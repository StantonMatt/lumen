//! Screen capture: KWin's `zkde_screencast_unstable_v1` gives a PipeWire node for an output, and a
//! PipeWire stream delivers its frames as DMA-BUFs.
//!
//! KWin offers the protocol only to programs whose `.desktop` file lists it in
//! `X-KDE-Wayland-Interfaces` (see the README). The same goes for `org_kde_kwin_fake_input`, which
//! [`crate::input`] uses on a connection of its own.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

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

/// A KWin screencast of one output or a part of it. Dropping it ends the screencast.
pub struct Screencast {
	cursor: Option<CursorSender>,
	connection: Connection,
	stream: ZkdeScreencastStreamUnstableV1,
	/// The PipeWire node with its frames.
	pub node: u32,
	/// Its place on the output and its size, in pixels.
	pub at: (u32, u32),
	pub size: (u32, u32),
}

impl Screencast {
	/// Cast the output, or a part of it. A sender requests shape and visibility changes only. Without it, KWin embeds
	/// the pointer.
	pub fn start(output: &str, part: Option<[i32; 4]>, cursor: Option<CursorSender>) -> Result<Self, String> {
		let (connection, mut queue, mut state, index) = connect(output, false)?;
		let screencast = state.screencast.clone().ok_or(
			"KWin did not offer zkde_screencast_unstable_v1: run ./install.sh, then log \
			 out and in (or set KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 for KWin)",
		)?;
		let Output {
			wl_output,
			size,
			logical,
			..
		} = state.outputs[index].clone();
		let pointer = if cursor.is_some() {
			Pointer::Metadata
		} else {
			Pointer::Embedded
		} as u32;
		let handle = queue.handle();
		let (stream, [x, y, width, height]) = if let Some(part) = part {
			// The logical size is rounded, but scales come in steps of 1/120. With 0, KWin takes the monitor's own.
			let scale = (f64::from(size.0) / f64::from(logical.2) * 120.0).round() / 120.0;
			let [x, y, width, height] = part;
			let (x, y, width, height) = (logical.0 + x, logical.1 + y, width as u32, height as u32);
			let stream = screencast.stream_region(x, y, width, height, 0.0, pointer, &handle, ());
			(stream, part.map(|n| (f64::from(n) * scale).round() as u32))
		} else {
			let stream = screencast.stream_output(&wl_output, pointer, &handle, ());
			(stream, [0, 0, size.0, size.1])
		};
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
			// Each number is rounded on its own.
			at: (
				x.min(size.0.saturating_sub(width)),
				y.min(size.1.saturating_sub(height)),
			),
			size: (width, height),
		})
	}
}

impl Drop for Screencast {
	fn drop(&mut self) {
		self.stream.close();
		let _ = self.connection.flush();
	}
}

/// A DMA-BUF that KWin sent, valid while a `Hold` keeps KWin out of it.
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

/// Buffers KWin sent that never arrived, and what became of the pictures in them.
#[derive(Clone, Copy)]
pub enum Missed {
	/// All of them, with or without a picture.
	All,
	Rescued,
	/// KWin was already using the buffer again, so a picture may be lost until the next one.
	Refused,
	/// KWin had already sent something newer in it, so a picture may be lost until the next one.
	Stale,
}

/// What a capture stream calls on its thread.
pub trait Handler {
	type Command;
	/// Called for each valid captured frame; `coalesced` is true if it replaced an unsubmitted one.
	fn captured(&mut self, _coalesced: bool) {}
	fn missed(&mut self, _what: Missed, _count: u64) {}
	/// While false, KWin draws nothing for this stream.
	fn wanted(&self) -> bool;
	/// The buffer goes back to KWin when this returns, so nothing may read it after that.
	fn frame(&mut self, buffer: &Buffer);
	/// The stream no longer uses the buffer with this key.
	fn buffer_removed(&mut self, key: usize);
	/// The stream's format changed: buffers seen so far may not be used again.
	fn format_changed(&mut self);
	/// False ends the stream.
	fn command(&mut self, command: Self::Command) -> bool;
}

/// The damage of a picture that replaces an unsubmitted one. The newest image also contains the
/// changes we never submitted.
pub fn merge(old: Option<Vec<[u32; 4]>>, new: Option<Vec<[u32; 4]>>) -> Option<Vec<[u32; 4]>> {
	old.zip(new).and_then(|(mut a, b)| {
		a.extend(b);
		(a.len() <= 256).then_some(a)
	})
}

/// A buffer's metadata of one kind, shared with KWin.
fn metadata<T>(raw: *mut pw::sys::pw_buffer, kind: sys::spa_meta_type) -> Option<*mut T> {
	// SAFETY: the stream keeps a buffer's metadata mapped until it removes the buffer.
	let meta = unsafe { sys::spa_buffer_find_meta((*raw).buffer, kind).as_ref() }?;
	(!meta.data.is_null() && meta.size as usize >= size_of::<T>()).then(|| meta.data.cast())
}

/// The number KWin gives each buffer it sends. It writes a new one only after drawing.
fn sequence(raw: *mut pw::sys::pw_buffer) -> Option<u64> {
	let header = metadata::<sys::spa_meta_header>(raw, sys::SPA_META_Header)?;
	// SAFETY: mapped and large enough, see `metadata`.
	Some(unsafe { (&raw const (*header).seq).read_volatile() })
}

/// Keeps KWin from drawing into a buffer until this is dropped.
enum Hold<'a> {
	/// It arrived, and goes back to the stream.
	Arrived(&'a pw::stream::Stream, *mut pw::sys::pw_buffer),
	/// It never arrived. PipeWire counts a buffer's users: it adds one before KWin draws, and gives
	/// KWin nothing if someone else is counted already.
	Claimed(&'a AtomicU32),
}

impl Drop for Hold<'_> {
	fn drop(&mut self) {
		match *self {
			// SAFETY: made once for each dequeued buffer, and no GPU reads of it are left.
			Hold::Arrived(stream, raw) => unsafe { stream.queue_raw_buffer(raw) },
			Hold::Claimed(users) => {
				users.fetch_sub(1, Ordering::SeqCst);
			},
		}
	}
}

/// Hold the buffer KWin sent as `number`, if it still has the same content.
fn claim<'a>(buffers: &[*mut pw::sys::pw_buffer], number: u64) -> Result<(*mut pw::sys::pw_buffer, Hold<'a>), Missed> {
	let found = buffers.iter().find(|&&raw| sequence(raw) == Some(number));
	let raw = *found.ok_or(Missed::Stale)?;
	let busy = metadata::<sys::spa_meta_busy>(raw, sys::SPA_META_Busy).ok_or(Missed::Refused)?;
	// SAFETY: mapped and large enough, see `metadata`. KWin's side also changes the count atomically.
	// The stream removes buffers only between two rounds, and no hold lasts longer than one.
	let users = unsafe { AtomicU32::from_ptr(&raw mut (*busy).count) };
	let others = users.fetch_add(1, Ordering::SeqCst);
	let hold = Hold::Claimed(users);
	if others > 0 {
		return Err(Missed::Refused);
	}
	// KWin may have sent it again just before the claim.
	(sequence(raw) == Some(number))
		.then_some((raw, hold))
		.ok_or(Missed::Stale)
}

fn serialize(object: Object) -> Vec<u8> {
	PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
		.expect("serializing to memory does not fail")
		.0
		.into_inner()
}

/// A video format KWin can offer: DMA-BUFs of `size` with one of `modifiers`, up to `fps` frames a
/// second, or without a limit if that is 0.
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
	// A variable frame rate: KWin sends a frame when the output changes.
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

/// Commands to a handler, and those it hasn't had yet.
pub type Commands<C> = (pw::channel::Receiver<C>, VecDeque<C>);

/// Run the screencast's capture stream on this thread until the handler or the stream ends it. Returns the commands for
/// the next screencast.
pub fn run<H: Handler + 'static>(
	screencast: &Screencast,
	fps: u32,
	modifiers: &[u64],
	(commands, waiting): Commands<H::Command>,
	handler: H,
) -> Result<Commands<H::Command>, String> {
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

	// All callbacks run on one PipeWire loop.
	let handler = Rc::new(RefCell::new(handler));
	let buffers: Rc<RefCell<Vec<*mut pw::sys::pw_buffer>>> = Rc::default();
	let failure: Rc<RefCell<Option<String>>> = Rc::default();
	let started = Rc::new(Cell::new(false));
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
			let (main_loop, failure, handler) = (main_loop.clone(), failure.clone(), handler.clone());
			let size = screencast.size;
			let metadata = screencast.cursor.is_some();
			move |stream, format, id, param| {
				if id != ParamType::Format.as_raw() {
					return;
				}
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
				handler.borrow_mut().format_changed();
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
					properties: vec![
						// KWin's maximum. The longer its round, the more time to read each buffer.
						Property::new(spa::sys::SPA_PARAM_BUFFERS_buffers, Value::Int(4)),
						Property::new(
							spa::sys::SPA_PARAM_BUFFERS_dataType,
							Value::Int(1 << spa::buffer::DataType::DmaBuf.as_raw()),
						),
					],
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
				let header = meta(
					sys::SPA_META_Header,
					Value::Int(size_of::<sys::spa_meta_header>() as i32),
				);
				params.push(Pod::from_bytes(&header).expect("serialized above"));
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
		.add_buffer({
			let buffers = buffers.clone();
			move |_, _, buffer| buffers.borrow_mut().push(buffer)
		})
		.remove_buffer({
			let (handler, buffers) = (handler.clone(), buffers.clone());
			move |_, _, buffer| {
				handler.borrow_mut().buffer_removed(buffer as usize);
				buffers.borrow_mut().retain(|&b| b != buffer);
			}
		})
		.process({
			let cursor = screencast.cursor.clone();
			let mut hidden = None;
			let (handler, started) = (handler.clone(), started.clone());
			// KWin's number of the last buffer that arrived.
			let mut last = None;
			// What changed since the last picture handed on, `None` if unknown.
			let mut damage = Some(Vec::new());
			move |stream, format| {
				let mut handler = handler.borrow_mut();
				let mut newest = None;
				let mut unread = None;
				loop {
					// SAFETY: the buffer's `Hold` returns it once to this stream.
					let raw = unsafe { stream.dequeue_raw_buffer() };
					if raw.is_null() {
						break;
					}
					let arrived = Ok((raw, Hold::Arrived(stream, raw)));
					// PipeWire hands over only the newest buffer. If this thread wakes too late, the ones before
					// it never arrive. KWin sends an empty one right behind each picture while something
					// animates, and one for each move of the pointer. So read the missed ones too, oldest first.
					let number = sequence(raw);
					let skipped = last.zip(number).map_or(0..0, |(last, number)| last + 1..number);
					last = number.or(last);
					handler.missed(Missed::All, skipped.clone().count() as u64);
					for next in skipped.map(|n| claim(&buffers.borrow(), n)).chain([arrived]) {
						let (raw, hold) = match next {
							Ok(next) => next,
							Err(why) => {
								unread = Some(why);
								damage = None;
								continue;
							},
						};
						// Read metadata before dmabuf discards cursor-only chunks marked CORRUPTED by KWin.
						if let Some(tx) = &cursor
							&& let Some(b) = unsafe { (*raw).buffer.as_ref() }
							&& let Some(m) = unsafe { sys::spa_buffer_find_meta(b, sys::SPA_META_Cursor).as_ref() }
							&& !m.data.is_null() && m.size as usize <= CURSOR_BYTES
						{
							// SAFETY: `hold` keeps KWin from writing these m.size bytes.
							let data = unsafe { std::slice::from_raw_parts(m.data.cast(), m.size as usize) };
							update_cursor(data, tx, &mut hidden);
						}
						if let Some(mut buffer) = unsafe { dmabuf(raw, format) } {
							handler.captured(newest.is_some());
							damage = merge(damage.take(), buffer.damage.take());
							unread = None;
							newest = Some((buffer, hold));
						}
					}
				}
				if let Some(why) = unread {
					handler.missed(why, 1);
				}
				if let Some((mut buffer, hold)) = newest {
					started.set(true);
					// A later buffer that nobody could read may hold changes that only the next picture shows.
					buffer.damage = std::mem::replace(&mut damage, unread.is_none().then(Vec::new));
					handler.frame(&buffer);
					if matches!(hold, Hold::Claimed(_)) {
						handler.missed(Missed::Rescued, 1);
					}
				}
			}
		})
		.register()
		.map_err(error)?;

	// KWin's limit would hold a change until 16 ms after the previous capture, moves of the pointer
	// included. The handler limits the rate itself. A view-only session keeps KWin's limit: with the
	// pointer drawn into the picture, KWin sends hundreds of captures a second without one.
	let limit = if screencast.cursor.is_some() { 0 } else { fps };
	let params: Vec<Vec<u8>> = [VideoFormat::BGRx, VideoFormat::BGRA]
		.into_iter()
		.map(|format| format_param(format, screencast.size, limit, modifiers))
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

	// KWin draws the whole screen when a stream starts, and on a still screen no other picture follows. If
	// that one is lost on the way, start the stream again until one arrives.
	let waited = Rc::new(Cell::new(false));
	let retry = main_loop.loop_().add_timer({
		let (stream, started, waited) = (stream.clone(), started.clone(), waited.clone());
		move |_| {
			let streaming = matches!(stream.state(), pw::stream::StreamState::Streaming);
			if waited.replace(streaming) && streaming && !started.get() {
				tracing::info!("No picture from KWin yet, starting the capture again");
				waited.set(false);
				if let Err(e) = stream.set_active(false).and_then(|()| stream.set_active(true)) {
					tracing::warn!("Failed to start the capture again: {e}");
				}
			}
		}
	});
	let round = Some(Duration::from_millis(250));
	let _ = retry.update_timer(round, round);

	// PipeWire's channel holds its lock while its callback runs, and other threads wait for that
	// lock to send. So commands only queue up there, and run from a second channel that no other
	// thread uses.
	let queued = Rc::new(RefCell::new(waiting));
	let (wake_tx, wake_rx) = pw::channel::channel::<()>();
	let _ = wake_tx.send(());
	let _wake = wake_rx.attach(main_loop.loop_(), {
		let (main_loop, queued) = (main_loop.clone(), queued.clone());
		let (handler, stream) = (handler.clone(), stream.clone());
		let active = Cell::new(true);
		move |()| loop {
			let Some(command) = queued.borrow_mut().pop_front() else {
				break;
			};
			if !handler.borrow_mut().command(command) {
				main_loop.quit();
				return;
			}
			let wanted = handler.borrow().wanted();
			if active.replace(wanted) != wanted {
				// KWin draws the whole screen again after a pause, and that picture can be lost too.
				started.set(!wanted);
				waited.set(false);
				if let Err(e) = stream.set_active(wanted) {
					tracing::warn!("Failed to pause or resume the capture: {e}");
				}
			}
		}
	});
	let rest = queued.clone();
	let commands = commands.attach(main_loop.loop_(), move |command| {
		let mut queue = queued.borrow_mut();
		queue.push_back(command);
		if queue.len() == 1 {
			let _ = wake_tx.send(());
		}
	});
	main_loop.run();
	let failure = failure.take();
	let _ = stream.disconnect();
	match failure {
		Some(failure) => Err(failure),
		None => Ok((commands.deattach(), rest.take())),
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
	// An empty list is known too: nothing visible changed, such as when a spinner repaints behind another window.
	Some(rects)
}

/// The DMA-BUF of a dequeued buffer, or `None` if it isn't a whole one: buffers without data, a
/// corrupted or empty frame, or planes that aren't DMA-BUFs of the same fd.
///
/// # Safety
/// A `Hold` on `buffer` must be alive, so that KWin writes neither its metadata nor its pixels.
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
		assert_eq!(read([0; 8], 32), Some(vec![]));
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

	#[test]
	fn a_claim_never_shares_a_buffer_with_kwin() {
		// SAFETY: plain C structs of integers and pointers.
		let mut header: sys::spa_meta_header = unsafe { std::mem::zeroed() };
		header.seq = 7;
		let mut busy = sys::spa_meta_busy { flags: 0, count: 0 };
		let mut metas = [
			sys::spa_meta {
				type_: sys::SPA_META_Header,
				size: size_of::<sys::spa_meta_header>() as u32,
				data: (&raw mut header).cast(),
			},
			sys::spa_meta {
				type_: sys::SPA_META_Busy,
				size: size_of::<sys::spa_meta_busy>() as u32,
				data: (&raw mut busy).cast(),
			},
		];
		let mut inner: sys::spa_buffer = unsafe { std::mem::zeroed() };
		(inner.n_metas, inner.metas) = (2, metas.as_mut_ptr());
		let mut buffer: pw::sys::pw_buffer = unsafe { std::mem::zeroed() };
		buffer.buffer = &raw mut inner;
		let buffers = [&raw mut buffer];
		let count = || unsafe { (&raw const busy.count).read_volatile() };
		let refused = |number| match super::claim(&buffers, number) {
			Ok(_) => None,
			Err(why) => Some(why as usize),
		};

		let claim = super::claim(&buffers, 7);
		assert!(claim.is_ok() && count() == 1);
		// KWin has it, or Lumen already does: refused, and the count is as before.
		assert_eq!((refused(7), count()), (Some(super::Missed::Refused as usize), 1));
		drop(claim);
		assert_eq!(count(), 0);
		// KWin has sent something newer in it.
		assert_eq!((refused(6), count()), (Some(super::Missed::Stale as usize), 0));
		// Older PipeWire without the counter.
		unsafe { (*buffer.buffer).n_metas = 1 };
		assert_eq!((refused(7), count()), (Some(super::Missed::Refused as usize), 0));
	}

	#[test]
	fn merged_damage_is_unknown_when_either_part_is() {
		let one = || Some(vec![[0, 0, 1, 1]]);
		assert_eq!(super::merge(one(), one()).unwrap().len(), 2);
		assert!(super::merge(None, one()).is_none() && super::merge(one(), None).is_none());
		assert!(super::merge(Some(vec![[0; 4]; 256]), one()).is_none());
	}
}
