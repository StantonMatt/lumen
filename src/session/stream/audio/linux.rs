//! Audio: the default sink's monitor, captured through PipeWire and Opus-encoded into sequenced
//! QUIC datagrams.
//!
//! The capture stream follows whatever the default sink is and asks for no particular latency, so
//! it never changes the graph's quantum; it gets the sink's buffers at that quantum.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use async_shutdown::ShutdownManager;
use lumen_protocol::media::LATER;
use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::{Object, Pod};

use crate::native::try_send;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::outputs::{self, Outputs};

use super::{CHANNELS, COPIES, Encoder, Native, SAMPLE_RATE, notify_failure};

/// Count at most this much lost sound, in samples per channel. After a longer gap clients start anew.
const MAX_LOST: i64 = SAMPLE_RATE as i64 / 2;

enum Command {
	Active(bool),
	Later(u16),
	Stop,
}

/// Switches the audio stream on and off, or ends it.
#[derive(Clone)]
pub(crate) struct AudioStreamHandle(pw::channel::Sender<Command>);

impl AudioStreamHandle {
	pub fn stop(&self) {
		let _ = self.0.send(Command::Stop);
	}

	pub fn pause(&self, paused: bool) {
		let _ = self.0.send(Command::Active(!paused));
	}

	/// Let video players here show their pictures this many ms later.
	pub fn later(&self, ms: u16) {
		let _ = self.0.send(Command::Later(ms));
	}
}

/// Send 10 ms of stereo Opus per QUIC datagram until stopped. A failure ends only the audio.
/// `picture` closes with the first captured picture, or at once if that takes a while.
pub(crate) fn start(
	connection: quinn::Connection,
	stop: ShutdownManager<SessionShutdownReason>,
	picture: mpsc::Receiver<()>,
) -> Result<AudioStreamHandle, ()> {
	let on_failure = connection.clone();
	let on_thread_failure = connection.clone();
	spawn(stop, move |commands| {
		let viewer = connection.clone();
		let mut native = Native::new(connection);
		Encoder::new()
			.and_then(|encoder| {
				capture(commands, viewer, encoder, picture, move |encoder, time, data| {
					native.skip(encoder.lost(time, data));
					let distance = encoder.copy_distance(data);
					encoder.encode(data, |opus| native.send(opus, distance))
				})
			})
			.inspect_err(|_| notify_failure(&on_thread_failure))
	})
	.inspect_err(|_| notify_failure(&on_failure))
}

impl Native {
	/// Number on past packets whose sound was never captured. Clients then fill the gap, instead of
	/// playing everything after it that much later.
	pub(super) fn skip(&mut self, packets: usize) {
		for _ in 0..packets {
			self.sent[usize::from(self.sequence) % COPIES].clear();
			self.sequence = self.sequence.wrapping_add(1);
		}
		self.lost += packets;
	}
}

fn spawn(
	stop: ShutdownManager<SessionShutdownReason>,
	worker: impl FnOnce(pw::channel::Receiver<Command>) -> Result<(), String> + Send + 'static,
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

impl Encoder {
	/// How many packets are missing before `data`. It holds the sound since the last cycle began, up to
	/// `time`, when this one did. PipeWire skips the cycles that this thread is too late for, starts no new
	/// ones while the output stalls or changes, and drops the rest of a long buffer when cycles get shorter.
	fn lost(&mut self, time: i64, data: &[u8]) -> usize {
		let frames = (data.len() / 4 / CHANNELS) as i64;
		let length = frames * 1_000_000_000 / i64::from(SAMPLE_RATE);
		let gap = time - self.began.replace(time).unwrap_or(time - length) - length;
		let lost = gap.clamp(0, 1_000_000_000) * i64::from(SAMPLE_RATE) / 1_000_000_000;
		if lost < frames / 2 || lost > MAX_LOST {
			return 0;
		}
		// Sound from before the gap can't share a packet with what follows it.
		self.owed += (self.samples.len() / CHANNELS) as i64 + lost;
		self.samples.clear();
		let packet = (self.frame / CHANNELS) as i64;
		let packets = (self.owed + packet / 2) / packet;
		self.owed -= packets * packet;
		packets as usize
	}
}

/// Whether any sound card is open for playback. Bluetooth is not listed there and counts as asleep.
fn card_open() -> bool {
	let inside = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
	inside("/proc/asound".into())
		.flat_map(inside)
		.filter(|pcm| pcm.to_string_lossy().ends_with('p'))
		.flat_map(inside)
		.any(|sub| std::fs::read_to_string(sub.join("status")).is_ok_and(|s| !s.starts_with("closed")))
}

fn capture(
	commands: pw::channel::Receiver<Command>,
	viewer: quinn::Connection,
	encoder: Encoder,
	picture: mpsc::Receiver<()>,
	mut process: impl FnMut(&mut Encoder, i64, &[u8]) -> Result<(), String> + 'static,
) -> Result<(), String> {
	let error = |e: pw::Error| format!("PipeWire: {e}");
	let (main_loop, core) = outputs::connect().map_err(error)?;
	let stream = pw::stream::StreamRc::new(
		core.clone(),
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
			// PipeWire 1.2 and later hand over each cycle's buffer within that cycle, so this is its time.
			let time = stream.time().map_or(0, |time| time.now());
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
			if let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset + size))
				&& let Err(e) = process(encoder, time, bytes)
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
	let format = outputs::pod(Object {
		type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
		id: ParamType::EnumFormat.as_raw(),
		properties: info.into(),
	});
	// PipeWire opens a sleeping sound card on its main thread. That takes about 150 ms, and the first
	// picture would wait behind it. Nothing is playing then, so let the picture go first, if one comes soon.
	if !card_open() {
		let _ = picture.recv_timeout(Duration::from_millis(250));
	}
	stream
		.connect(
			spa::utils::Direction::Input,
			None,
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut [Pod::from_bytes(&format).expect("serialized above")],
		)
		.map_err(error)?;

	let recorder = stream.clone();
	let (outputs, _listener) = Outputs::watch(&core, move || recorder.node_id()).map_err(error)?;
	let commands = commands.attach(main_loop.loop_(), {
		let (main_loop, stream, outputs) = (main_loop.clone(), stream.clone(), outputs.clone());
		let hears = Cell::new(true);
		move |command| match command {
			Command::Active(active) => {
				hears.set(active);
				let _ = stream.set_active(active);
				outputs.tell(0); // Until the next report.
			},
			Command::Later(ms) => {
				let told = outputs.tell(if hears.get() { ms } else { 0 });
				let _ = try_send(&viewer, [&[LATER][..], &told.to_be_bytes()].concat());
			},
			Command::Stop => main_loop.quit(),
		}
	});
	main_loop.run();
	drop(commands); // A last report must not undo this.
	outputs.tell(0);
	let _ = stream.disconnect();
	outputs::settle(&main_loop, &core);
	failure.take().map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn lost_capture_cycles_count_in_the_numbering() {
		const SECOND: i64 = 1_000_000_000;
		let mut encoder = Encoder::new().unwrap();
		// A buffer is as long as the cycle before it, plus this many milliseconds that it doesn't hold.
		let (mut time, mut elapsed, mut numbered) = (5 * SECOND, 0, 0);
		let mut buffer = |late: f64, frames: i64, counted: bool| {
			time += frames * SECOND / 48_000 + (late * 1e6) as i64;
			elapsed += frames + if counted { (late * 48.0) as i64 } else { 0 };
			let data = vec![0; frames as usize * CHANNELS * 4];
			let lost = encoder.lost(time, &data);
			numbered += lost as i64;
			let count = |_: &[u8]| {
				numbered += 1;
				Ok(())
			};
			encoder.encode(&data, count).unwrap();
			// The numbers follow the clock to within half a packet, besides what waits for a full one.
			let waiting = encoder.samples.len() as i64 / 2;
			assert!(
				(elapsed - 480 * numbered - waiting).abs() <= 256,
				"{elapsed} {numbered} {waiting}"
			);
			lost
		};
		// In time, early or late by a little, and blocks that grow.
		for (late, frames) in [
			(0.0, 1024),
			(3.0, 1024),
			(-3.0, 1024),
			(0.0, 256),
			(0.0, 512),
			(0.0, 2048),
		] {
			assert_eq!(buffer(late, frames, false), 0, "{late} {frames}");
		}
		// The rest of a long block before shorter ones, one, two and nineteen lost blocks, small ones,
		// and an output that takes 300 ms to change.
		for (late, frames) in [
			(21.34, 1024),
			(21.34, 1024),
			(42.67, 1024),
			(405.4, 1024),
			(5.34, 256),
			(16.0, 256),
			(300.0, 1024),
		] {
			buffer(late, frames, true);
			assert_eq!(buffer(0.0, frames, false), 0);
		}
		// A clock that jumps, a time that can't be read, or a longer silence never move the numbers.
		for late in [600.0, 3_600_000.0, -40.0, -3_600_000.0] {
			assert_eq!(buffer(late, 1024, false), 0, "{late}");
			assert_eq!(buffer(0.0, 1024, false), 0);
		}
	}
}
