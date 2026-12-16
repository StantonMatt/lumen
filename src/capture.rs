//! Screen capture: KWin's `zkde_screencast_unstable_v1` gives a PipeWire node for an output, and a
//! PipeWire stream delivers its frames as DMA-BUFs.
//!
//! KWin offers the protocol only to programs whose `.desktop` file lists it in
//! `X-KDE-Wayland-Interfaces` (see the README). The same goes for `org_kde_kwin_fake_input`, which
//! [`crate::input`] uses on a connection of its own.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Cursor;
use std::os::fd::RawFd;
use std::rc::Rc;

use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value, serialize::PodSerializer};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_stream_unstable_v1::{
	self as stream_v1, ZkdeScreencastStreamUnstableV1,
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

/// `zkde_screencast_unstable_v1.pointer.embedded`: the cursor is drawn into the frames.
const POINTER_EMBEDDED: u32 = 2;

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
	xdg_outputs: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
	pub outputs: Vec<Output>,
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
					state.fake_input = Some(registry.bind(name, version.min(5), qh, ()))
				},
				"zxdg_output_manager_v1" if version >= 2 => state.xdg_outputs = Some(registry.bind(name, 2, qh, ())),
				_ => {},
			}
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
	let index = state.outputs.iter().position(|o| o.name == name).ok_or_else(|| {
		let names: Vec<&str> = state.outputs.iter().map(|o| o.name.as_str()).collect();
		format!("No output named {name}; there are {names:?}")
	})?;
	Ok((connection, queue, state, index))
}

/// The current width, height and refresh rate of the output named `name`.
pub fn output_mode(name: &str) -> Result<(u32, u32, u32), String> {
	let (_, _, state, index) = connect(name, false)?;
	let output = &state.outputs[index];
	Ok((output.size.0, output.size.1, output.refresh))
}

/// A KWin screencast of one output. Dropping it ends the screencast.
pub struct Screencast {
	connection: Connection,
	stream: ZkdeScreencastStreamUnstableV1,
	/// The PipeWire node with the output's frames.
	pub node: u32,
	/// The output's size.
	pub size: (u32, u32),
}

impl Screencast {
	pub fn start(output: &str) -> Result<Self, String> {
		let (connection, mut queue, mut state, index) = connect(output, false)?;
		let screencast = state.screencast.clone().ok_or(
			"KWin did not offer zkde_screencast_unstable_v1: add the lumen .desktop file from the README, then log \
			 out and in (or set KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 for KWin)",
		)?;
		let Output { wl_output, size, .. } = state.outputs[index].clone();
		let stream = screencast.stream_output(&wl_output, POINTER_EMBEDDED, &queue.handle(), ());
		while state.node.is_none() {
			queue
				.blocking_dispatch(&mut state)
				.map_err(|e| format!("Wayland dispatch failed: {e}"))?;
		}
		let node = state.node.take().expect("checked above")?;
		Ok(Self {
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

/// A captured frame's DMA-BUF. Valid only during [`Handler::frame`].
pub struct Buffer {
	/// Tells the stream's buffers apart for as long as the stream has them.
	pub key: usize,
	pub fd: RawFd,
	pub width: u32,
	pub height: u32,
	/// DRM fourcc.
	pub format: u32,
	pub modifier: u64,
	/// Offset and stride of each plane.
	pub planes: Vec<(u64, u64)>,
}

/// What a capture stream calls on its thread.
pub trait Handler {
	type Command;
	/// A new frame. The buffer goes back to KWin when this returns, so its reads must be done.
	fn frame(&mut self, buffer: &Buffer);
	/// The stream no longer uses the buffer with this key.
	fn buffer_removed(&mut self, key: usize);
	/// The stream's format changed: buffers seen so far may not be used again.
	fn format_changed(&mut self);
	/// A command sent to the stream. False ends the stream.
	fn command(&mut self, command: Self::Command) -> bool;
}

fn serialize(object: Object) -> Vec<u8> {
	PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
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
	let stream = pw::stream::StreamBox::new(
		&core,
		"lumen",
		pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Video",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_ROLE => "Screen",
		},
	)
	.map_err(error)?;

	let handler = Rc::new(RefCell::new(handler));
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
			let (main_loop, failure, handler) = (main_loop.clone(), failure.clone(), handler.clone());
			let size = screencast.size;
			move |stream, format, id, param| {
				let Some(param) = param.filter(|_| id == ParamType::Format.as_raw()) else {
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
					properties: vec![Property::new(
						spa::sys::SPA_PARAM_BUFFERS_dataType,
						Value::Int(1 << spa::buffer::DataType::DmaBuf.as_raw()),
					)],
				});
				let mut params = [Pod::from_bytes(&buffers).expect("serialized above")];
				if let Err(e) = stream.update_params(&mut params) {
					tracing::warn!("Failed to set the PipeWire buffer parameters: {e}");
				}
			}
		})
		.remove_buffer({
			let handler = handler.clone();
			move |_, _, buffer| handler.borrow_mut().buffer_removed(buffer as usize)
		})
		.process({
			let handler = handler.clone();
			move |stream, format| {
				// Take the newest frame and give the older ones back.
				let mut newest: *mut pw::sys::pw_buffer = std::ptr::null_mut();
				loop {
					// SAFETY: buffers come from this stream and go back to it once.
					let buffer = unsafe { stream.dequeue_raw_buffer() };
					if buffer.is_null() {
						break;
					}
					if !newest.is_null() {
						unsafe { stream.queue_raw_buffer(newest) };
					}
					newest = buffer;
				}
				if newest.is_null() {
					return;
				}
				// SAFETY: a dequeued buffer and its data stay valid until it is queued again.
				if let Some(buffer) = unsafe { dmabuf(newest, format) } {
					handler.borrow_mut().frame(&buffer);
				}
				unsafe { stream.queue_raw_buffer(newest) };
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
		move |()| loop {
			let Some(command) = queued.borrow_mut().pop_front() else {
				break;
			};
			if !handler.borrow_mut().command(command) {
				main_loop.quit();
			}
		}
	});
	let _commands = commands.attach(main_loop.loop_(), move |command| {
		queued.borrow_mut().push_back(command);
		let _ = wake_tx.send(());
	});
	main_loop.run();
	let failure = failure.take();
	let _ = stream.disconnect();
	match failure {
		Some(failure) => Err(failure),
		None => Ok(()),
	}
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
	let mut planes = Vec::with_capacity(datas.len());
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
	Some(Buffer {
		key: buffer as usize,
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
