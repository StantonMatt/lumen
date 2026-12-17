//! Video encoding and streaming pipeline.
//!
//! The capture thread runs the PipeWire loop: each frame KWin sends is imported and submitted to
//! pixelforge, and its buffer goes back to KWin as soon as the GPU has read it. The send thread
//! waits for each bitstream, packetizes and encrypts it, then paces the datagrams independently
//! of capture. When the queue fills, capture keeps only the newest unsubmitted buffer.

mod adaptive;
mod encoder;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, MutexGuard, atomic::Ordering, mpsc};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use pipewire as pw;
use pixelforge::{DmaBufImage, EncodeFuture, PixelForgeError, VideoContext};

use super::{Destination, Native, NativeTelemetry};
use crate::capture::{self, Buffer, Screencast};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::gso_socket::batch_wire_bytes;
use crate::session::stream::video::packetizer::{FrameType, Packetizer};

use adaptive::AdaptiveRate;
use encoder::StreamEncoder;

/// Two encoder slots and one frame of slack. Coalesce before encoding to keep the
/// prediction chain valid and bound latency even when sending takes longer than capture.
const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// Frames the queue to the send thread holds: the in-flight frames, plus key or recovery frames
/// the client asked for, which aren't held back by the in-flight limit.
const QUEUE_CAPACITY: usize = MAX_FRAMES_IN_FLIGHT + 2;

/// How long the send thread waits for the client's first video `PING`. Moonlight gives up after
/// 10 s without video.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Messages from control and the video sender to capture.
pub(crate) enum Command {
	/// Make the next frame a key frame.
	Idr {
		client: bool,
	},
	/// The client lost the frames `first..=last`.
	Invalidate(u32, u32),
	/// A send slot is available, even if KWin has no further damage.
	Sent,
	/// One follow-up after damage stops lets Moonlight detect a missing final frame.
	Idle,
	/// ENet peer RTT estimate and smoothed RTT in milliseconds.
	Rtt(Option<u32>, u32),
	Path(u32, u32),
	/// End the stream.
	Stop,
}

fn lock_rate(rate: &Mutex<AdaptiveRate>) -> MutexGuard<'_, AdaptiveRate> {
	rate.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether an invalidation request for the lost display orders `first..=last`
/// repeats the last one answered, `answered = (its first lost display order,
/// the display order of the frame answering it)`. The client reports every frame
/// it drops until that answer reaches it; a request that reaches the answering
/// frame means the answer was lost too.
fn covered_by(answered: Option<(u64, u64)>, first: u64, last: u64) -> bool {
	answered.is_some_and(|(answered_first, answer)| first >= answered_first && last < answer)
}

/// Release a slot on every exit, including readback and packetization errors.
struct InFlightGuard<'a>(&'a pw::channel::Sender<Command>);

impl Drop for InFlightGuard<'_> {
	fn drop(&mut self) {
		let _ = self.0.send(Command::Sent);
	}
}

/// A submitted frame, on its way to the send thread.
struct Submitted {
	/// When the capture thread got the frame from KWin.
	captured_at: Instant,
	/// When it was submitted to the encoder.
	submitted_at: Instant,
	arm_refresh: bool,
	base: u32,
	future: EncodeFuture,
}

/// Stream `output` to the client until a `Stop` command, or until a part of the stream fails.
pub(super) fn run(
	output: &str,
	ctx: VideoStreamContext,
	destination: Destination,
	commands_tx: pw::channel::Sender<Command>,
	commands_rx: pw::channel::Receiver<Command>,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	// The send thread warms its FEC encoders while the encoder and the capture start.
	let max_wire = ctx.configured_bitrate.max(ctx.bitrate);
	let now = Instant::now();
	let (rate_init, cursor, telemetry) = match &destination {
		Destination::Native(n) => (
			AdaptiveRate::new_native(max_wire, ctx.bitrate, ctx.fps, now),
			n.cursor.clone(),
			Some(n.telemetry.clone()),
		),
		Destination::Moonlight(..) => (AdaptiveRate::new(max_wire, ctx.bitrate, ctx.fps, now), None, None),
	};
	let initial_bitrate = rate_init.encoder_bps();
	let adaptive = Arc::new(Mutex::new(rate_init));
	let (frames_tx, frames_rx) = mpsc::sync_channel(QUEUE_CAPACITY);
	let sender = std::thread::Builder::new()
		.name("video-send".to_string())
		.spawn({
			let (ctx, rate, stop) = (ctx.clone(), adaptive.clone(), stop.clone());
			move || run_sender(frames_rx, destination, ctx, commands_tx, rate, stop)
		})
		.map_err(|e| format!("Failed to start the send thread: {e}"))?;

	let context = crate::gpu::video_context(encoder::codec(ctx.video_format))?;
	let mut encoder = StreamEncoder::new(&context, &ctx)?;
	encoder.set_bitrate(initial_bitrate);
	if let Some(t) = &telemetry {
		t.sync_rate(lock_rate(&adaptive).snapshot());
		t.encoder.store(u64::from(encoder.current_bitrate()), Ordering::Relaxed);
	}
	let modifiers = encoder.modifiers()?;
	let screencast = Screencast::start(output, cursor)?;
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
		in_flight: 0,
		adaptive,
		telemetry,
		stop: stop.clone(),
		owes_frame: false,
		submitted_count: 0,
		last_invalidation: None,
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
	in_flight: usize,
	adaptive: Arc<Mutex<AdaptiveRate>>,
	telemetry: Option<Arc<NativeTelemetry>>,
	stop: ShutdownManager<SessionShutdownReason>,
	/// Whether the client waits for a key or recovery frame that the full queue held back. The
	/// next captured frame is that frame, and it isn't held back by the in-flight limit.
	owes_frame: bool,
	/// The display order the next submitted frame gets. The send thread numbers the frames it
	/// sends from 1, so the client's frame index `n` is display order `n - 1`.
	submitted_count: u64,
	/// The last invalidation answered, for `covered_by`.
	last_invalidation: Option<(u64, u64)>,
}

impl Encoding {
	/// Only capture increments the count, so a free slot guarantees a non-blocking send.
	fn send(&mut self, captured_at: Instant, future: EncodeFuture, arm_refresh: bool) {
		self.in_flight += 1;
		let base = match self.last_invalidation {
			Some((lost, answer)) if answer == self.submitted_count => lost,
			_ => self.submitted_count,
		} as u32;
		self.submitted_count += 1;
		self.owes_frame = false;
		let submitted = Submitted {
			captured_at,
			submitted_at: Instant::now(),
			arm_refresh,
			base,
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

	fn set_bitrate(&mut self, bps: u32) {
		self.encoder.set_bitrate(bps);
		if let Some(t) = &self.telemetry {
			t.encoder
				.store(u64::from(self.encoder.current_bitrate()), Ordering::Relaxed);
		}
	}

	fn rate_ready(&self, now: Instant) -> MutexGuard<'_, AdaptiveRate> {
		let mut rate = lock_rate(&self.adaptive);
		rate.recover(now);
		rate
	}

	fn repeat(&mut self, arm_refresh: bool) {
		let bitrate = self.rate_ready(Instant::now()).encoder_bps();
		self.set_bitrate(bitrate);
		match self.encoder.repeat() {
			Ok(future) => self.send(Instant::now(), future, arm_refresh),
			Err(e) => self.failed("Failed to encode the last frame again", e),
		}
	}
}

impl capture::Handler for Encoding {
	type Command = Command;

	fn captured(&mut self, coalesced: bool) {
		if let Some(t) = &self.telemetry {
			t.captured.fetch_add(1, Ordering::Relaxed);
			if coalesced {
				t.coalesced.fetch_add(1, Ordering::Relaxed);
			}
		}
	}

	fn frame(&mut self, buffer: &Buffer) -> bool {
		let now = Instant::now();
		let bitrate = {
			let rate = self.rate_ready(now);
			if self.in_flight >= QUEUE_CAPACITY
				|| (!self.owes_frame
					&& (self.in_flight >= MAX_FRAMES_IN_FLIGHT || rate.paced_backlog(self.in_flight, now)))
			{
				return false;
			}
			rate.frame_encoder_bps(self.in_flight, now)
		};
		self.set_bitrate(bitrate);
		let image = match self.imports.entry(buffer.key()) {
			Entry::Occupied(entry) => entry.into_mut(),
			Entry::Vacant(entry) => match self.encoder.import(buffer) {
				Ok(image) => {
					tracing::debug!("Imported a capture buffer (zero copy: {})", image.is_zero_copy());
					entry.insert(image)
				},
				Err(e) => {
					tracing::warn!("Failed to import a captured frame: {e}");
					return true;
				},
			},
		};
		let submitted = self.encoder.submit(image);
		// KWin draws into the buffer again once it's back, so the encoder must be done reading it.
		if let Err(e) = encoder::wait_released(&self.context, image) {
			tracing::warn!("{e}");
		}
		match submitted {
			Ok(future) => self.send(buffer.captured_at, future, true),
			Err(e) => self.failed("Failed to encode a frame", e),
		}
		true
	}

	fn buffer_removed(&mut self, key: usize) {
		self.imports.remove(&key);
	}

	fn format_changed(&mut self) {
		self.imports.clear();
	}

	fn command(&mut self, command: Command, pending: bool) -> bool {
		match command {
			Command::Stop => return false,
			Command::Sent => self.in_flight -= 1,
			Command::Idle => {
				if self.in_flight == 0 && !pending {
					self.repeat(false);
				}
				return true;
			},
			Command::Path(rtt, queue) => {
				let mut rate = lock_rate(&self.adaptive);
				rate.report_path(rtt, queue, Instant::now());
				if let Some(t) = &self.telemetry {
					t.sync_rate(rate.snapshot());
				}
			},
			Command::Rtt(sample, smoothed) => lock_rate(&self.adaptive).report_rtt(sample, smoothed, Instant::now()),
			Command::Idr { client } => {
				tracing::debug!("IDR frame requested");
				if client && self.submitted_count > 10 {
					lock_rate(&self.adaptive).report_frame_loss(Instant::now());
				}
				self.encoder.request_idr();
				self.owes_frame = true;
			},
			Command::Invalidate(first, last) => {
				let first = u64::from(first.max(1)) - 1;
				let last = u64::from(last.max(1)) - 1;
				if covered_by(self.last_invalidation, first, last) {
					return true;
				}
				tracing::debug!("Reference frame invalidation requested from display order {first}");
				lock_rate(&self.adaptive).report_frame_loss(Instant::now());
				if let Some(t) = &self.telemetry {
					t.invalidations.fetch_add(1, Ordering::Relaxed);
				}
				// When no reference from before the loss is left, the encoder makes the next frame
				// a key frame itself.
				self.encoder.invalidate_reference_frames(first);
				self.last_invalidation = Some((first, self.submitted_count));
				self.owes_frame = true;
			},
		}
		if self.owes_frame && !pending && self.submitted_count > 0 && self.in_flight < QUEUE_CAPACITY {
			self.repeat(true);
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
	destination: Destination,
	ctx: VideoStreamContext,
	commands: pw::channel::Sender<Command>,
	adaptive: Arc<Mutex<AdaptiveRate>>,
	stop: ShutdownManager<SessionShutdownReason>,
) {
	let (mut moonlight, native) = match destination {
		Destination::Moonlight(keys, socket) => {
			let mut packetizer = Packetizer::new(ctx.encrypt_video, keys);
			packetizer.warm_up(ctx.fec_percentage, ctx.minimum_fec_packets);
			(Some((socket, packetizer)), None)
		},
		Destination::Native(sender) => (None, Some(sender)),
	};
	let mut frame_number = 0u32;
	let mut sequence_number = 0u32;
	let mut epoch = None;
	let mut next_rtp_ticks = 0u64;
	let mut last_send_warn: Option<Instant> = None;
	let mut pace_clock = Instant::now();
	let mut stats = Stats::default();

	let mut refresh = false;
	loop {
		// Allow the last picture to arrive and its ACK to return, even on long RTT paths.
		let pending = native.as_ref().filter(|n| n.ack() < frame_number);
		let frame = if refresh || pending.is_some() {
			let idle = Duration::from_millis(120);
			let wait = pending.map_or(idle, |n| idle.max(2 * n.connection.rtt()));
			match frames.recv_timeout(wait) {
				Ok(frame) => frame,
				Err(mpsc::RecvTimeoutError::Timeout) => {
					let command = match pending.map(Native::ack) {
						Some(ack) if ack < frame_number => Command::Invalidate(ack + 1, frame_number),
						_ if refresh => Command::Idle,
						_ => continue,
					};
					let _ = commands.send(command);
					refresh = false;
					continue;
				},
				Err(mpsc::RecvTimeoutError::Disconnected) => break,
			}
		} else if let Ok(frame) = frames.recv() {
			frame
		} else {
			break;
		};
		refresh = frame.arm_refresh;
		let _slot = InFlightGuard(&commands);
		let packet = match block_on(encoder::resolve(frame.future)) {
			Ok(packet) => packet,
			Err(e) => {
				// A frame whose bitstream overflowed its buffer was truncated and is not sent.
				// The next frame must be a keyframe to keep the client's reference chain decodable.
				// Its number is used, so that frame numbers keep matching display orders.
				tracing::warn!("Failed to read back an encoded frame: {e}; requesting IDR");
				frame_number += 1;
				let _ = commands.send(Command::Idr { client: false });
				continue;
			},
		};
		let encoded_at = Instant::now();

		frame_number += 1;
		if let Some(sender) = &native {
			let t = &sender.telemetry;
			t.encoded.fetch_add(1, Ordering::Relaxed);
			t.payload.fetch_add(packet.data.len() as u64, Ordering::Relaxed);
			if packet.key_frame {
				t.keyframes.fetch_add(1, Ordering::Relaxed);
			}
			let picture = lumen_protocol::media::Picture {
				id: frame_number,
				base: if packet.key_frame { 0 } else { frame.base },
				data: &packet.data,
				sent_ms: epoch.get_or_insert(encoded_at).elapsed().as_millis() as u32,
			};
			sender.sent.store(frame_number, Ordering::Relaxed);
			match sender.transmit(picture, &adaptive) {
				Ok(()) => &t.sent,
				Err(e) if e.kind() == std::io::ErrorKind::TimedOut => &t.timeouts,
				Err(_) => {
					let _ = stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
					break;
				},
			}
			.fetch_add(1, Ordering::Relaxed);
		} else if let Some((socket, packetizer)) = &mut moonlight {
			// Clients take the RTP timestamp (90 kHz) as the frame's presentation time. A re-encoded
			// frame is stamped when it is encoded, which can be later than a queued frame's capture.
			let epoch = *epoch.get_or_insert(frame.captured_at);
			let since_epoch = frame.captured_at.duration_since(epoch);
			let rtp_ticks = ((since_epoch.as_micros() * 90_000 / 1_000_000) as u64).max(next_rtp_ticks);
			next_rtp_ticks = rtp_ticks + 1;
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
			let wire = batch_wire_bytes(&shards, client);
			let recovery = packet.key_frame || packet.recovery_frame;
			let plan = lock_rate(&adaptive).on_frame_packetized(wire, recovery, Instant::now());
			let failed_chunks =
				socket.send_paced(&shards, client, plan, &mut pace_clock, || stop.is_shutdown_triggered());
			if failed_chunks > 0 && last_send_warn.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
				tracing::warn!("GSO send failed for {failed_chunks} chunk(s), sent per-shard instead");
				last_send_warn = Some(Instant::now());
			}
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

impl Native {
	fn ack(&self) -> u32 {
		self.decoded.load(Ordering::Relaxed)
	}

	fn transmit(&self, picture: lumen_protocol::media::Picture<'_>, rate: &Mutex<AdaptiveRate>) -> std::io::Result<()> {
		let mtu = self
			.connection
			.max_datagram_size()
			.filter(|size| *size >= 600)
			.ok_or(std::io::ErrorKind::Unsupported)?;
		let now = Instant::now();
		let (bytes, is_key) = (picture.wire_size(mtu), picture.base == 0);
		let cwnd = self.connection.stats().path.cwnd;
		let pace = {
			let mut rate = lock_rate(rate);
			if cwnd <= 8 * 1024 {
				rate.note_probe_rtt(now);
			}
			let plan = rate.on_frame_packetized(bytes, is_key || picture.base != picture.id - 1, now);
			let tight = is_key || rate.congested_burst(now) || (picture.id <= 30 && cwnd < 256 * 1024);
			let burst = if tight { 4_800 } else { 9_600 };
			self.telemetry.sync_rate(rate.snapshot());
			// Leave the startup IDR unpaced so artificial pacing cannot make QUIC BBR exit Startup early.
			plan.filter(|_| picture.id > 1)
				.map(|(bps, _)| (if is_key { bps.max(1_000_000) } else { bps }, burst))
		};
		let pace_ms = pace.map_or(0, |(b, burst)| (bytes.saturating_sub(burst) as u64 * 8_000) / b.max(1));
		let (lo, pad, hi) = if is_key { (500, 300, 1_500) } else { (45, 45, 220) };
		let wait = (pace_ms + pad).clamp(lo, hi);
		let res = self.runtime.block_on(async {
			let send = picture.send_paced(&self.connection, mtu, pace);
			tokio::time::timeout(Duration::from_millis(wait), send).await?
		});
		if self.connection.stats().path.cwnd <= 8 * 1024 {
			lock_rate(rate).note_probe_rtt(Instant::now());
		}
		res
	}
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
