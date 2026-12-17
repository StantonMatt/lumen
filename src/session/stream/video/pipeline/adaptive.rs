//! Adaptive CBR and pacing controller for constrained uplinks.

use std::time::{Duration, Instant};

const MEASURE_WINDOW: Duration = Duration::from_millis(250);

/// Capture reports ENet RTT or native forward delay, plus losses. The sender counts packetized frames,
/// including parity and headers, to estimate the wire cost per encoder bit.
pub(super) struct AdaptiveRate {
	max_wire_bps: u64,
	max_video_bps: u32,
	frame_interval: Duration,
	target_wire_bps: u64,
	min_rtt_ms: u32,
	next_min_rtt_ms: u32,
	min_rtt_at: Instant,
	forward_delay: bool,
	queue_delay_ms: u32,
	high_delay_since: Option<Instant>,
	last_cut_at: Option<Instant>,
	window_start: Instant,
	window_wire_bytes: u64,
	active_wire_bps: u64,
	wire_per_enc: f64,
	pace_until: Instant,
	drain_until: Instant,
}

impl AdaptiveRate {
	pub fn new(max_wire_bps: usize, max_video_bps: usize, fps: u32, now: Instant) -> Self {
		let max_video_bps = (max_video_bps as u64).clamp(1, u32::MAX as u64) as u32;
		let max_wire_bps = (max_wire_bps as u64).max(u64::from(max_video_bps));
		Self {
			max_wire_bps,
			max_video_bps,
			frame_interval: Duration::from_secs_f64(1.0 / f64::from(fps.max(1))),
			target_wire_bps: max_wire_bps,
			min_rtt_ms: u32::MAX,
			next_min_rtt_ms: u32::MAX,
			min_rtt_at: now,
			forward_delay: false,
			queue_delay_ms: 0,
			high_delay_since: None,
			last_cut_at: None,
			window_start: now,
			window_wire_bytes: 0,
			active_wire_bps: 0,
			wire_per_enc: (max_wire_bps as f64 / f64::from(max_video_bps)).clamp(0.85, 2.0),
			pace_until: now,
			drain_until: now,
		}
	}

	fn min_wire(&self) -> u64 {
		(self.max_wire_bps / 20)
			.clamp(500_000, 1_500_000)
			.min(self.max_wire_bps)
	}

	pub fn encoder_bps(&self) -> u32 {
		if self.target_wire_bps >= self.max_wire_bps {
			return self.max_video_bps;
		}
		let cap = u64::from(self.max_video_bps);
		let min_v = (self.min_wire() * 2 / 3).clamp(250_000.min(cap), cap);
		((self.target_wire_bps as f64 / self.wire_per_enc) as u64).clamp(min_v, cap) as u32
	}

	pub fn paced_backlog(&self, in_flight: usize, now: Instant) -> bool {
		(in_flight >= 2 && self.target_wire_bps < self.max_wire_bps)
			|| (in_flight >= 1 && self.pace_until > now + self.frame_interval)
	}

	// Sparse updates can restart the measurement window without filling the link.
	fn active(&self, now: Instant) -> bool {
		now.duration_since(self.window_start) <= 2 * MEASURE_WINDOW
			&& (self.active_wire_bps >= self.min_wire() || self.window_wire_bytes * 8 >= self.min_wire() / 4)
	}

	// Forward delay and RTT can measure the same queue. Count it only once.
	pub fn report_path(&mut self, rtt: u32, forward_queue: u32, now: Instant) {
		// Only native feedback includes forward delay. ENet RTT alone is too noisy for the early cut.
		self.forward_delay = true;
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
		// A stale ENet average is not a second observation of high delay.
		if sample_ms.is_some() && self.queue_delay_ms >= 25 && self.active(now) {
			let since = *self.high_delay_since.get_or_insert(now);
			let elapsed = now.duration_since(since);
			let growing = self.forward_delay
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
			_ => (0.82, false),
		};
		self.apply_cut(factor, congested, now, "frame-loss");
	}

	/// Account for actual encrypted wire bytes and return `(pace_bps, earliest_send)` when pacing applies.
	pub fn on_frame_packetized(&mut self, wire_bytes: usize, recovery: bool, now: Instant) -> Option<(u64, Instant)> {
		self.window_wire_bytes += wire_bytes as u64;
		let elapsed = now.duration_since(self.window_start);
		if elapsed >= MEASURE_WINDOW {
			let measured = (self.window_wire_bytes as f64 * 8.0 / elapsed.as_secs_f64()) as u64;
			let prev = self.active_wire_bps;
			self.active_wire_bps = if elapsed > 2 * MEASURE_WINDOW || measured < self.min_wire() {
				0
			} else if prev == 0 {
				measured
			} else {
				(prev + measured) / 2
			};
			let enc = self.encoder_bps();
			let quiet = self.last_cut_at.is_none_or(|t| now.duration_since(t) >= MEASURE_WINDOW);
			if measured > u64::from(enc) / 3 && quiet {
				let ratio = (measured as f64 / f64::from(enc.max(1))).clamp(0.85, 2.0);
				self.wire_per_enc = self.wire_per_enc * 0.75 + ratio * 0.25;
			}
			let (probe_delay, min_step) = if self.forward_delay {
				(10, 100_000)
			} else {
				(15, 200_000)
			};
			let probe_cooldown_elapsed = self
				.last_cut_at
				.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(750));
			if self.target_wire_bps < self.max_wire_bps
				&& probe_cooldown_elapsed
				&& self.high_delay_since.is_none()
				&& self.queue_delay_ms < probe_delay
				&& measured >= self.target_wire_bps * 78 / 100
			{
				let step = (self.target_wire_bps / 40).max(min_step);
				self.target_wire_bps = (self.target_wire_bps + step).min(self.max_wire_bps);
				let (w, m) = (self.target_wire_bps / 1000, measured / 1000);
				tracing::debug!("Adaptive probe: {w} kbps (measured {m})");
			}
			(self.window_start, self.window_wire_bytes) = (now, 0);
		}
		if !recovery && self.target_wire_bps >= self.max_wire_bps {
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
		let use_active = congested && self.active_wire_bps >= min_w;
		let anchor = if use_active {
			self.target_wire_bps.min(self.active_wire_bps)
		} else {
			self.target_wire_bps
		};
		self.target_wire_bps = ((anchor as f64 * factor) as u64).clamp(min_w, self.max_wire_bps);
		(self.last_cut_at, self.high_delay_since) = (Some(now), None);
		if self.queue_delay_ms >= 30 {
			let pause = Duration::from_millis(u64::from((self.queue_delay_ms / 2).min(50)));
			self.drain_until = self.drain_until.max(now + pause);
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
			let mut s = AdaptiveRate::new(20_000_000, 16_000_000, 60, t0);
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
				assert_eq!(s.encoder_bps() < 16_000_000, native && dt == 660);
			}
		}
	}
}
