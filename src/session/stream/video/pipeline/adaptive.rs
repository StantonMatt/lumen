//! Adaptive CBR and pacing controller for constrained uplinks.

use std::time::{Duration, Instant};

use super::fec::{AdaptiveFec, FecTelemetry};

const MEASURE_WINDOW: Duration = Duration::from_millis(250);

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
}

impl AdaptiveRate {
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
		}
	}

	fn min_wire(&self) -> u64 {
		500_000.min(self.max_wire_bps)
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
		let floor = self.native_wire_floor();
		let ceil = 2.2;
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
		if now < self.drain_until || q >= max_q {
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
		(recovery, refine, optional): (bool, bool, bool),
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
		if optional {
			return (parity, bytes, (cap_bps, self.drain_until.max(now)));
		}
		self.wire_at = (self.wire_at.max(now) + cost(bytes)).min(now + limit);
		self.fec_ratio = self.fec.record_frame(data_wire, bytes, data_shards, parity);
		let plan = self.on_frame_packetized_fec(bytes, data_wire, (recovery, refine), now);
		(parity, bytes, plan)
	}

	// Optional pictures can be interrupted. Only charge shards actually handed to QUIC.
	pub fn charge_optional(&mut self, (bytes, count): (usize, usize), (data, shards): (usize, usize), now: Instant) {
		if count == 0 {
			return;
		}
		let data = data.min(bytes);
		let parity = count.saturating_sub(shards);
		self.fec_ratio = self.fec.record_frame(data, bytes, count - parity, parity);
		let (bps, _) = self.on_frame_packetized_fec(bytes, data, (false, true), now);
		let cost = Duration::from_secs_f64(bytes as f64 * 8.0 / bps as f64);
		self.wire_at = (self.wire_at.max(now) + cost).min(now + self.frame_interval * 2);
	}

	pub fn note_headroom_waits(&mut self, waits: u16) {
		self.fec.stats.headroom_waits += u64::from(waits);
	}

	pub fn note_invalidation(&mut self, now: Instant, covered: bool) {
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
		let Some((cut_at, base)) = self.last_cut else {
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

	/// Per-frame encoder target; lowers quality transiently under pressure instead of coalescing.
	pub fn frame_encoder_bps(&self, in_flight: usize, now: Instant) -> u32 {
		let base = u64::from(self.encoder_bps());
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
		self.window_qdelay.1 = self.window_qdelay.1.min(q);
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
		let encoder = u64::from(self.encoder_bps());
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
	) -> (u64, Instant) {
		self.window_wire_bytes += wire_bytes as u64;
		self.window_refined |= refine;
		if !recovery && !refine {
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
		let bps = if refine {
			self.refine_wire_bps(now, 28).unwrap_or(self.target_wire_bps)
		} else {
			(self.target_wire_bps.saturating_mul(pct) / 100).min(self.max_wire_bps)
		}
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
		let min_w = self.min_wire();
		let mut anchor = self.target_wire_bps;
		let fresh = now.duration_since(self.window_start) <= 2 * MEASURE_WINDOW;
		if congested && self.delivery_wire_bps >= min_w && self.filling_target && fresh {
			anchor = anchor.min(self.delivery_wire_bps);
		}
		self.target_wire_bps = ((anchor as f64 * factor) as u64).clamp(min_w, self.max_wire_bps);
		(self.last_cut, self.high_delay, self.clean_probes, self.loss_burst.1) =
			(Some((now, self.target_wire_bps)), None, 0, 0);
		if congested && self.filling_target {
			self.ceiling = Some(anchor);
		}
		if q >= 25 {
			self.drain_until = self.drain_until.max(now + Duration::from_millis(u64::from(drain_ms)));
		}
		let (w, e) = (self.target_wire_bps / 1000, self.encoder_bps() / 1000);
		tracing::debug!(target: "lumen::native", "Adaptive cut ({reason}): {w} kbps (enc {e}, qdelay {q} ms, anchor {}, fill={})", anchor / 1000, self.filling_target);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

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
			assert_eq!(s.encoder_bps() < 4_000_000, dt == 660);
		}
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
		assert_eq!(AdaptiveRate::new(5_000_000, 4_000_000, 60, t0).snapshot().0, 5_000_000);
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
		let clean = rate.encoder_bps();
		for r in [&mut rate, &mut AdaptiveRate::new(20_000_000, 16_000_000, 60, t)] {
			for i in 0..=90u64 {
				r.peer_fec = i >= 45;
				let (ts, p) = (t + Duration::from_millis(i * 16), [i * 8, i / 10, i / 10]);
				let (parity, ..) = r.plan_native_frame((6, 6_000), |m| 6_000 + m * 1_100, (false, false, false), p, ts);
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
		let mut r = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		let base_enc = r.encoder_bps();
		r.report_path(2, 0, t);
		assert!(r.refine_wire_bps(t, 28).unwrap() >= 15_000_000 && r.refine_encoder_bps(t).unwrap() >= 24_000_000);
		assert!(r.idle_burst_bps(t).unwrap() >= base_enc * 3);
		assert!(!r.consume_idle_burst(3_000, t) && r.idle_burst_bps(t).is_some());
		assert!(r.consume_idle_burst(32_000, t) && r.idle_burst_bps(t + Duration::from_millis(100)).is_none());
		assert!(r.idle_burst_bps(t + Duration::from_millis(450)).is_some());
		for _ in 0..8 {
			t += Duration::from_millis(40);
			r.plan_native_frame((40, 48_000), |_| 48_000, (false, true, false), [0, 0, 0], t);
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
	fn only_accepted_optional_shards_create_debt() {
		let t = Instant::now();
		let mut r = AdaptiveRate::new(10_000_000, 5_500_000, 60, t);
		r.plan_native_frame((6, 6000), |_| 6000, (false, true, true), [0; 3], t);
		r.charge_optional((0, 0), (6000, 6), t);
		assert_eq!(r.pace_wait(t), Duration::ZERO);
		r.charge_optional((1000, 1), (6000, 6), t);
		r.charge_optional((7000, 7), (6000, 6), t);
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
			assert_eq!(r.refine_encoder_bps(now).is_some(), dt < 120, "elapsed {dt} ms");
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
