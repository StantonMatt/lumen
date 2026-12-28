use super::*;
use std::collections::VecDeque;

/// So many pictures may be on their way from the capture to the link: one is encoded while the last one leaves.
const MOST: usize = 2;

/// A picture the app was told to encode.
#[derive(Clone, Copy)]
pub(crate) struct Asked {
	pub bps: u32,
	pub key: bool,
}

pub(crate) struct Sender {
	native: Native,
	rate: Mutex<AdaptiveRate>,
	/// In the order in which they come back.
	asked: Mutex<VecDeque<Asked>>,
	start: Instant,
	recovery: AtomicU32,
	force: AtomicBool,
	turn: AtomicU32,
}

impl Sender {
	fn rate(per_second: u32, now: Instant) -> AdaptiveRate {
		let wire = 20_000_000 - super::super::audio::NATIVE_WIRE_BPS;
		AdaptiveRate::new(wire, wire * 80 / 100, per_second, now)
	}

	pub fn new(native: Native) -> Self {
		let start = Instant::now();
		Self {
			native,
			rate: Mutex::new(Self::rate(60, start)),
			asked: Mutex::default(),
			start,
			recovery: AtomicU32::new(0),
			force: AtomicBool::new(true),
			turn: AtomicU32::new(0),
		}
	}

	pub fn started(&self) -> bool {
		self.native.telemetry.sent.load(Ordering::Relaxed) > 0
	}

	/// The next key picture has another shape. Until the viewer has seen it, a click would land somewhere else.
	pub fn turned(&self) {
		self.turn.store(u32::MAX, Ordering::Relaxed);
	}

	pub fn settled(&self) -> bool {
		self.native.ack() >= self.turn.load(Ordering::Relaxed)
	}

	pub fn report_path(&self, rtt: u32, queue: u32, fec: bool) {
		let mut rate = lock_rate(&self.rate);
		rate.peer_fec = fec;
		rate.report_path(rtt, queue, Instant::now());
		self.native.telemetry.sync_rate(rate.snapshot());
	}

	/// So many pictures a second at most come from the screen. Before the first one, so nothing learned gets lost.
	pub fn pictures(&self, per_second: u32) {
		let mut rate = lock_rate(&self.rate);
		let fec = rate.peer_fec;
		*rate = Self::rate(per_second, Instant::now());
		rate.peer_fec = fec;
	}

	/// The next picture, or none for now. `changed` is 0 for the same screen again.
	pub fn next(&self, changed: u32) -> Option<Asked> {
		let mut asked = self.asked.lock().unwrap();
		let mut rate = lock_rate(&self.rate);
		let (now, waiting) = (Instant::now(), asked.len());
		rate.recover(now);
		// One on its way answers every loss until it's out.
		let key = self.force.load(Ordering::Relaxed) && !asked.iter().any(|a| a.key);
		if waiting >= MOST || rate.paced_backlog(waiting, now) || changed == 0 && !key {
			return None;
		}
		let bps = rate.encoder_bps(now);
		self.native.telemetry.encoder.store(bps.into(), Ordering::Relaxed);
		let next = Asked { bps, key };
		asked.push_back(next);
		Some(next)
	}

	pub fn loss(&self, first: u32, last: u32) {
		let now = Instant::now();
		let mut rate = lock_rate(&self.rate);
		let covered = last <= self.native.ack() || last < self.recovery.load(Ordering::Relaxed);
		rate.note_invalidation(now, covered);
		if first <= last && !covered && !self.force.swap(true, Ordering::Relaxed) {
			rate.report_frame_loss(now);
			self.native.telemetry.invalidations.fetch_add(1, Ordering::Relaxed);
		}
	}

	pub fn needs_key(&self, check_ack: bool) -> bool {
		if check_ack && self.native.ack() < self.native.sent.load(Ordering::Relaxed) {
			self.force.store(true, Ordering::Relaxed);
		}
		self.force.load(Ordering::Relaxed)
	}

	pub fn budget(&self) -> u32 {
		let mut rate = lock_rate(&self.rate);
		let now = Instant::now();
		rate.recover(now);
		let bps = rate.encoder_bps(now);
		self.native.telemetry.encoder.store(bps.into(), Ordering::Relaxed);
		bps | (u32::from(self.force.load(Ordering::Relaxed)) << 31)
	}

	/// The next picture that was asked for has come back. Without data, the encoder left it out.
	pub fn send(&self, data: &[u8], key: bool) -> bool {
		let live = data.is_empty() || self.transmit(data, key);
		self.asked.lock().unwrap().pop_front();
		live
	}

	fn transmit(&self, data: &[u8], key: bool) -> bool {
		let n = &self.native;
		let t = &n.telemetry;
		let id = n.sent.fetch_add(1, Ordering::Relaxed) + 1;
		if id == 1 && !key {
			return false;
		}
		t.encoded.fetch_add(1, Ordering::Relaxed);
		t.payload.fetch_add(data.len() as u64, Ordering::Relaxed);
		if key {
			self.recovery.store(id, Ordering::Relaxed);
			let _ = self
				.turn
				.compare_exchange(u32::MAX, id, Ordering::Relaxed, Ordering::Relaxed);
			self.force.store(false, Ordering::Relaxed);
			t.keyframes.fetch_add(1, Ordering::Relaxed);
		}
		let picture = lumen_protocol::media::Picture {
			id,
			base: if key { 0 } else { id - 1 },
			data,
			sent_ms: self.start.elapsed().as_millis() as u32,
		};
		match n.transmit(picture, (false, false, false), None, &self.rate) {
			Ok(true) => {
				t.sent.fetch_add(1, Ordering::Relaxed);
			},
			Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
				t.timeouts.fetch_add(1, Ordering::Relaxed);
				self.force.store(true, Ordering::Relaxed);
			},
			_ => return false,
		}
		true
	}
}
