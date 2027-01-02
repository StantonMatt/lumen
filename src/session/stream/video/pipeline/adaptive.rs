//! Adaptive CBR and pacing controller for constrained uplinks.

use std::time::{Duration, Instant};

use lumen_protocol::media::MAX_FEC_DATA;

use super::{
	fast::Fast,
	fec::{AdaptiveFec, FecTelemetry},
};

const MEASURE_WINDOW: Duration = Duration::from_millis(250);
/// The shortest round trip in ms at home, where it is 5 to 7. Outside it has been 19 or more.
const HOME: u32 = 15;
/// Forward queue in ms that shows a full link. Ordinary delay noise stays below it.
const FULL: u32 = 25;
/// Picture bytes that try how much the link carries, how many of them are enough to tell, and how many of them have to leave
/// in a millisecond. Slower ones only show their own pace, which has to be well above what clears a slow link.
const TRY: u64 = 64_000;
const ENOUGH: u64 = 40_000;
const FAST: u64 = 1_100;
/// The time until the next try. It doubles after each one that could tell, up to eightfold. After a slow one it's `SOON`.
const ASK: Duration = Duration::from_secs(10);
const SOON: Duration = Duration::from_secs(2);

/// What the last sharpening bursts showed about the link.
#[derive(Clone, Copy)]
struct Carried {
	bps: u64,
	at: Instant,
	/// The rate that last filled the link. Gone once it has carried clearly more.
	full: Option<u64>,
}

/// A sharpening picture on its way.
struct Sharpening {
	id: u32,
	/// Its first packet left.
	start: Instant,
	/// The first picture of its burst left.
	burst: Instant,
	/// At its pace, the last packet has left.
	end: Instant,
	/// All picture bytes sent before it. A spinner's go out in between, and the link has to carry them too.
	ahead: u64,
}

/// Capture reports native forward delay and losses. The sender counts packetized frames,
/// including headers, to estimate the wire cost per encoder bit.
pub(super) struct AdaptiveRate {
	max_wire_bps: u64,
	max_video_bps: u32,
	frame_interval: Duration,
	initial_wire_bps: u64,
	target_wire_bps: u64,
	min_rtt_ms: u32,
	next_min_rtt_ms: u32,
	min_rtt_at: Instant,
	last_path_at: Instant,
	queue_delay_ms: u32,
	high_delay: Option<(Instant, u32)>,
	last_cut: Option<(Instant, u64)>,
	loss_burst: (Instant, u32),
	ceiling: Option<u64>,
	clean_probes: u32,
	window_start: Instant,
	window_active: (u64, u32, u32), // (nonrec_wire_bytes, frames, clipped)
	window_qdelay: (u32, u32),      // (start, min)
	window_wire_bytes: u64,
	active_wire_bps: u64,
	delivery_wire_bps: u64,
	filling_target: bool,
	wire_per_enc: f64,
	pace_until: Instant,
	wire_at: Instant,
	drain_until: Instant,
	pub(super) peer_fec: bool,
	fec: AdaptiveFec,
	fec_ratio: f64,
	window_refined: bool,
	burst_cooldown: Instant,
	// Recovery deadline and the loss report’s queue sample. A duplicate cannot extend the deadline.
	loss_path: Option<(Instant, Instant)>,
	carried: Option<Carried>,
	/// The most that the last burst on a full link carried, and when that was measured.
	filled: Option<(u64, Instant)>,
	/// The rates that filled a slow link within the last minute, and when. Only those that no later one undercut.
	slow: Vec<(u64, Instant)>,
	/// A measurement that filled the link and was lower than its rate, until the next one confirms it.
	lower: Option<u64>,
	/// Bytes the next sharpening picture may have.
	room: u64,
	/// When sharpening may next try how much a limited link carries, and how long the last try that could tell made it wait.
	asked: (Instant, Duration),
	/// Picture bytes before the running try.
	trying: Option<u64>,
	/// The last second's.
	sharpening: Vec<Sharpening>,
	/// When a sharpening picture could last ask a full link for more.
	tried: Instant,
	/// All picture bytes so far.
	sent: u64,
	/// For the session log, in bits per second: the most ever carried, and the last rate that filled the link.
	pub link_seen: (u64, u64),
	/// Also for the log: the pictures of short movements that got more, and all that asked for it.
	pub movements: (u32, u32),
	/// And the longest queue in ms, and the cuts because of a growing queue, a lasting one and losses.
	longest: u32,
	cuts: [u32; 3],
	pub fast: Fast,
	/// The next picture gets more than the usual rate, so it says nothing about what the usual one needs.
	apart: bool,
	/// For an app: the last row as of its last piece, and what the link carried when a piece last came slower than it left.
	piece: Option<lumen_protocol::Carried>,
	link: Option<(u64, Instant)>,
}

impl AdaptiveRate {
	/// So many pictures a second share the rate, or one would never look as large as it may be.
	#[cfg_attr(target_os = "linux", allow(dead_code))] // Only an app learns this after the start.
	pub fn pictures(&mut self, fps: u32) {
		self.frame_interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
	}

	#[cfg_attr(target_os = "linux", allow(dead_code))]
	pub fn share(&self, bps: u32) -> usize {
		(f64::from(bps) * self.frame_interval.as_secs_f64() / 8.0) as usize
	}

	pub fn new(max_wire_bps: usize, max_video_bps: usize, fps: u32, now: Instant) -> Self {
		let max_video_bps = (max_video_bps as u64).clamp(1, u32::MAX as u64) as u32;
		let max_wire_bps = (max_wire_bps as u64).max(u64::from(max_video_bps));
		let initial_wire_bps = max_wire_bps.min(5_500_000);
		Self {
			max_wire_bps,
			max_video_bps,
			frame_interval: Duration::from_secs_f64(1.0 / f64::from(fps.max(1))),
			initial_wire_bps,
			target_wire_bps: initial_wire_bps,
			min_rtt_ms: u32::MAX,
			next_min_rtt_ms: u32::MAX,
			min_rtt_at: now,
			last_path_at: now,
			queue_delay_ms: 0,
			high_delay: None,
			last_cut: None,
			loss_burst: (now, 0),
			ceiling: None,
			clean_probes: 0,
			window_start: now,
			window_active: (0, 0, 0),
			window_qdelay: (0, 0),
			window_wire_bytes: 0,
			active_wire_bps: 0,
			delivery_wire_bps: 0,
			filling_target: false,
			wire_per_enc: (max_wire_bps as f64 / f64::from(max_video_bps)).clamp(0.85, 2.0),
			pace_until: now,
			wire_at: now,
			drain_until: now,
			peer_fec: false,
			fec: AdaptiveFec::default(),
			fec_ratio: 1.0,
			window_refined: false,
			burst_cooldown: now,
			loss_path: None,
			carried: None,
			filled: None,
			slow: Vec::new(),
			lower: None,
			room: u64::MAX,
			asked: (now + ASK, ASK),
			trying: None,
			sharpening: Vec::new(),
			tried: now,
			sent: 0,
			link_seen: (0, 0),
			movements: (0, 0),
			longest: 0,
			cuts: [0; 3],
			fast: Fast::new(0, now),
			apart: false,
			piece: None,
			link: None,
		}
	}

	/// A fast link got a queue or lost a picture. Go on like a new session does, but after a queue with the cut that the
	/// usual rate control makes at the first one. Otherwise that comes only with the next queue, and letters wait until then.
	fn slow_down(&mut self, now: Instant) {
		self.target_wire_bps = self.initial_wire_bps;
		(self.last_cut, self.high_delay, self.ceiling, self.clean_probes) = (None, None, None, 0);
		if self.fast.over_by_queue() {
			self.target_wire_bps /= 2;
			self.last_cut = Some((now, self.target_wire_bps));
		}
		self.carried = None;
		self.sharpening.clear();
		(self.pace_until, self.wire_at) = (now, now);
		self.drain_until = now + Duration::from_millis(u64::from(self.queue_delay_ms.saturating_mul(3) / 4).min(80));
		(self.active_wire_bps, self.delivery_wire_bps, self.filling_target) = (0, 0, false);
		self.start_window(now);
	}

	fn start_window(&mut self, now: Instant) {
		(self.window_start, self.window_active, self.window_wire_bytes) = (now, (0, 0, 0), 0);
		self.window_refined = false;
		self.window_qdelay = (self.queue_delay_ms, self.queue_delay_ms);
	}

	fn min_wire(&self) -> u64 {
		500_000.min(self.max_wire_bps)
	}

	pub fn snapshot(&self) -> (u64, u64, u32) {
		(
			self.target(self.last_path_at),
			self.delivery_wire_bps,
			self.queue_delay_ms,
		)
	}

	/// Never less on a fast link than without it, as `encoder_bps`.
	fn target(&self, now: Instant) -> u64 {
		self.fast.rate(now).unwrap_or(0).max(self.target_wire_bps)
	}

	fn known(&self, now: Instant) -> Option<Carried> {
		self.carried
			.filter(|c| now.saturating_duration_since(c.at) < Duration::from_secs(60))
	}

	/// How much longer sharpening may take on a slow link. Its passes are smaller there, and the usual
	/// number of them would leave the picture soft.
	pub fn refine_stretch(&self, now: Instant) -> f64 {
		// With few of them on their way at a time, they may go on until the picture is sharp, but at most 4 s.
		if self.slowest(now).is_some() {
			return 8.0;
		}
		let usual =
			(self.target_wire_bps * if self.fec_ratio <= 1.01 { 240 } else { 180 } / 100).min(self.max_wire_bps);
		self.known(now).map_or(1.0, |c| {
			let pace = if c.full.is_some() { c.bps } else { c.bps * 3 / 2 };
			(usual as f64 / pace as f64).clamp(1.0, 3.0)
		})
	}

	/// The last sharpening picture, if the next one still belongs to its burst.
	fn burst(&self, now: Instant) -> Option<&Sharpening> {
		self.sharpening
			.last()
			.filter(|p| now <= p.end + self.frame_interval * 2)
	}

	/// The first packet of sharpening picture `id` leaves now.
	pub fn begin_optional(&mut self, id: u32, now: Instant) {
		self.sharpening
			.retain(|p| now.saturating_duration_since(p.start) < Duration::from_secs(1));
		let burst = self.burst(now).map_or(now, |p| p.burst);
		if self.trying.is_some_and(|sent| self.sent - sent >= ENOUGH) {
			// The waiting time of this one tells what the link carries, if enough went out right before it, and fast.
			let fast = |p: &Sharpening| {
				let ms = now.saturating_duration_since(p.start).as_millis() as u64;
				p.start >= burst && self.sent - p.ahead >= ENOUGH.max(FAST * ms)
			};
			if self.sharpening.iter().any(fast) {
				self.asked.1 = (self.asked.1 * 2).min(ASK * 8);
				self.asked.0 = now + self.asked.1;
			} else {
				self.asked.0 = now + SOON;
			}
			self.trying = None;
		}
		self.sharpening.push(Sharpening {
			id,
			start: now,
			burst,
			end: now,
			ahead: self.sent,
		});
	}

	/// The round trip now, and how the last long row of packets passed the link.
	pub fn passed(&mut self, rtt: Duration, row: Option<lumen_protocol::Carried>, now: Instant) {
		if self.fast.app.is_some() {
			self.watch(row, now);
		}
		if self.fast.moves(rtt, now) {
			self.slow_down(now);
		}
		if let Some(row) = row
			// Sharpening may have found it full since. But a question asked after that wants its answer.
			&& (self.fast.rate(now).is_some()
				|| self.known(now).is_none_or(|c| c.full.is_none() || self.fast.answers(&row, c.at)))
			&& self.fast.learn(row, now)
		{
			self.slow_down(now);
		}
	}

	/// A row grows with each look. Its newest piece tells what the link carries now, also when it has dropped in the middle.
	fn watch(&mut self, row: Option<lumen_protocol::Carried>, now: Instant) {
		let Some(row) = row else { return };
		let old = self.piece.filter(|old| old.start == row.start);
		let (bytes, left, came) = old.map_or((row.bytes, row.left, row.came), |old| {
			let newer = row.came.saturating_sub(old.came);
			(
				row.bytes.saturating_sub(old.bytes),
				row.left.saturating_sub(old.left),
				newer,
			)
		});
		// Less of it can be a bundle of ACKs.
		if old.is_some() && (bytes < 12_000 || came < Duration::from_millis(8)) {
			return;
		}
		self.piece = Some(row);
		let bps = (bytes as f64 * 8.0 / left.max(came).as_secs_f64().max(0.001)) as u64;
		if came > left * 11 / 10 {
			self.link = Some((bps, now));
		} else if let Some((link, _)) = &mut self.link {
			// It was only late before. The link carries at least the pace of a piece that came on time.
			*link = bps.max(*link);
		}
	}

	/// What the link carried when we last filled it, if that's newer than what a row has told.
	#[cfg_attr(target_os = "linux", allow(dead_code))]
	pub fn filled(&mut self, link: Option<(u64, Instant)>) {
		if link.is_some_and(|(_, at)| self.link.is_none_or(|(_, old)| old < at)) {
			self.link = link;
		}
	}

	/// The pace of a key picture: a little less than the link has just carried. It has the same size at any rate. So right
	/// after a cut it would take a second, and above what the link carries, its end gets lost and the next one is due.
	#[cfg_attr(target_os = "linux", allow(dead_code))]
	pub fn key_pace(&self, now: Instant) -> Option<u64> {
		let (bps, at) = self.link?;
		let most = self.target_wire_bps.max(self.initial_wire_bps);
		let fresh = now.saturating_duration_since(at) < Duration::from_secs(2);
		(fresh && self.fast.rate(now).is_none()).then_some((bps / 10 * 9).min(most))
	}

	/// The bytes a picture may still have that got `budget` at `submitted`. Less if the link has been too slow since.
	pub fn budget_left(&self, budget: usize, submitted: Instant, now: Instant) -> usize {
		if self.fast.over_since(submitted) {
			budget.min((f64::from(self.encoder_bps(now)) * self.frame_interval.as_secs_f64() / 8.0) as usize)
		} else {
			budget
		}
	}

	/// The first packet of picture `id` waited `queue` ms. It can't arrive before everything sent
	/// ahead of it has passed the link, so no stretch of that claims more than the link carried.
	/// Idle time between two bursts would make any link look slow, and so would a standstill. It held back the
	/// pictures up to `held`.
	pub fn learn(&mut self, id: u32, queue: u32, held: u32, now: Instant) {
		self.sharpening.retain(|p| p.id > held);
		let Some(new) = self.sharpening.iter().find(|p| p.id == id) else {
			return;
		};
		let (arrived, begun) = (new.start + Duration::from_millis(u64::from(queue) + 1), new.burst);
		let (before, filled) = (self.known(now), queue >= FULL);
		// Anything shorter than 40 kB, or than 30 ms of a slower link, mostly shows its delay noise.
		let least = before.map_or(40_000, |c| (c.bps * 30 / 8_000).clamp(2_000, 40_000));
		let stretches = self
			.sharpening
			.iter()
			.filter(|p| p.start >= new.burst && p.ahead + least <= new.ahead);
		let Some(mut bps) = stretches
			.map(|p| ((new.ahead - p.ahead) as f64 * 8.0 / (arrived - p.start).as_secs_f64()) as u64)
			.max()
		else {
			return;
		};
		if filled {
			self.fast.full(bps, now);
		}
		if bps >= self.initial_wire_bps * 6 / 5 && self.slowest(now).is_some() {
			// Clearly more than usual: it isn't a slow link.
			(self.slow, self.filled) = (Vec::new(), None);
		}
		// Every measurement is a lower bound, and a late host, viewer or packet lowers it further. So the rate rises at once,
		// but falls only after two lower ones in a row, and then to the better one.
		if filled && before.is_some_and(|c| bps < c.bps * 9 / 10) {
			let Some(earlier) = self.lower.replace(bps) else {
				return;
			};
			bps = bps.max(earlier);
		}
		if filled || before.is_none_or(|c| bps >= c.bps * 9 / 10) {
			self.lower = None;
			let last = before.and_then(|c| c.full).filter(|full| bps < full * 11 / 10);
			let full = if filled { Some(bps) } else { last };
			// Noise or a stop can make a link look slow. But hardly ever by a quarter of the usual rate, and again in a burst that
			// began after the first measurement. Once a link is slow, each one below that counts.
			if filled {
				let recent = |&(_, at): &(u64, Instant)| now.saturating_duration_since(at) < Duration::from_secs(60);
				let earlier = self.filled.filter(recent);
				let (most, at) = earlier.map_or((bps, now), |(most, at)| (most.max(bps), at));
				let again = begun > at;
				self.filled = Some((if again { bps } else { most }, now));
				let line = self.initial_wire_bps * 3 / 4;
				if again && most < line || bps < line && self.slowest(now).is_some() {
					if self.slowest(now).is_none() {
						self.asked = (self.asked.0.min(now + SOON), ASK);
					}
					let bps = bps.max(self.min_wire());
					self.slow.retain(|x| x.0 < bps && recent(x));
					self.slow.push((bps, now));
				}
			} else if full.is_none() {
				self.filled = None;
			}
			// A little less confirms the number.
			let bps = before.filter(|_| !filled).map_or(bps, |c| bps.max(c.bps));
			self.carried = Some(Carried { bps, at: now, full });
			self.link_seen = (self.link_seen.0.max(bps), if filled { bps } else { self.link_seen.1 });
			tracing::debug!(target: "lumen::native", "Link carried {} kbps (queue {queue} ms, full={})", bps / 1000, full.is_some());
		}
	}

	/// The wire rate for the pictures of a short movement, and the encoder's for it: the one sharpening uses now. But on a
	/// link found full only what it carried, else at most half as much again, and on a slow link never above its slowest
	/// rate. None if that is hardly more than the usual rate of a healthy link, while 20 ms of queue wait, or without any
	/// sharpening lately.
	pub fn motion_bps(&mut self, now: Instant) -> Option<(u64, u32)> {
		if self.fast.rate(now).is_some() {
			return None; // Every picture gets more.
		}
		self.movements.1 += 1;
		let known = self.known(now)?;
		let most = if known.full.is_some() {
			known.bps
		} else {
			known.bps * 3 / 2
		};
		let wire = self
			.refine_wire_bps(now, 20, false)?
			.min(most)
			.min(self.slowest(now).unwrap_or(u64::MAX));
		let more = wire >= self.target_wire_bps.max(self.initial_wire_bps) / 4 * 5;
		self.movements.0 += u32::from(more);
		more.then(|| (wire, self.clamp_video((wire as f64 / self.native_wire_floor()) as u64)))
	}

	/// The slowest rate that filled a slow link within the last minute.
	fn slowest(&self, now: Instant) -> Option<u64> {
		let recent = |&&(_, at): &&(u64, Instant)| now.saturating_duration_since(at) < Duration::from_secs(60);
		self.slow.iter().find(recent).map(|&(bps, _)| bps)
	}

	/// The slowest rate for a change right after sharpening. A letter often follows it at once.
	fn careful(&self, now: Instant) -> Option<u64> {
		let sharpened = |p: &Sharpening| now < p.start + Duration::from_millis(300);
		self.slowest(now)
			.filter(|_| self.sharpening.last().is_some_and(sharpened))
	}

	/// Whether a sharpening picture may go out, if the viewer has those up to `confirmed`. A letter waits for all that is
	/// on its way, and a link that was slow can be slow again at any time. So no more goes out than its slowest rate
	/// carries in a round trip and 50 ms. Less than a quarter of that isn't worth a picture.
	/// So little never shows that a link carries more than we believe. So now and then several go out at full pace, one right
	/// behind the other.
	pub fn has_room(&mut self, confirmed: u32, now: Instant) -> bool {
		let low = self.slowest(now);
		let most = low.map_or(u64::MAX, |bps| bps * u64::from(self.min_rtt_ms.min(500) + 50) / 8_000);
		let first = self.sharpening.iter().find(|p| p.id > confirmed);
		let left = most.saturating_sub(first.map_or(0, |p| self.sent - p.ahead));
		let limited = low.is_some() || self.known(now).is_some_and(|c| c.full.is_some());
		// Only one of us asks.
		let other = self.question(now).is_some() || self.fast.rate(now).is_some();
		if other || self.trying.is_none() || self.burst(now).is_none() {
			self.trying = (limited && !other && first.is_none() && now >= self.asked.0).then_some(self.sent);
		}
		if let Some(sent) = self.trying {
			let sent = self.sent - sent;
			self.room = if sent < ENOUGH { TRY - sent } else { 4_000 };
			return true;
		}
		self.room = left.max(most / 4);
		left >= most / 4
	}

	fn native_wire_floor(&self) -> f64 {
		((self.max_wire_bps as f64 / f64::from(self.max_video_bps)).clamp(1.18, 1.28) * self.fec_ratio).min(2.2)
	}

	/// Never less on a fast link than without it.
	pub fn encoder_bps(&self, now: Instant) -> u32 {
		let fast = self
			.fast
			.size_rate(now)
			.map_or(0, |bps| (bps as f64 / self.native_wire_floor()) as u32);
		// An app's encoder uses all it may while something moves. That would fill the pace, and what one large picture holds
		// up would stay behind for good. So a fifth stays free, as at the usual rate.
		let fast = if self.fast.app.is_some() { fast / 5 * 4 } else { fast };
		fast.max(self.usual_encoder_bps())
	}

	/// The next picture has `budget`.
	pub fn expect(&mut self, budget: usize, now: Instant) {
		let usual = f64::from(self.usual_encoder_bps()) * self.frame_interval.as_secs_f64() / 8.0;
		self.apart = self.fast.rate(now).is_some() && budget as f64 > usual * 1.25;
	}

	/// The most the usual rate control ever gives a picture.
	pub fn most_encoder_bps(&self) -> u32 {
		self.max_video_bps
	}

	/// What the usual rate control gives a picture.
	pub fn usual_encoder_bps(&self) -> u32 {
		if self.target_wire_bps >= self.max_wire_bps && self.fec_ratio <= 1.01 {
			return self.max_video_bps;
		}
		let floor = self.native_wire_floor();
		let ceil = 2.2;
		self.clamp_video((self.target_wire_bps as f64 / self.wire_per_enc.max(floor).min(ceil)) as u64)
	}

	/// The pace of a sharpening picture that asks whether the link is fast. Not on one that counts as slow, where pictures are
	/// too small for that and the row of tries asks. And not on one that loses a hundredth of its packets: it isn't calm
	/// enough.
	fn question(&self, now: Instant) -> Option<u64> {
		self.fast
			.ask(now)
			.filter(|_| self.slowest(now).is_none() && self.fec.estimate().0 < 0.01)
	}

	/// The pace of a question that goes out by itself, if one is due.
	pub fn probe(&self, now: Instant) -> Option<u64> {
		self.fast
			.probe(now)
			.filter(|_| self.question(now).is_some() && self.fresh_qdelay(now) < 12)
	}

	/// So many bytes of it have left from `start` on. If something came in between too soon, it has asked nothing.
	pub fn probed(&mut self, bytes: usize, start: Instant, now: Instant) {
		if bytes >= super::fast::SMALLEST {
			self.fast.asked(start);
		}
		self.fast.sent(bytes, now);
	}

	/// Spare-capacity wire rate for static refinement/burst, decaying stale queue once quiet.
	/// An `optional` picture may ask a full link for more.
	fn refine_wire_bps(&self, now: Instant, max_q: u32, optional: bool) -> Option<u64> {
		let last = self.last_path_at.max(self.pace_until);
		let mut q = self
			.fresh_qdelay(now)
			.saturating_sub(now.saturating_duration_since(last).as_millis() as u32);
		if self
			.loss_path
			.is_some_and(|(until, sample)| now < until && sample == self.last_path_at)
		{
			q = q.min(20);
		}
		if now < self.drain_until || q >= max_q {
			return None;
		}
		if let Some(bps) = self
			.question(now)
			.filter(|_| optional && q < 12)
			.or_else(|| self.fast.rate(now))
		{
			return Some(bps);
		}
		if optional && self.trying.is_some() {
			return Some(self.max_wire_bps);
		}
		// The usual pace. What the link has shown can only make it slower.
		let guess = match (q, self.fec_ratio <= 1.01, self.min_rtt_ms <= 8) {
			(0..=6, true, true) => 350,
			(0..=6, true, false) => 240,
			(0..=12, _, _) => 180,
			_ => 125,
		} * self.target_wire_bps;
		// A full link gets what it carries: the pauses between sharpening pictures use up the 15%. A spinner's pictures
		// fill them, so then a fifth stays free. Once a second one asks for more, to notice when the link has room
		// again. The next two give that back.
		let beside = self.burst(now).is_some_and(|p| p.end != self.pace_until);
		let lead = if beside { 80 } else { 115 };
		let percent = match now.saturating_duration_since(self.tried).as_millis() {
			0..100 => lead - 20,
			1000.. if optional => 150,
			_ => lead,
		};
		let bps = match self.known(now) {
			// Never faster than the guess, whatever the link has shown: when it suddenly drops, the queue would cause a cut.
			Some(c) if c.full.is_some() => guess.min(c.bps * percent),
			// In steps, because after a short stall a slow link can look faster than it did.
			Some(c) => guess.min(c.bps * 150),
			None => guess,
		};
		Some((bps / 100).max(self.min_wire()).min(self.max_wire_bps))
	}

	pub fn refine_encoder_bps(&self, now: Instant, optional: bool) -> Option<u32> {
		let wire = self.refine_wire_bps(now, 28, optional)? as f64;
		let max_v = u64::from(self.max_video_bps);
		// On a fast link, no more than leaves within a picture's time.
		let one = (wire / self.native_wire_floor()) as u64;
		let enc = (wire * 3.0 / self.native_wire_floor()) as u64;
		let enc = enc.clamp(
			u64::from(self.encoder_bps(now)),
			max_v.max(32_000_000.min(max_v * 2)).max(one),
		);
		let room = self.room.min(self.fast.room(wire as u64, now)) as f64 * 8.0;
		let room = room / self.frame_interval.as_secs_f64() / self.native_wire_floor();
		Some(if optional { enc.min(room as u64) } else { enc } as u32)
	}

	pub fn pace_wait(&self, now: Instant) -> Duration {
		self.pace_until.saturating_duration_since(now)
	}

	/// Bounded first-frame idle-resume burst (<=4x normal frame and <=18 ms extra pacing). On a fast link only a `small`
	/// change needs it, the others get more anyway.
	pub fn idle_burst_bps(&self, small: bool, now: Instant) -> Option<u32> {
		if now < self.burst_cooldown || self.careful(now).is_some() || self.fast.rate(now).is_some() && !small {
			return None;
		}
		let data = (8_400.0 + self.refine_wire_bps(now, 18, false)? as f64 * 0.018 / 8.0) / self.native_wire_floor();
		let bps = (data * 8.0 / self.frame_interval.as_secs_f64()) as u64;
		let (normal, max_v) = (u64::from(self.usual_encoder_bps()), u64::from(self.max_video_bps));
		let cap = (normal * 4).min(max_v.max(32_000_000.min(max_v * 2)));
		(bps > normal * 5 / 4).then_some(bps.min(cap) as u32)
	}

	/// Consume cooldown only when the frame actually needed the burst (skip small edits).
	pub fn consume_idle_burst(&mut self, bytes: usize, now: Instant) -> bool {
		let used =
			bytes * 2 > (f64::from(self.usual_encoder_bps()) * self.frame_interval.as_secs_f64() / 8.0) as usize * 3;
		if used {
			self.burst_cooldown = now + Duration::from_millis(400);
		}
		used
	}

	/// Whether a picture gets a repair packet although nothing was lost lately. On Wi-Fi a single packet gets lost now and
	/// then, and that would cost three or four pictures. Only on a fast link close by, where there's room for it.
	fn spares(&self, data_shards: usize, now: Instant) -> bool {
		self.fast.rate(now).is_some() && self.min_rtt_ms <= HOME && data_shards <= MAX_FEC_DATA
	}

	pub fn plan_native_frame(
		&mut self,
		(data_shards, data_wire): (usize, usize),
		total_wire: impl Fn(usize) -> usize,
		(recovery, refine, optional): (bool, bool, bool),
		motion: Option<u64>,
		path: [u64; 3], // [sent, lost, cong]
		now: Instant,
	) -> (usize, usize, (u64, Instant)) {
		self.recover(now);
		self.fec.observe_path(path, now);
		let draining = now < self.drain_until || self.fresh_qdelay(now) >= 35;
		let wanted = if self.peer_fec {
			self.fec.parity_shards(data_shards, recovery, draining, now)
		} else {
			0
		};
		let spare = wanted == 0 && self.peer_fec && !refine && !optional && self.spares(data_shards, now);
		let wanted = wanted.max(usize::from(spare));
		// Count whole shards against sustained capacity. Pacing alone permits a short burst.
		let sharpen = || {
			let known = self.known(now).map_or(u64::MAX, |c| c.bps);
			let usual = self.target_wire_bps.min(known).max(self.min_wire());
			self.refine_wire_bps(now, 28, optional)
				.unwrap_or(self.fast.rate(now).unwrap_or(0).max(usual))
		};
		let may = self.fast.app.is_some() && !recovery && !refine && !optional && self.fresh_qdelay(now) < 12;
		let asks = self
			.question(now)
			.filter(|&bps| may && self.fast.fits(bps, data_wire, now));
		let extra = motion.or(asks).or_else(|| refine.then(sharpen));
		let cap_bps = extra.unwrap_or(self.target(now));
		let cost = |b: usize| Duration::from_secs_f64((b as f64 * 8.0) / cap_bps as f64);
		let (debt, limit) = (self.wire_at.saturating_duration_since(now), self.frame_interval * 2);
		let (parity, bytes) = if wanted == 0 || recovery || refine {
			(wanted, total_wire(wanted))
		} else {
			(1..=wanted)
				.rev()
				.map(|m| (m, total_wire(m)))
				.find(|&(_, b)| debt + cost(b) <= limit)
				.unwrap_or((0, data_wire))
		};
		if optional {
			if bytes >= lumen_protocol::ROW && self.fast.ask(now) == Some(cap_bps) {
				self.fast.asked(now);
			}
			return (parity, bytes, (cap_bps, self.drain_until.max(now)));
		}
		if asks.is_some() {
			self.fast.asked(now);
		}
		self.wire_at = (self.wire_at.max(now) + cost(bytes)).min(now + limit);
		// The spare one says nothing about the link, so the pictures don't get smaller or slower for it.
		let counted = if spare { data_wire } else { bytes };
		self.fec_ratio = self.fec.record_frame(data_wire, counted, data_shards, parity);
		let plan = self.on_frame_packetized_fec(bytes, data_wire, (recovery, extra), now);
		(parity, bytes, plan)
	}

	// Optional pictures can be interrupted. Only charge shards actually handed to QUIC, at the planned rate.
	pub fn charge_optional(
		&mut self,
		(bytes, count): (usize, usize),
		(data, shards): (usize, usize),
		(bps, now): (u64, Instant),
	) {
		if count == 0 {
			return;
		}
		let data = data.min(bytes);
		let parity = count.saturating_sub(shards);
		self.fec_ratio = self.fec.record_frame(data, bytes, count - parity, parity);
		self.on_frame_packetized_fec(bytes, data, (false, Some(bps)), now);
		if now.saturating_duration_since(self.tried) >= Duration::from_secs(1) {
			self.tried = now;
		}
		if let Some(p) = self.sharpening.last_mut() {
			p.end = self.pace_until;
			if count < shards {
				p.id = 0; // An input cut it short, so the viewer will never confirm it.
			}
		}
		let cost = Duration::from_secs_f64(bytes as f64 * 8.0 / bps as f64);
		self.wire_at = (self.wire_at.max(now) + cost).min(now + self.frame_interval * 2);
	}

	pub fn note_headroom_waits(&mut self, waits: u16) {
		self.fec.stats.headroom_waits += u64::from(waits);
	}

	pub fn note_invalidation(&mut self, now: Instant, covered: bool) {
		// The link may not have carried them all.
		self.sharpening.clear();
		if !covered {
			self.fec.note_invalidation(now);
		}
		let sustained = self
			.high_delay
			.is_some_and(|(s, _)| now.saturating_duration_since(s) >= Duration::from_millis(60));
		self.loss_path = if self.filling_target || now < self.drain_until || sustained {
			None
		} else if covered {
			self.loss_path.map(|(until, _)| (until, self.last_path_at))
		} else {
			Some((now + Duration::from_millis(120), self.last_path_at))
		};
	}

	/// For the session log. The ends of a fast rate aren't among the cuts.
	pub fn summary(&self, now: Instant) -> String {
		let (fast, queue, [growing, lasting, loss]) = (self.fast.summary(now), self.longest, self.cuts);
		format!("{fast} queue_ms={queue} cuts: growing={growing} lasting={lasting} loss={loss}")
	}

	pub fn fec_telemetry(&self) -> (FecTelemetry, f64) {
		(self.fec.stats, self.fec_ratio)
	}

	fn clamp_video(&self, bps: u64) -> u32 {
		let cap = u64::from(self.max_video_bps).max(self.fast.rate(self.last_path_at).unwrap_or(0));
		bps.clamp((self.min_wire() * 2 / 3).clamp(250_000.min(cap), cap), cap) as u32
	}

	fn fresh_qdelay(&self, now: Instant) -> u32 {
		if now.duration_since(self.last_path_at) < 2 * MEASURE_WINDOW {
			self.queue_delay_ms
		} else {
			0
		}
	}

	/// Time-based recovery back to the resting rate when idle or app-limited.
	pub fn recover(&mut self, now: Instant) {
		let Some((cut_at, base)) = self.last_cut else {
			return;
		};
		let (goal, elapsed) = (self.initial_wire_bps, now.duration_since(cut_at));
		if self.target_wire_bps >= goal
			|| elapsed <= Duration::from_millis(500)
			|| (self.active(now) && self.active_wire_bps >= u64::from(self.usual_encoder_bps()) / 2)
			|| self.fresh_qdelay(now) >= 25
		{
			return;
		}
		let p = ((elapsed.as_secs_f64() - 0.5) / 1.3).min(1.0);
		let next = base + ((goal - base) as f64 * p * p) as u64;
		if next > self.target_wire_bps {
			self.target_wire_bps = next;
			if next == goal {
				(self.ceiling, self.last_cut) = (None, None);
				tracing::debug!(target: "lumen::native", "Adaptive recover (time): {} -> {} kbps after {} ms", base / 1000, goal / 1000, elapsed.as_millis());
			}
		}
	}

	/// Per-frame encoder target; lowers quality transiently under pressure instead of coalescing.
	pub fn frame_encoder_bps(&self, in_flight: usize, now: Instant) -> u32 {
		let mut base = u64::from(self.encoder_bps(now));
		if let Some(low) = self.careful(now) {
			base = base.min(base * low / self.target(now));
		}
		let debt = self.pace_until.saturating_duration_since(now);
		let pct = if now < self.drain_until {
			60
		} else if debt > self.frame_interval * 3 / 2 {
			(self.frame_interval.as_secs_f64() / debt.as_secs_f64() * 100.0).clamp(55.0, 85.0) as u64
		} else if in_flight >= 2 || self.fresh_qdelay(now) >= 25 {
			80
		} else {
			100
		};
		self.clamp_video(base * pct / 100)
	}

	pub fn paced_backlog(&self, in_flight: usize, now: Instant) -> bool {
		(in_flight >= 1 && now < self.drain_until)
			|| (in_flight >= 2 && (self.fresh_qdelay(now) >= 35 || self.pace_until > now + self.frame_interval * 2))
	}

	/// The shortest round trip lately, in ms. 0 before the first one.
	#[cfg_attr(target_os = "linux", allow(dead_code))]
	pub fn way(&self) -> u32 {
		if self.min_rtt_ms == u32::MAX {
			0
		} else {
			self.min_rtt_ms
		}
	}

	pub fn congested_burst(&self, now: Instant) -> bool {
		self.fresh_qdelay(now) >= 14 || now < self.drain_until
	}

	// Sparse updates can restart the measurement window without filling the link.
	fn active(&self, now: Instant) -> bool {
		const FLOOR: u64 = 200_000;
		now.duration_since(self.window_start) <= 2 * MEASURE_WINDOW
			&& (self.active_wire_bps >= FLOOR || self.window_wire_bytes * 8 >= FLOOR / 4)
	}

	// Forward queue isolates uplink congestion from reverse-path RTT jitter.
	pub fn report_path(&mut self, rtt: u32, forward_queue: u32, now: Instant) {
		let base = rtt.max(1);
		if now.duration_since(self.min_rtt_at) >= Duration::from_secs(30) {
			(self.min_rtt_ms, self.next_min_rtt_ms, self.min_rtt_at) = (self.next_min_rtt_ms.min(base), base, now);
		} else {
			self.next_min_rtt_ms = self.next_min_rtt_ms.min(base);
		}
		self.min_rtt_ms = self.min_rtt_ms.min(base);
		self.last_path_at = now;
		let prev = self.queue_delay_ms;
		let q = forward_queue;
		self.queue_delay_ms = q;
		self.longest = self.longest.max(q);
		let fast = self.fast.rate(now).is_some();
		self.window_qdelay.1 = self.window_qdelay.1.min(q);
		if self.fast.waits(q, now) {
			self.slow_down(now);
		} else if fast {
			self.high_delay = None;
			return;
		}
		let (floor, hold_ms, grow_q, grow_ms) = if self.filling_target {
			(25, 200, 30, 15)
		} else {
			(35, 240, 50, 60)
		};
		if q >= floor && self.active(now) {
			let (since, start) = *self.high_delay.get_or_insert((now, q));
			let held = now.duration_since(since);
			let growing = held >= Duration::from_millis(grow_ms)
				&& ((q >= grow_q && q >= start + 10 && q > prev) || (self.filling_target && q >= 42 && q >= start));
			let draining = q + 10 < start;
			if (held >= Duration::from_millis(hold_ms) && !draining) || growing {
				let (factor, reason) = if growing {
					(0.50, "growing-queue")
				} else {
					(if q >= 60 { 0.50 } else { 0.72 }, "sustained-queue")
				};
				self.apply_cut(factor, true, now, reason);
			}
		} else {
			self.high_delay = None;
		}
		self.recover(now);
	}

	pub fn report_frame_loss(&mut self, now: Instant) {
		let fast = self.fast.rate(now).is_some();
		if self.fast.loses(self.fresh_qdelay(now), now) {
			// Not a sign of a slower link: a small film keeps what the usual control has reached for it.
			let reached = self.target_wire_bps.max(self.initial_wire_bps);
			self.slow_down(now);
			self.target_wire_bps = reached;
			return;
		} else if fast {
			return;
		}
		if !self.active(now) {
			return;
		}
		if now.duration_since(self.loss_burst.0) > Duration::from_millis(500) {
			self.loss_burst = (now, 0);
		}
		self.loss_burst.1 += 1;
		let held = self
			.high_delay
			.is_some_and(|(s, _)| now.duration_since(s) >= Duration::from_millis(100));
		let (factor, congested, reason) = match (self.fresh_qdelay(now), held, self.loss_burst.1) {
			(60.., _, _) => (0.50, true, "loss-high-queue"),
			(35.., true, _) => (0.65, true, "loss-sustained-queue"),
			(_, _, 5..) => (0.85, false, "loss-cluster"),
			_ => return,
		};
		self.apply_cut(factor, congested, now, reason);
	}

	fn measure(&mut self, elapsed: Duration, now: Instant) {
		let bits = self.window_wire_bytes as f64 * 8.0;
		let measured = (bits / elapsed.as_secs_f64()) as u64;
		let active = elapsed <= 2 * MEASURE_WINDOW && measured >= 200_000;
		self.active_wire_bps = match (active, self.active_wire_bps) {
			(false, _) => 0,
			(true, 0) => measured,
			(true, prev) => (prev + measured) / 2,
		};
		let encoder = u64::from(self.usual_encoder_bps());
		let since_cut = self.last_cut.map(|(t, _)| now.duration_since(t));
		if measured > encoder / 3
			&& !self.window_refined
			&& since_cut.is_none_or(|d| d >= MEASURE_WINDOW)
			&& self.pace_until <= now + self.frame_interval
		{
			// An easy frame can undershoot CBR. Don't treat that as a reduction in packet overhead.
			let floor = self.native_wire_floor();
			let ratio = (measured as f64 / encoder as f64).clamp(floor, 2.2);
			self.wire_per_enc = self.wire_per_enc * 0.75 + ratio * 0.25;
		}
		let target = self.target_wire_bps;
		let probe_ok = since_cut.is_none_or(|d| d >= Duration::from_millis(500));
		let ((start, min), queue) = (self.window_qdelay, self.fresh_qdelay(now));
		let den = elapsed.as_secs_f64() + f64::from(queue.saturating_sub(start)) / 1000.0;
		self.delivery_wire_bps = if active { (bits / den) as u64 } else { 0 };
		// Count active frames separately so pauses don't dilute demand.
		let (bytes, frames, clipped) = self.window_active;
		let active_s = f64::from(frames) * self.frame_interval.as_secs_f64();
		let frame_bps = if frames >= 6 {
			(bytes as f64 * 8.0 / active_s) as u64
		} else {
			0
		};
		let initial = self.initial_wire_bps;
		let demand_pct = if target <= initial { 108 } else { 86 };
		let limited = frames >= 6 && clipped * 5 >= frames * 2 && frame_bps >= encoder * demand_pct / 100;
		self.filling_target = active && !self.window_refined && measured >= target / 2;
		// Trim a standing or rising queue whenever actively filling the link.
		let trim_min = if self.fec_ratio > 1.01 { 10 } else { 12 };
		if self.filling_target
			&& probe_ok
			&& (min >= trim_min || (min >= trim_min - 2 && queue >= 24 && queue >= start + 10))
		{
			let anchor = target.min(self.delivery_wire_bps.max(self.min_wire()));
			self.target_wire_bps = (anchor * 88 / 100).max(self.min_wire());
			(self.ceiling, self.last_cut, self.clean_probes) = (Some(anchor), Some((now, self.target_wire_bps)), 0);
			self.carried = None;
			tracing::debug!(target: "lumen::native", "Adaptive trim (standing-queue): {} kbps (min {min} ms)", self.target_wire_bps / 1000);
			return;
		}
		self.recover(now);
		let target = self.target_wire_bps;
		if (target >= initial && min >= 8) || queue >= 22 {
			self.clean_probes = 0;
			return;
		}
		let want_up = limited || (target < initial && active && measured.max(frame_bps) >= encoder / 2);
		if target >= self.max_wire_bps || !probe_ok || self.high_delay.is_some() || !want_up {
			return;
		}
		self.clean_probes = self.clean_probes.saturating_add(1);
		let clean = min < 6 && queue < 22;
		if clean && self.ceiling.is_some_and(|bps| target >= bps) {
			self.ceiling = None;
		}
		let near = self.ceiling.is_some_and(|bps| target >= bps * 88 / 100);
		if (target == initial && self.clean_probes < 2)
			|| (near && ((!clean && target >= initial) || !self.clean_probes.is_multiple_of(2)))
		{
			return;
		}
		let capped = self.ceiling.is_some() && target >= initial;
		let far = self.ceiling.is_none_or(|bps| target < bps * 75 / 100);
		let fast = limited && clean && far && self.clean_probes >= if capped { 4 } else { 2 };
		let step = if fast {
			(target / 8).max(300_000)
		} else if limited && clean {
			(target / 14).max(200_000)
		} else {
			(target / 40).max(100_000)
		};
		self.target_wire_bps = (target + step).min(if target < initial || !limited {
			initial
		} else {
			self.max_wire_bps
		});
		let mode = if fast { "fast" } else { "cautious" };
		tracing::debug!(target: "lumen::native", "Adaptive probe ({mode}): {} kbps (demand {}, min {min} ms)", self.target_wire_bps / 1000, measured.max(frame_bps) / 1000);
	}

	/// Account for packetized bytes and return the pacing rate and earliest send time.
	#[cfg(test)]
	fn on_frame_packetized(&mut self, wire_bytes: usize, recovery: bool, now: Instant) -> (u64, Instant) {
		self.recover(now);
		self.on_frame_packetized_fec(wire_bytes, wire_bytes, (recovery, None), now)
	}

	/// Account for full wire bytes (including parity) in throughput/pacing, while measuring
	/// encoder demand against data-only wire bytes so FEC overhead never spoofs clipping.
	/// `extra` is the pace of a picture that gets more than the target. It doesn't count as demand.
	fn on_frame_packetized_fec(
		&mut self,
		wire_bytes: usize,
		data_wire_bytes: usize,
		(recovery, extra): (bool, Option<u64>),
		now: Instant,
	) -> (u64, Instant) {
		self.sent += wire_bytes as u64;
		self.fast.drew(now);
		self.fast.sent(wire_bytes, now);
		// On a fast link the usual control goes on for the pictures that get its rate, as if there were no others.
		let apart = std::mem::take(&mut self.apart) && extra.is_none();
		if !apart {
			self.window_wire_bytes += wire_bytes as u64;
		}
		// An app's key picture gets a pace of its own, but it fills the link as before.
		self.window_refined |= extra.is_some() && !(recovery && self.fast.app.is_some());
		if !recovery && extra.is_none() && !apart {
			let budget = (f64::from(self.usual_encoder_bps()) * self.frame_interval.as_secs_f64() / 8.0) as u64;
			let (bytes, frames, clipped) = &mut self.window_active;
			*bytes += data_wire_bytes as u64;
			*frames += 1;
			*clipped += u32::from(data_wire_bytes as u64 >= budget * 95 / 100);
		}
		let elapsed = now.duration_since(self.window_start);
		if elapsed >= MEASURE_WINDOW {
			self.measure(elapsed, now);
			self.start_window(now);
		}
		let draining = self
			.last_cut
			.is_some_and(|(t, _)| now.duration_since(t) < Duration::from_millis(280))
			&& self.queue_delay_ms >= 25;
		let pct = if draining {
			65
		} else if recovery || self.queue_delay_ms >= 12 {
			100
		} else {
			115
		};
		let bps = extra
			.unwrap_or_else(|| {
				let usual = (self.target_wire_bps.saturating_mul(pct) / 100).min(self.max_wire_bps);
				self.fast.rate(now).unwrap_or(0).max(usual)
			})
			.max(self.min_wire());
		let earliest = self.drain_until.max(now);
		let send_time = Duration::from_secs_f64((wire_bytes as f64 * 8.0) / bps as f64);
		self.pace_until = (self.pace_until.max(earliest) + send_time).min(now + Duration::from_millis(120));
		(bps, earliest)
	}

	fn apply_cut(&mut self, factor: f64, congested: bool, now: Instant, reason: &'static str) {
		let (rtt3, q) = (u64::from(self.min_rtt_ms.min(80)) * 3, self.queue_delay_ms);
		let cd_ms = (rtt3 + 100).clamp(220, 320);
		let drain_ms = (q.saturating_mul(3) / 4).min(80);
		if self
			.last_cut
			.is_some_and(|(t, _)| now.duration_since(t) < Duration::from_millis(cd_ms))
		{
			return;
		}
		self.cuts[match reason {
			"growing-queue" => 0,
			"sustained-queue" => 1,
			_ => 2,
		}] += 1;
		let min_w = self.min_wire();
		let mut anchor = self.target_wire_bps;
		let fresh = now.duration_since(self.window_start) <= 2 * MEASURE_WINDOW;
		if congested && self.delivery_wire_bps >= min_w && self.filling_target && fresh {
			anchor = anchor.min(self.delivery_wire_bps);
		}
		self.target_wire_bps = ((anchor as f64 * factor) as u64).clamp(min_w, self.max_wire_bps);
		(self.last_cut, self.high_delay, self.clean_probes, self.loss_burst.1) =
			(Some((now, self.target_wire_bps)), None, 0, 0);
		if congested {
			self.carried = None;
			if self.filling_target {
				self.ceiling = Some(anchor);
			}
		}
		if q >= 25 {
			self.drain_until = self.drain_until.max(now + Duration::from_millis(u64::from(drain_ms)));
		}
		let (w, e) = (self.target_wire_bps / 1000, self.encoder_bps(now) / 1000);
		tracing::debug!(target: "lumen::native", "Adaptive cut ({reason}): {w} kbps (enc {e}, qdelay {q} ms, anchor {}, fill={})", anchor / 1000, self.filling_target);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_key_picture_leaves_a_little_below_what_the_link_carries_now() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let row = |bytes, left, came| {
			Some(lumen_protocol::Carried {
				start: t + ms(1),
				bytes,
				left: ms(left),
				came: ms(came),
			})
		};
		let later = |bytes, left, came| {
			row(bytes, left, came).map(|row| lumen_protocol::Carried {
				start: t + ms(150),
				..row
			})
		};
		for (rows, after, pace) in [
			// 80 Mbps, then a drop to 5 in the middle of the row.
			(
				&[row(60_000, 20, 20), row(110_000, 40, 100), row(160_000, 60, 180)][..],
				500,
				Some(4_500_000),
			),
			(&[row(60_000, 20, 20), row(110_000, 40, 220)], 500, Some(1_800_000)), // To 2.
			(&[row(60_000, 20, 20), row(66_000, 22, 60)], 500, None),              // Too little to tell.
			(&[row(60_000, 100, 101)], 500, None),                                 // As fast as it left.
			(&[row(60_000, 20, 40)], 500, Some(5_500_000)),
			(&[row(50_000, 40, 80)], 2_500, None),
			(&[row(30_000, 43, 83), later(30_000, 43, 43)], 500, Some(5_023_251)), // Only its last ACKs were late.
			(&[row(30_000, 43, 83), later(30_000, 120, 120)], 500, Some(2_602_404)), // Sent too slowly to tell more.
			(&[None], 500, None),
		] {
			let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			r.fast = Fast::new(44_000_000, t);
			r.fast.app = Some(24_000_000);
			for &row in rows {
				r.passed(ms(12), row, t + ms(200));
			}
			r.target_wire_bps = 1_300_000; // Whatever the cut has left of the rate.
			assert_eq!(r.key_pace(t + ms(200 + after)), pace, "{:?}", rows.len());
			r.fast.carried = 30_000_000;
			assert_eq!(r.key_pace(t + ms(200 + after)), None);
		}
	}

	#[test]
	fn a_link_that_loses_a_hundredth_gets_no_question() {
		let t = Instant::now();
		for (lost, asks) in [(0, true), (5, true), (10, false), (30, false)] {
			let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			let usual = r.refine_wire_bps(t, 28, true);
			r.fast = Fast::new(100_000_000, t);
			r.fast.carried = 11_000_000;
			r.fec.observe_path([0; 3], t);
			r.fec.observe_path([1000, lost, lost], t);
			assert_eq!(r.refine_wire_bps(t, 28, true) != usual, asks, "{lost}");
			assert_eq!(r.refine_wire_bps(t, 28, false), usual);
		}
	}

	#[test]
	fn any_large_picture_may_ask_the_link() {
		let t = Instant::now();
		for (may, bytes, key, asks) in [
			(true, 100_000, false, true),
			(true, 10_000, false, false),
			(true, 100_000, true, false),
			(false, 100_000, false, false),
		] {
			let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			r.fast = Fast::new(44_000_000, t);
			(r.fast.app, r.fast.carried) = (may.then_some(24_000_000), 12_000_000);
			let plan = r.plan_native_frame((bytes / 1200, bytes), |_| bytes, (key, false, false), None, [0; 3], t);
			assert_eq!(plan.2.0 == 30_000_000, asks, "{may} {bytes} {key}");
			// The next one can prove twice `FAST`, but the app sends at no more than its own rate.
			r.fast.carried = 32_000_000;
			assert!(!may || (r.fast.ask(t), r.fast.rate(t)) == (Some(44_000_000), Some(24_000_000)));
		}
	}

	#[test]
	fn a_faster_screen_can_fill_the_link_too() {
		for (fps, grows) in [(60, false), (75, true)] {
			let t0 = Instant::now();
			let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t0);
			r.pictures(fps);
			for i in 1..=150 {
				let t = t0 + Duration::from_secs(i) / 75;
				// With what the packets add, a picture is a little larger than its share.
				r.on_frame_packetized(r.usual_encoder_bps() as usize * 11 / 10 / 8 / 75, false, t);
				r.report_path(10, 0, t);
			}
			assert_eq!(r.snapshot().0 > 5_500_000, grows, "{fps}");
		}
	}

	#[test]
	fn early_cut_requires_a_rising_queue() {
		let t0 = Instant::now();
		let mut s = AdaptiveRate::new(5_000_000, 4_000_000, 60, t0);
		s.report_path(36, 0, t0);
		for i in 1..=20 {
			s.on_frame_packetized(40_000, false, t0 + Duration::from_millis(i * 16));
		}
		for (ms, dt) in [(160, 400), (130, 460), (105, 520), (36, 560), (80, 600), (92, 660)] {
			s.report_path(36, ms - 36, t0 + Duration::from_millis(dt));
			assert_eq!(s.encoder_bps(Instant::now()) < 4_000_000, dt == 660);
		}
		let summary = s.summary(t0);
		assert!(
			summary.ends_with(" queue_ms=124 cuts: growing=1 lasting=0 loss=0"),
			"{summary}"
		);
	}

	#[test]
	fn native_auto_ramps_under_demand_ignores_app_limited_and_scales_per_frame() {
		let t0 = Instant::now();
		let mut s = AdaptiveRate::new(20_000_000, 16_000_000, 60, t0);
		s.report_path(38, 0, t0);
		// Sparse updates and 60 Hz app-limited scroll must hold at 5.5M/4.4M with no wire_per_enc drift.
		let mut t = t0;
		for _ in 0..20 {
			t += Duration::from_millis(100);
			s.on_frame_packetized(2_000, false, t);
		}
		assert_eq!(s.snapshot(), (5_500_000, 0, 0));
		for _ in 0..120 {
			t += Duration::from_millis(16);
			s.on_frame_packetized(7_000, false, t);
		}
		assert_eq!((s.snapshot().0, s.encoder_bps(Instant::now())), (5_500_000, 4_400_000));
		// Isolated losses + ~15-24 ms jitter + app-limited delivery never anchor or collapse target.
		for _ in 0..3 {
			for _ in 0..20 {
				t += Duration::from_millis(16);
				s.on_frame_packetized(2_500, false, t);
			}
			s.report_path(53, 22, t);
			s.report_frame_loss(t + Duration::from_millis(10));
		}
		assert_eq!(s.snapshot().0, 5_500_000);
		// Real growing congestion cuts (without anchoring to app-limited delivery), then recovers after ~1.8s idle.
		s.report_path(38, 40, t + Duration::from_millis(20));
		s.report_path(38, 65, t + Duration::from_millis(90));
		assert!(s.snapshot().0 < 5_500_000 && s.snapshot().0 >= 2_500_000);
		t += Duration::from_millis(2_000);
		s.recover(t);
		assert_eq!((s.snapshot().0, s.frame_encoder_bps(0, t)), (5_500_000, 4_400_000));
		// Explicit lower cap still wins over the 5.5M default resting rate.
		assert_eq!(AdaptiveRate::new(5_000_000, 4_000_000, 60, t0).snapshot().0, 5_000_000);
		// Bursty clipping demand across 350 ms pauses breaks above 5.5M and ramps while keeping cadence open.
		s.report_path(38, 0, t);
		for _ in 0..14 {
			t += Duration::from_millis(350);
			for _ in 0..18 {
				t += Duration::from_millis(16);
				s.on_frame_packetized(
					(s.encoder_bps(Instant::now()) as usize / 8 / 60 * 115 / 100).max(11_000),
					false,
					t,
				);
			}
		}
		assert!(s.snapshot().0 > 14_000_000, "target={}", s.snapshot().0);
		assert!(s.snapshot().1 >= 5_500_000);
		// Sustained full-budget frames must not accumulate pacing debt on a clear path.
		t += Duration::from_millis(200);
		for _ in 0..60 {
			t += s.frame_interval;
			s.report_path(38, 0, t);
			assert_eq!(s.frame_encoder_bps(0, t), s.encoder_bps(Instant::now()));
			s.on_frame_packetized(s.snapshot().0 as usize / 8 / 60, false, t);
		}
		// Persistent standing queue trims gently while filling and keeps probing cautious near the ceiling.
		let before_trim = s.snapshot().0;
		for _ in 0..34 {
			t += Duration::from_millis(16);
			s.report_path(38, 18, t);
			s.on_frame_packetized(35_000, false, t);
		}
		assert!(s.snapshot().0 < before_trim && s.snapshot().0 > before_trim / 2);
		// Oversized burst lowers per-frame quality instead of coalescing at in_flight=1.
		s.on_frame_packetized(80_000, false, t + Duration::from_millis(1));
		assert!(s.frame_encoder_bps(1, t + Duration::from_millis(2)) < s.encoder_bps(Instant::now()));
		assert!(!s.paced_backlog(1, t + Duration::from_millis(2)));
		// Sustained congestion cuts and enables backlog gating down to the 500 kbps floor.
		s.report_path(38, 45, t + Duration::from_millis(300));
		s.report_path(38, 70, t + Duration::from_millis(370));
		assert!(s.paced_backlog(2, t + Duration::from_millis(375)));
		assert_eq!(s.min_wire(), 500_000);
	}

	#[test]
	fn light_traffic_after_a_cut_recovers_despite_jitter() {
		let mut t = Instant::now();
		let mut rate = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		for _ in 0..17 {
			t += Duration::from_millis(16);
			rate.on_frame_packetized(11_000, false, t);
		}
		rate.report_path(60, 30, t);
		t += Duration::from_millis(20);
		rate.report_path(80, 50, t);
		assert_eq!(rate.snapshot().0, 2_750_000);
		for _ in 0..125 {
			t += Duration::from_millis(16);
			rate.report_path(37, 12, t);
			rate.on_frame_packetized(800, false, t);
		}
		assert_eq!(rate.snapshot().0, 5_500_000);
	}

	#[test]
	fn fec_overhead_is_budgeted_in_encoder_and_pacing_without_spoofing_demand() {
		let t = Instant::now();
		let mut rate = AdaptiveRate::new(5_500_000, 4_400_000, 60, t);
		let clean = rate.encoder_bps(Instant::now());
		for r in [&mut rate, &mut AdaptiveRate::new(20_000_000, 16_000_000, 60, t)] {
			for i in 0..=90u64 {
				r.peer_fec = i >= 45;
				let (ts, p) = (t + Duration::from_millis(i * 16), [i * 8, i / 10, i / 10]);
				let (parity, ..) =
					r.plan_native_frame((6, 6_000), |m| 6_000 + m * 1_100, (false, false, false), None, p, ts);
				if !r.peer_fec {
					assert_eq!(parity, 0);
				}
			}
			assert_eq!(r.snapshot().0, 5_500_000);
		}
		let enc = rate.encoder_bps(Instant::now());
		assert!(clean == 4_400_000 && enc < clean && f64::from(enc) * 1.25 <= 5_600_000.0);
	}

	#[test]
	fn static_refine_and_idle_burst_stay_bounded_and_recover_from_stale_queue() {
		let mut t = Instant::now();
		let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		let base_enc = r.encoder_bps(Instant::now());
		r.report_path(2, 0, t);
		assert!(
			r.refine_wire_bps(t, 28, true).unwrap() >= 15_000_000
				&& r.refine_encoder_bps(t, true).unwrap() >= 24_000_000
		);
		assert!(r.idle_burst_bps(false, t).unwrap() >= base_enc * 3);
		assert!(!r.consume_idle_burst(3_000, t) && r.idle_burst_bps(false, t).is_some());
		assert!(r.consume_idle_burst(32_000, t) && r.idle_burst_bps(false, t + Duration::from_millis(100)).is_none());
		assert!(r.idle_burst_bps(false, t + Duration::from_millis(450)).is_some());
		for _ in 0..8 {
			t += Duration::from_millis(40);
			r.plan_native_frame((40, 48_000), |_| 48_000, (false, true, false), None, [0, 0, 0], t);
		}
		assert_eq!((r.encoder_bps(Instant::now()), r.snapshot().0), (base_enc, 5_500_000));
		// Transient slot jitter after a refine burst must not falsely cut target, and decays once quiet.
		r.report_path(40, 32, t);
		r.report_path(40, 42, t + Duration::from_millis(20));
		assert_eq!(r.snapshot().0, 5_500_000);
		assert!(r.refine_encoder_bps(t + Duration::from_millis(20), true).is_none());
		assert!(r.refine_encoder_bps(t + Duration::from_millis(40), true).is_some());
		// Single post-loss spike (and covered repeat) uses 125% tier until clean path; sustained queue is not masked.
		let (ms, t2) = (Duration::from_millis, t + Duration::from_millis(100));
		r.report_path(40, 5, t + ms(60));
		r.report_path(40, 38, t2);
		r.note_invalidation(t2, false);
		assert_eq!(r.refine_wire_bps(t2, 28, true), Some(5_500_000 * 125 / 100));
		r.report_path(40, 36, t2 + ms(20));
		r.note_invalidation(t2 + ms(20), true);
		assert!(r.refine_encoder_bps(t2 + ms(20), true).is_some());
		r.report_path(40, 36, t2 + ms(40));
		assert!(r.refine_encoder_bps(t2 + ms(40), true).is_none());
		r.report_path(40, 42, t2 + ms(80));
		r.note_invalidation(t2 + ms(80), false);
		assert!(r.refine_encoder_bps(t2 + ms(80), true).is_none());
	}

	#[test]
	fn a_sharpening_burst_shows_what_the_link_carries_and_never_more() {
		let (t, ms) = (Instant::now(), |x: f64| Duration::from_secs_f64(x / 1000.0));
		// Mbps at first and later, pictures a burst, and the bytes of a spinner's picture after each. Input often ends a burst
		// early.
		let same = [
			(3.0, 8, 0),
			(6.0, 8, 0),
			(9.0, 8, 0),
			(14.0, 8, 0),
			(14.0, 8, 25_000),
			(30.0, 8, 0),
			(5.0, 3, 0),
			(5.0, 2, 0),
		];
		for (first, link, pictures, beside) in same
			.map(|(link, n, beside)| (link, link, n, beside))
			.into_iter()
			.chain([(6.0, 30.0, 8, 0)])
		{
			let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			let (mut now, mut link_free, mut reports) = (0.0, 0.0f64, Vec::new());
			for id in 1..=80u32 {
				// Bursts half a second apart, or later when the link has to drain.
				now += if id % pictures == 1 { 500.0 } else { 0.0 };
				let (start, bps) = loop {
					now += 1.0;
					reports.retain(|&(at, id, queue): &(f64, u32, u32)| {
						if at <= now {
							r.report_path(40, queue, t + ms(at));
							r.learn(id, queue, 0, t + ms(at));
						}
						at > now
					});
					if let Some(bps) = r.refine_wire_bps(t + ms(now), FULL + 1, true) {
						break (t + ms(now), bps);
					}
				};
				r.begin_optional(id, start);
				r.charge_optional((25_000, 21), (25_000, 21), (bps, start));
				// The noise of the live link, up to 20 ms.
				let queue = (link_free - now).max(0.0) + f64::from(id * 7 % 20);
				reports.push((now + queue + 45.0, id, queue as u32));
				if beside > 0 {
					r.plan_native_frame((21, beside), |_| beside, (false, false, false), None, [0; 3], start);
				}
				link_free =
					link_free.max(now) + (200_000 + 8 * beside) as f64 / 1000.0 / if id > 40 { link } else { first };
				now += r.pace_wait(start).as_secs_f64() * 1000.0;
			}
			if pictures == 2 {
				assert_eq!(r.link_seen, (0, 0), "too little to tell");
				continue;
			}
			let (seen, full, limit) = (r.link_seen.0 as f64 / 1e6, r.link_seen.1 as f64 / 1e6, link.min(20.0));
			assert!(seen <= limit * 1.02 && seen >= limit * 0.6, "{seen} of {limit}");
			let end = t + ms(now);
			// Slow links are found full, though noise makes short bursts look slower. A link faster than the
			// ceiling never is.
			assert!(
				full <= limit * 1.02 && (link > 6.0 || full >= link * 0.6) && (first < 20.0 || full == 0.0),
				"last full {full} of {link}"
			);
			// Only a link found full gets longer rounds, and only until it is faster again.
			let stretch = r.refine_stretch(end);
			assert!(
				(link > 6.0 || stretch > 1.5) && (link < 20.0 || stretch == 1.0),
				"{stretch} for {link}"
			);
			// Whatever a viewer claims, there is a rate left to divide by, also while a picture is being encoded.
			r.report_path(40, i32::MAX as u32, end);
			r.learn(80, i32::MAX as u32, 0, end);
			let (_, _, (bps, _)) = r.plan_native_frame((6, 6000), |_| 6000, (false, true, true), None, [0; 3], end);
			r.report_path(40, 0, end);
			assert!(bps >= 500_000 && r.refine_wire_bps(end, FULL, true).is_none_or(|bps| bps >= 500_000));
			// Two pictures get lost, two others are held back by a standstill. Then the next one says nothing about the link.
			let before = r.link_seen;
			for (id, lost, held) in [(101, true, 0), (111, false, 112)] {
				for id in [id, id + 1] {
					r.begin_optional(id, end);
					r.charge_optional((100_000, 84), (100_000, 84), (20_000_000, end));
				}
				if lost {
					r.note_invalidation(end, false);
				}
				r.begin_optional(id + 2, end + ms(20.0));
				r.learn(id + 2, 30, held, end + ms(95.0));
				assert_eq!(r.link_seen, before);
			}
			assert!(r.known(end).is_some() && r.known(end + Duration::from_secs(60)).is_none());
			(r.filling_target, r.target_wire_bps) = (true, 5_500_000);
			r.apply_cut(0.5, true, end, "test");
			assert!(r.known(end).is_none());
		}
	}

	#[test]
	fn a_link_stays_full_until_it_carries_more_than_what_filled_it() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		// Each picture finds so much queue, and the kB before it took so long. The rate rises in small steps. A little less
		// only confirms it, much less or a short stretch says nothing. If it filled the link, two in a row count, and the
		// better one of them. A slow link has to fill twice in a row too, then each time counts, until it carries clearly more
		// than usual or for a minute.
		for (id, kb, queue, took, full, kbps, counts, slowest) in [
			(1, 50, 30, 50, true, 7_800, true, None),
			(3, 50, 0, 47, true, 8_300, true, None),
			(5, 50, 0, 44, false, 8_800, true, None),
			(7, 50, 0, 47, false, 8_800, true, None),
			(9, 50, 0, 60, false, 8_800, false, None),
			(11, 20, 30, 30, false, 8_800, false, None),
			(13, 35, 30, 80, false, 8_800, false, None),
			(15, 50, 0, 47, false, 8_800, true, None),
			(17, 35, 30, 80, false, 8_800, false, None),
			(19, 35, 30, 60, true, 4_500, true, None),
			(21, 35, 0, 85, true, 4_500, false, None),
			(23, 35, 0, 52, false, 5_200, true, None),
			(25, 35, 30, 80, false, 5_200, false, None),
			(27, 35, 30, 85, true, 3_400, true, None),
			(29, 35, 30, 75, true, 3_600, true, Some(3_600)),
			(31, 35, 30, 68, true, 4_000, true, Some(3_600)),
			(33, 35, 30, 85, true, 4_000, false, Some(3_600)),
			(35, 35, 30, 90, true, 3_200, true, Some(3_200)),
			(37, 50, 30, 50, true, 7_800, true, None),
			(39, 35, 30, 80, true, 7_800, false, None),
			(41, 35, 30, 80, true, 3_400, true, None),
			(43, 35, 30, 80, true, 3_400, true, Some(3_400)),
			(165, 50, 0, 60, false, 6_500, true, None),
		] {
			let at = t + ms(500 * u64::from(id));
			let bps = r.refine_wire_bps(at, 28, true).unwrap();
			r.begin_optional(id, at);
			r.charge_optional((kb * 1000, kb), (kb * 1000, kb), (bps, at));
			// The next one waits as long as this one takes at its own rate.
			assert_eq!(r.pace_wait(at).as_micros() as u64, kb as u64 * 8_000_000_000 / bps);
			r.begin_optional(id + 1, at + ms(took - u64::from(queue)));
			let then = at + ms(took + 45);
			r.learn(id + 1, queue, 0, then);
			let known = r.known(then).unwrap();
			let result = (known.full.is_some(), known.bps / 100_000 * 100, known.at == then);
			assert_eq!(result, (full, kbps, counts), "{id}");
			assert_eq!(r.slowest(then).map(|bps| bps / 100_000 * 100), slowest, "{id}");
		}
	}

	#[test]
	fn a_question_after_a_full_link_gets_its_answer() {
		let ms = Duration::from_millis;
		// How much longer the ACKs of a probe take than it does itself.
		for (late, fast, bad) in [(1, true, 0), (60, false, 1)] {
			let t = Instant::now();
			let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			r.fast = Fast::new(100_000_000, t);
			assert!(r.fast.near(t));
			// A sharpening burst finds it full.
			r.begin_optional(1, t);
			r.charge_optional((50_000, 50), (50_000, 50), (13_000_000, t));
			r.begin_optional(2, t + ms(30));
			r.learn(2, 40, 0, t + ms(80));
			assert!(r.known(t + ms(80)).unwrap().full.is_some());
			// Then it's calm, and only probes go out.
			let mut last = None;
			for n in 1..=3 {
				let at = t + ms(11_000 + 100 * n);
				r.passed(ms(6), last, at);
				let Some(bps) = r.probe(at) else { break };
				r.probed(48_000, at, at + ms(13));
				let left = Duration::from_secs_f64(43_200.0 * 8.0 / bps as f64);
				last = Some(lumen_protocol::Carried {
					start: at,
					bytes: 43_200,
					left,
					came: left + ms(late),
				});
			}
			assert_eq!(r.fast.rate(t + ms(12_000)).is_some(), fast, "{late} ms");
			assert_eq!(r.fast.near, Some(bad), "{late} ms");
		}
	}

	#[test]
	fn a_single_stop_does_not_make_a_link_slow() {
		let (t, never) = (Instant::now(), i32::MAX as u32);
		let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		let mut id = 0;
		r.asked = (t + ASK * 60, ASK * 8);
		// A burst counts with the most it carried. A stop can spoil two measurements of it, and even the next burst, if that
		// began before the last was measured. After a minute it's forgotten, or once the link has carried more. A lower rate
		// has to show twice. Once a link is slow, each measurement below the line counts, and the next slowest takes over
		// after a minute. When a burst begins in ms, how long its later passes waited, and the slowest rate in 100 kbps.
		// Whatever a viewer claims, passes keep a size.
		for (begin, waits, slowest) in [
			(0, &[40, 200][..], None),
			(1000, &[70, 130], None),
			(1300, &[25], None),
			(62_000, &[70], None),
			(63_000, &[0], None),
			(64_000, &[100, 100], None),
			(65_000, &[90, 90], Some(28)),
			(66_000, &[90, 90], Some(24)),
			(90_000, &[0], Some(24)),
			(100_000, &[25], Some(24)),
			(127_000, &[0], Some(38)),
			(128_000, &[30, 30], Some(38)),
			(161_000, &[never], None),
			(222_000, &[56, 125], None),
			(223_000, &[90, 90], None),
			(224_000, &[90, 90], Some(24)),
			(225_000, &[never, never, never], Some(5)),
		] {
			let mut at = t + Duration::from_millis(begin);
			for &queue in [0].iter().chain(waits) {
				let bps = r.refine_wire_bps(at, 100, true).unwrap();
				id += 1;
				r.begin_optional(id, at);
				r.charge_optional((45_000, 38), (45_000, 38), (bps, at));
				r.learn(id, queue, 0, at + Duration::from_millis(200));
				at = r.pace_until;
			}
			assert_eq!(r.slowest(at).map(|bps| bps / 100_000), slowest, "burst at {begin} ms");
		}
		assert!(r.asked.1 == ASK && r.asked.0 < t + ASK * 8, "not soon");
	}

	/// Sharpening over a link with a round trip of 40 ms, all in ms.
	struct Link {
		start: Instant,
		now: f64,
		free: f64, // When the link has carried everything.
		reports: Vec<(f64, u32, u32)>,
		confirmed: u32,
		id: u32,
		least: usize,
	}

	impl Link {
		fn at(&self) -> Instant {
			self.start + Duration::from_secs_f64(self.now / 1000.0)
		}

		/// So many rounds of 700 ms, one a second. How long a letter would have waited at most, and the kB sent.
		fn rounds(&mut self, r: &mut AdaptiveRate, count: usize, kbps: f64) -> (f64, f64) {
			let rounds = (0..count).map(|_| self.round(r, kbps));
			rounds.fold((0.0, 0.0), |sum, round| (sum.0.max(round.0), sum.1 + round.1))
		}

		fn round(&mut self, r: &mut AdaptiveRate, kbps: f64) -> (f64, f64) {
			let (next, mut wait, mut kb) = (self.now + 1000.0, 0f64, 0.0);
			while self.now < next - 300.0 {
				let (start, now) = (self.start, self.now);
				let at = |ms: f64| start + Duration::from_secs_f64(ms / 1000.0);
				self.reports.retain(|&(back, id, queue)| {
					if back <= now {
						r.report_path(40, queue, at(back));
						r.learn(id, queue, 0, at(back));
						self.confirmed = id;
					}
					back > now
				});
				let bps = r
					.has_room(self.confirmed, at(now))
					.then(|| r.refine_encoder_bps(at(now), true));
				let Some(bytes) = bps.flatten().map(|bps| bps as usize / 480 * 85 / 100) else {
					self.now += 4.0;
					continue;
				};
				self.id += 1;
				r.begin_optional(self.id, at(now));
				let (_, _, (pace, _)) =
					r.plan_native_frame((9, bytes), |_| bytes, (false, true, true), None, [0; 3], at(now));
				r.charge_optional((bytes, 9), (bytes, 9), (pace, at(now)));
				let kbit = bytes as f64 * 8.0 / 1000.0;
				let queue = (self.free - now).max(0.0);
				self.now += (kbit * 1e6 / pace as f64).max(4.0);
				self.free = (self.free.max(now) + kbit * 1000.0 / kbps).max(self.now);
				self.reports.push((self.free + 45.0, self.id, queue as u32));
				(wait, kb) = (wait.max(self.free - self.now), kb + kbit / 8.0);
				self.least = self.least.min(bytes);
			}
			self.now = next;
			(wait, kb)
		}
	}

	fn link() -> (AdaptiveRate, Link) {
		let start = Instant::now();
		let r = AdaptiveRate::new(20_000_000, 16_000_000, 60, start);
		(
			r,
			Link {
				start,
				now: 0.0,
				free: 0.0,
				reports: Vec::new(),
				confirmed: 0,
				id: 0,
				least: usize::MAX,
			},
		)
	}

	#[test]
	fn a_letter_never_finds_much_sharpening_on_a_link_that_was_slow() {
		let (mut r, mut l) = link();
		let parts = [6000.0, 2000.0, 6000.0, 2000.0].map(|kbps| {
			r.asked.0 = l.at() + ASK; // No tries here.
			r.target_wire_bps = 5_500_000; // Nor cuts: far below it, passes are too small to fill the link.
			l.rounds(&mut r, 3, kbps)
		});
		assert!(parts[1].0 > 100.0, "nobody could know yet: {parts:?}");
		assert!(parts[2].0.max(parts[3].0) < 50.0, "{parts:?}");
		assert!(
			parts[3].1 > 3.0 * 175.0 * 0.8 && l.least > 4_000,
			"the slow link stays busy: {parts:?}, {}",
			l.least
		);
		let (id, now) = (l.id, l.now - 300.0);
		let at = |ms: f64| l.start + Duration::from_secs_f64(ms / 1000.0);
		assert_eq!(r.refine_stretch(at(now)), 8.0);
		// The first pictures of a change get no more either, but later ones do. After a minute nothing is left of it.
		r.target_wire_bps = 4_000_000;
		let (soon, later) = (at(now), at(now + 400.0));
		assert!(r.frame_encoder_bps(0, soon) < 1_200_000 && r.frame_encoder_bps(0, later) > 2_000_000);
		// Nor does the first picture after a pause get a bonus.
		assert!(r.idle_burst_bps(false, soon).is_none() && r.idle_burst_bps(false, later).is_some());
		// A repair isn't held back.
		assert!(!r.has_room(0, later) && r.refine_encoder_bps(later, true) < r.refine_encoder_bps(later, false));
		// The viewer never confirms a pass that an input cut short, even if nothing on the screen changes.
		let (room, bps) = (r.has_room(id, later), 2_000_000);
		r.begin_optional(id + 1, later);
		r.charge_optional((20_000, 17), (24_000, 20), (bps, later));
		assert!(room && r.has_room(id, later + Duration::from_millis(1)));
		r.begin_optional(id + 2, later);
		r.charge_optional((24_000, 20), (24_000, 20), (bps, later));
		assert!(!r.has_room(id, later) && r.has_room(id + 2, later));
		assert!(r.has_room(0, soon + Duration::from_secs(60)) && r.room > 1 << 40);
		assert!(r.refine_stretch(soon + Duration::from_secs(60)) <= 3.0);
	}

	#[test]
	fn a_fast_link_never_counts_as_slow_for_long() {
		// So late that a link with 14 Mbps counts as one with 1 Mbps. The first try finds it out.
		let (mut r, mut l) = link();
		let before = l.rounds(&mut r, 11, 14_000.0).1 / 11.0;
		let (bps, at) = (1_000_000, l.at());
		(r.slow, r.carried) = (
			vec![(bps, at)],
			Some(Carried {
				bps,
				at,
				full: Some(bps),
			}),
		);
		let after = l.rounds(&mut r, 1, 14_000.0).1;
		assert!(
			after > before * 0.9 && r.slowest(l.at()).is_none(),
			"{before} {after} kB"
		);
		// On a link found slow after 5 s it asks soon, then after 20, 40 and 80 s. The first round finds an unknown link.
		let (mut r, mut l) = link();
		let long = (0..155).filter(|_| l.rounds(&mut r, 1, 2_000.0).0 > 120.0);
		assert_eq!(long.collect::<Vec<_>>(), [0, 7, 28, 69, 150]);
		// Passes are only as large as what is left to sharpen, and the host asks for room more often than one goes out. A row
		// tells something only if a pass begins right behind 40 kB that left fast. After a slow one the next has to wait too.
		// Each pass: ms before it's ordered and until it begins, its size and room, and for how long it ends the tries in s.
		(r.slow, r.asked) = (vec![(2_000_000, l.at())], (l.at(), ASK * 8));
		let (mut at, mut due) = (l.at(), l.at());
		for (id, (pause, late, bytes, room, wait)) in (l.id + 1..).zip([
			(0, 0, 10_000, 64_000, 0), // Nothing more to sharpen.
			(200, 0, 39_000, 64_000, 0),
			(0, 0, 39_000, 25_000, 0),
			(0, 35, 3_000, 4_000, 2), // The host stopped.
			(200, 0, 10_000, 22_500, 0),
			(2_000, 0, 20_000, 64_000, 0), // 8 Mbps.
			(24, 0, 22_000, 44_000, 0),
			(0, 0, 3_000, 4_000, 2),
			(2_000, 0, 25_000, 64_000, 0), // 10 Mbps.
			(10, 0, 20_000, 39_000, 0),
			(8, 0, 3_000, 4_000, 80),
		]) {
			at += Duration::from_millis(pause);
			// Within a row nothing is confirmed yet.
			let confirmed = if pause < 100 { l.id } else { id - 1 };
			assert!(
				(0..3).all(|_| r.has_room(confirmed, at) && r.room == room),
				"{id} {}",
				r.room
			);
			let full_pace = r.refine_wire_bps(at, 100, true) > r.refine_wire_bps(at, 100, false);
			assert_eq!(full_pace, room != 22_500, "{id}");
			at += Duration::from_millis(late);
			r.begin_optional(id, at);
			if wait > 0 {
				due = at + Duration::from_secs(wait);
			}
			assert_eq!(r.asked, (due, ASK * 8), "{id}");
			r.charge_optional((bytes, 9), (bytes, 9), (20_000_000, at));
			at = r.pace_until;
		}
		// While the link is fast or gets asked whether it is, no row starts, and a running one ends. But a question that can't
		// be asked mustn't stop it: on a link that counts as slow or loses packets.
		for (carried, slow, lossy, question, row) in [
			(0, false, false, false, true),
			(11_000_000, false, false, true, false),
			(11_000_000, true, false, false, true),
			(11_000_000, false, true, false, true),
			(90_000_000, false, false, false, false),
		] {
			for running in [false, true] {
				let (mut r, _) = link();
				let (bps, at) = (3_000_000, r.last_path_at + ASK * 2);
				let full = Some(bps);
				(r.fast, r.fast.carried) = (Fast::new(100_000_000, at), carried);
				(r.min_rtt_ms, r.asked.0, r.trying) = (40, at, running.then_some(0));
				r.carried = Some(Carried { bps, at, full });
				r.slow = vec![(bps, at); usize::from(slow)];
				if running {
					r.begin_optional(1, at);
				}
				if lossy {
					r.fec.observe_path([0; 3], at);
					r.fec.observe_path([1_000, 30, 30], at + Duration::from_millis(1));
				}
				let at = at + Duration::from_millis(2);
				assert!(r.has_room(0, at));
				let asks = (r.question(at).is_some(), r.trying.is_some());
				assert_eq!(asks, (question, row), "{carried} {slow} {lossy} {running}");
				// 60 kB, as much as leaves in 16 ms.
				assert!(!question || r.refine_encoder_bps(at, true).unwrap() < 25_000_000);
			}
		}
		// Found full a second time within a minute, a link gets no question for as long, even if that was too slow to be
		// believed at once.
		let (mut r, _) = link();
		let mut at = r.last_path_at + ASK;
		(r.fast, r.fast.carried) = (Fast::new(100_000_000, at), 11_000_000);
		for (id, queue, pause, question) in [(1, 0, 0, true), (2, 40, 15, true), (3, 0, 0, true), (4, 200, 15, false)] {
			r.begin_optional(id, at);
			r.charge_optional((45_000, 38), (45_000, 38), (9_000_000, at));
			r.learn(id, queue, 0, at + Duration::from_millis(200));
			at = r.pace_until + Duration::from_secs(pause);
			assert_eq!(r.question(at).is_some(), question, "{id}");
		}
		// Nobody has to ask a link that was never full.
		let (mut r, l) = link();
		assert!(r.has_room(0, l.start + ASK) && r.room > 1 << 40);
	}

	#[test]
	fn sharpening_asks_a_full_link_for_more_once_a_second_and_climbs_in_steps() {
		let (t, mbps) = (Instant::now(), 1_000_000);
		let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		r.tried = t;
		// Mbps carried, whether the link is full, ms since the last faster picture, the pace in kbps, and the pace if a
		// spinner's picture went out since the last sharpening picture.
		for (carried, full, ms, optional, kbps, beside) in [
			(6, true, 40, true, 5_700, 3_600),
			(6, true, 100, true, 6_900, 4_800),
			(6, true, 999, true, 6_900, 4_800),
			(6, true, 1000, true, 9_000, 9_000),
			(6, true, 1000, false, 6_900, 4_800),
			(6, false, 1000, true, 9_000, 9_000),
			(10, false, 1000, true, 13_200, 13_200),
			(16, false, 1000, true, 13_200, 13_200), // Never faster than the usual pace.
			(16, true, 1000, true, 13_200, 13_200),
		] {
			let (bps, at) = (carried * mbps, t + Duration::from_millis(ms));
			let full = full.then_some(bps);
			r.carried = Some(Carried { bps, at, full });
			r.pace_until = at;
			r.begin_optional(1, at);
			r.sharpening.last_mut().unwrap().end = at;
			let pace = r.refine_wire_bps(at, 28, optional);
			r.pace_until += Duration::from_millis(5);
			let paces = (pace, r.refine_wire_bps(at, 28, optional));
			assert_eq!(
				paces,
				(Some(kbps * 1000), Some(beside * 1000)),
				"{carried} Mbps, {ms} ms"
			);
		}
		// With a ceiling of 6 Mbps the usual pace is no higher than that either.
		let (mut r, bps) = (AdaptiveRate::new(6_000_000, 4_800_000, 60, t), 5 * mbps);
		r.carried = Some(Carried {
			bps,
			at: t,
			full: Some(bps),
		});
		assert_eq!(r.refine_stretch(t), 1.2);
		// A queue that shows up while a picture is encoded doesn't make a slow link faster.
		r.report_path(40, 30, t);
		r.carried = Some(Carried {
			bps: 3 * mbps,
			at: t,
			full: None,
		});
		let (_, _, (bps, _)) = r.plan_native_frame((6, 6000), |_| 6000, (false, true, true), None, [0; 3], t);
		assert_eq!(bps, 3 * mbps);
	}

	#[test]
	fn a_short_movement_gets_the_pace_of_sharpening_if_the_link_has_lately_shown_enough() {
		let t = Instant::now();
		let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		assert_eq!(r.motion_bps(t), None);
		let motion = |r: &mut AdaptiveRate, (kbps, full): (u64, bool), queue, age| {
			let (bps, at) = (kbps * 1000, t + Duration::from_secs(age));
			let full = full.then_some(bps);
			r.carried = Some(Carried { bps, at: t, full });
			r.report_path(40, queue, at);
			r.motion_bps(at)
		};
		// What the link carried in kbps, and whether that filled it. The queue now, the seconds since, and the rate in kbps.
		for (carried, queue, age, more) in [
			((7_900, false), 0, 0, Some(11_850)),
			((7_900, false), 12, 0, Some(9_900)),
			((7_900, false), 19, 0, Some(6_875)),
			((7_900, false), 20, 0, None),
			((4_500, false), 0, 0, None),
			((8_000, true), 0, 0, Some(7_600)), // Less for 100 ms after one asked for more.
			((6_000, true), 0, 0, None),
			((7_900, false), 0, 59, Some(11_850)),
			((7_900, false), 0, 60, None),
		] {
			let more = more.map(|kbps| (kbps * 1000, kbps as u32 * 800));
			assert_eq!(motion(&mut r, carried, queue, age), more, "{carried:?} {queue} {age}");
		}
		// However much a link carries now, not if it was slow within the last minute.
		r.slow = vec![(3_000_000, t)];
		assert_eq!(motion(&mut r, (20_000, false), 0, 59), None);
		assert_eq!(r.movements, (5, 11));
		// These pictures are no sign that the usual rate should rise.
		let (active, size) = (r.window_active, (15, 17_700));
		let (.., (bps, _)) = r.plan_native_frame(size, |_| 17_700, (false, false, false), Some(9_000_000), [0; 3], t);
		assert_eq!((bps, r.window_active, r.window_refined), (9_000_000, active, true));
	}

	#[test]
	fn only_accepted_optional_shards_create_debt() {
		let t = Instant::now();
		let mut r = AdaptiveRate::new(10_000_000, 5_500_000, 60, t);
		r.plan_native_frame((6, 6000), |_| 6000, (false, true, true), None, [0; 3], t);
		r.charge_optional((0, 0), (6000, 6), (5_000_000, t));
		assert_eq!(r.pace_wait(t), Duration::ZERO);
		r.charge_optional((1000, 1), (6000, 6), (5_000_000, t));
		r.charge_optional((7000, 7), (6000, 6), (5_000_000, t));
		let (stats, _) = r.fec_telemetry();
		assert_eq!(
			(stats.data_wire, stats.parity_wire, r.window_wire_bytes),
			(7000, 1000, 8000)
		);
		assert_eq!((stats.data_pkts, stats.parity_pkts), (7, 1));
		assert!(r.pace_wait(t) > Duration::ZERO);
	}

	#[test]
	fn duplicate_does_not_reopen_stale_refine_allowance() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		for dt in [0, 80, 130, 260] {
			let now = t + ms(dt);
			r.report_path(40, 32, now);
			r.note_invalidation(now, dt != 0);
			assert_eq!(r.refine_encoder_bps(now, true).is_some(), dt < 120, "elapsed {dt} ms");
		}
	}

	#[test]
	fn parity_fits_sustained_rate_without_shortchanging_recovery() {
		let t = Instant::now();
		for (bytes, hz) in [(801, 60), (407, 60), (801, 30)] {
			let mut r = AdaptiveRate::new(500_000, 400_000, 60, t);
			r.peer_fec = true;
			let send = |r: &mut AdaptiveRate, i: u64, recovery| {
				let now = t + Duration::from_secs_f64(i as f64 / hz as f64);
				r.plan_native_frame(
					(1, bytes),
					|m| bytes * (1 + m),
					(recovery, false, false),
					None,
					[8 * i, i / 6, i / 6],
					now,
				)
			};
			for i in 0..hz {
				send(&mut r, i, false);
			}
			let mut total = 0;
			for i in hz..3 * hz {
				let (parity, wire, _) = send(&mut r, i, false);
				if bytes == 407 || hz == 30 {
					assert!(parity > 0);
				}
				total += wire;
			}
			assert!(total > bytes * (2 * hz) as usize && total * 4 <= 515_000);
			assert!(send(&mut r, 3 * hz, true).0 >= 2);
		}
	}

	#[test]
	fn a_fast_link_at_home_gets_one_spare_repair_packet_that_counts_as_no_loss() {
		let t = Instant::now();
		// Carried Mbps, round trip, one packet in a hundred lost, data packets of a picture.
		for (carried, rtt, loses, shards, wanted) in [
			(40, 6, false, 20, 1),
			(40, 15, false, 20, 1),
			(40, 16, false, 20, 0),
			(19, 6, false, 20, 0),
			(100, 6, false, MAX_FEC_DATA, 1),
			(100, 6, false, MAX_FEC_DATA + 1, 0),
			(40, 6, false, 120, 0), // It would take more than two pictures' time.
			(40, 6, true, 20, 3),   // No spare one on top of these.
		] {
			let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			(r.peer_fec, r.fast) = (true, Fast::new(100_000_000, t));
			r.fast.carried = carried * 1_000_000;
			let mut parity = 0;
			for i in 0..60 {
				let now = t + Duration::from_millis(100 * i);
				r.report_path(rtt, 0, now);
				let (sent, lost) = (100 * i, if loses { i } else { 0 });
				let wire = |m| (shards + m) * 1_250;
				let kind = (false, false, false);
				(parity, ..) = r.plan_native_frame((shards, wire(0)), wire, kind, None, [sent, lost, lost], now);
			}
			let case = format!("{carried} Mbps, {rtt} ms, {shards} packets, loses {loses}");
			assert_eq!(parity, wanted, "{case}");
			assert_eq!(r.fec_telemetry().1 > 1.0, loses, "{case}");
		}
	}

	#[test]
	fn a_fast_link_never_gets_less_than_a_slow_one() {
		let start = Instant::now();
		let cases = [20, 24, 30, 40, 100].into_iter().flat_map(|c| [(c, 0), (c, 61)]);
		for ((carried, later), app) in cases.flat_map(|c| [(c, None), (c, Some(24_000_000))]) {
			let now = start + Duration::from_secs(later);
			// A long movement has raised the usual target to its most.
			let [usual, fast] = [0, carried].map(|carried| {
				let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, start);
				(r.target_wire_bps, r.fast) = (20_000_000, Fast::new(100_000_000, start));
				(r.fast.carried, r.fast.app) = (carried * 1_000_000, app);
				assert_eq!(r.fast.rate(now).is_some_and(|bps| bps >= 8_000_000), carried > 0);
				let (.., (pace, _)) =
					r.plan_native_frame((28, 33_000), |_| 35_000, (false, false, false), None, [0; 3], now);
				(r.encoder_bps(now), pace, r.target(now))
			});
			assert!(
				fast.0 >= usual.0 && fast.1 >= usual.1 && fast.2 >= usual.2,
				"{carried} {later} {app:?}: {fast:?} {usual:?}"
			);
		}
	}
}
