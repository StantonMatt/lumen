use super::*;

pub(crate) struct Sender {
	native: Native,
	rate: Mutex<AdaptiveRate>,
	start: Instant,
	recovery: AtomicU32,
	force: AtomicBool,
	turn: AtomicU32,
}

impl Sender {
	pub fn new(native: Native) -> Self {
		let wire = 20_000_000 - super::super::audio::NATIVE_WIRE_BPS;
		let start = Instant::now();
		let rate = Mutex::new(AdaptiveRate::new(wire, wire * 80 / 100, 60, start));
		Self {
			native,
			rate,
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

	pub fn send(&self, data: &[u8], key: bool) -> bool {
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
