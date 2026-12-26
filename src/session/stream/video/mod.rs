use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use pipewire as pw;
use tokio::sync::watch;

use crate::session::manager::SessionShutdownReason;

mod pipeline;

pub(crate) use pipeline::Command;

/// How long ago a lost frame can be and still be recovered by reference invalidation.
const INVALIDATION_WINDOW_MS: u32 = 150;
const MIN_INVALIDATION_REFERENCES: u32 = 4;
const MAX_REFERENCES: u32 = 16;

/// Reference frames held so invalidation can reach back to a frame before a loss.
pub(crate) fn reference_frames(fps: u32) -> u32 {
	(fps * INVALIDATION_WINDOW_MS)
		.div_ceil(1000)
		.clamp(MIN_INVALIDATION_REFERENCES, MAX_REFERENCES)
}

/// Parameters for a native HEVC SDR 4:2:0 video stream.
#[derive(Clone, Debug)]
pub struct VideoStreamContext {
	/// Width of the video stream in pixels.
	pub width: u32,

	/// Height of the video stream in pixels.
	pub height: u32,

	/// Frames per second of the video stream.
	pub fps: u32,

	/// Total stream bitrate ceiling in bits per second.
	pub configured_bitrate: usize,

	/// Target bitrate for the video stream in bits per second.
	pub bitrate: usize,

	/// The ceiling on a link that has shown that it carries far more than usual.
	pub fast_bitrate: usize,

	/// Maximum number of reference frames for the video encoder.
	pub max_reference_frames: u32,
}

/// Sends the running video pipeline what the client reports.
#[derive(Clone)]
pub(crate) struct VideoStreamHandle(pw::channel::Sender<Command>, watch::Sender<Option<[i32; 4]>>);

impl VideoStreamHandle {
	/// Request reference frame invalidation for the inclusive client frame-index
	/// range `[first, last]` the client reported it could not decode.
	///
	/// The encoder drops the affected references and recovers by predicting from
	/// a surviving reference where possible, falling back to an IDR only when no
	/// reference survives — much cheaper than always re-sending a keyframe.
	pub fn invalidate_reference_frames(&self, first: u32, last: u32) {
		let _ = self.0.send(Command::Invalidate(first, last));
	}

	pub fn report_path(&self, rtt: u32, forward_queue: u32, fec: bool) {
		let _ = self.0.send(Command::Path(rtt, forward_queue, fec));
	}

	/// The first packet of picture `latest` waited `queue` ms. A standstill held back those up to `held`.
	pub fn learn(&self, latest: u32, queue: u32, held: u32) {
		let _ = self.0.send(Command::Learn(latest, queue, held));
	}

	/// Stop capturing and encoding, or start again with a new picture.
	pub fn pause(&self, paused: bool) {
		let _ = self.0.send(Command::Pause(paused));
	}

	/// Show a part of the output from now on, or all of it, starting with a keyframe of that size.
	pub fn show(&self, part: Option<[i32; 4]>) {
		self.1.send_replace(part);
		let _ = self.0.send(Command::Show);
	}

	/// End the stream.
	pub fn stop(&self) {
		let _ = self.0.send(Command::Stop);
	}
}

/// What the pictures show: a part of the output, or all of it.
#[derive(Clone, Copy, Default)]
pub(crate) struct View {
	/// x, y, width and height on the output.
	pub part: Option<[i32; 4]>,
	/// The same in pixels.
	pub pixels: [u16; 4],
	/// The number of the last picture before this view.
	pub before: u64,
}

/// Session-local counters shared by the capture, sender and logging tasks.
#[derive(Default)]
pub(crate) struct NativeTelemetry {
	priority: watch::Sender<Priority>,
	pub view: watch::Sender<View>,
	pub captured: AtomicU64,
	pub coalesced: AtomicU64,
	/// Buffers of KWin that never arrived, indexed by `capture::Missed`.
	pub missed: [AtomicU64; 4],
	pub encoded: AtomicU64,
	pub sent: AtomicU64,
	pub keyframes: AtomicU64,
	pub invalidations: AtomicU64,
	pub timeouts: AtomicU64,
	/// Rates the encoder refused.
	pub refused_rates: AtomicU64,
	pub payload: AtomicU64,
	pub target: AtomicU64,
	pub peak_target: AtomicU64,
	pub estimated_video: AtomicU64,
	pub encoder: AtomicU64,
	pub queue_ms: AtomicU64,
	/// Whether the last input was the wheel.
	pub scrolled: AtomicBool,
}

// Only one optional picture may be in flight. Serialize cancellation with
// admission of the first picture that would depend on it.
#[derive(Default)]
struct Priority {
	received: Option<Instant>,
	/// The last input with an answer of its own.
	pressed: Option<Instant>,
	/// The last key that writes something.
	typed: Option<Instant>,
	/// When the viewer last typed, clicked or turned the wheel. Moving the pointer doesn't count.
	acted: Option<Instant>,
	dispatched: Option<Instant>,
	until: Option<Instant>,
	quiet: Option<Instant>,
	paused: Duration,
	bonus_after: Option<Instant>,
	optional: u32,
	committed: bool,
	retired: u32,
	exceptions: u64,
}

impl Priority {
	// A cancelled or deferred optional could have occupied the sender until its timeout.
	const BONUS_DELAY: Duration = Duration::from_millis(280);
	fn receive(&mut self, now: Instant) {
		self.paused = self.pause(now);
		(self.received, self.dispatched, self.until) = (Some(now), None, None);
		if self.optional != 0 && self.optional != self.retired {
			if self.committed {
				self.exceptions += 1;
				tracing::debug!(id = self.optional, count = self.exceptions, "Committed dependency");
			} else {
				self.retired = self.optional;
				self.bonus_after = Some(now + Self::BONUS_DELAY);
			}
		}
	}

	/// The link has just become too slow for the optional picture on its way.
	fn retire(&mut self) {
		if !self.committed {
			self.retired = self.optional;
		}
	}

	fn pause(&self, now: Instant) -> Duration {
		let end = self.until.unwrap_or(now).min(now);
		self.paused + end.saturating_duration_since(self.received.unwrap_or(end))
	}

	fn blocked(&self, now: Instant) -> bool {
		self.received.is_some() && self.until.is_none_or(|end| now < end)
	}

	fn defer(&mut self, issued: Instant) -> bool {
		if self.blocked(issued) {
			self.bonus_after = Some(Instant::now() + Self::BONUS_DELAY);
			return true;
		}
		false
	}

	fn admit(&mut self, id: u32, optional: bool, at: Instant) -> bool {
		if optional && self.defer(at) {
			return false;
		}
		self.committed = !optional;
		if optional {
			self.optional = id;
		}
		true
	}

	fn finish_optional(&mut self, skipped: bool) {
		if !skipped && self.retired == self.optional {
			self.retired = 0;
		}
		self.optional = 0;
	}

	fn response(&mut self, cap: Instant, small: bool, now: Instant) {
		if self.dispatched.is_some_and(|t| cap >= t) && self.blocked(now) {
			self.dispatched = None;
			self.quiet = self.received.filter(|_| small).map(|t| t + Duration::from_millis(200));
			self.until = Some(self.quiet.unwrap_or(now).max(now));
		} else if !small && self.dispatched.is_none() && self.blocked(now) && self.until.is_some() {
			self.quiet = None;
			self.until = Some(now);
		}
	}
}

/// How long a program may take to answer an input. Of 1958 letters in real programs, 8 took longer.
const ANSWER: Duration = Duration::from_millis(250);

pub(crate) struct Dispatch<'a>(&'a NativeTelemetry);

impl Drop for Dispatch<'_> {
	fn drop(&mut self) {
		self.0.priority.send_modify(|p| {
			let now = Instant::now();
			p.dispatched = Some(now);
			p.until = Some(now + ANSWER);
		});
	}
}

impl NativeTelemetry {
	/// `pressed` is false when somebody lets go of a key or button, `typed` is true only
	/// for a key that writes something, not for one that scrolls or a shortcut.
	pub fn input(&self, pressed: bool, typed: bool) -> Dispatch<'_> {
		let now = Instant::now();
		self.priority.send_modify(|p| {
			p.receive(now);
			p.pressed = pressed.then_some(now).or(p.pressed);
			p.typed = typed.then_some(now).or(p.typed);
		});
		Dispatch(self)
	}

	pub fn acted(&self) {
		self.priority.send_modify(|p| p.acted = Some(Instant::now()));
	}

	pub fn counts(&self) -> [u64; 8] {
		[
			&self.captured,
			&self.coalesced,
			&self.encoded,
			&self.sent,
			&self.keyframes,
			&self.invalidations,
			&self.timeouts,
			&self.payload,
		]
		.map(|n| n.load(Ordering::Relaxed))
	}

	fn sync_rate(&self, (target, estimated, queue_ms): (u64, u64, u32)) {
		self.target.store(target, Ordering::Relaxed);
		self.peak_target.fetch_max(target, Ordering::Relaxed);
		self.estimated_video.store(estimated, Ordering::Relaxed);
		self.queue_ms.store(u64::from(queue_ms), Ordering::Relaxed);
	}
}

pub(crate) struct Native {
	pub cursor: Option<tokio::sync::watch::Sender<Option<crate::capture::Cursor>>>,
	pub connection: quinn::Connection,
	pub decoded: Arc<AtomicU32>,
	pub sent: Arc<AtomicU32>,
	pub telemetry: Arc<NativeTelemetry>,
	pub runtime: tokio::runtime::Handle,
	pub audio: bool,
	pub datagram_capacity: usize,
	/// Dropped with the first captured picture, or at once if that takes a while.
	pub capturing: Option<mpsc::Sender<()>>,
}

/// Start capturing `output`, encoding and sending to the client, on threads of their
/// own. Triggers `stop` when they end, and holds it open until they have.
pub(crate) fn start(
	output: String,
	context: VideoStreamContext,
	destination: Native,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<VideoStreamHandle, ()> {
	let (commands_tx, commands_rx) = pw::channel::channel();
	let (part, wanted) = watch::channel(None);
	let handle = VideoStreamHandle(commands_tx.clone(), part);
	let delay = stop
		.delay_shutdown_token()
		.map_err(|e| tracing::warn!("The session is stopping: {e:?}"))?;
	std::thread::Builder::new()
		.name("video-capture".to_string())
		.spawn(move || {
			let _stop_token = stop.trigger_shutdown_token(SessionShutdownReason::VideoStopped);
			if let Err(e) = pipeline::run(&output, context, destination, commands_tx, commands_rx, wanted, &stop) {
				tracing::error!("Video stream failed: {e}");
			}
			drop(delay);
		})
		.map_err(|e| tracing::error!("Failed to start the video thread: {e}"))?;
	Ok(handle)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn dispatch_ignores_stale_buffers_and_expires_without_damage() {
		let (t, ms) = (NativeTelemetry::default(), Duration::from_millis);
		let pending = t.input(true, false);
		let before = Instant::now();
		assert!(t.priority.borrow().blocked(before));
		drop(pending);
		let first = t.priority.borrow().dispatched.unwrap();
		drop(t.input(true, false));
		t.priority.send_modify(|p| {
			let at = p.dispatched.unwrap();
			p.response(first - ms(1), false, at);
			assert!(p.blocked(at + ms(249)));
			assert!(!p.blocked(at + ms(250)));
			assert!(!p.admit(8, true, before));
			assert!(p.admit(8, true, at + ms(250)));
		});
	}

	#[test]
	fn small_response_blocks_repeats_and_bonus_but_large_replacement_releases_them() {
		let (now, ms) = (Instant::now(), Duration::from_millis);
		for small in [true, false] {
			let mut p = Priority::default();
			p.receive(now);
			p.dispatched = Some(now + ms(1));
			p.response(now + ms(3), small, now + ms(20));
			assert_eq!(p.blocked(now + ms(199)), small);
			assert!(!p.blocked(now + ms(200)));
			assert_eq!(p.quiet.is_some(), small);
			p.response(now + ms(90), true, now + ms(100));
			assert_eq!(p.blocked(now + ms(110)), small);
			p.response(now + ms(120), false, now + ms(130));
			assert!(!p.blocked(now + ms(131)) && p.quiet.is_none());
		}
	}

	#[tokio::test]
	async fn dependency_commit_and_input_choose_one_winner() {
		let t = NativeTelemetry::default();
		let mut updates = t.priority.subscribe();
		let at = Instant::now();
		t.priority.send_modify(|p| assert!(p.admit(7, true, at)));
		drop(t.input(true, false));
		let retired = updates.wait_for(|p| p.retired == 7);
		let p = tokio::time::timeout(Duration::from_secs(1), retired)
			.await
			.unwrap()
			.unwrap();
		assert!(p.bonus_after.is_some() && p.exceptions == 0);
		drop(p);
		t.priority.send_modify(|p| {
			p.finish_optional(true);
			let later = p.until.unwrap();
			assert!(p.admit(8, true, later));
			assert!(p.admit(9, false, later));
			p.receive(later);
			assert_eq!((p.retired, p.exceptions), (7, 1));
			p.finish_optional(false);
			assert_eq!((p.optional, p.retired), (0, 7));
		});
	}

	#[test]
	fn reference_frames_hold_the_invalidation_window() {
		assert_eq!(reference_frames(24), 4);
		assert_eq!(reference_frames(60), 9);
		assert_eq!(reference_frames(120), 16);
	}
}
