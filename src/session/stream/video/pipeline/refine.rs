//! When a still picture is sent again, better each time, and when a loss gets its answer without a word from the viewer.
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use super::pipeline::Command;

/// What a desktop's pipeline has to do. An app does it itself.
#[cfg(not(target_os = "linux"))]
pub(super) enum Command {
	Refine(Instant),
	Invalidate(u32, u32),
}

pub(super) const REFINE_START: Duration = Duration::from_millis(40);
/// On a fast link, after a pause. In a movement a little more than the time between two pictures, so that it's clear that
/// it's over. A film has to wait longer: at 24 a second its pictures come 33 and 50 ms apart in turn.
pub(super) const QUICK_START: Duration = Duration::from_millis(20);
pub(super) const REFINE_DONE_BYTES: usize = 4_096;
/// For a session's first picture. Desktop screens take 0.2 to 0.6 MB to VMAF 95, a dense page of text 0.9.
pub(super) const OPENING_BYTES: usize = 1_000_000;

/// Progressive static convergence schedule and ACK timeout tracker for native streams.
#[derive(Clone)]
pub(super) struct StaticRefine {
	// None keeps the original schedule for recovery or unknown damage.
	pub(super) remaining: Option<usize>,
	pub(super) capture_pause: Duration,
	pub(super) paused: Duration,
	pub(super) step: u8,
	pub(super) due: Instant,
	pub(super) stop_at: Instant,
	pub(super) ack_due: Instant,
	// Skip invalidated frames only for refinement. Retries still use the actual ACK.
	pub(super) ack_floor: u32,
	/// The newest encoded picture, and whether it answers a loss.
	pub(super) newest: (u32, bool),
	/// It's a change too small to earn passes, such as a caret's, and answers no loss.
	pub(super) small: bool,
	/// Such pictures since the round began.
	pub(super) beside: Vec<u32>,
	/// The passes of the current screen, by picture.
	pub(super) passes: Vec<u32>,
	/// The last picture the viewer had confirmed when nothing came back in time.
	pub(super) asked: Option<u32>,
	pub(super) last_cap: Option<Instant>,
	pub(super) start: Duration,
	/// The screen has not changed since the session began.
	pub(super) opening: bool,
	/// The link is fast.
	pub(super) quick: bool,
	/// How much longer than usual a round may take.
	pub(super) stretch: f64,
}

impl StaticRefine {
	pub(super) fn new(now: Instant) -> Self {
		Self {
			remaining: None,
			capture_pause: Duration::ZERO,
			paused: Duration::ZERO,
			step: 0,
			due: now,
			stop_at: now,
			ack_due: now,
			ack_floor: 0,
			newest: (0, false),
			small: false,
			beside: Vec::new(),
			passes: Vec::new(),
			asked: None,
			last_cap: None,
			start: REFINE_START,
			opening: false,
			quick: false,
			stretch: 1.0,
		}
	}

	/// Sharpen a session's first picture at once and until it is sharp. Nobody could have used it yet.
	pub(super) fn opening(now: Instant) -> Self {
		Self {
			start: Duration::ZERO,
			opening: true,
			..Self::new(now)
		}
	}

	pub(super) fn arm(&mut self, allowance: Option<usize>, recovery: bool, now: Instant) {
		let fallback = self.step > 0 && now < self.stop_at && self.remaining.is_none();
		let left = self.remaining.unwrap_or(0);
		let opening = self.remaining.unwrap_or(OPENING_BYTES);
		self.remaining = allowance
			.filter(|_| !recovery && !fallback)
			.map(|n| n.max(left))
			.or((self.opening && recovery && opening > 0).then_some(opening));
	}

	/// Picture `id` is encoded, but may still be thrown away. A new screen starts without passes. After a loss, the viewer
	/// has only those up to `base`.
	pub(super) fn encoded(&mut self, id: u32, capture: Option<(Instant, Option<usize>)>, base: Option<u32>) {
		self.newest = (id, base.is_some());
		self.small = base.is_none() && capture.is_some_and(|(_, allowance)| allowance == Some(0));
		let new = capture.is_some_and(|(at, allowance)| Some(at) > self.last_cap && allowance != Some(0));
		self.passes.retain(|&pass| !new && base.is_none_or(|base| pass <= base));
		// Such as the first picture of another view. It gets a round of its own, not the rest of the session's first one.
		if base.is_some() && capture.zip(self.last_cap).is_some_and(|((at, _), last)| at > last) {
			self.opening = false;
		}
	}

	pub(super) fn on_frame(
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
		self.ack_due = now + Duration::from_millis(120).max(2 * rtt);
		// A caret or a spinner must not restart the wait for the rest of the screen.
		if self.small && sent_ok && self.step > 0 && now < self.stop_at && !self.opening {
			self.last_cap = Some(cap);
			self.beside.push(self.newest.0);
			return;
		}
		// A recovery reuses the capture timestamp and must not change the measured cadence.
		if arm
			&& let Some(prev) = self.last_cap.replace(cap)
			&& cap > prev
		{
			self.opening = false;
			let (gap, ms) = (cap.saturating_duration_since(prev), Duration::from_millis);
			let target = if self.quick && gap <= ms(20) {
				(gap + ms(4)).max(QUICK_START)
			} else if self.quick && gap <= ms(85) {
				gap + ms(12)
			} else if self.quick {
				QUICK_START
			} else if gap <= ms(85) {
				(gap + ms(20)).max(REFINE_START)
			} else {
				REFINE_START
			};
			self.start = if gap >= ms(150) || target >= self.start {
				target
			} else {
				self.start
					.saturating_sub(ms(if self.quick { 2 } else { 4 }))
					.max(target)
			};
			// What repainted during the last round and goes on starts no other.
			if self.small && sent_ok && !self.beside.is_empty() && gap <= ms(100) {
				self.remaining = Some(0);
			}
		}
		let (id, repair) = self.newest;
		let mut late = Duration::ZERO;
		if repair {
			// Only the passes the viewer lacks follow, and their half second starts now.
			(self.step, self.capture_pause) = (self.passes.len().min(100) as u8, self.paused);
			late = now.saturating_duration_since(cap);
		} else if arm {
			self.step = 0;
			self.beside.clear();
		}
		let wait = pace.max(Duration::from_millis(4));
		let stop = if arm {
			let round = if self.opening {
				Duration::from_secs(3)
			} else {
				Duration::from_millis(500).mul_f64(self.stretch)
			};
			cap + round + self.paused.saturating_sub(self.capture_pause)
		} else {
			self.stop_at
		};
		let stop = stop + late;
		if refine && !arm && sent_ok {
			self.passes.push(id);
			self.remaining = self.remaining.map(|left| left.saturating_sub(bytes));
			// Once the opening's bytes are spent, a loss gets the usual schedule.
			self.opening &= self.remaining != Some(0);
		}
		let done = REFINE_DONE_BYTES.min(budget / 4);
		let more = f64::from(self.step) < 8.0 * self.stretch || self.opening;
		let cont = sent_ok && now < stop && (arm || (refine && more)) && !(refine && bytes <= done);
		if !cont || !more || self.remaining == Some(0) {
			self.step = 0;
			if refine && !arm && sent_ok {
				self.passes.resize(100, id); // The round is over, so a viewer with this picture lacks nothing.
			}
		} else if arm {
			(self.step, self.due, self.stop_at) = (self.step + 1, (cap + self.start).max(now + wait), stop);
		} else {
			(self.step, self.due) = (self.step.saturating_add(1), now + wait);
		}
	}

	pub(super) fn deadline(&self, unacked: u32) -> Option<Instant> {
		let ack = (unacked > 0).then_some(self.ack_due);
		ack.into_iter().chain((self.step > 0).then_some(self.due)).min()
	}

	/// The time of a running round follows, as a link is often found full only in the middle of it.
	pub(super) fn stretch(&mut self, stretch: f64) {
		if self.step > 0 && !self.opening {
			let usual = Duration::from_millis(500);
			self.stop_at = self.stop_at + usual.mul_f64(stretch) - usual.mul_f64(self.stretch);
		}
		self.stretch = stretch;
	}

	pub(super) fn await_recovery(&mut self, now: Instant) {
		self.step = 0;
		self.ack_due = now + Duration::from_millis(120);
	}

	pub(super) fn pause(&mut self, total: Duration) {
		self.stop_at += total.saturating_sub(self.paused);
		self.paused = total;
	}

	pub(super) fn on_timeout(&mut self, ack: u32, frame_number: u32, now: Instant) -> Option<Command> {
		let unacked = frame_number.saturating_sub(ack);
		if unacked > 0 && now >= self.ack_due {
			// Packets are often only held up. A repair would then replace the passes the viewer is about to get by a softer
			// picture, so send another pass first. If the others are lost, the viewer reports it.
			let first = self.asked.replace(ack) != Some(ack);
			if first && self.step > 0 && self.passes.last() == Some(&frame_number) {
				self.ack_due = now + Duration::from_millis(120);
				return Some(Command::Refine(now));
			}
			self.await_recovery(now);
			return Some(Command::Invalidate(ack + 1, frame_number));
		}
		if self.step > 0 && now >= self.due {
			if now >= self.stop_at {
				self.step = 0;
			} else {
				let seen = ack.max(self.ack_floor);
				// At 60 a second, more than three of these small pictures are always on their way.
				let small = self.beside.iter().filter(|&&id| id > seen).count() as u32;
				let inflight = frame_number.saturating_sub(seen + small);
				let cap = if ack < self.ack_floor { 2 } else { 3 };
				self.due = now + Duration::from_millis(if inflight > cap { 16 } else { 20 });
				return (inflight <= cap).then_some(Command::Refine(now));
			}
		}
		None
	}
}
