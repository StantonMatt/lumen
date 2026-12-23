//! Audio: the default sink's monitor, captured through PipeWire and Opus-encoded into sequenced
//! QUIC datagrams.
//!
//! The capture stream follows whatever the default sink is and asks for no particular latency, so
//! it never changes the graph's quantum; it gets the sink's buffers at that quantum.

use std::cell::Cell;
use std::rc::Rc;

use async_shutdown::ShutdownManager;
use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::{Object, Pod, Value, serialize::PodSerializer};

use crate::session::manager::SessionShutdownReason;

use super::{CHANNELS, Encoder, Native, SAMPLE_RATE, notify_failure};

/// Ends the audio stream.
#[derive(Clone)]
pub(crate) struct AudioStreamHandle(pw::channel::Sender<()>);

impl AudioStreamHandle {
	pub fn stop(&self) {
		let _ = self.0.send(());
	}
}

/// Send 10 ms of stereo Opus per QUIC datagram until stopped. A failure ends only the audio.
pub(crate) fn start(
	connection: quinn::Connection,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<AudioStreamHandle, ()> {
	let on_failure = connection.clone();
	let on_thread_failure = connection.clone();
	spawn(stop, move |commands| {
		let mut native = Native::new(connection);
		Encoder::new()
			.and_then(|encoder| {
				capture(commands, encoder, move |encoder, data| {
					let distance = encoder.copy_distance(data);
					encoder.encode(data, |opus| native.send(opus, distance))
				})
			})
			.inspect_err(|_| notify_failure(&on_thread_failure))
	})
	.inspect_err(|_| notify_failure(&on_failure))
}

fn spawn(
	stop: ShutdownManager<SessionShutdownReason>,
	worker: impl FnOnce(pw::channel::Receiver<()>) -> Result<(), String> + Send + 'static,
) -> Result<AudioStreamHandle, ()> {
	let (commands_tx, commands_rx) = pw::channel::channel();
	let delay = stop
		.delay_shutdown_token()
		.map_err(|e| tracing::warn!("The session is stopping: {e:?}"))?;
	std::thread::Builder::new()
		.name("audio".to_string())
		.spawn(move || {
			if let Err(e) = worker(commands_rx) {
				tracing::error!("Audio stream failed: {e}");
			}
			drop(delay);
		})
		.map_err(|e| tracing::error!("Failed to start the audio thread: {e}"))?;
	Ok(AudioStreamHandle(commands_tx))
}

fn capture(
	commands: pw::channel::Receiver<()>,
	encoder: Encoder,
	mut process: impl FnMut(&mut Encoder, &[u8]) -> Result<(), String> + 'static,
) -> Result<(), String> {
	pw::init();
	let error = |e: pw::Error| format!("PipeWire: {e}");
	let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(error)?;
	let pw_context = pw::context::ContextRc::new(&main_loop, None).map_err(error)?;
	let core = pw_context.connect_rc(None).map_err(error)?;
	let stream = pw::stream::StreamBox::new(
		&core,
		"lumen",
		pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_ROLE => "Music",
			*pw::keys::NODE_NAME => "lumen",
			// The default sink's monitor, following the default when it changes.
			*pw::keys::STREAM_CAPTURE_SINK => "true",
		},
	)
	.map_err(error)?;
	let failure = Rc::new(Cell::new(None));
	let fail = {
		let failure = failure.clone();
		let main_loop = main_loop.clone();
		move |error| {
			failure.set(Some(error));
			main_loop.quit();
		}
	};
	let _listener = stream
		.add_local_listener_with_user_data(encoder)
		.state_changed({
			let fail = fail.clone();
			move |_, _, _, state| match state {
				pw::stream::StreamState::Error(e) => fail(format!("PipeWire: {e}")),
				state => tracing::debug!("PipeWire audio stream: {state:?}"),
			}
		})
		.process(move |stream, encoder| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
			if let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset + size))
				&& let Err(e) = process(encoder, bytes)
			{
				fail(e);
			}
		})
		.register()
		.map_err(error)?;

	let mut info = AudioInfoRaw::new();
	info.set_format(AudioFormat::F32LE);
	info.set_rate(SAMPLE_RATE);
	info.set_channels(CHANNELS as u32);
	let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
	position[..2].copy_from_slice(&[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR]);
	info.set_position(position);
	let format = PodSerializer::serialize(
		std::io::Cursor::new(Vec::new()),
		&Value::Object(Object {
			type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
			id: ParamType::EnumFormat.as_raw(),
			properties: info.into(),
		}),
	)
	.expect("serializing to memory does not fail")
	.0
	.into_inner();
	stream
		.connect(
			spa::utils::Direction::Input,
			None,
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut [Pod::from_bytes(&format).expect("serialized above")],
		)
		.map_err(error)?;

	let _commands = commands.attach(main_loop.loop_(), {
		let main_loop = main_loop.clone();
		move |()| main_loop.quit()
	});
	main_loop.run();
	let _ = stream.disconnect();
	failure.take().map_or(Ok(()), Err)
}
