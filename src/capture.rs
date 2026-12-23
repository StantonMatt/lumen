//! Screen capture: KWin's `zkde_screencast_unstable_v1` gives a PipeWire node for an output, and a
//! PipeWire stream delivers its frames as DMA-BUFs.
//!
//! KWin offers the protocol only to programs whose `.desktop` file lists it in
//! `X-KDE-Wayland-Interfaces` (see the README). The same goes for `org_kde_kwin_fake_input`, which
//! [`crate::input`] uses on a connection of its own.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::fd::RawFd;
use std::rc::Rc;
use std::time::Instant;

use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value, serialize::PodSerializer};
use spa::sys;
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};
use tokio::sync::watch;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_plasma::keystate::client::org_kde_kwin_keystate::OrgKdeKwinKeystate;
use wayland_protocols_plasma::output_order::v1::client::kde_output_order_v1::{self, KdeOutputOrderV1};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_stream_unstable_v1::{
	self as stream_v1, ZkdeScreencastStreamUnstableV1,
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::{
	Pointer, ZkdeScreencastUnstableV1,
};

use crate::input::fake::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;

/// KWin supplies tightly packed premultiplied RGBA8 and a hotspot in output pixels.
#[derive(Clone, PartialEq)]
pub struct Cursor {
	pub width: u16,
	pub height: u16,
	pub hotspot_x: u16,
	pub hotspot_y: u16,
	pub rgba: Vec<u8>,
}

type CursorSender = watch::Sender<Option<Cursor>>;
const MAX_CURSOR: u32 = 256;
const CURSOR_BYTES: usize =
	size_of::<sys::spa_meta_cursor>() + size_of::<sys::spa_meta_bitmap>() + (MAX_CURSOR * MAX_CURSOR * 4) as usize;

fn cursor_bitmap(data: &[u8], cursor: sys::spa_meta_cursor) -> Option<Cursor> {
	let offset = cursor.bitmap_offset as usize;
	let data = data.get(offset..)?;
	if offset < size_of::<sys::spa_meta_cursor>() || data.len() < size_of::<sys::spa_meta_bitmap>() {
		return None;
	}
	// SAFETY: the complete, integer-only SPA header fits, even at an unaligned offset.
	let bitmap = unsafe { data.as_ptr().cast::<sys::spa_meta_bitmap>().read_unaligned() };
	let sys::spa_rectangle { width, height } = bitmap.size;
	if bitmap.format != sys::SPA_VIDEO_FORMAT_RGBA
		|| (bitmap.offset as usize) < size_of::<sys::spa_meta_bitmap>()
		|| width > MAX_CURSOR
		|| height > MAX_CURSOR
		|| cursor.hotspot.x as u32 >= width
		|| cursor.hotspot.y as u32 >= height
		|| bitmap.stride < (width * 4) as i32
	{
		return None;
	}
	let mut rows = data.get(bitmap.offset as usize..)?.chunks_exact(bitmap.stride as usize);
	let mut rgba = Vec::with_capacity((width * height * 4) as usize);
	for _ in 0..height {
		rgba.extend_from_slice(&rows.next()?[..width as usize * 4]);
	}
	Some(Cursor {
		width: width as u16,
		height: height as u16,
		hotspot_x: cursor.hotspot.x as u16,
		hotspot_y: cursor.hotspot.y as u16,
		rgba,
	})
}

fn update_cursor(data: &[u8], tx: &CursorSender, hidden: &mut Option<Cursor>) {
	if data.len() < size_of::<sys::spa_meta_cursor>() {
		return;
	}
	// SAFETY: the complete integer-only cursor header fits.
	let cursor = unsafe { data.as_ptr().cast::<sys::spa_meta_cursor>().read_unaligned() };
	// KWin sets id to zero outside the output and can reuse the same shape on return.
	if cursor.id == 0 {
		if tx.borrow().is_some() {
			*hidden = tx.send_replace(None);
		}
	} else if cursor.bitmap_offset == 0 {
		if hidden.is_some() {
			tx.send_replace(hidden.take());
		}
	} else {
		*hidden = None;
		let next = cursor_bitmap(data, cursor);
		if *tx.borrow() != next {
			tx.send_replace(next);
		}
	}
}

/// DRM fourccs of the formats offered to KWin (BGRx and BGRA in memory).
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const ARGB8888: u32 = u32::from_le_bytes(*b"AR24");

/// An output as KWin describes it.
#[derive(Clone)]
pub(crate) struct Output {
	wl_output: wl_output::WlOutput,
	/// Connector name.
	name: String,
	/// Current mode, in pixels.
	pub size: (u32, u32),
	/// Its refresh rate in Hz, rounded.
	refresh: u32,
	/// Position and size in KWin's global (logical) coordinates: x, y, width, height.
	pub logical: (i32, i32, i32, i32),
}

#[derive(Default)]
pub(crate) struct Wayland {
	screencast: Option<ZkdeScreencastUnstableV1>,
	/// Bind `org_kde_kwin_fake_input`: KWin adds an input device for each binding.
	bind_fake_input: bool,
	pub fake_input: Option<OrgKdeKwinFakeInput>,
	/// Lock key states, bound with fake input, and its last reported Caps Lock state.
	pub keystate: Option<OrgKdeKwinKeystate>,
	pub caps: Option<u32>,
	/// Keyboard layouts KWin has announced. It switches for a character the layout lacks.
	pub layouts: u32,
	keyboard: Option<wl_keyboard::WlKeyboard>,
	xdg_outputs: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
	pub outputs: Vec<Output>,
	primary: Option<String>,
	/// KWin's answer to `stream_output`: the PipeWire node, or why it failed.
	node: Option<Result<u32, String>>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Wayland {
	fn event(
		state: &mut Self,
		registry: &wl_registry::WlRegistry,
		event: wl_registry::Event,
		_: &(),
		_: &Connection,
		qh: &QueueHandle<Self>,
	) {
		if let wl_registry::Event::Global {
			name,
			interface,
			version,
		} = event
		{
			match interface.as_str() {
				"kde_output_order_v1" => {
					registry.bind::<KdeOutputOrderV1, _, _>(name, 1, qh, ());
				},
				"wl_output" if version >= 4 => {
					let wl_output = registry.bind::<wl_output::WlOutput, _, _>(name, 4, qh, ());
					state.outputs.push(Output {
						wl_output,
						name: String::new(),
						size: (0, 0),
						refresh: 0,
						logical: (0, 0, 0, 0),
					});
				},
				"zkde_screencast_unstable_v1" => state.screencast = Some(registry.bind(name, version.min(4), qh, ())),
				"org_kde_kwin_fake_input" if version >= 4 && state.bind_fake_input => {
					state.fake_input = Some(registry.bind(name, version.min(6), qh, ()))
				},
				// Older versions make KWin copy the layout for each client.
				"wl_seat" if version >= 7 && state.bind_fake_input => {
					registry.bind::<wl_seat::WlSeat, _, _>(name, 7, qh, ());
				},
				"org_kde_kwin_keystate" if state.bind_fake_input => {
					state.keystate = Some(registry.bind(name, 1, qh, ()))
				},
				"zxdg_output_manager_v1" if version >= 2 => state.xdg_outputs = Some(registry.bind(name, 2, qh, ())),
				_ => {},
			}
		}
	}
}

impl Dispatch<wl_seat::WlSeat, ()> for Wayland {
	fn event(
		state: &mut Self,
		seat: &wl_seat::WlSeat,
		event: wl_seat::Event,
		_: &(),
		_: &Connection,
		qh: &QueueHandle<Self>,
	) {
		// Asking a seat without a keyboard for one is a protocol error.
		if let wl_seat::Event::Capabilities {
			capabilities: WEnum::Value(has),
		} = event && has.contains(wl_seat::Capability::Keyboard)
			&& state.keyboard.is_none()
		{
			state.keyboard = Some(seat.get_keyboard(qh, ()));
		}
	}
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Wayland {
	fn event(
		state: &mut Self,
		_: &wl_keyboard::WlKeyboard,
		event: wl_keyboard::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_keyboard::Event::Keymap { .. } = event {
			state.layouts += 1;
		}
	}
}

impl Dispatch<KdeOutputOrderV1, ()> for Wayland {
	fn event(
		state: &mut Self,
		_: &KdeOutputOrderV1,
		event: kde_output_order_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let kde_output_order_v1::Event::Output { output_name } = event {
			state.primary.get_or_insert(output_name);
		}
	}
}

impl Dispatch<wl_output::WlOutput, ()> for Wayland {
	fn event(
		state: &mut Self,
		output: &wl_output::WlOutput,
		event: wl_output::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let Some(entry) = state.outputs.iter_mut().find(|o| o.wl_output.id() == output.id()) else {
			return;
		};
		match event {
			wl_output::Event::Name { name } => entry.name = name,
			wl_output::Event::Mode {
				flags: WEnum::Value(flags),
				width,
				height,
				refresh,
			} if flags.contains(wl_output::Mode::Current) => {
				entry.size = (width as u32, height as u32);
				entry.refresh = (refresh as u32 + 500) / 1000;
			},
			_ => {},
		}
	}
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, wl_output::WlOutput> for Wayland {
	fn event(
		state: &mut Self,
		_: &zxdg_output_v1::ZxdgOutputV1,
		event: zxdg_output_v1::Event,
		output: &wl_output::WlOutput,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let Some(entry) = state.outputs.iter_mut().find(|o| o.wl_output.id() == output.id()) else {
			return;
		};
		match event {
			zxdg_output_v1::Event::LogicalPosition { x, y } => (entry.logical.0, entry.logical.1) = (x, y),
			zxdg_output_v1::Event::LogicalSize { width, height } => {
				(entry.logical.2, entry.logical.3) = (width, height)
			},
			_ => {},
		}
	}
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for Wayland {
	fn event(
		state: &mut Self,
		_: &ZkdeScreencastStreamUnstableV1,
		event: stream_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		state.node = match event {
			stream_v1::Event::Created { node } => Some(Ok(node)),
			stream_v1::Event::Failed { error } => Some(Err(error)),
			stream_v1::Event::Closed => Some(Err("KWin closed the stream".to_string())),
			_ => return,
		};
	}
}

delegate_noop!(Wayland: ignore ZkdeScreencastUnstableV1);
delegate_noop!(Wayland: ignore OrgKdeKwinFakeInput);
delegate_noop!(Wayland: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

/// A connection to KWin and the output named `name` on it, with a fake input device if asked.
pub(crate) fn connect(
	name: &str,
	fake_input: bool,
) -> Result<(Connection, EventQueue<Wayland>, Wayland, usize), String> {
	let connection = Connection::connect_to_env().map_err(|e| format!("Failed to connect to Wayland: {e}"))?;
	let mut queue = connection.new_event_queue();
	connection.display().get_registry(&queue.handle(), ());
	let mut state = Wayland {
		bind_fake_input: fake_input,
		..Default::default()
	};
	let error = |e| format!("Wayland roundtrip failed: {e}");
	queue.roundtrip(&mut state).map_err(error)?;
	if let Some(manager) = &state.xdg_outputs {
		for output in &state.outputs {
			manager.get_xdg_output(&output.wl_output, &queue.handle(), output.wl_output.clone());
		}
	}
	// The second roundtrip gets the outputs' names, modes and positions.
	queue.roundtrip(&mut state).map_err(error)?;
	let index = if name.is_empty() {
		state
			.outputs
			.iter()
			.enumerate()
			.filter(|(_, o)| !o.name.is_empty() && o.size.0 > 0 && o.size.1 > 0)
			.max_by_key(|(_, o)| {
				(
					Some(&o.name) == state.primary.as_ref(),
					u64::from(o.size.0) * u64::from(o.size.1),
				)
			})
			.map(|(i, _)| i)
			.ok_or("No active outputs")?
	} else {
		state.outputs.iter().position(|o| o.name == name).ok_or_else(|| {
			let names: Vec<&str> = state.outputs.iter().map(|o| o.name.as_str()).collect();
			format!("No output named {name}; there are {names:?}")
		})?
	};
	Ok((connection, queue, state, index))
}

/// Resolve the default once so input and capture always target the same connector.
pub fn default_output() -> Result<String, String> {
	let (_, _, mut state, index) = connect("", false)?;
	Ok(state.outputs.swap_remove(index).name)
}

/// The current width, height and refresh rate of the output named `name`.
pub fn output_mode(name: &str) -> Result<(u32, u32, u32), String> {
	let (_, _, state, index) = connect(name, false)?;
	let output = &state.outputs[index];
	Ok((output.size.0, output.size.1, output.refresh))
}

/// A KWin screencast of one output. Dropping it ends the screencast.
pub struct Screencast {
	cursor: Option<CursorSender>,
	connection: Connection,
	stream: ZkdeScreencastStreamUnstableV1,
	/// The PipeWire node with the output's frames.
	pub node: u32,
	/// The output's size.
	pub size: (u32, u32),
}

impl Screencast {
	/// A sender requests shape and visibility changes only. Without it, KWin embeds the pointer.
	pub fn start(output: &str, cursor: Option<CursorSender>) -> Result<Self, String> {
		let (connection, mut queue, mut state, index) = connect(output, false)?;
		let screencast = state.screencast.clone().ok_or(
			"KWin did not offer zkde_screencast_unstable_v1: run ./install.sh, then log \
			 out and in (or set KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 for KWin)",
		)?;
		let Output { wl_output, size, .. } = state.outputs[index].clone();
		let pointer = if cursor.is_some() {
			Pointer::Metadata
		} else {
			Pointer::Embedded
		};
		let stream = screencast.stream_output(&wl_output, pointer as u32, &queue.handle(), ());
		while state.node.is_none() {
			queue
				.blocking_dispatch(&mut state)
				.map_err(|e| format!("Wayland dispatch failed: {e}"))?;
		}
		let node = state.node.take().expect("checked above")?;
		Ok(Self {
			cursor,
			connection,
			stream,
			node,
			size,
		})
	}
}

impl Drop for Screencast {
	fn drop(&mut self) {
		self.stream.close();
		let _ = self.connection.flush();
	}
}

/// A dequeued DMA-BUF, valid until returned to PipeWire or removed by the stream.
pub struct Buffer {
	pub damage: Option<Vec<[u32; 4]>>,
	/// Tells the stream's buffers apart for as long as the stream has them.
	raw: *mut pw::sys::pw_buffer,
	pub captured_at: Instant,
	pub fd: RawFd,
	pub width: u32,
	pub height: u32,
	/// DRM fourcc.
	pub format: u32,
	pub modifier: u64,
	/// Offset and stride of each plane.
	pub planes: Vec<(u64, u64)>,
}

impl Buffer {
	pub fn key(&self) -> usize {
		self.raw as usize
	}
}

/// What a capture stream calls on its thread.
pub trait Handler {
	type Command;
	/// Called for each valid captured frame; `coalesced` is true if it replaced an unsubmitted one.
	fn captured(&mut self, _coalesced: bool) {}
	/// Return true when done reading, or false to retry after the next command.
	fn frame(&mut self, buffer: &Buffer) -> bool;
	/// The stream no longer uses the buffer with this key.
	fn buffer_removed(&mut self, key: usize);
	/// The stream's format changed: buffers seen so far may not be used again.
	fn format_changed(&mut self);
	/// A command and whether a fresh capture awaits submission. False ends the stream.
	fn command(&mut self, command: Self::Command, pending: bool) -> bool;
}

// All callbacks run on one PipeWire loop. Keep at most the latest valid capture while
// the sender is busy. Returning it early would let KWin overwrite the final change.
struct Capture<H> {
	handler: H,
	pending: Option<Buffer>,
}

impl<H: Handler> Capture<H> {
	fn release(&mut self, stream: &pw::stream::Stream) {
		if let Some(buffer) = self.pending.take() {
			// SAFETY: only dequeue installs a buffer. remove_buffer clears it before
			// PipeWire destroys it. No GPU reads survive a successful frame callback.
			unsafe { stream.queue_raw_buffer(buffer.raw) };
		}
	}

	fn submit(&mut self, stream: &pw::stream::Stream) {
		if let Some(buffer) = &self.pending
			&& self.handler.frame(buffer)
		{
			self.release(stream);
		}
	}
}

fn serialize(object: Object) -> Vec<u8> {
	PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
		.expect("serializing to memory does not fail")
		.0
		.into_inner()
}

/// A video format KWin can offer: DMA-BUFs of `size` with one of `modifiers`, up to `fps` frames a
/// second.
fn format_param(format: VideoFormat, (width, height): (u32, u32), fps: u32, modifiers: &[u64]) -> Vec<u8> {
	let modifiers: Vec<i64> = modifiers.iter().map(|&m| m as i64).collect();
	let mut properties = vec![
		Property::new(
			FormatProperties::MediaType.as_raw(),
			Value::Id(Id(MediaType::Video.as_raw())),
		),
		Property::new(
			FormatProperties::MediaSubtype.as_raw(),
			Value::Id(Id(MediaSubtype::Raw.as_raw())),
		),
		Property::new(FormatProperties::VideoFormat.as_raw(), Value::Id(Id(format.as_raw()))),
		Property {
			key: FormatProperties::VideoModifier.as_raw(),
			flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
			value: Value::Choice(ChoiceValue::Long(Choice(
				ChoiceFlags::empty(),
				ChoiceEnum::Enum {
					default: modifiers[0],
					alternatives: modifiers,
				},
			))),
		},
		// The output's size only: the encoder is made for it.
		Property::new(
			FormatProperties::VideoSize.as_raw(),
			Value::Rectangle(Rectangle { width, height }),
		),
	];
	// A variable frame rate: KWin sends a frame when the output changes, at most `fps` a second.
	properties.push(Property::new(
		FormatProperties::VideoFramerate.as_raw(),
		Value::Fraction(Fraction { num: 0, denom: 1 }),
	));
	properties.push(Property::new(
		FormatProperties::VideoMaxFramerate.as_raw(),
		Value::Choice(ChoiceValue::Fraction(Choice(
			ChoiceFlags::empty(),
			ChoiceEnum::Range {
				default: Fraction { num: fps, denom: 1 },
				min: Fraction { num: 0, denom: 1 },
				max: Fraction { num: fps, denom: 1 },
			},
		))),
	));
	serialize(Object {
		type_: SpaTypes::ObjectParamFormat.as_raw(),
		id: ParamType::EnumFormat.as_raw(),
		properties,
	})
}

/// Run the screencast's capture stream on this thread until the handler or the stream ends it.
pub fn run<H: Handler + 'static>(
	screencast: &Screencast,
	fps: u32,
	modifiers: &[u64],
	commands: pw::channel::Receiver<H::Command>,
	handler: H,
) -> Result<(), String> {
	if modifiers.is_empty() {
		return Err("The encoder can import no DMA-BUF modifier".to_string());
	}
	pw::init();
	let error = |e: pw::Error| format!("PipeWire: {e}");
	let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(error)?;
	let context = pw::context::ContextRc::new(&main_loop, None).map_err(error)?;
	let core = context.connect_rc(None).map_err(error)?;
	let stream = pw::stream::StreamRc::new(
		core,
		"lumen",
		pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Video",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_ROLE => "Screen",
		},
	)
	.map_err(error)?;

	let capture = Rc::new(RefCell::new(Capture { handler, pending: None }));
	let failure: Rc<RefCell<Option<String>>> = Rc::default();
	let _listener = stream
		.add_local_listener_with_user_data(VideoInfoRaw::default())
		.state_changed({
			let (main_loop, failure) = (main_loop.clone(), failure.clone());
			move |_, _, _, state| match state {
				pw::stream::StreamState::Error(e) => {
					*failure.borrow_mut() = Some(format!("PipeWire stream failed: {e}"));
					main_loop.quit();
				},
				pw::stream::StreamState::Unconnected => {
					*failure.borrow_mut() = Some("PipeWire stream disconnected".to_string());
					main_loop.quit();
				},
				state => tracing::debug!("PipeWire stream: {state:?}"),
			}
		})
		.param_changed({
			let (main_loop, failure, capture) = (main_loop.clone(), failure.clone(), capture.clone());
			let size = screencast.size;
			let metadata = screencast.cursor.is_some();
			move |stream, format, id, param| {
				if id != ParamType::Format.as_raw() {
					return;
				}
				capture.borrow_mut().release(stream);
				let Some(param) = param else {
					return;
				};
				if format.parse(param).is_err() {
					tracing::warn!("Failed to parse the capture format");
					return;
				}
				// KWin picks the modifier and sends the format again.
				if format.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED != 0 {
					return;
				}
				if (format.size().width, format.size().height) != size {
					*failure.borrow_mut() = Some(format!(
						"The output changed size to {}x{}; the stream is {}x{}",
						format.size().width,
						format.size().height,
						size.0,
						size.1
					));
					main_loop.quit();
					return;
				}
				capture.borrow_mut().handler.format_changed();
				tracing::info!(
					"Capturing {:?} {}x{}, modifier {:#x}, up to {}/{} fps",
					format.format(),
					format.size().width,
					format.size().height,
					format.modifier(),
					format.max_framerate().num,
					format.max_framerate().denom
				);
				// DMA-BUFs only.
				let buffers = serialize(Object {
					type_: SpaTypes::ObjectParamBuffers.as_raw(),
					id: ParamType::Buffers.as_raw(),
					properties: vec![Property::new(
						spa::sys::SPA_PARAM_BUFFERS_dataType,
						Value::Int(1 << spa::buffer::DataType::DmaBuf.as_raw()),
					)],
				});
				let mut params = vec![Pod::from_bytes(&buffers).expect("serialized above")];
				let meta = |kind, size| {
					serialize(Object {
						type_: SpaTypes::ObjectParamMeta.as_raw(),
						id: ParamType::Meta.as_raw(),
						properties: vec![
							Property::new(sys::SPA_PARAM_META_type, Value::Id(Id(kind))),
							Property::new(sys::SPA_PARAM_META_size, size),
						],
					})
				};
				let bytes = size_of::<[sys::spa_meta_region; 16]>() as i32;
				let damage = meta(sys::SPA_META_VideoDamage, Value::Int(bytes));
				params.push(Pod::from_bytes(&damage).expect("serialized above"));
				let cursor;
				if metadata {
					cursor = meta(sys::SPA_META_Cursor, Value::Int(CURSOR_BYTES as i32));
					params.push(Pod::from_bytes(&cursor).expect("serialized above"));
				}
				if let Err(e) = stream.update_params(&mut params) {
					tracing::warn!("Failed to set the PipeWire buffer parameters: {e}");
				}
			}
		})
		.remove_buffer({
			let capture = capture.clone();
			move |_, _, buffer| {
				let mut c = capture.borrow_mut();
				if c.pending.as_ref().is_some_and(|pending| pending.raw == buffer) {
					c.pending = None;
				}
				c.handler.buffer_removed(buffer as usize);
			}
		})
		.process({
			let cursor = screencast.cursor.clone();
			let mut hidden = None;
			let capture = capture.clone();
			move |stream, format| {
				let mut c = capture.borrow_mut();
				let mut fresh = false;
				loop {
					// SAFETY: each buffer is returned once to this stream, or removed by it.
					let raw = unsafe { stream.dequeue_raw_buffer() };
					if raw.is_null() {
						break;
					}
					// Read metadata before dmabuf discards cursor-only chunks marked CORRUPTED by KWin.
					if let Some(tx) = &cursor
						&& let Some(b) = unsafe { (*raw).buffer.as_ref() }
						&& let Some(m) = unsafe { sys::spa_buffer_find_meta(b, sys::SPA_META_Cursor).as_ref() }
						&& !m.data.is_null()
						&& m.size as usize <= CURSOR_BYTES
					{
						// SAFETY: PipeWire owns m.size bytes until this buffer is returned.
						let data = unsafe { std::slice::from_raw_parts(m.data.cast(), m.size as usize) };
						update_cursor(data, tx, &mut hidden);
					}
					if let Some(mut buffer) = unsafe { dmabuf(raw, format) } {
						if let Some(old) = &mut c.pending {
							// The newest image also contains the changes we never submitted.
							buffer.damage = old.damage.take().zip(buffer.damage).and_then(|(mut a, b)| {
								a.extend(b);
								(a.len() <= 256).then_some(a)
							});
						}
						let coalesced = c.pending.is_some();
						c.handler.captured(coalesced);
						c.release(stream);
						c.pending = Some(buffer);
						fresh = true;
					} else {
						unsafe { stream.queue_raw_buffer(raw) };
					}
				}
				if fresh || cursor.is_none() {
					c.submit(stream);
				}
			}
		})
		.register()
		.map_err(error)?;

	let params: Vec<Vec<u8>> = [VideoFormat::BGRx, VideoFormat::BGRA]
		.into_iter()
		.map(|format| format_param(format, screencast.size, fps, modifiers))
		.collect();
	let mut params: Vec<&Pod> = params
		.iter()
		.map(|p| Pod::from_bytes(p).expect("serialized above"))
		.collect();
	stream
		.connect(
			spa::utils::Direction::Input,
			Some(screencast.node),
			pw::stream::StreamFlags::AUTOCONNECT,
			&mut params,
		)
		.map_err(error)?;

	// PipeWire's channel holds its lock while its callback runs, and other threads wait for that
	// lock to send. So commands only queue up there, and run from a second channel that no other
	// thread uses.
	let queued: Rc<RefCell<VecDeque<H::Command>>> = Rc::default();
	let (wake_tx, wake_rx) = pw::channel::channel::<()>();
	let _wake = wake_rx.attach(main_loop.loop_(), {
		let (main_loop, queued) = (main_loop.clone(), queued.clone());
		let (capture, stream) = (capture.clone(), stream.clone());
		move |()| loop {
			let Some(command) = queued.borrow_mut().pop_front() else {
				break;
			};
			let mut c = capture.borrow_mut();
			let pending = c.pending.is_some();
			if !c.handler.command(command, pending) {
				queued.borrow_mut().clear();
				main_loop.quit();
				return;
			}
			c.submit(&stream);
		}
	});
	let _commands = commands.attach(main_loop.loop_(), move |command| {
		let mut queue = queued.borrow_mut();
		queue.push_back(command);
		if queue.len() == 1 {
			let _ = wake_tx.send(());
		}
	});
	main_loop.run();
	let failure = failure.take();
	capture.borrow_mut().release(&stream);
	let _ = stream.disconnect();
	match failure {
		Some(failure) => Err(failure),
		None => Ok(()),
	}
}

/// PipeWire must own the metadata until the last region has been read.
unsafe fn damage(meta: Option<&sys::spa_meta>, size: Rectangle) -> Option<Vec<[u32; 4]>> {
	let stride = size_of::<sys::spa_meta_region>() as u32;
	let m = meta.filter(|m| !m.data.is_null() && m.size <= 256 * stride && m.size.is_multiple_of(stride))?;
	let mut rects = Vec::new();
	for i in 0..(m.size / stride) as usize {
		// SAFETY: each integer-only region fits in the dequeued metadata, even if unaligned.
		let r = unsafe { m.data.cast::<sys::spa_meta_region>().add(i).read_unaligned() }.region;
		let (x, y, w, h) = (r.position.x as u32, r.position.y as u32, r.size.width, r.size.height);
		if w == 0 || h == 0 {
			break;
		}
		let (right, bottom) = (x.checked_add(w)?, y.checked_add(h)?);
		if right > size.width || bottom > size.height {
			return None;
		}
		rects.push([x, y, right, bottom]);
	}
	(!rects.is_empty()).then_some(rects)
}

/// The DMA-BUF of a dequeued buffer, or `None` if it isn't a whole one: buffers without data, a
/// corrupted or empty frame, or planes that aren't DMA-BUFs of the same fd.
///
/// # Safety
/// `buffer` must be dequeued from a stream and not queued again yet.
unsafe fn dmabuf(buffer: *mut pw::sys::pw_buffer, format: &VideoInfoRaw) -> Option<Buffer> {
	let skip = |why: &str| tracing::debug!("Skipping a captured buffer: {why}");
	// SAFETY: a dequeued buffer and the data it points to stay valid until it is queued again.
	let spa_buffer = unsafe { (*buffer).buffer.as_ref() }?;
	if spa_buffer.datas.is_null() || spa_buffer.n_datas == 0 {
		skip("no data");
		return None;
	}
	let datas = unsafe { std::slice::from_raw_parts(spa_buffer.datas, spa_buffer.n_datas as usize) };
	let first = &datas[0];
	let mut planes = Vec::new();
	for data in datas {
		let Some(chunk) = (unsafe { data.chunk.as_ref() }) else {
			skip("no chunk");
			return None;
		};
		if data.type_ != spa::sys::SPA_DATA_DmaBuf || data.fd < 0 || data.fd != first.fd {
			skip("not a DMA-BUF, or planes in several");
			return None;
		}
		if chunk.flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 || chunk.stride <= 0 {
			skip("corrupted");
			return None;
		}
		planes.push((u64::from(chunk.offset), chunk.stride as u64));
	}
	if unsafe { (*first.chunk).size } == 0 {
		skip("empty");
		return None;
	}
	let meta = unsafe { sys::spa_buffer_find_meta(spa_buffer, sys::SPA_META_VideoDamage).as_ref() };
	Some(Buffer {
		damage: unsafe { damage(meta, format.size()) },
		raw: buffer,
		captured_at: Instant::now(),
		fd: first.fd as RawFd,
		width: format.size().width,
		height: format.size().height,
		format: if format.format() == VideoFormat::BGRA {
			ARGB8888
		} else {
			XRGB8888
		},
		modifier: format.modifier(),
		planes,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn damage_requires_complete_in_bounds_regions() {
		let size = Rectangle { width: 100, height: 80 };
		assert_eq!(unsafe { damage(None, size) }, None);
		let read = |mut words: [u32; 8], bytes| {
			let m = sys::spa_meta {
				type_: sys::SPA_META_VideoDamage,
				size: bytes,
				data: words.as_mut_ptr().cast(),
			};
			// SAFETY: two initialized regions live through the call.
			unsafe { damage(Some(&m), size) }
		};
		assert_eq!(read([98, 60, 2, 20, 0, 0, 0, 0], 32), Some(vec![[98, 60, 100, 80]]));
		assert_eq!(read([0; 8], 32), None);
		assert_eq!(read([1; 8], 31), None);
		assert_eq!(read([1, 1, 1, 1, 99, 0, 2, 3], 32), None);
		assert_eq!(read([u32::MAX, 0, 1, 1, 0, 0, 0, 0], 32), None);
	}

	#[test]
	fn cursor_updates() {
		let (tx, mut rx) = watch::channel(None);
		let mut hidden = None;
		let mut send = |header: [u32; 12]| {
			let mut data: Vec<_> = header.into_iter().flat_map(u32::to_ne_bytes).collect();
			data.extend([1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0]);
			update_cursor(&data, &tx, &mut hidden);
		};
		let shape = [1, 0, 10, 20, 0, 1, 28, sys::SPA_VIDEO_FORMAT_RGBA, 1, 2, 8, 20];
		send(shape);
		let saved = rx.borrow_and_update().clone().unwrap();
		assert_eq!(saved.rgba, [1, 2, 3, 4, 5, 6, 7, 8]);
		let mut motion = shape;
		motion[2] += 1;
		motion[6] = 0;
		send(motion);
		send(shape);
		assert!(!rx.has_changed().unwrap());
		send([0; 12]);
		assert!(rx.borrow_and_update().is_none());
		send(motion);
		assert!(rx.borrow_and_update().as_ref() == Some(&saved));
		let cursor = [(4, u32::MAX), (5, 2), (6, 27), (6, u32::MAX)];
		let bitmap = [(7, 0), (8, 0), (9, 257), (10, 3), (10, u32::MAX), (11, 19), (11, 21)];
		for (index, value) in cursor.into_iter().chain(bitmap) {
			let mut bad = shape;
			bad[index] = value;
			send(bad);
			assert!(rx.borrow().is_none());
			send(shape);
		}
	}
}
