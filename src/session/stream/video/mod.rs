use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::watch;

#[path = "pipeline/adaptive.rs"]
mod adaptive;
#[path = "pipeline/fast.rs"]
mod fast;
#[path = "pipeline/fec.rs"]
mod fec;
#[path = "pipeline/refine.rs"]
mod refine;
use adaptive::AdaptiveRate;

#[cfg(not(target_os = "linux"))]
mod app;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "linux"))]
pub(crate) use app::Sender;
#[cfg(target_os = "linux")]
mod pipeline;
#[cfg(target_os = "linux")]
pub(crate) mod text;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

fn lock_rate(rate: &Mutex<AdaptiveRate>) -> MutexGuard<'_, AdaptiveRate> {
	rate.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A question of its own to a link at home, large enough that the time of its ACKs hardly depends on how Wi-Fi bundles them,
/// and how long the last input has to be ago. Whatever comes meanwhile ends it.
const PROBE: usize = 44_000;
/// So often somebody looks whether one is due. Not every 50 ms, or beside 20 pictures a second that's always the same moment.
pub(crate) const LOOK: Duration = Duration::from_millis(47);
const IDLE: Duration = Duration::from_secs(1);

/// Whether the viewer is in the same house, and what came of that.
pub(crate) struct Home {
	start: Instant,
	/// The viewer has an address as in the same house.
	pub here: AtomicBool,
	/// When the round trip has shown that it's near, and whether that was news.
	near: OnceLock<(Duration, bool)>,
	probes: AtomicU32,
	/// The viewer has stopped the pictures for a while.
	pub paused: AtomicBool,
	/// A picture is on its way out.
	#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
	pub leaving: AtomicBool,
}

impl Default for Home {
	fn default() -> Self {
		Self {
			start: Instant::now(),
			here: AtomicBool::new(false),
			near: OnceLock::new(),
			probes: AtomicU32::new(0),
			paused: AtomicBool::new(false),
			leaving: AtomicBool::new(false),
		}
	}
}

impl Home {
	/// Whether the viewer is near right now. The rate control hears of it.
	fn look(&self, connection: &quinn::Connection, rate: &mut AdaptiveRate, now: Instant) -> bool {
		let path = connection.stats().path;
		// The shortest one is the whole session's. Meanwhile the way may have become another one.
		let near = self.here.load(Ordering::Relaxed)
			&& path.min_rtt <= lumen_protocol::HOME
			&& path.rtt <= 2 * lumen_protocol::HOME;
		if near {
			let news = rate.fast.near(now);
			self.near.get_or_init(|| (self.start.elapsed(), news));
		} else {
			rate.fast.away(now);
		}
		near
	}

	/// For the session log.
	fn summary(&self, rate: &AdaptiveRate) -> String {
		let near = match self.near.get() {
			None => "false".into(),
			Some((after, news)) => {
				let then = match rate.fast.near {
					_ if !news => "_already_fast",
					Some(1..) => "_bad_answer",
					_ => "",
				};
				format!("{}ms{then}", after.as_millis())
			},
		};
		let (here, probes) = (self.here.load(Ordering::Relaxed), self.probes.load(Ordering::Relaxed));
		format!("at_home={here} near={near} probes={probes}")
	}
}

/// Whether the viewer is in the same house. After a rest, Tailscale begins with a relay and finds the straight way a moment
/// later.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) async fn at_home(viewer: std::net::IpAddr) -> bool {
	for _ in 0..4 {
		if lumen_protocol::tailnet::near(viewer).await {
			return true;
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
	false
}

/// Session-local counters shared by the capture, sender and logging tasks.
#[derive(Default)]
pub(crate) struct NativeTelemetry {
	priority: watch::Sender<Priority>,
	#[cfg(target_os = "linux")]
	pub view: watch::Sender<View>,
	#[cfg(target_os = "linux")]
	pub text: text::Tap,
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
	pub home: Home,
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
	#[cfg(target_os = "linux")]
	pub cursor: Option<tokio::sync::watch::Sender<Option<crate::capture::Cursor>>>,
	pub connection: quinn::Connection,
	pub decoded: Arc<AtomicU32>,
	pub sent: Arc<AtomicU32>,
	pub telemetry: Arc<NativeTelemetry>,
	pub runtime: tokio::runtime::Handle,
	pub audio: bool,
	pub datagram_capacity: usize,
	/// Dropped with the first captured picture, or at once if that takes a while.
	#[cfg(target_os = "linux")]
	pub capturing: Option<std::sync::mpsc::Sender<()>>,
}

impl Native {
	fn ack(&self) -> u32 {
		self.decoded.load(Ordering::Relaxed)
	}

	/// While nothing happens, asks a link at home whether it's fast, so that the next large picture finds it so. It's sent as the
	/// picture that the viewer has shown last: every viewer throws away what comes again. `look` says whether it's near right
	/// now, and `calm` whether the next picture isn't on its way yet.
	async fn probe(
		&self,
		rate: &Mutex<AdaptiveRate>,
		look: impl Fn(&mut AdaptiveRate, Instant) -> bool,
		calm: impl Fn() -> bool,
	) {
		let (id, last) = (self.ack(), self.sent.load(Ordering::Relaxed));
		let idle = || {
			let old = |at: Instant| at.elapsed() >= IDLE;
			let quiet = self.telemetry.priority.borrow().received.is_none_or(old);
			quiet && self.sent.load(Ordering::Relaxed) == last && calm()
		};
		// Beside a film, the viewer's word on the last picture would come too late.
		if id == 0 || id + 1 < last {
			return;
		}
		let Some(mtu) = self
			.connection
			.max_datagram_size()
			.filter(|size| *size >= 600 && idle())
		else {
			return;
		};
		let picture = lumen_protocol::media::Picture {
			id,
			base: id - 1,
			data: &[0; PROBE],
			sent_ms: 0,
		};
		let start = Instant::now();
		let bps = {
			let mut rate = lock_rate(rate);
			if look(&mut rate, start) {
				rate.probe(start)
			} else {
				None
			}
		};
		let (audio, mut handed) = ((self.datagram_capacity, self.audio), (0, 0));
		if let Some(bps) = bps {
			let send = picture.send_paced_fec(&self.connection, (mtu, 0), Some((bps, 4_800)), audio, &mut handed, idle);
			let _ = tokio::time::timeout(Duration::from_millis(200), send).await;
			lock_rate(rate).probed(handed.0, start, Instant::now());
			self.telemetry.home.probes.fetch_add(1, Ordering::Relaxed);
		}
	}

	fn transmit(
		&self,
		mut picture: lumen_protocol::media::Picture<'_>,
		(refine, burst, optional): (bool, bool, bool),
		motion: Option<u64>,
		rate: &Mutex<AdaptiveRate>,
	) -> std::io::Result<bool> {
		let id = picture.id;
		let priority = &self.telemetry.priority;
		let proceed = || !optional || priority.borrow().retired != id;
		if !proceed() {
			return Ok(false);
		}
		let mtu = self
			.connection
			.max_datagram_size()
			.filter(|size| *size >= 600)
			.ok_or(std::io::ErrorKind::Unsupported)?;
		let (now, is_key) = (Instant::now(), picture.base == 0);
		let recovery = is_key || picture.base != picture.id - 1;
		let path = self.connection.stats().path;
		let (parity, bytes, pace, delay, app) = {
			let mut rate = lock_rate(rate);
			let used_burst = burst && rate.consume_idle_burst(picture.data.len(), now);
			if burst {
				tracing::debug!(id, used_burst, "Idle bonus: >=150ms, free slot, outside input hold");
			}
			let stats = [path.sent_packets, path.lost_packets, path.congestion_events];
			let (parity, bytes, (bps, at)) = rate.plan_native_frame(
				(picture.data_shards(mtu), picture.wire_size(mtu)),
				|m| picture.wire_size_with_parity(mtu, m),
				(recovery, refine || used_burst, optional),
				motion,
				stats,
				now,
			);
			let tight = is_key
				|| ((refine || used_burst) && path.rtt > Duration::from_millis(8))
				|| rate.congested_burst(now)
				|| picture.id <= 30;
			let burst = if tight { 4_800 } else { 8_400 };
			self.telemetry.sync_rate(rate.snapshot());
			let delay = if bytes > 8_000 {
				at.saturating_duration_since(now).min(Duration::from_millis(45))
			} else {
				Duration::ZERO
			};
			// Losing one packet of the first picture would cost a second one, and no loss is known yet.
			// Viewers that can't use parity ignore it.
			let parity = if picture.id > 1 {
				parity
			} else {
				(picture.data_shards(mtu) / 10).max(2)
			};
			// The first keyframe has no earlier media to protect.
			let pace = (picture.id > 1).then_some((if is_key { bps.max(1_000_000) } else { bps }, burst));
			let app = rate.fast.app.is_some() && !rate.fast.useless;
			(parity, bytes, pace, delay, app)
		};
		let pace_ms = pace.map_or(0, |(b, burst)| (bytes.saturating_sub(burst) as u64 * 8_000) / b.max(1));
		let wait = patience(is_key, app, delay.as_millis() as u64 + pace_ms);
		let mut handed = (0, 0);
		let mut begun = !optional;
		// Asked before every packet, right after the first one got its time.
		let proceed = || {
			if !std::mem::replace(&mut begun, true) {
				lock_rate(rate).begin_optional(id, Instant::now());
			}
			proceed()
		};
		let result = self.runtime.block_on(async {
			let mut input = priority.subscribe();
			let send = async {
				if delay >= Duration::from_millis(1) {
					let t0 = Instant::now();
					tokio::time::sleep(delay).await;
					picture.sent_ms = picture.sent_ms.wrapping_add(t0.elapsed().as_millis() as u32);
				}
				let audio = (self.datagram_capacity, self.audio);
				picture
					.send_paced_fec(&self.connection, (mtu, parity), pace, audio, &mut handed, proceed)
					.await
			};
			tokio::select! {
				biased;
				_ = input.wait_for(|p| p.retired == id), if optional => Ok(0),
				r = tokio::time::timeout(Duration::from_millis(wait), send) => r?,
			}
		});
		if optional && let Some((bps, _)) = pace {
			let size = (picture.wire_size(mtu), picture.data_shards(mtu));
			lock_rate(rate).charge_optional(handed, size, (bps, now));
		}
		let waits = result?;
		if waits > 0 {
			lock_rate(rate).note_headroom_waits(waits);
		}
		Ok(handed.1 >= picture.data_shards(mtu))
	}
}

/// How long a picture may take, if its pace needs `needs` ms.
fn patience(key: bool, app: bool, needs: u64) -> u64 {
	let (least, room, most) = if key { (500, 300, 1_500) } else { (120, 90, 280) };
	// An app's encoder can't take a picture back. One that is given up costs a key picture, and that takes several times as
	// long as what was missing.
	(needs + room).clamp(least, if app { 4_000 } else { most })
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_app_gives_no_picture_up_that_only_needs_its_time() {
		for (key, app, needs, wait) in [
			(false, false, 10, 120),
			(false, false, 350, 280),
			(false, true, 10, 120),
			(false, true, 350, 440), // 100 kB at 2.3 Mbps, right after a cut.
			(true, false, 1_600, 1_500),
			(true, true, 1_600, 1_900),
			(true, true, 9_000, 4_000),
		] {
			assert_eq!(patience(key, app, needs), wait, "{key} {app} {needs}");
		}
	}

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

	#[cfg(target_os = "linux")]
	#[test]
	fn reference_frames_hold_the_invalidation_window() {
		assert_eq!(reference_frames(24), 4);
		assert_eq!(reference_frames(60), 9);
		assert_eq!(reference_frames(120), 16);
	}
}
