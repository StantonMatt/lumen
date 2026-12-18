//! Adaptive CBR and pacing controller for constrained uplinks.

use std::time::{Duration, Instant};

use super::fec::{AdaptiveFec, FecTelemetry};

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
		}
	}

	pub fn new_native(max_wire: usize, max_video: usize, fps: u32, now: Instant) -> Self {
		let mut rate = Self::new(max_wire, max_video, fps, now);
		rate.native = true;
		rate.initial_wire_bps = rate.max_wire_bps.min(5_500_000);
		rate.target_wire_bps = rate.initial_wire_bps;
		rate
	}

	fn min_wire(&self) -> u64 {
		let m = (self.max_wire_bps / 20).clamp(500_000, 1_500_000);
		if self.native { 500_000 } else { m }.min(self.max_wire_bps)
	}

	pub fn snapshot(&self) -> (u64, u64, u32) {
		(self.target_wire_bps, self.delivery_wire_bps, self.queue_delay_ms)
	}

	fn native_wire_floor(&self) -> f64 {
		((self.max_wire_bps as f64 / f64::from(self.max_video_bps)).clamp(1.18, 1.28) * self.fec_ratio).min(2.2)
	}

	pub fn encoder_bps(&self) -> u32 {
		if self.target_wire_bps >= self.max_wire_bps && self.fec_ratio <= 1.01 {
			return self.max_video_bps;
		}
		let floor = if self.native { self.native_wire_floor() } else { 0.85 };
		let ceil = if self.native { 2.2 } else { 2.0 };
		self.clamp_video((self.target_wire_bps as f64 / self.wire_per_enc.max(floor).min(ceil)) as u64)
	}

	/// Spare-capacity wire rate for static refinement/burst, decaying stale queue once quiet.
	fn refine_wire_bps(&self, now: Instant, max_q: u32) -> Option<u64> {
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
		if !self.native || now < self.drain_until || q >= max_q {
			return None;
		}
		let mult = match (q, self.fec_ratio <= 1.01, self.min_rtt_ms <= 8) {
			(0..=6, true, true) => 350,
			(0..=6, true, false) => 240,
			(0..=12, _, _) => 180,
			_ => 125,
		};
		Some((self.target_wire_bps.saturating_mul(mult) / 100).min(self.max_wire_bps))
	}

	pub fn refine_encoder_bps(&self, now: Instant) -> Option<u32> {
		let enc = (self.refine_wire_bps(now, 28)? as f64 * 3.0 / self.native_wire_floor()) as u64;
		let max_v = u64::from(self.max_video_bps);
		Some(enc.clamp(u64::from(self.encoder_bps()), max_v.max(32_000_000.min(max_v * 2))) as u32)
	}

	pub fn pace_wait(&self, now: Instant) -> Duration {
		self.pace_until.saturating_duration_since(now)
	}

	/// Bounded first-frame idle-resume burst (<=4x normal frame and <=18 ms extra pacing).
	pub fn idle_burst_bps(&self, now: Instant) -> Option<u32> {
		if now < self.burst_cooldown {
			return None;
		}
		let data = (8_400.0 + self.refine_wire_bps(now, 18)? as f64 * 0.018 / 8.0) / self.native_wire_floor();
		let bps = (data * 8.0 / self.frame_interval.as_secs_f64()) as u64;
		let (normal, max_v) = (u64::from(self.encoder_bps()), u64::from(self.max_video_bps));
		let cap = (normal * 4).min(max_v.max(32_000_000.min(max_v * 2)));
		(bps > normal * 5 / 4).then_some(bps.min(cap) as u32)
	}

	/// Consume cooldown only when the frame actually needed the burst (skip small edits).
	pub fn consume_idle_burst(&mut self, bytes: usize, now: Instant) -> bool {
		let used = bytes * 2 > (f64::from(self.encoder_bps()) * self.frame_interval.as_secs_f64() / 8.0) as usize * 3;
		if used {
			self.burst_cooldown = now + Duration::from_millis(400);
		}
		used
	}

	pub fn plan_native_frame(
		&mut self,
		(data_shards, data_wire): (usize, usize),
		total_wire: impl Fn(usize) -> usize,
		(recovery, refine): (bool, bool),
		path: [u64; 3], // [sent, lost, cong]
		now: Instant,
	) -> (usize, usize, Option<(u64, Instant)>) {
		self.recover(now);
		self.fec.observe_path(path, now);
		let draining = now < self.drain_until || self.fresh_qdelay(now) >= 35;
		let wanted = if self.peer_fec {
			self.fec.parity_shards(data_shards, recovery, draining, now)
		} else {
			0
		};
		// Count whole shards against sustained capacity. Pacing alone permits a short burst.
		let cap_bps = if refine {
			self.refine_wire_bps(now, 28).unwrap_or(self.target_wire_bps)
		} else {
			self.target_wire_bps
		};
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
		self.wire_at = (self.wire_at.max(now) + cost(bytes)).min(now + limit);
		self.fec_ratio = self.fec.record_frame(data_wire, bytes, data_shards, parity);
		let plan = self.on_frame_packetized_fec(bytes, data_wire, (recovery, refine), now);
		(parity, bytes, plan)
	}

	pub fn note_headroom_waits(&mut self, waits: u16) {
		self.fec.stats.headroom_waits += u64::from(waits);
	}

	pub fn note_invalidation(&mut self, now: Instant, covered: bool) {
		if !self.native {
			return;
		}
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

	pub fn fec_telemetry(&self) -> (FecTelemetry, f64) {
		(self.fec.stats, self.fec_ratio)
	}

	fn clamp_video(&self, bps: u64) -> u32 {
		let cap = u64::from(self.max_video_bps);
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
		let Some((cut_at, base)) = self.last_cut.filter(|_| self.native) else {
			return;
		};
		let (goal, elapsed) = (self.initial_wire_bps, now.duration_since(cut_at));
		if self.target_wire_bps >= goal
			|| elapsed <= Duration::from_millis(500)
			|| (self.active(now) && self.active_wire_bps >= u64::from(self.encoder_bps()) / 2)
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

	/// Per-frame encoder target; native streams lower quality transiently under pressure instead of coalescing.
	pub fn frame_encoder_bps(&self, in_flight: usize, now: Instant) -> u32 {
		let base = u64::from(self.encoder_bps());
		if !self.native {
			return base as u32;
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
		if self.native {
			return (in_flight >= 1 && now < self.drain_until)
				|| (in_flight >= 2
					&& (self.fresh_qdelay(now) >= 35 || self.pace_until > now + self.frame_interval * 2));
		}
		(in_flight >= 2 && self.target_wire_bps < self.max_wire_bps)
			|| (in_flight >= 1 && self.pace_until > now + self.frame_interval)
	}

	pub fn congested_burst(&self, now: Instant) -> bool {
		self.fresh_qdelay(now) >= 14 || now < self.drain_until
	}

	// Sparse updates can restart the measurement window without filling the link.
	fn active(&self, now: Instant) -> bool {
		let floor = if self.native { 200_000 } else { self.min_wire() };
		now.duration_since(self.window_start) <= 2 * MEASURE_WINDOW
			&& (self.active_wire_bps >= floor || self.window_wire_bytes * 8 >= floor / 4)
	}

	// Native forward queue isolates uplink congestion from reverse-path RTT jitter.
	pub fn report_path(&mut self, rtt: u32, forward_queue: u32, now: Instant) {
		self.report_rtt(Some(forward_queue), rtt, now);
		self.recover(now);
	}

	pub fn report_rtt(&mut self, sample_ms: Option<u32>, smoothed_ms: u32, now: Instant) {
		let base = smoothed_ms.max(1);
		if now.duration_since(self.min_rtt_at) >= Duration::from_secs(30) {
			(self.min_rtt_ms, self.next_min_rtt_ms, self.min_rtt_at) = (self.next_min_rtt_ms.min(base), base, now);
		} else {
			self.next_min_rtt_ms = self.next_min_rtt_ms.min(base);
		}
		self.min_rtt_ms = self.min_rtt_ms.min(base);
		self.last_path_at = now;
		let (prev, raw) = (self.queue_delay_ms, sample_ms.unwrap_or(base));
		let q = if self.native {
			raw
		} else {
			raw.saturating_sub(self.min_rtt_ms)
		};
		self.queue_delay_ms = q;
		self.window_qdelay.1 = self.window_qdelay.1.min(q);
		let (floor, hold_ms, grow_q, grow_ms) = match (self.native, self.filling_target) {
			(false, _) => (25, 180, 0, 0),
			(true, true) => (25, 200, 30, 15),
			(true, false) => (35, 240, 50, 60),
		};
		// A stale ENet average is not a second observation of high delay.
		if sample_ms.is_some() && q >= floor && self.active(now) {
			let (since, start) = *self.high_delay.get_or_insert((now, q));
			let held = now.duration_since(since);
			let growing = self.native
				&& held >= Duration::from_millis(grow_ms)
				&& ((q >= grow_q && q >= start + 10 && q > prev) || (self.filling_target && q >= 42 && q >= start));
			let draining = self.native && q + 10 < start;
			if (held >= Duration::from_millis(hold_ms) && !draining) || growing {
				let (factor, reason) = match (self.native, growing) {
					(false, _) => (if q >= 60 { 0.50 } else { 0.72 }, "sustained-rtt"),
					(true, true) => (0.50, "growing-queue"),
					_ => (if q >= 60 { 0.50 } else { 0.72 }, "sustained-queue"),
				};
				self.apply_cut(factor, true, now, reason);
			}
		} else {
			self.high_delay = None;
		}
	}

	pub fn report_frame_loss(&mut self, now: Instant) {
		if !self.active(now) {
			return;
		}
		let (factor, congested, reason) = if self.native {
			if now.duration_since(self.loss_burst.0) > Duration::from_millis(500) {
				self.loss_burst = (now, 0);
			}
			self.loss_burst.1 += 1;
			let held = self
				.high_delay
				.is_some_and(|(s, _)| now.duration_since(s) >= Duration::from_millis(100));
			match (self.fresh_qdelay(now), held, self.loss_burst.1) {
				(60.., _, _) => (0.50, true, "loss-high-queue"),
				(35.., true, _) => (0.65, true, "loss-sustained-queue"),
				(_, _, 5..) => (0.85, false, "loss-cluster"),
				_ => return,
			}
		} else {
			match self.queue_delay_ms {
				60.. => (0.45, true, "frame-loss"),
				15.. => (0.55, true, "frame-loss"),
				_ => (0.82, false, "frame-loss"),
			}
		};
		self.apply_cut(factor, congested, now, reason);
	}

	fn measure(&mut self, elapsed: Duration, now: Instant) {
		let bits = self.window_wire_bytes as f64 * 8.0;
		let measured = (bits / elapsed.as_secs_f64()) as u64;
		let active = elapsed <= 2 * MEASURE_WINDOW && measured >= if self.native { 200_000 } else { self.min_wire() };
		self.active_wire_bps = match (active, self.active_wire_bps) {
			(false, _) => 0,
			(true, 0) => measured,
			(true, prev) => (prev + measured) / 2,
		};
		let encoder = u64::from(self.encoder_bps());
		let since_cut = self.last_cut.map(|(t, _)| now.duration_since(t));
		if measured > encoder / 3
			&& !self.window_refined
			&& since_cut.is_none_or(|d| d >= MEASURE_WINDOW)
			&& (!self.native || self.pace_until <= now + self.frame_interval)
		{
			// An easy frame can undershoot CBR. Don't treat that as a reduction in packet overhead.
			let floor = if self.native { self.native_wire_floor() } else { 0.85 };
			let ratio = (measured as f64 / encoder as f64).clamp(floor, if self.native { 2.2 } else { 2.0 });
			self.wire_per_enc = self.wire_per_enc * 0.75 + ratio * 0.25;
		}
		let target = self.target_wire_bps;
		let probe_ok = since_cut.is_none_or(|d| d >= Duration::from_millis(if self.native { 500 } else { 750 }));
		if !self.native {
			let can_probe = target < self.max_wire_bps && probe_ok && self.high_delay.is_none();
			if can_probe && self.queue_delay_ms < 15 && measured >= target * 78 / 100 {
				let next = (target + (target / 40).max(200_000)).min(self.max_wire_bps);
				self.target_wire_bps = next;
				tracing::debug!("Adaptive probe: {} kbps (measured {})", next / 1000, measured / 1000);
			}
			return;
		}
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
	pub fn on_frame_packetized(&mut self, wire_bytes: usize, recovery: bool, now: Instant) -> Option<(u64, Instant)> {
		self.recover(now);
		self.on_frame_packetized_fec(wire_bytes, wire_bytes, (recovery, false), now)
	}

	/// Account for full wire bytes (including parity) in throughput/pacing, while measuring
	/// encoder demand against data-only wire bytes so FEC overhead never spoofs clipping.
	fn on_frame_packetized_fec(
		&mut self,
		wire_bytes: usize,
		data_wire_bytes: usize,
		(recovery, refine): (bool, bool),
		now: Instant,
	) -> Option<(u64, Instant)> {
		self.window_wire_bytes += wire_bytes as u64;
		self.window_refined |= refine;
		if self.native && !recovery && !refine {
			let budget = (f64::from(self.encoder_bps()) * self.frame_interval.as_secs_f64() / 8.0) as u64;
			let (bytes, frames, clipped) = &mut self.window_active;
			*bytes += data_wire_bytes as u64;
			*frames += 1;
			*clipped += u32::from(data_wire_bytes as u64 >= budget * 95 / 100);
		}
		let elapsed = now.duration_since(self.window_start);
		if elapsed >= MEASURE_WINDOW {
			self.measure(elapsed, now);
			(self.window_start, self.window_active, self.window_wire_bytes) = (now, (0, 0, 0), 0);
			self.window_refined = false;
			self.window_qdelay = (self.queue_delay_ms, self.queue_delay_ms);
		}
		if !self.native && !recovery && self.target_wire_bps >= self.max_wire_bps {
			return None;
		}
		let (d_ms, d_q) = if self.native { (280, 25) } else { (200, 40) };
		let draining = self
			.last_cut
			.is_some_and(|(t, _)| now.duration_since(t) < Duration::from_millis(d_ms))
			&& self.queue_delay_ms >= d_q;
		let q_pace = if self.native { 12 } else { 15 };
		let pct = match (draining, self.native, recovery || self.queue_delay_ms >= q_pace) {
			(true, true, _) => 65,
			(true, false, _) => 90,
			(false, _, true) => 100,
			(false, true, false) => 115,
			(false, false, false) => 118,
		};
		let bps = if refine {
			self.refine_wire_bps(now, 28).unwrap_or(self.target_wire_bps)
		} else {
			(self.target_wire_bps.saturating_mul(pct) / 100).min(if self.native { self.max_wire_bps } else { u64::MAX })
		}
		.max(self.min_wire());
		let earliest = self.drain_until.max(now);
		let send_time = Duration::from_secs_f64((wire_bytes as f64 * 8.0) / bps as f64);
		self.pace_until = (self.pace_until.max(earliest) + send_time).min(now + Duration::from_millis(120));
		Some((bps, earliest))
	}

	fn apply_cut(&mut self, factor: f64, congested: bool, now: Instant, reason: &'static str) {
		let (rtt3, q) = (u64::from(self.min_rtt_ms.min(80)) * 3, self.queue_delay_ms);
		let (rate, cd_ms, drain_ms) = if self.native {
			let drain = (q.saturating_mul(3) / 4).min(80);
			(self.delivery_wire_bps, (rtt3 + 100).clamp(220, 320), drain)
		} else {
			(self.active_wire_bps, rtt3.clamp(140, 240), (q / 2).min(50))
		};
		if self
			.last_cut
			.is_some_and(|(t, _)| now.duration_since(t) < Duration::from_millis(cd_ms))
		{
			return;
		}
		let min_w = self.min_wire();
		let mut anchor = self.target_wire_bps;
		let fresh = now.duration_since(self.window_start) <= 2 * MEASURE_WINDOW;
		if congested && rate >= min_w && (!self.native || (self.filling_target && fresh)) {
			anchor = anchor.min(rate);
		}
		self.target_wire_bps = ((anchor as f64 * factor) as u64).clamp(min_w, self.max_wire_bps);
		(self.last_cut, self.high_delay, self.clean_probes, self.loss_burst.1) =
			(Some((now, self.target_wire_bps)), None, 0, 0);
		if self.native && congested && self.filling_target {
			self.ceiling = Some(anchor);
		}
		if q >= 30 || (self.native && q >= 25) {
			self.drain_until = self.drain_until.max(now + Duration::from_millis(u64::from(drain_ms)));
		}
		let (w, e) = (self.target_wire_bps / 1000, self.encoder_bps() / 1000);
		if self.native {
			tracing::debug!(target: "lumen::native", "Adaptive cut ({reason}): {w} kbps (enc {e}, qdelay {q} ms, anchor {}, fill={})", anchor / 1000, self.filling_target);
		} else {
			tracing::debug!("Adaptive cut ({reason}): {w} kbps (enc {e}, qdelay {q} ms)");
		}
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
		s.report_rtt(Some(50), 36, t); // q=14ms < 15ms legacy threshold keeps 118% pace burst
		assert_eq!(
			s.on_frame_packetized(10_000, false, t).unwrap().0,
			s.snapshot().0 * 118 / 100
		);
		for _ in 0..400 {
			t += Duration::from_millis(16);
			s.on_frame_packetized(120_000, false, t);
		}
		assert!(s.wire_per_enc <= 2.0);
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
		assert_eq!((s.snapshot().0, s.encoder_bps()), (5_500_000, 4_400_000));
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
		assert_eq!(
			AdaptiveRate::new_native(5_000_000, 4_000_000, 60, t0).snapshot().0,
			5_000_000
		);
		// Bursty clipping demand across 350 ms pauses breaks above 5.5M and ramps while keeping cadence open.
		s.report_path(38, 0, t);
		for _ in 0..14 {
			t += Duration::from_millis(350);
			for _ in 0..18 {
				t += Duration::from_millis(16);
				s.on_frame_packetized((s.encoder_bps() as usize / 8 / 60 * 115 / 100).max(11_000), false, t);
			}
		}
		assert!(s.snapshot().0 > 14_000_000, "target={}", s.snapshot().0);
		assert!(s.snapshot().1 >= 5_500_000);
		// Sustained full-budget frames must not accumulate pacing debt on a clear path.
		t += Duration::from_millis(200);
		for _ in 0..60 {
			t += s.frame_interval;
			s.report_path(38, 0, t);
			assert_eq!(s.frame_encoder_bps(0, t), s.encoder_bps());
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
		assert!(s.frame_encoder_bps(1, t + Duration::from_millis(2)) < s.encoder_bps());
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
		let mut rate = AdaptiveRate::new_native(20_000_000, 16_000_000, 60, t);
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
		let mut rate = AdaptiveRate::new_native(5_500_000, 4_400_000, 60, t);
		let clean = rate.encoder_bps();
		for r in [&mut rate, &mut AdaptiveRate::new_native(20_000_000, 16_000_000, 60, t)] {
			for i in 0..=90u64 {
				r.peer_fec = i >= 45;
				let (ts, p) = (t + Duration::from_millis(i * 16), [i * 8, i / 10, i / 10]);
				let (parity, ..) = r.plan_native_frame((6, 6_000), |m| 6_000 + m * 1_100, (false, false), p, ts);
				if !r.peer_fec {
					assert_eq!(parity, 0);
				}
			}
			assert_eq!(r.snapshot().0, 5_500_000);
		}
		let enc = rate.encoder_bps();
		assert!(clean == 4_400_000 && enc < clean && f64::from(enc) * 1.25 <= 5_600_000.0);
	}

	#[test]
	fn static_refine_and_idle_burst_stay_bounded_and_recover_from_stale_queue() {
		let mut t = Instant::now();
		let mut r = AdaptiveRate::new_native(20_000_000, 16_000_000, 60, t);
		let base_enc = r.encoder_bps();
		r.report_path(2, 0, t);
		assert!(r.refine_wire_bps(t, 28).unwrap() >= 15_000_000 && r.refine_encoder_bps(t).unwrap() >= 24_000_000);
		assert!(r.idle_burst_bps(t).unwrap() >= base_enc * 3);
		assert!(!r.consume_idle_burst(3_000, t) && r.idle_burst_bps(t).is_some());
		assert!(r.consume_idle_burst(32_000, t) && r.idle_burst_bps(t + Duration::from_millis(100)).is_none());
		assert!(r.idle_burst_bps(t + Duration::from_millis(450)).is_some());
		for _ in 0..8 {
			t += Duration::from_millis(40);
			r.plan_native_frame((40, 48_000), |_| 48_000, (false, true), [0, 0, 0], t);
		}
		assert_eq!((r.encoder_bps(), r.snapshot().0), (base_enc, 5_500_000));
		// Transient slot jitter after a refine burst must not falsely cut target, and decays once quiet.
		r.report_path(40, 32, t);
		r.report_path(40, 42, t + Duration::from_millis(20));
		assert_eq!(r.snapshot().0, 5_500_000);
		assert!(r.refine_encoder_bps(t + Duration::from_millis(20)).is_none());
		assert!(r.refine_encoder_bps(t + Duration::from_millis(40)).is_some());
		// Single post-loss spike (and covered repeat) uses 125% tier until clean path; sustained queue is not masked.
		let (ms, t2) = (Duration::from_millis, t + Duration::from_millis(100));
		r.report_path(40, 5, t + ms(60));
		r.report_path(40, 38, t2);
		r.note_invalidation(t2, false);
		assert_eq!(r.refine_wire_bps(t2, 28), Some(5_500_000 * 125 / 100));
		r.report_path(40, 36, t2 + ms(20));
		r.note_invalidation(t2 + ms(20), true);
		assert!(r.refine_encoder_bps(t2 + ms(20)).is_some());
		r.report_path(40, 36, t2 + ms(40));
		assert!(r.refine_encoder_bps(t2 + ms(40)).is_none());
		r.report_path(40, 42, t2 + ms(80));
		r.note_invalidation(t2 + ms(80), false);
		assert!(r.refine_encoder_bps(t2 + ms(80)).is_none());
	}

	#[test]
	fn duplicate_does_not_reopen_stale_refine_allowance() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let mut r = AdaptiveRate::new_native(20_000_000, 16_000_000, 60, t);
		for dt in [0, 80, 130, 260] {
			let now = t + ms(dt);
			r.report_path(40, 32, now);
			r.note_invalidation(now, dt != 0);
			assert_eq!(r.refine_encoder_bps(now).is_some(), dt < 120, "elapsed {dt} ms");
		}
	}

	#[test]
	fn parity_fits_sustained_rate_without_shortchanging_recovery() {
		let t = Instant::now();
		for (bytes, hz) in [(801, 60), (407, 60), (801, 30)] {
			let mut r = AdaptiveRate::new_native(500_000, 400_000, 60, t);
			r.peer_fec = true;
			let send = |r: &mut AdaptiveRate, i: u64, recovery| {
				let now = t + Duration::from_secs_f64(i as f64 / hz as f64);
				r.plan_native_frame(
					(1, bytes),
					|m| bytes * (1 + m),
					(recovery, false),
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
}
