//! Video encoding and streaming pipeline.
//!
//! The capture thread runs the PipeWire loop: each frame KWin sends is imported and submitted to
//! pixelforge, and its buffer goes back to KWin as soon as the GPU has read it. The send thread
//! waits for each bitstream, packetizes and encrypts it, then paces the datagrams independently
//! of capture. When the queue fills, capture keeps only the newest unsubmitted buffer.

mod adaptive;
mod encoder;
mod fec;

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
	/// Progressive static refinement repeat for native streams when spare bandwidth is available.
	Refine,
	/// ENet peer RTT estimate and smoothed RTT in milliseconds.
	Rtt(Option<u32>, u32),
	Path(u32, u32, bool),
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
	refine: bool,
	burst: bool,
	budget: usize,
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
	let mut encoder = StreamEncoder::new(&context, &ctx, telemetry.is_some())?;
	encoder.set_bitrate(initial_bitrate, false);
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
		fps: ctx.fps,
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
		last_capture: None,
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
	fps: u32,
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
	/// Timestamp of the last real captured frame, to gate idle-resume bursts and static RFI.
	last_capture: Option<Instant>,
}

impl Encoding {
	/// Only capture increments the count, so a free slot guarantees a non-blocking send.
	fn send(&mut self, captured_at: Instant, future: EncodeFuture, [arm_refresh, refine, burst]: [bool; 3]) {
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
			refine,
			burst,
			budget: (self.encoder.current_bitrate() / 8 / self.fps) as usize,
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

	fn set_bitrate(&mut self, bps: u32, refine: bool) {
		self.encoder.set_bitrate(bps, refine);
		if !refine && let Some(t) = &self.telemetry {
			t.encoder
				.store(u64::from(self.encoder.current_bitrate()), Ordering::Relaxed);
		}
	}

	fn rate_ready(&self, now: Instant) -> MutexGuard<'_, AdaptiveRate> {
		let mut rate = lock_rate(&self.adaptive);
		rate.recover(now);
		rate
	}

	fn repeat(&mut self, captured_at: Instant, arm_refresh: bool, refine: bool, bps: u32) {
		self.set_bitrate(bps, refine);
		match self.encoder.repeat() {
			Ok(future) => self.send(captured_at, future, [arm_refresh, refine, false]),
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
		let idle_gap = self
			.last_capture
			.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(150));
		let (bitrate, burst_bps) = {
			let rate = self.rate_ready(now);
			if self.in_flight >= QUEUE_CAPACITY
				|| (!self.owes_frame
					&& (self.in_flight >= MAX_FRAMES_IN_FLIGHT || rate.paced_backlog(self.in_flight, now)))
			{
				return false;
			}
			let burst = (idle_gap && self.in_flight == 0 && !self.owes_frame)
				.then(|| rate.idle_burst_bps(now))
				.flatten();
			(rate.frame_encoder_bps(self.in_flight, now), burst)
		};
		self.set_bitrate(burst_bps.unwrap_or(bitrate), burst_bps.is_some());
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
			Ok(future) => {
				self.last_capture = Some(buffer.captured_at);
				self.send(buffer.captured_at, future, [true, false, burst_bps.is_some()]);
			},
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
					let now = Instant::now();
					let bps = self.rate_ready(now).encoder_bps();
					self.repeat(now, false, false, bps);
				}
				return true;
			},
			Command::Refine => {
				if self.in_flight == 0 && !pending && !self.owes_frame {
					let now = Instant::now();
					let bps = self.rate_ready(now).refine_encoder_bps(now);
					if let Some(bps) = bps {
						self.repeat(now, false, true, bps);
					}
				}
				return true;
			},
			Command::Path(rtt, queue, fec) => {
				let mut rate = lock_rate(&self.adaptive);
				rate.peer_fec = fec;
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
				let now = Instant::now();
				if covered_by(self.last_invalidation, first, last) {
					lock_rate(&self.adaptive).note_invalidation(now, true);
					return true;
				}
				tracing::debug!("Reference frame invalidation requested from display order {first}");
				{
					let mut rate = lock_rate(&self.adaptive);
					rate.report_frame_loss(now);
					rate.note_invalidation(now, false);
				}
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
			let now = Instant::now();
			let cap = self.last_capture.filter(|_| self.telemetry.is_some());
			let (normal, rfi) = {
				let r = self.rate_ready(now);
				let idle = cap.filter(|&t| now.saturating_duration_since(t) >= REFINE_START);
				(r.encoder_bps(), idle.and_then(|_| r.refine_encoder_bps(now)))
			};
			let (bps, refine) = rfi.map_or((normal, false), |b| (b, true));
			self.repeat(cap.unwrap_or(now), true, refine, bps);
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

	let (mut refresh, mut static_refine) = (false, StaticRefine::new(Instant::now()));
	loop {
		let deadline = match &native {
			Some(sender) => static_refine.deadline(frame_number.saturating_sub(sender.ack())),
			None if refresh => Some(Instant::now() + Duration::from_millis(120)),
			None => None,
		};
		let frame = if let Some(at) = deadline {
			match frames.recv_timeout(at.saturating_duration_since(Instant::now())) {
				Ok(frame) => frame,
				Err(mpsc::RecvTimeoutError::Timeout) => {
					let cmd = match &native {
						Some(s) => static_refine.on_timeout(s.ack(), frame_number, Instant::now()),
						None => {
							refresh = false;
							Some(Command::Idle)
						},
					};
					let _ = cmd.map(|c| commands.send(c));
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
				static_refine.await_recovery(Instant::now());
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
			let base = if packet.key_frame { 0 } else { frame.base };
			let picture = lumen_protocol::media::Picture {
				id: frame_number,
				base,
				data: &packet.data,
				sent_ms: epoch.get_or_insert(encoded_at).elapsed().as_millis() as u32,
			};
			sender.sent.store(frame_number, Ordering::Relaxed);
			let sent_ok = match sender.transmit(picture, (frame.refine, frame.burst), &adaptive) {
				Ok(()) => true,
				Err(e) if e.kind() == std::io::ErrorKind::TimedOut => false,
				Err(_) => {
					let _ = stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
					break;
				},
			};
			if sent_ok { &t.sent } else { &t.timeouts }.fetch_add(1, Ordering::Relaxed);
			let now = Instant::now();
			let pr = (lock_rate(&adaptive).pace_wait(now), sender.connection.rtt());
			static_refine.on_frame(
				(frame.refine, frame.arm_refresh),
				(packet.data.len(), frame.budget),
				sent_ok,
				(base != frame_number - 1).then_some(frame_number),
				pr,
				(frame.captured_at, now),
			);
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
	if native.is_some() {
		let (f, ratio) = lock_rate(&adaptive).fec_telemetry();
		let ovh_pm = f.parity_wire.saturating_mul(1000).checked_div(f.data_wire).unwrap_or(0);
		tracing::info!(
			target: "lumen::native",
			"Native FEC summary: planned frames={} protected={} data_pkts={} parity_pkts={} data_wire={} parity_wire={} ovh_pm={} ratio={ratio:.3} headroom_waits={} (completed sends) blackouts={}",
			f.frames, f.protected, f.data_pkts, f.parity_pkts, f.data_wire, f.parity_wire, ovh_pm, f.headroom_waits, f.blackouts
		);
	}
	tracing::debug!("Video send thread stopped.");
}

impl Native {
	fn ack(&self) -> u32 {
		self.decoded.load(Ordering::Relaxed)
	}

	fn transmit(
		&self,
		mut picture: lumen_protocol::media::Picture<'_>,
		(refine, burst): (bool, bool),
		rate: &Mutex<AdaptiveRate>,
	) -> std::io::Result<()> {
		let mtu = self
			.connection
			.max_datagram_size()
			.filter(|size| *size >= 600)
			.ok_or(std::io::ErrorKind::Unsupported)?;
		let (now, is_key) = (Instant::now(), picture.base == 0);
		let recovery = is_key || picture.base != picture.id - 1;
		let path = self.connection.stats().path;
		let (parity, bytes, pace, delay) = {
			let mut rate = lock_rate(rate);
			let used_burst = burst && rate.consume_idle_burst(picture.data.len(), now);
			let stats = [path.sent_packets, path.lost_packets, path.congestion_events];
			let (parity, bytes, plan) = rate.plan_native_frame(
				(picture.data_shards(mtu), picture.wire_size(mtu)),
				|m| picture.wire_size_with_parity(mtu, m),
				(recovery, refine || used_burst),
				stats,
				now,
			);
			let tight = is_key
				|| ((refine || used_burst) && path.rtt > Duration::from_millis(8))
				|| rate.congested_burst(now)
				|| picture.id <= 30;
			let burst = if tight { 4_800 } else { 8_400 };
			self.telemetry.sync_rate(rate.snapshot());
			let delay = plan
				.filter(|_| bytes > 8_000)
				.map_or(Duration::ZERO, |(_, at)| at.saturating_duration_since(now))
				.min(Duration::from_millis(45));
			// The first keyframe already has a bounded QUIC window and no earlier media to protect.
			let pace = plan
				.filter(|_| picture.id > 1)
				.map(|(bps, _)| (if is_key { bps.max(1_000_000) } else { bps }, burst));
			(parity, bytes, pace, delay)
		};
		let pace_ms = pace.map_or(0, |(b, burst)| (bytes.saturating_sub(burst) as u64 * 8_000) / b.max(1));
		let (lo, pad, hi) = if is_key { (500, 300, 1_500) } else { (120, 90, 280) };
		let wait = (delay.as_millis() as u64 + pace_ms + pad).clamp(lo, hi);
		let waits = self.runtime.block_on(async {
			tokio::time::timeout(Duration::from_millis(wait), async {
				if delay >= Duration::from_millis(1) {
					let t0 = Instant::now();
					tokio::time::sleep(delay).await;
					picture.sent_ms = picture.sent_ms.wrapping_add(t0.elapsed().as_millis() as u32);
				}
				picture
					.send_paced_fec(&self.connection, mtu, parity, pace, self.datagram_capacity, self.audio)
					.await
			})
			.await?
		})?;
		if waits > 0 {
			lock_rate(rate).note_headroom_waits(waits);
		}
		Ok(())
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

const REFINE_START: Duration = Duration::from_millis(40);
const REFINE_DONE_BYTES: usize = 4_096;

/// Progressive static convergence schedule and ACK timeout tracker for native streams.
struct StaticRefine {
	step: u8,
	due: Instant,
	stop_at: Instant,
	ack_due: Instant,
	// Skip invalidated frames only for refinement. Retries still use the actual ACK.
	ack_floor: u32,
	last_cap: Option<Instant>,
	start: Duration,
}

impl StaticRefine {
	fn new(now: Instant) -> Self {
		Self {
			step: 0,
			due: now,
			stop_at: now,
			ack_due: now,
			ack_floor: 0,
			last_cap: None,
			start: REFINE_START,
		}
	}

	fn on_frame(
		&mut self,
		(refine, arm): (bool, bool),
		(bytes, budget): (usize, usize),
		sent_ok: bool,
		recovery: Option<u32>,
		(pace, rtt): (Duration, Duration),
		(cap, now): (Instant, Instant),
	) {
		if sent_ok && let Some(id) = recovery {
			self.ack_floor = id.saturating_sub(1);
		}
		// A recovery reuses the capture timestamp and must not change the measured cadence.
		if arm
			&& let Some(prev) = self.last_cap.replace(cap)
			&& cap > prev
		{
			let (gap, ms) = (cap.saturating_duration_since(prev), Duration::from_millis);
			let target = if gap <= ms(85) {
				(gap + ms(20)).max(REFINE_START)
			} else {
				REFINE_START
			};
			self.start = if gap >= ms(150) || target >= self.start {
				target
			} else {
				self.start.saturating_sub(ms(4)).max(target)
			};
		}
		self.ack_due = now + Duration::from_millis(120).max(2 * rtt);
		let wait = pace.max(Duration::from_millis(4));
		let stop = if arm {
			cap + Duration::from_millis(500)
		} else {
			self.stop_at
		};
		let done = REFINE_DONE_BYTES.min(budget / 4);
		let cont = sent_ok && now < stop && (arm || (refine && self.step < 8)) && !(refine && bytes <= done);
		if !cont {
			self.step = 0;
		} else if arm {
			(self.step, self.due, self.stop_at) = (1, (cap + self.start).max(now + wait), stop);
		} else {
			(self.step, self.due) = (self.step + 1, now + wait);
		}
	}

	fn deadline(&self, unacked: u32) -> Option<Instant> {
		let ack = (unacked > 0).then_some(self.ack_due);
		ack.into_iter().chain((self.step > 0).then_some(self.due)).min()
	}

	fn await_recovery(&mut self, now: Instant) {
		self.step = 0;
		self.ack_due = now + Duration::from_millis(120);
	}

	fn on_timeout(&mut self, ack: u32, frame_number: u32, now: Instant) -> Option<Command> {
		let unacked = frame_number.saturating_sub(ack);
		if unacked > 0 && now >= self.ack_due {
			self.await_recovery(now);
			return Some(Command::Invalidate(ack + 1, frame_number));
		}
		if self.step > 0 && now >= self.due {
			if now >= self.stop_at {
				self.step = 0;
			} else {
				let inflight = frame_number.saturating_sub(ack.max(self.ack_floor));
				let cap = if ack < self.ack_floor { 2 } else { 3 };
				self.due = now + Duration::from_millis(if inflight > cap { 16 } else { 20 });
				return (inflight <= cap).then_some(Command::Refine);
			}
		}
		None
	}
}

#[cfg(test)]
mod tests {
	use super::{Command, REFINE_DONE_BYTES, REFINE_START, StaticRefine, covered_by};
	use std::time::{Duration, Instant};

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

	#[test]
	fn static_refine_converges_yields_to_motion_polls_unacked_and_preserves_rfi() {
		let (mut t, ms) = (Instant::now(), Duration::from_millis);
		let mut r = StaticRefine::new(t);
		let timing = (Duration::ZERO, ms(30));
		for _ in 0..8 {
			r.on_frame((false, true), (12_000, 32_000), true, None, timing, (t, t));
			t += ms(16);
			assert!(r.on_timeout(10, 10, t).is_none());
		}
		t += REFINE_START;
		assert!(matches!(r.on_timeout(10, 10, t), Some(Command::Refine)));
		r.on_frame((true, false), (24_000, 32_000), true, None, (ms(20), ms(30)), (t, t));
		// Handover backlog (unacked > 3) polls in 16 ms steps rather than sleeping 120 ms ack_due.
		assert_eq!(r.deadline(4), Some(t + ms(20)));
		assert!(r.on_timeout(6, 10, t + ms(20)).is_none());
		assert_eq!(r.deadline(4), Some(t + ms(36)));
		assert!(matches!(r.on_timeout(10, 10, t + ms(36)), Some(Command::Refine)));
		// Static RFI preserves capture anchor and lets up to 2 post-recovery refines pipeline before ACK.
		let (cap, rec) = (t, (ms(10), ms(30)));
		let rfi = |r: &mut StaticRefine, a, id, dt| {
			r.on_frame((true, a), (20_000, 32_000), true, id, rec, (cap, cap + ms(dt)))
		};
		rfi(&mut r, true, Some(11), 250);
		assert_eq!(r.deadline(5), Some(cap + ms(260)));
		assert!(matches!(r.on_timeout(6, 11, cap + ms(260)), Some(Command::Refine)));
		rfi(&mut r, false, None, 280);
		assert!(matches!(r.on_timeout(6, 12, cap + ms(290)), Some(Command::Refine)));
		assert!(r.on_timeout(6, 13, cap + ms(310)).is_none());
		assert!(matches!(
			r.on_timeout(6, 13, cap + ms(405)),
			Some(Command::Invalidate(7, 13))
		));
		rfi(&mut r, true, Some(14), 420);
		assert!(r.on_timeout(14, 14, cap + ms(510)).is_none() && r.deadline(0).is_none());
		r.on_frame((false, true), (12_000, 32_000), true, None, timing, (t, t));
		r.on_frame((true, false), (REFINE_DONE_BYTES, 32_000), true, None, timing, (t, t));
		assert!(r.deadline(0).is_none());
		assert!(matches!(
			r.on_timeout(8, 12, t + ms(130)),
			Some(Command::Invalidate(9, 12))
		));
		// A failed readback already requested an IDR. Give it time to arrive.
		r.await_recovery(t + ms(500));
		assert!(r.on_timeout(12, 13, t + ms(500)).is_none());
		assert_eq!(r.deadline(1), Some(t + ms(620)));
	}

	#[test]
	fn refinement_yields_to_20_and_24_hz_then_resets_after_idle() {
		let ms = Duration::from_millis;
		for gaps in [[50, 50, 50, 50], [33, 50, 33, 50]] {
			let mut t = Instant::now();
			let mut r = StaticRefine::new(t);
			let capture = |r: &mut StaticRefine, t| {
				r.on_frame((false, true), (12_000, 32_000), true, None, (ms(0), ms(20)), (t, t))
			};
			capture(&mut r, t);
			for gap in gaps {
				t += ms(gap);
				capture(&mut r, t);
				assert!(r.deadline(0).unwrap() > t + ms(50));
			}
			assert!(matches!(r.on_timeout(1, 1, t + ms(75)), Some(Command::Refine)));
			t += ms(200);
			capture(&mut r, t);
			assert_eq!(r.deadline(0), Some(t + REFINE_START));
		}
	}

	#[test]
	fn convergence_scales_with_the_encoder_budget() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let mut r = StaticRefine::new(t);
		let timing = (ms(15), ms(20));
		r.on_frame((false, true), (2_000, 3_333), true, None, timing, (t, t));
		for (bytes, at, more) in [(3_300, 40, true), (833, 60, false)] {
			r.on_frame((true, false), (bytes, 3_333), true, None, timing, (t, t + ms(at)));
			assert_eq!(r.deadline(0).is_some(), more);
		}
	}
}
