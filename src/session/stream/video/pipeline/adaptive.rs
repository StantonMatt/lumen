//! Adaptive CBR and pacing controller for constrained uplinks.

use std::time::{Duration, Instant};

const MEASURE_WINDOW: Duration = Duration::from_millis(250);

/// Capture reports ENet RTT or native forward delay, plus losses. The sender counts packetized frames,
/// including parity and headers, to estimate the wire cost per encoder bit.
pub(super) struct AdaptiveRate {
	native: bool,
	max_wire_bps: u64,
	max_video_bps: u32,
	frame_interval: Duration,
	initial_wire_bps: u64,
	target_wire_bps: u64,
	min_rtt_ms: u32,
	next_min_rtt_ms: u32,
	min_rtt_at: Instant,
	queue_delay_ms: u32,
	high_delay_since: Option<Instant>,
	last_cut_at: Option<Instant>,
	last_cut_congested: bool,
	ceiling: Option<(u64, Instant)>,
	clean_probes: u32,
	window_start: Instant,
	window_active: (u64, u32, u32), // (nonrec_wire_bytes, frames, clipped)
	window_qdelay: (u32, u32, u32), // (start, min, peak)
	window_wire_bytes: u64,
	active_wire_bps: u64,
	delivery_wire_bps: u64,
	wire_per_enc: f64,
	pace_until: Instant,
	drain_until: Instant,
}

impl AdaptiveRate {
	pub fn new(max_wire_bps: usize, max_video_bps: usize, fps: u32, now: Instant) -> Self {
		let max_video_bps = (max_video_bps as u64).clamp(1, u32::MAX as u64) as u32;
		let max_wire_bps = (max_wire_bps as u64).max(u64::from(max_video_bps));
		Self {
			native: false,
			max_wire_bps,
			max_video_bps,
			frame_interval: Duration::from_secs_f64(1.0 / f64::from(fps.max(1))),
			initial_wire_bps: max_wire_bps,
			target_wire_bps: max_wire_bps,
			min_rtt_ms: u32::MAX,
			next_min_rtt_ms: u32::MAX,
			min_rtt_at: now,
			queue_delay_ms: 0,
			high_delay_since: None,
			last_cut_at: None,
			last_cut_congested: false,
			ceiling: None,
			clean_probes: 0,
			window_start: now,
			window_active: (0, 0, 0),
			window_qdelay: (0, 0, 0),
			window_wire_bytes: 0,
			active_wire_bps: 0,
			delivery_wire_bps: 0,
			wire_per_enc: (max_wire_bps as f64 / f64::from(max_video_bps)).clamp(0.85, 2.0),
			pace_until: now,
			drain_until: now,
		}
	}

	pub fn new_native(max_wire: usize, max_video: usize, fps: u32, now: Instant) -> Self {
		let mut rate = Self::new(max_wire, max_video, fps, now);
		rate.native = true;
		rate.initial_wire_bps = rate.max_wire_bps.min(5_000_000);
		rate.target_wire_bps = rate.initial_wire_bps;
		rate
	}

	fn min_wire(&self) -> u64 {
		let floor = if self.native {
			500_000
		} else {
			(self.max_wire_bps / 20).clamp(500_000, 1_500_000)
		};
		floor.min(self.max_wire_bps)
	}

	pub fn snapshot(&self) -> (u64, u64, u32) {
		(self.target_wire_bps, self.delivery_wire_bps, self.queue_delay_ms)
	}

	pub fn encoder_bps(&self) -> u32 {
		if self.target_wire_bps >= self.max_wire_bps {
			return self.max_video_bps;
		}
		self.clamp_video((self.target_wire_bps as f64 / self.wire_per_enc) as u64)
	}

	fn clamp_video(&self, bps: u64) -> u32 {
		let cap = u64::from(self.max_video_bps);
		bps.clamp((self.min_wire() * 2 / 3).clamp(250_000.min(cap), cap), cap) as u32
	}

	/// Per-frame encoder target; native streams lower quality transiently under pressure instead of coalescing.
	pub fn frame_encoder_bps(&self, in_flight: usize, now: Instant) -> u32 {
		let base = u64::from(self.encoder_bps());
		if !self.native {
			return base as u32;
		}
		let debt = self.pace_until.saturating_duration_since(now);
		let pct = if now < self.drain_until {
			65
		} else if debt > self.frame_interval * 3 / 2 {
			(self.frame_interval.as_secs_f64() / debt.as_secs_f64() * 100.0).clamp(60.0, 85.0) as u64
		} else if in_flight >= 2 || self.queue_delay_ms >= 25 {
			80
		} else {
			100
		};
		self.clamp_video(base * pct / 100)
	}

	pub fn paced_backlog(&self, in_flight: usize, now: Instant) -> bool {
		if self.native {
			return in_flight >= 2
				&& (self.queue_delay_ms >= 35
					|| now < self.drain_until
					|| self.pace_until > now + self.frame_interval * 3);
		}
		(in_flight >= 2 && self.target_wire_bps < self.max_wire_bps)
			|| (in_flight >= 1 && self.pace_until > now + self.frame_interval)
	}

	pub fn congested_burst(&self, now: Instant) -> bool {
		self.queue_delay_ms >= 20 || now < self.drain_until
	}

	// Sparse updates can restart the measurement window without filling the link.
	fn active(&self, now: Instant) -> bool {
		now.duration_since(self.window_start) <= 2 * MEASURE_WINDOW
			&& (self.active_wire_bps >= self.min_wire() || self.window_wire_bytes * 8 >= self.min_wire() / 4)
	}

	// Forward delay and RTT can measure the same queue. Count it only once.
	pub fn report_path(&mut self, rtt: u32, forward_queue: u32, now: Instant) {
		let forward = self.min_rtt_ms.min(rtt).saturating_add(forward_queue);
		self.report_rtt(Some(rtt.max(forward)), rtt, now);
	}

	pub fn report_rtt(&mut self, sample_ms: Option<u32>, smoothed_ms: u32, now: Instant) {
		let base = smoothed_ms.max(1);
		if now.duration_since(self.min_rtt_at) >= Duration::from_secs(30) {
			(self.min_rtt_ms, self.next_min_rtt_ms, self.min_rtt_at) = (self.next_min_rtt_ms.min(base), base, now);
		} else {
			self.next_min_rtt_ms = self.next_min_rtt_ms.min(base);
		}
		self.min_rtt_ms = self.min_rtt_ms.min(base);
		let prev_delay = self.queue_delay_ms;
		self.queue_delay_ms = sample_ms.unwrap_or(base).saturating_sub(self.min_rtt_ms);
		self.window_qdelay.1 = self.window_qdelay.1.min(self.queue_delay_ms);
		self.window_qdelay.2 = self.window_qdelay.2.max(self.queue_delay_ms);
		// A stale ENet average is not a second observation of high delay.
		if sample_ms.is_some() && self.queue_delay_ms >= 25 && self.active(now) {
			let since = *self.high_delay_since.get_or_insert(now);
			let elapsed = now.duration_since(since);
			// ENet RTT alone is too noisy for the early cut.
			let growing = self.native
				&& self.queue_delay_ms >= 45
				&& self.queue_delay_ms > prev_delay
				&& elapsed >= Duration::from_millis(60);
			if elapsed >= Duration::from_millis(180) || growing {
				let factor = match self.queue_delay_ms {
					60.. => 0.50,
					_ if growing => 0.55,
					_ => 0.72,
				};
				self.apply_cut(factor, true, now, "sustained-rtt");
			}
		} else {
			self.high_delay_since = None;
		}
	}

	pub fn report_frame_loss(&mut self, now: Instant) {
		if !self.active(now) {
			return;
		}
		let (factor, congested) = match self.queue_delay_ms {
			60.. => (0.45, true),
			15.. => (0.55, true),
			_ if self.native => (0.85, false),
			_ => (0.82, false),
		};
		self.apply_cut(factor, congested, now, "frame-loss");
	}

	fn measure(&mut self, elapsed: Duration, now: Instant) {
		let bits = self.window_wire_bytes as f64 * 8.0;
		let measured = (bits / elapsed.as_secs_f64()) as u64;
		let active = elapsed <= 2 * MEASURE_WINDOW && measured >= self.min_wire();
		self.active_wire_bps = match (active, self.active_wire_bps) {
			(false, _) => 0,
			(true, 0) => measured,
			(true, prev) => (prev + measured) / 2,
		};
		let encoder = u64::from(self.encoder_bps());
		let quiet = self.last_cut_at.is_none_or(|t| now.duration_since(t) >= MEASURE_WINDOW);
		if measured > encoder / 3 && quiet && (!self.native || self.pace_until <= now + self.frame_interval) {
			// An easy frame can undershoot CBR. Don't treat that as a reduction in packet overhead.
			let floor = if self.native {
				self.max_wire_bps as f64 / f64::from(self.max_video_bps)
			} else {
				0.85
			};
			let ratio = (measured as f64 / encoder as f64).clamp(floor.min(2.0), 2.0);
			self.wire_per_enc = self.wire_per_enc * 0.75 + ratio * 0.25;
		}
		let target = self.target_wire_bps;
		let cooldown = if self.native && !self.last_cut_congested {
			500
		} else {
			750
		};
		let probe_cooldown_elapsed = self
			.last_cut_at
			.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(cooldown));
		if !self.native {
			if target < self.max_wire_bps
				&& probe_cooldown_elapsed
				&& self.high_delay_since.is_none()
				&& self.queue_delay_ms < 15
				&& measured >= target * 78 / 100
			{
				self.target_wire_bps = (target + (target / 40).max(200_000)).min(self.max_wire_bps);
				tracing::debug!(
					"Adaptive probe: {} kbps (measured {})",
					self.target_wire_bps / 1000,
					measured / 1000
				);
			}
			return;
		}

		let (start, min, peak) = self.window_qdelay;
		let queue = self.queue_delay_ms;
		let growth = f64::from(queue.saturating_sub(start)) / 1000.0;
		self.delivery_wire_bps = if active {
			(bits / (elapsed.as_secs_f64() + growth)) as u64
		} else {
			0
		};
		let initial = self.initial_wire_bps;
		// Trim a standing or rising queue before the larger congestion cut kicks in.
		if active
			&& probe_cooldown_elapsed
			&& target > initial
			&& ((min >= 10 && peak >= 14) || (queue >= 15 && peak >= 18 && queue > start))
		{
			let anchor = target.min(self.delivery_wire_bps.max(self.min_wire()));
			self.target_wire_bps = (anchor * 88 / 100).max(self.min_wire());
			self.ceiling = (anchor > initial).then_some((anchor, now));
			(self.last_cut_at, self.last_cut_congested, self.clean_probes) = (Some(now), true, 0);
			tracing::debug!("Adaptive trim: {} kbps (min {min} ms)", self.target_wire_bps / 1000);
			return;
		}
		if queue >= 10 || peak >= 15 {
			self.clean_probes = 0;
			return;
		}
		if target >= self.max_wire_bps || !probe_cooldown_elapsed || self.high_delay_since.is_some() {
			return;
		}

		// Count active frames separately so a pause between short animations doesn't
		// dilute their demand. Require repeated near-budget frames before going above the initial rate.
		let (bytes, frames, clipped) = self.window_active;
		let frame_bps = if frames >= 6 {
			(bytes as f64 * 8.0 / (f64::from(frames) * self.frame_interval.as_secs_f64())) as u64
		} else {
			0
		};
		let demand = measured.max(frame_bps);
		let threshold = if target <= initial { 108 } else { 86 };
		let limited = frames >= 6 && clipped * 5 >= frames * 2 && frame_bps >= encoder * threshold / 100;
		if !(limited || (target < initial && active && demand >= encoder / 2)) {
			return;
		}
		self.clean_probes = self.clean_probes.saturating_add(1);
		let cap = self
			.ceiling
			.filter(|(_, at)| now.duration_since(*at) < Duration::from_secs(6))
			.map(|(bps, _)| bps);
		let clean = queue < 6 && peak < 10;
		let near = cap.is_some_and(|bps| target > initial && target >= bps * 88 / 100);
		if (target == initial && self.clean_probes < 2) || (near && (!clean || !self.clean_probes.is_multiple_of(2))) {
			return;
		}
		let fast = clean
			&& cap.is_none_or(|bps| target < bps * 70 / 100)
			&& (!self.last_cut_congested || limited)
			&& self.clean_probes >= if self.last_cut_congested { 4 } else { 2 };
		let step = if fast {
			(target / 8).max(250_000)
		} else {
			(target / 40).max(100_000)
		};
		let limit = if limited { self.max_wire_bps } else { initial };
		self.target_wire_bps = (target + step).min(limit);
		if !limited && self.target_wire_bps == initial {
			self.clean_probes = 0;
		}
		tracing::debug!(
			"Adaptive probe: {} kbps (demand {})",
			self.target_wire_bps / 1000,
			demand / 1000
		);
	}

	/// Account for packetized bytes and return the pacing rate and earliest send time.
	pub fn on_frame_packetized(&mut self, wire_bytes: usize, recovery: bool, now: Instant) -> Option<(u64, Instant)> {
		self.window_wire_bytes += wire_bytes as u64;
		if self.native && !recovery {
			let budget = (f64::from(self.encoder_bps()) * self.frame_interval.as_secs_f64() / 8.0) as u64;
			let (bytes, frames, clipped) = &mut self.window_active;
			*bytes += wire_bytes as u64;
			*frames += 1;
			*clipped += u32::from(wire_bytes as u64 >= budget * 95 / 100);
		}
		let elapsed = now.duration_since(self.window_start);
		if elapsed >= MEASURE_WINDOW {
			self.measure(elapsed, now);
			(self.window_start, self.window_active, self.window_wire_bytes) = (now, (0, 0, 0), 0);
			self.window_qdelay = (self.queue_delay_ms, self.queue_delay_ms, self.queue_delay_ms);
		}
		if !self.native && !recovery && self.target_wire_bps >= self.max_wire_bps {
			return None;
		}
		let draining = self
			.last_cut_at
			.is_some_and(|t| now.duration_since(t) < Duration::from_millis(200))
			&& self.queue_delay_ms >= 40;
		let pct = if draining {
			90
		} else if recovery || self.queue_delay_ms >= 15 {
			100
		} else {
			118
		};
		let bps = (self.target_wire_bps.saturating_mul(pct) / 100).max(self.min_wire());
		let earliest = self.drain_until.max(now);
		let send_time = Duration::from_secs_f64((wire_bytes as f64 * 8.0) / bps as f64);
		self.pace_until = (self.pace_until.max(earliest) + send_time).min(now + Duration::from_millis(120));
		Some((bps, earliest))
	}

	fn apply_cut(&mut self, factor: f64, congested: bool, now: Instant, reason: &'static str) {
		let cooldown = Duration::from_millis((u64::from(self.min_rtt_ms.min(80)) * 3).clamp(140, 240));
		if self.last_cut_at.is_some_and(|t| now.duration_since(t) < cooldown) {
			return;
		}
		let min_w = self.min_wire();
		let rate = if self.native {
			self.delivery_wire_bps
		} else {
			self.active_wire_bps
		};
		let mut anchor = self.target_wire_bps;
		if congested && rate >= min_w {
			anchor = anchor.min(rate);
		}
		self.target_wire_bps = ((anchor as f64 * factor) as u64).clamp(min_w, self.max_wire_bps);
		(self.last_cut_at, self.high_delay_since) = (Some(now), None);
		(self.last_cut_congested, self.clean_probes) = (congested, 0);
		if self.native && congested && anchor > self.initial_wire_bps {
			self.ceiling = Some((anchor, now));
		}
		if self.queue_delay_ms >= 30 {
			self.drain_until = self
				.drain_until
				.max(now + Duration::from_millis(u64::from((self.queue_delay_ms / 2).min(50))));
		}
		let (w, e, q) = (
			self.target_wire_bps / 1000,
			self.encoder_bps() / 1000,
			self.queue_delay_ms,
		);
		tracing::debug!("Adaptive cut ({reason}): {w} kbps (enc {e}, qdelay {q} ms)");
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn wifi_spike_and_ceiling_pframes_stay_unpaced_while_recovery_paces() {
		let t0 = Instant::now();
		let mut s = AdaptiveRate::new(40_000_000, 31_500_000, 60, t0);
		assert!(s.on_frame_packetized(128_000, true, t0).is_some());
		assert!(s.paced_backlog(1, t0 + Duration::from_millis(1)));
		assert!(
			s.on_frame_packetized(40_000, false, t0 + Duration::from_millis(16))
				.is_none()
		);
		for (ms, dt) in [(36, 0), (155, 50), (105, 150), (38, 200)] {
			s.report_rtt(Some(ms), ms.min(45), t0 + Duration::from_millis(dt));
		}
		s.report_rtt(Some(236), 61, t0 + Duration::from_millis(250));
		s.report_rtt(None, 61, t0 + Duration::from_millis(450));
		assert_eq!(s.encoder_bps(), 31_500_000);
		assert!(
			s.on_frame_packetized(40_000, false, t0 + Duration::from_millis(460))
				.is_none()
		);
	}

	#[test]
	fn sustained_delay_loss_drain_probe_and_idle_coalesce_behave() {
		let t0 = Instant::now();
		let mut s = AdaptiveRate::new(40_000_000, 31_500_000, 60, t0);
		s.report_rtt(Some(36), 36, t0);
		for i in 1..=20 {
			s.on_frame_packetized(65_000, false, t0 + Duration::from_millis(i * 16));
		}
		s.report_rtt(Some(90), 44, t0 + Duration::from_millis(400));
		s.report_rtt(Some(120), 54, t0 + Duration::from_millis(600));
		let after_delay = s.encoder_bps();
		assert!(after_delay < 31_500_000);
		let (_, earliest) = s
			.on_frame_packetized(20_000, true, t0 + Duration::from_millis(610))
			.unwrap();
		assert!(earliest > t0 + Duration::from_millis(610));
		s.report_frame_loss(t0 + Duration::from_millis(850));
		let after_loss = s.encoder_bps();
		assert!(after_loss < after_delay);
		// Multi-ACK downward reconstruction undershoot must not poison min_rtt_ms.
		s.report_rtt(Some(10), 48, t0 + Duration::from_millis(950));
		s.report_rtt(Some(36), 36, t0 + Duration::from_millis(1_100));
		// A lasting RTT increase with no video in flight is not evidence of uplink pressure.
		s.report_rtt(Some(100), 45, t0 + Duration::from_millis(1_400));
		s.report_rtt(Some(100), 55, t0 + Duration::from_millis(1_650));
		s.report_rtt(Some(36), 41, t0 + Duration::from_millis(1_850));
		for sec in 2..=5 {
			let now = t0 + Duration::from_secs(sec);
			s.on_frame_packetized(2_000, false, now);
			s.report_rtt(Some(100), 44, now + Duration::from_millis(50));
			s.report_rtt(Some(100), 51, now + Duration::from_millis(250));
			s.report_frame_loss(now + Duration::from_millis(300));
			s.report_rtt(Some(36), 41, now + Duration::from_millis(350));
		}
		assert_eq!(s.encoder_bps(), after_loss);
		let mut t = t0 + Duration::from_secs(6);
		for _ in 0..200 {
			s.on_frame_packetized((s.encoder_bps() as usize / 8 / 60).max(5_000), false, t);
			t += Duration::from_millis(16);
		}
		assert!(s.encoder_bps() > after_loss && s.encoder_bps() <= 31_500_000);
		assert!(s.on_frame_packetized(60_000, true, t).is_some());
		assert!(s.paced_backlog(1, t + Duration::from_millis(5)));
	}

	#[test]
	fn early_cut_requires_native_feedback_and_a_rising_queue() {
		let t0 = Instant::now();
		for native in [false, true] {
			let mut s = if native {
				AdaptiveRate::new_native(5_000_000, 4_000_000, 60, t0)
			} else {
				AdaptiveRate::new(5_000_000, 4_000_000, 60, t0)
			};
			s.report_rtt(Some(36), 36, t0);
			for i in 1..=20 {
				s.on_frame_packetized(40_000, false, t0 + Duration::from_millis(i * 16));
			}
			for (ms, dt) in [(160, 400), (130, 460), (105, 520), (36, 560), (80, 600), (92, 660)] {
				let now = t0 + Duration::from_millis(dt);
				if native {
					s.report_path(36, ms - 36, now);
				} else {
					s.report_rtt(Some(ms), 40, now);
				}
				assert_eq!(s.encoder_bps() < 4_000_000, native && dt == 660);
			}
		}
	}

	#[test]
	fn native_auto_ramps_under_demand_ignores_app_limited_and_scales_per_frame() {
		let t0 = Instant::now();
		let mut s = AdaptiveRate::new_native(20_000_000, 16_000_000, 60, t0);
		s.report_path(38, 0, t0);
		// Sparse updates and 60 Hz app-limited scroll must hold at 5M/4M with no wire_per_enc drift.
		let mut t = t0;
		for _ in 0..20 {
			t += Duration::from_millis(100);
			s.on_frame_packetized(2_000, false, t);
		}
		assert_eq!(s.snapshot(), (5_000_000, 0, 0));
		for _ in 0..120 {
			t += Duration::from_millis(16);
			s.on_frame_packetized(6_500, false, t);
		}
		assert_eq!((s.snapshot().0, s.encoder_bps()), (5_000_000, 4_000_000));
		// After congestion cut, app-limited scroll recovers back to 5M baseline and stops there.
		s.report_path(38, 50, t + Duration::from_millis(10));
		s.report_path(38, 70, t + Duration::from_millis(80));
		assert!(s.snapshot().0 < 5_000_000);
		t += Duration::from_millis(900);
		s.report_path(38, 0, t);
		for _ in 0..700 {
			t += Duration::from_millis(16);
			s.on_frame_packetized((s.encoder_bps() as usize / 8 / 60 * 70 / 100).max(1_500), false, t);
		}
		assert_eq!(s.snapshot().0, 5_000_000);
		// Bursty clipping demand across 350 ms pauses breaks above 5M and ramps while keeping cadence open.
		for _ in 0..12 {
			t += Duration::from_millis(350);
			for _ in 0..18 {
				t += Duration::from_millis(16);
				s.on_frame_packetized((s.encoder_bps() as usize / 8 / 60 * 115 / 100).max(10_000), false, t);
			}
		}
		assert!(s.snapshot().0 > 12_000_000, "target={}", s.snapshot().0);
		assert!(s.snapshot().1 >= 5_000_000);
		// Persistent standing queue trims gently and keeps probing cautious near the ceiling.
		let before_trim = s.snapshot().0;
		for _ in 0..34 {
			t += Duration::from_millis(16);
			s.report_path(38, 18, t);
			s.on_frame_packetized(30_000, false, t);
		}
		assert!(s.snapshot().0 < before_trim && s.snapshot().0 > before_trim / 2);
		// Oversized burst lowers per-frame quality instead of coalescing at in_flight=1.
		s.on_frame_packetized(80_000, false, t + Duration::from_millis(1));
		assert!(s.frame_encoder_bps(1, t + Duration::from_millis(2)) < s.encoder_bps());
		assert!(!s.paced_backlog(1, t + Duration::from_millis(2)));
		// Sustained congestion cuts and enables backlog gating down to the 500 kbps floor.
		s.report_path(38, 50, t + Duration::from_millis(300));
		s.report_path(38, 70, t + Duration::from_millis(370));
		assert!(s.paced_backlog(2, t + Duration::from_millis(375)));
		assert_eq!(s.min_wire(), 500_000);
	}
}
