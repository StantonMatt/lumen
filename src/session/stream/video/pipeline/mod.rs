//! Video encoding and streaming pipeline.
//!
//! The capture thread runs the PipeWire loop: each frame KWin sends is imported and submitted to
//! pixelforge, and its buffer goes back to KWin as soon as the GPU has read it. The send thread
//! waits for each frame's bitstream and packetizes, encrypts and sends it at once, so a frame
//! leaves as soon as the GPU finishes it, independent of the capture loop's cadence.

mod encoder;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use pipewire as pw;
use pixelforge::{DmaBufImage, EncodeFuture, PixelForgeError, VideoContext};

use crate::capture::{self, Buffer, Screencast};
use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::gso_socket::UdpGsoSocket;
use crate::session::stream::video::packetizer::{FrameType, Packetizer};

use encoder::StreamEncoder;

/// Maximum number of frames in flight (submitted to the encoder but not yet
/// sent) before we start dropping new captures.
///
/// This is the pipeline's backpressure policy, chosen for low latency: rather
/// than let already-captured frames queue up (growing end-to-end latency), when
/// the send thread falls this far behind we *drop the new capture before encoding
/// it* so the stream stays realtime. Dropping pre-encode keeps the encoded
/// P-frame chain valid — a dropped frame never enters the encoder's reference
/// state. Sized just above pixelforge's encode pipeline depth (2) to keep the
/// GPU fed plus one slot of slack, bounding added latency to ~3 frames.
const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// Frames the queue to the send thread holds: the in-flight frames, plus key or recovery frames
/// the client asked for, which aren't held back by the in-flight limit.
const QUEUE_CAPACITY: usize = MAX_FRAMES_IN_FLIGHT + 2;

/// How long the send thread waits for the client's first video `PING`. Moonlight gives up after
/// 10 s without video.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

/// What the control stream asks of the video pipeline.
pub(crate) enum Command {
	/// Make the next frame a key frame.
	Idr,
	/// The client lost the frames `first..=last`.
	Invalidate(u32, u32),
	/// End the stream.
	Stop,
}

/// Whether an invalidation request for the lost display orders `first..=last`
/// repeats the last one answered, `answered = (its first lost display order,
/// the display order of the frame answering it)`. The client reports every frame
/// it drops until that answer reaches it; a request that reaches the answering
/// frame means the answer was lost too.
fn covered_by(answered: Option<(u64, u64)>, first: u64, last: u64) -> bool {
	answered.is_some_and(|(answered_first, answer)| first >= answered_first && last < answer)
}

/// Decrements the in-flight frame counter when dropped, once the send thread is done with the
/// frame. This is what tells the capture thread a slot has freed up so it can stop dropping new
/// captures.
struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::Relaxed);
	}
}

/// A submitted frame, on its way to the send thread.
struct Submitted {
	/// When the capture thread got the frame from KWin.
	captured_at: Instant,
	/// When it was submitted to the encoder.
	submitted_at: Instant,
	future: EncodeFuture,
}

/// Stream `output` to the client until a `Stop` command, or until a part of the stream fails.
pub(super) fn run(
	output: &str,
	ctx: VideoStreamContext,
	keys_rx: SessionKeysReceiver,
	socket: UdpGsoSocket,
	commands_tx: pw::channel::Sender<Command>,
	commands_rx: pw::channel::Receiver<Command>,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	// The send thread warms its FEC encoders while the encoder and the capture start.
	let in_flight = Arc::new(AtomicUsize::new(0));
	let (frames_tx, frames_rx) = mpsc::sync_channel(QUEUE_CAPACITY);
	let sender = std::thread::Builder::new()
		.name("video-send".to_string())
		.spawn({
			let packetizer = Packetizer::new(ctx.encrypt_video, keys_rx);
			let (ctx, in_flight, stop) = (ctx.clone(), in_flight.clone(), stop.clone());
			move || run_sender(frames_rx, socket, packetizer, ctx, in_flight, commands_tx, stop)
		})
		.map_err(|e| format!("Failed to start the send thread: {e}"))?;

	let context = crate::gpu::video_context(encoder::codec(ctx.video_format))?;
	let encoder = StreamEncoder::new(&context, &ctx)?;
	let modifiers = encoder.modifiers()?;
	let screencast = Screencast::start(output)?;
	if screencast.size != (ctx.width, ctx.height) {
		return Err(format!(
			"{output} is {}x{}, the client asked for {}x{}; lumen cannot scale yet",
			screencast.size.0, screencast.size.1, ctx.width, ctx.height
		));
	}

	let encoding = Encoding {
		imports: HashMap::new(),
		encoder,
		context,
		frames: frames_tx,
		in_flight,
		stop: stop.clone(),
		has_encoded: false,
		owes_frame: false,
		submitted_count: 0,
		last_invalidation: None,
		last_drop_warn: None,
	};
	let result = capture::run(&screencast, ctx.fps, &modifiers, commands_rx, encoding);
	drop(screencast);
	// The encoding is gone, so the send thread ends after the frames it has, or at once if it
	// still waits for the client.
	let _ = stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
	let _ = sender.join();
	result
}

/// The capture thread's state: KWin's frames go in, submitted frames go to the send thread.
struct Encoding {
	/// The stream's buffers, imported. Dropped before the encoder, waiting for the frames that
	/// read them.
	imports: HashMap<usize, DmaBufImage>,
	encoder: StreamEncoder,
	context: VideoContext,
	frames: mpsc::SyncSender<Submitted>,
	/// Frames submitted but not sent yet.
	in_flight: Arc<AtomicUsize>,
	stop: ShutdownManager<SessionShutdownReason>,
	/// Whether there is a last frame to encode again.
	has_encoded: bool,
	/// Whether the client waits for a key or recovery frame that the full queue held back. The
	/// next captured frame is that frame, and it isn't held back by the in-flight limit.
	owes_frame: bool,
	/// The display order the next submitted frame gets. The send thread numbers the frames it
	/// sends from 1, so the client's frame index `n` is display order `n - 1`.
	submitted_count: u64,
	/// The last invalidation answered, for `covered_by`.
	last_invalidation: Option<(u64, u64)>,
	/// Rate-limits the drop-to-catch-up warning.
	last_drop_warn: Option<Instant>,
}

impl Encoding {
	/// Whether the queue to the send thread has room for one more frame. Only this thread adds to
	/// it, and every queued frame counts as in flight, so a frame encoded now can be queued.
	fn has_room(&self) -> bool {
		self.in_flight.load(Ordering::Relaxed) < QUEUE_CAPACITY
	}

	/// Hand a submitted frame to the send thread. Never blocks: callers check `has_room` first.
	fn send(&mut self, captured_at: Instant, future: EncodeFuture) {
		self.in_flight.fetch_add(1, Ordering::Relaxed);
		self.submitted_count += 1;
		self.has_encoded = true;
		self.owes_frame = false;
		let submitted = Submitted {
			captured_at,
			submitted_at: Instant::now(),
			future,
		};
		// Only a send thread that ended fails this, never a full queue.
		if self.frames.try_send(submitted).is_err() {
			let _ = self.stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
		}
	}

	fn failed(&self, what: &str, error: PixelForgeError) {
		if matches!(error, PixelForgeError::DeviceLost) {
			tracing::error!("{what}: the GPU was lost");
			let _ = self.stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
		} else {
			tracing::warn!("{what}: {error}");
		}
	}

	/// Encode the last frame again: a static screen sends no new frame for a client that waits
	/// for a key or recovery frame. Not held back by the in-flight limit, as the client needs it.
	fn repeat(&mut self) {
		if !self.has_encoded {
			return;
		}
		if !self.has_room() {
			self.owes_frame = true;
			return;
		}
		match self.encoder.repeat() {
			Ok(future) => self.send(Instant::now(), future),
			Err(e) => self.failed("Failed to encode the last frame again", e),
		}
	}
}

impl capture::Handler for Encoding {
	type Command = Command;

	fn frame(&mut self, buffer: &Buffer) {
		let captured_at = Instant::now();
		// Drop-to-catch-up: if the send thread is too far behind, skip this capture *before*
		// encoding it so the stream stays realtime instead of accumulating latency.
		let limit = if self.owes_frame {
			QUEUE_CAPACITY
		} else {
			MAX_FRAMES_IN_FLIGHT
		};
		if self.in_flight.load(Ordering::Relaxed) >= limit {
			if self
				.last_drop_warn
				.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
			{
				tracing::warn!("Video backpressure: dropping captured frames before encode to stay realtime.");
				self.last_drop_warn = Some(captured_at);
			}
			return;
		}
		let image = match self.imports.entry(buffer.key) {
			Entry::Occupied(entry) => entry.into_mut(),
			Entry::Vacant(entry) => match self.encoder.import(buffer) {
				Ok(image) => {
					tracing::debug!("Imported a capture buffer (zero copy: {})", image.is_zero_copy());
					entry.insert(image)
				},
				Err(e) => {
					tracing::warn!("Failed to import a captured frame: {e}");
					return;
				},
			},
		};
		let submitted = self.encoder.submit(image);
		// KWin draws into the buffer again once it's back, so the encoder must be done reading it.
		if let Err(e) = encoder::wait_released(&self.context, image) {
			tracing::warn!("{e}");
		}
		match submitted {
			Ok(future) => self.send(captured_at, future),
			Err(e) => self.failed("Failed to encode a frame", e),
		}
	}

	fn buffer_removed(&mut self, key: usize) {
		self.imports.remove(&key);
	}

	fn format_changed(&mut self) {
		self.imports.clear();
	}

	fn command(&mut self, command: Command) -> bool {
		match command {
			Command::Stop => return false,
			Command::Idr => {
				tracing::debug!("IDR frame requested");
				self.encoder.request_idr();
				self.repeat();
			},
			Command::Invalidate(first, last) => {
				let first = u64::from(first.max(1)) - 1;
				let last = u64::from(last.max(1)) - 1;
				if covered_by(self.last_invalidation, first, last) {
					return true;
				}
				tracing::debug!("Reference frame invalidation requested from display order {first}");
				// When no reference from before the loss is left, the encoder makes the next frame
				// a key frame itself.
				self.encoder.invalidate_reference_frames(first);
				self.last_invalidation = Some((first, self.submitted_count));
				self.repeat();
			},
		}
		true
	}
}

/// Run `future` to completion on this thread.
fn block_on<F: Future>(future: F) -> F::Output {
	struct Unpark(std::thread::Thread);
	impl std::task::Wake for Unpark {
		fn wake(self: Arc<Self>) {
			self.0.unpark();
		}
	}
	let waker = Arc::new(Unpark(std::thread::current())).into();
	let mut context = std::task::Context::from_waker(&waker);
	let mut future = std::pin::pin!(future);
	loop {
		if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
			return output;
		}
		std::thread::park();
	}
}

/// The send thread: waits for each frame's bitstream, packetizes it (with FEC, encrypted when the
/// client asked), and sends it to the address of the client's video `PING`s.
fn run_sender(
	frames: mpsc::Receiver<Submitted>,
	mut socket: UdpGsoSocket,
	mut packetizer: Packetizer,
	ctx: VideoStreamContext,
	in_flight: Arc<AtomicUsize>,
	commands: pw::channel::Sender<Command>,
	stop: ShutdownManager<SessionShutdownReason>,
) {
	packetizer.warm_up(ctx.fec_percentage, ctx.minimum_fec_packets);
	let mut frame_number = 0u32;
	let mut sequence_number = 0u32;
	let mut epoch = None;
	let mut next_rtp_ticks = 0u64;
	let mut last_send_warn: Option<Instant> = None;
	let mut stats = Stats::default();

	while let Ok(frame) = frames.recv() {
		let _slot = InFlightGuard(in_flight.clone());
		let packet = match block_on(encoder::resolve(frame.future)) {
			Ok(packet) => packet,
			Err(e) => {
				// A frame whose bitstream overflowed its buffer was truncated and is not sent.
				// The next frame must be a keyframe to keep the client's reference chain decodable.
				// Its number is used, so that frame numbers keep matching display orders.
				tracing::warn!("Failed to read back an encoded frame: {e}; requesting IDR");
				frame_number += 1;
				let _ = commands.send(Command::Idr);
				continue;
			},
		};
		let encoded_at = Instant::now();

		// Clients take the RTP timestamp (90 kHz) as the frame's presentation time. A re-encoded
		// frame is stamped when it is encoded, which can be later than a queued frame's capture.
		let epoch = *epoch.get_or_insert(frame.captured_at);
		let since_epoch = frame.captured_at.duration_since(epoch);
		let rtp_ticks = ((since_epoch.as_micros() * 90_000 / 1_000_000) as u64).max(next_rtp_ticks);
		next_rtp_ticks = rtp_ticks + 1;
		frame_number += 1;
		// Capture-to-packetization latency in 100µs units, clamped before the cast.
		let latency_100us =
			(encoded_at.duration_since(frame.captured_at).as_micros() / 100).min(u16::MAX as u128) as u16;
		let frame_type = if packet.key_frame {
			FrameType::Key
		} else if packet.recovery_frame {
			FrameType::Recovery
		} else {
			FrameType::Predicted
		};
		// Drop just this frame rather than tearing down the session: the client sees a gap (the
		// frame number was already consumed) and requests an IDR, which recovers the stream.
		let Ok(shards) = packetizer.packetize(
			&packet.data,
			frame_type,
			ctx.packet_size,
			ctx.minimum_fec_packets,
			ctx.fec_percentage,
			frame_number,
			&mut sequence_number,
			rtp_ticks as u32,
			latency_100us,
		) else {
			tracing::warn!("Failed to packetize encoded frame");
			continue;
		};

		let Some(client) = socket.client(CLIENT_TIMEOUT, || stop.is_shutdown_triggered()) else {
			if !stop.is_shutdown_triggered() {
				tracing::error!("The client sent no video PING within {CLIENT_TIMEOUT:?}.");
			}
			let _ = stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
			break;
		};
		let failed_chunks = socket.send_batch(&shards, client);
		if failed_chunks > 0 && last_send_warn.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
			tracing::warn!("GSO send failed for {failed_chunks} chunk(s), sent per-shard instead");
			last_send_warn = Some(Instant::now());
		}
		let sent_at = Instant::now();
		stats.record(
			sent_at - frame.captured_at,
			encoded_at - frame.submitted_at,
			packet.wall_latency,
			packet.data.len(),
			packet.key_frame,
		);
	}
	tracing::debug!("Video send thread stopped.");
}

/// Per-frame timings, summarized in the log every 5 seconds (at debug level).
#[derive(Default)]
struct Stats {
	since: Option<Instant>,
	/// Capture to sent, capture-thread submit to bitstream on this thread, and pixelforge's own
	/// submit to bitstream, in µs.
	total: Vec<u64>,
	encode_wait: Vec<u64>,
	encode: Vec<u64>,
	bytes: usize,
	keyframes: usize,
}

impl Stats {
	fn record(&mut self, total: Duration, encode_wait: Duration, encode: Duration, bytes: usize, key_frame: bool) {
		if !tracing::enabled!(tracing::Level::DEBUG) {
			return;
		}
		let since = *self.since.get_or_insert_with(Instant::now);
		self.total.push(total.as_micros() as u64);
		self.encode_wait.push(encode_wait.as_micros() as u64);
		self.encode.push(encode.as_micros() as u64);
		self.bytes += bytes;
		self.keyframes += usize::from(key_frame);
		let elapsed = since.elapsed();
		if elapsed < Duration::from_secs(5) {
			return;
		}
		let percentiles = |values: &mut Vec<u64>| {
			values.sort_unstable();
			let at = |p: f64| values[((values.len() - 1) as f64 * p) as usize];
			(at(0.5), at(0.95), at(0.99))
		};
		tracing::debug!(
			frames = self.total.len(),
			fps = (self.total.len() as f64 / elapsed.as_secs_f64()).round() as u32,
			kbps = (self.bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1000.0).round() as u64,
			keyframes = self.keyframes,
			total_us = ?percentiles(&mut self.total),
			encode_wait_us = ?percentiles(&mut self.encode_wait),
			encode_us = ?percentiles(&mut self.encode),
			"Frame latency (p50, p95, p99)"
		);
		*self = Self::default();
	}
}

#[cfg(test)]
mod tests {
	use super::covered_by;

	#[test]
	fn covered_by_skips_only_repeats_of_the_answered_loss() {
		// The loss from display order 10 was answered by the frame at 20.
		let answered = Some((10, 20));
		assert!(covered_by(answered, 10, 10));
		assert!(covered_by(answered, 12, 19));
		// The answer itself was lost.
		assert!(!covered_by(answered, 12, 20));
		// Loss from before the answered one.
		assert!(!covered_by(answered, 8, 9));
		assert!(!covered_by(None, 1, 2));
	}
}
