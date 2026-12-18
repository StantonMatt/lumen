//! Adaptive per-picture FEC loss tracking and parity sizing for native video.

use std::time::{Duration, Instant};

use lumen_protocol::media::{MAX_FEC_DATA, MAX_FEC_PARITY};

const BUCKET_MS: u64 = 250;
const BUCKETS: usize = 16; // 4.0 s sliding window
const COOLDOWN: Duration = Duration::from_millis(450);

#[derive(Default, Clone, Copy)]
pub(super) struct FecTelemetry {
	pub frames: u64,
	pub protected: u64,
	pub data_pkts: u64,
	pub parity_pkts: u64,
	pub data_wire: u64,
	pub parity_wire: u64,
	pub headroom_waits: u64,
	pub blackouts: u64,
}

#[derive(Default)]
pub(super) struct AdaptiveFec {
	last: Option<[u64; 3]>, // [sent, lost, cong]
	buckets: [[u32; 3]; BUCKETS],
	idx: usize,
	bucket_at: Option<Instant>,
	cur: [u32; 3],
	cur_blackout: bool,
	last_blackout: Option<Instant>,
	invs: [Option<Instant>; 2],
	ewma: [f64; 2], // [data_wire, total_wire]
	pub stats: FecTelemetry,
}

impl AdaptiveFec {
	/// Filter 100%-loss handover blackouts so clean-between-handover links stay at 0% parity.
	fn is_blackout([s, l, c]: [u32; 3]) -> bool {
		l >= 5 && u64::from(l) >= u64::from(c.max(1)) * 4 && u64::from(l) * 6 >= u64::from(s)
	}

	fn flush(&mut self) {
		self.stats.blackouts += u64::from(self.cur_blackout);
		self.buckets[self.idx] = if self.cur_blackout {
			[self.cur[0], 0, 0]
		} else {
			self.cur
		};
		self.idx = (self.idx + 1) % BUCKETS;
		(self.cur, self.cur_blackout) = ([0; 3], false);
	}

	pub fn observe_path(&mut self, path: [u64; 3], now: Instant) {
		let Some(prev) = self.last.replace(path) else {
			self.bucket_at = Some(now);
			return;
		};
		let steps =
			(now.saturating_duration_since(self.bucket_at.unwrap_or(now)).as_millis() / u128::from(BUCKET_MS)) as usize;
		// Age out skipped buckets before adding the new observation.
		for _ in 0..steps.saturating_sub(1).min(BUCKETS) {
			self.flush();
		}
		for i in 0..3 {
			self.cur[i] = self.cur[i].saturating_add(path[i].saturating_sub(prev[i]) as u32);
		}
		if Self::is_blackout(self.cur) {
			(self.cur_blackout, self.last_blackout) = (true, Some(now));
			self.invs = self
				.invs
				.map(|t| t.filter(|&a| now.saturating_duration_since(a) > COOLDOWN));
		}
		if steps > 0 {
			self.flush();
			self.bucket_at = Some(now);
		}
	}

	pub fn note_invalidation(&mut self, now: Instant) {
		let ok = self
			.last_blackout
			.is_none_or(|t| now.saturating_duration_since(t) > COOLDOWN);
		if ok && !self.cur_blackout {
			self.invs = [self.invs[1], Some(now)];
		}
	}

	pub fn estimate(&self) -> (f64, f64) {
		let mut live = self.cur;
		if self.cur_blackout {
			(live[1], live[2]) = (0, 0);
		}
		let (mut w1, mut w4) = ([u64::from(live[0]), u64::from(live[1])], live.map(u64::from));
		for back in 1..=BUCKETS {
			let b = self.buckets[(self.idx + BUCKETS - back) % BUCKETS];
			for i in 0..3 {
				w4[i] += u64::from(b[i]);
				if back <= 4 && i < 2 {
					w1[i] += u64::from(b[i]);
				}
			}
		}
		let fast = w1[1] as f64 / w1[0].max(100) as f64;
		let slow = w4[1] as f64 / w4[0].max(200) as f64;
		let p = if w4[0] < 250 || fast > slow * 1.75 {
			(0.5 * (fast + slow)).max(slow)
		} else {
			slow
		};
		let burst = if w4[2] >= 4 {
			(w4[1] as f64 / w4[2] as f64).clamp(1.0, 3.0)
		} else {
			1.0
		};
		(p.min(0.08), burst)
	}

	pub fn parity_shards(&self, k: usize, recovery: bool, draining: bool, now: Instant) -> usize {
		if k == 0 || k > MAX_FEC_DATA {
			return 0;
		}
		let (p, burst) = self.estimate();
		let recent = self.invs[0].is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(4));
		if p < 0.0005 && !recent {
			return 0;
		}
		let p_eff = p.max(if recent { 0.004 } else { 0.0 }).min(0.08);
		let pct = if burst > 1.5 { 28 } else { 35 };
		let cap = match (draining && !recovery, recovery, k) {
			(true, _, _) => (k * 15).div_ceil(100).clamp(1, 2),
			(_, true, _) => (k * 45).div_ceil(100).clamp(2, MAX_FEC_PARITY),
			(_, _, 1) => usize::from(p_eff >= 0.025) + 1,
			_ => (k * pct).div_ceil(100).clamp(1, MAX_FEC_PARITY),
		};
		let target = if recovery { 0.0002 } else { 0.0012 };
		let m = (1..=cap)
			.find(|&c| binom_tail(k + c, p_eff, c) <= target)
			.unwrap_or(cap);
		let floor = if !draining && burst > 1.5 {
			(burst.ceil() as usize).min(3)
		} else {
			0
		};
		m.max(floor).min(cap)
	}

	pub fn record_frame(&mut self, dw: usize, tw: usize, dp: usize, pp: usize) -> f64 {
		let s = &mut self.stats;
		(s.frames, s.protected) = (s.frames + 1, s.protected + u64::from(pp > 0));
		(s.data_pkts, s.parity_pkts) = (s.data_pkts + dp as u64, s.parity_pkts + pp as u64);
		(s.data_wire, s.parity_wire) = (s.data_wire + dw as u64, s.parity_wire + tw.saturating_sub(dw) as u64);
		if pp == 0 && self.ewma[1] <= self.ewma[0] * 1.005 {
			self.ewma = [0.0; 2];
			return 1.0;
		}
		self.ewma = [self.ewma[0] * 0.8 + dw as f64, self.ewma[1] * 0.8 + tw as f64];
		let r = (self.ewma[1] / self.ewma[0].max(1.0)).clamp(1.0, 1.5);
		if r < 1.005 { 1.0 } else { r }
	}
}

fn binom_tail(n: usize, p: f64, m: usize) -> f64 {
	if m >= n || p <= 0.0 {
		return 0.0;
	}
	let (q, r) = (1.0 - p, p / (1.0 - p));
	let (mut term, mut cdf) = (q.powi(n as i32), q.powi(n as i32));
	for x in 1..=m {
		term *= (n - x + 1) as f64 / x as f64 * r;
		cdf += term;
	}
	(1.0 - cdf).max(0.0)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn feed(f: &mut AdaptiveFec, t: &mut Instant, s: &mut [u64; 3], n: usize, d: [u64; 3]) {
		for i in 0..n {
			*t += Duration::from_millis(250);
			for j in 0..3 {
				s[j] += d[j] + u64::from(j > 0 && d[1] == 1 && i % 2 == 1);
			}
			f.observe_path(*s, *t);
		}
	}

	#[test]
	fn clean_and_handover_paths_keep_zero_parity() {
		let (mut t, mut f, mut st) = (Instant::now(), AdaptiveFec::default(), [10, 0, 0]);
		f.observe_path(st, t);
		for i in 0..30 {
			let d = if i == 10 {
				[100, 30, 1]
			} else if i == 20 {
				[25, 7, 1]
			} else {
				[100, 0, 0]
			};
			if d[1] > 0 {
				f.note_invalidation(t + Duration::from_millis(240));
			}
			feed(&mut f, &mut t, &mut st, 1, d);
			if d[1] > 0 {
				f.note_invalidation(t + Duration::from_millis(50));
			}
			assert!(f.parity_shards(12, false, false, t) == 0 && f.record_frame(14_000, 14_000, 12, 0) == 1.0);
		}
		assert_eq!(f.stats.blackouts, 2);
	}

	#[test]
	fn random_and_burst_loss_scale_bounded_parity_and_decay_when_clean() {
		let (mut t, mut f, mut st) = (Instant::now(), AdaptiveFec::default(), [0; 3]);
		f.observe_path(st, t);
		feed(&mut f, &mut t, &mut st, 8, [125, 1, 1]);
		let (p, b) = f.estimate();
		assert!((0.009..=0.016).contains(&p) && b <= 1.2);
		assert!(f.parity_shards(6, false, false, t) == 2 && f.parity_shards(16, false, false, t) == 3);
		assert!((5..=7).contains(&f.parity_shards(60, true, false, t)) && f.parity_shards(16, false, true, t) <= 2);
		assert_eq!(f.parity_shards(MAX_FEC_DATA + 1, true, false, t), 0);
		feed(&mut f, &mut t, &mut st, 8, [200, 3, 1]);
		assert!(
			f.stats.blackouts == 0 && f.estimate().1 >= 1.8 && (2..=4).contains(&f.parity_shards(12, false, false, t))
		);
		feed(&mut f, &mut t, &mut st, 18, [125, 0, 0]);
		assert!(f.parity_shards(16, false, false, t) == 0 && f.record_frame(18_000, 18_000, 16, 0) == 1.0);
	}

	#[test]
	fn ring_jumps_and_mid_bucket_handover_preserve_clean_loss_estimate() {
		let ms = Duration::from_millis;
		for (jump, extra) in [(4_000, 0), (500, 100)] {
			let (mut t, mut f, mut st) = (Instant::now(), AdaptiveFec::default(), [0; 3]);
			f.observe_path(st, t);
			for (n, d) in [(1, [100, 0, 0]), (1, [100, 8, 8]), (14, [100, 0, 0])] {
				feed(&mut f, &mut t, &mut st, n, d);
			}
			f.observe_path([st[0] + extra, st[1], st[2]], t + ms(jump));
			assert_eq!(f.estimate().0, 0.0);
		}
		let (t0, mut f) = (Instant::now(), AdaptiveFec::default());
		f.observe_path([0, 0, 0], t0);
		f.observe_path([25, 7, 1], t0 + ms(100));
		f.note_invalidation(t0 + ms(120));
		f.observe_path([100, 7, 1], t0 + ms(250));
		assert_eq!(f.stats.blackouts, 1);
		assert_eq!(f.estimate().0, 0.0);
		assert_eq!(f.parity_shards(12, false, false, t0 + ms(250)), 0);
	}
}
