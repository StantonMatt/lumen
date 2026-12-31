use super::*;
use std::{collections::VecDeque, sync::OnceLock};

/// So many pictures may be on their way from the capture to the link: one is encoded while the last one leaves.
const MOST: usize = 2;
/// The most it asks the link for. With less than this, a link never counts as proven, and after each hiccup of a Wi-Fi the
/// usual rate stays for minutes.
const QUESTION: u64 = 2 * fast::FAST * 11 / 10;
/// The most it sends at. An encoder here can't take a picture back, so when the link drops, the one just made for the fast
/// link has to go out whole. At 29 Mbps a router then loses several times as many packets.
const MOST_BPS: u64 = 24_000_000;
/// The next part of a page may be encoded once the last one has left except for so much. Before that, a letter would have to
/// wait for both.
const PART_AHEAD: Duration = Duration::from_millis(20);

/// A question of its own to a link at home, large enough that the time of its ACKs hardly depends on how Wi-Fi bundles them,
/// and how long the last input has to be ago. Whatever comes meanwhile ends it.
const PROBE: usize = 44_000;
const IDLE: Duration = Duration::from_secs(1);

/// A picture the app was told to encode.
#[derive(Clone, Copy)]
pub(crate) struct Asked {
	pub bps: u32,
	pub key: bool,
	/// A small repair will do in the place of the key picture.
	pub repair: bool,
	/// Its size is known and in the pace.
	leaving: bool,
	/// It goes on with a page.
	part: bool,
}

/// From this round trip on, some of a spinner's pictures are always on their way.
const LONG_WAY: u32 = 80;
/// Small changes never hold up a page for longer than this.
const HELD: Duration = Duration::from_secs(1);

/// The last two parts of pages, and since when small changes hold up the next one.
#[derive(Default)]
struct Parts {
	/// For the session log: how many there were after each page's first, how many of them had to wait for the viewer, and
	/// whether the next one does.
	count: u32,
	waited: u32,
	waits: bool,
	older: u32,
	newer: u32,
	held: Option<Instant>,
}

impl Parts {
	/// Part `id` leaves. If the viewer has all others, the picture before it counts too: that one began the page.
	fn sent(&mut self, id: u32, seen: u32) {
		self.older = if seen >= self.newer { id - 1 } else { self.newer };
		(self.newer, self.held) = (id, None);
		self.count += 1;
		self.waited += u32::from(std::mem::take(&mut self.waits));
	}

	/// Whether the viewer has shown all pictures but one, of `sent` so far. Otherwise letters would wait behind the next
	/// parts once the link has become slower. On a long way only parts count, or a spinner would keep a page from ever
	/// being complete.
	fn room(&mut self, sent: u32, seen: u32, way: u32, now: Instant) -> bool {
		if sent.saturating_sub(seen) <= 1 {
			self.held = None;
			return true;
		}
		let held = now.saturating_duration_since(*self.held.get_or_insert(now));
		seen >= self.older && (way >= LONG_WAY || held > HELD)
	}
}

pub(crate) struct Sender {
	native: Native,
	rate: Mutex<AdaptiveRate>,
	/// In the order in which they come back.
	asked: Mutex<VecDeque<Asked>>,
	parts: Mutex<Parts>,
	start: Instant,
	/// The last key picture or small repair, and the last key picture.
	recovery: AtomicU32,
	keyed: AtomicU32,
	force: AtomicBool,
	/// Only a key picture will do.
	whole: AtomicBool,
	/// The viewer's decoder takes small repairs.
	mends: AtomicBool,
	repairs: AtomicU32,
	turn: AtomicU32,
	/// The viewer has an address as in the same house. When the round trip has shown that it's near, and whether that was news.
	at_home: AtomicBool,
	near: OnceLock<(Duration, bool)>,
	probes: AtomicU32,
}

impl Sender {
	pub fn new(native: Native) -> Self {
		let wire = 20_000_000 - super::super::audio::NATIVE_WIRE_BPS;
		let start = Instant::now();
		let mut rate = AdaptiveRate::new(wire, wire * 80 / 100, 60, start);
		rate.fast = fast::Fast::new(QUESTION, start);
		// Only an app that uses `next` gets the fast rate, so for now the Mac. A phone as a host still uses `budget`.
		rate.fast.app = Some(MOST_BPS);
		Self {
			native,
			rate: Mutex::new(rate),
			asked: Mutex::default(),
			parts: Mutex::default(),
			start,
			recovery: AtomicU32::new(0),
			keyed: AtomicU32::new(0),
			force: AtomicBool::new(true),
			whole: AtomicBool::new(true),
			mends: AtomicBool::new(false),
			repairs: AtomicU32::new(0),
			turn: AtomicU32::new(0),
			at_home: AtomicBool::new(false),
			near: OnceLock::new(),
			probes: AtomicU32::new(0),
		}
	}

	/// For the app's log at the end of a session.
	pub fn summary(&self) -> String {
		let n = &self.native;
		let session = crate::native::summary(&n.connection, &n.telemetry, self.start.elapsed());
		let fast = lock_rate(&self.rate).summary(Instant::now());
		let near = match self.near.get() {
			None => "false".into(),
			Some((after, news)) => {
				let then = match lock_rate(&self.rate).fast.near {
					_ if !news => "_already_fast",
					Some(1..) => "_bad_answer",
					_ => "",
				};
				format!("{}ms{then}", after.as_millis())
			},
		};
		let (at_home, parts) = (self.at_home.load(Ordering::Relaxed), self.parts.lock().unwrap());
		let (count, waited) = (parts.count, parts.waited);
		let read = |n: &AtomicU32| n.load(Ordering::Relaxed);
		let (probes, repairs) = (read(&self.probes), read(&self.repairs));
		let near = format!("at_home={at_home} near={near} probes={probes}");
		format!("{session} | {fast} {near} | parts={count} waited={waited} repairs={repairs}")
	}

	pub fn started(&self) -> bool {
		self.native.telemetry.sent.load(Ordering::Relaxed) > 0
	}

	/// The next key picture has another shape. Until the viewer has seen it, a click would land somewhere else.
	pub fn turned(&self) {
		self.turn.store(u32::MAX, Ordering::Relaxed);
		self.whole.store(true, Ordering::Relaxed);
		self.force.store(true, Ordering::Relaxed);
	}

	pub fn settled(&self) -> bool {
		self.native.ack() >= self.turn.load(Ordering::Relaxed)
	}

	pub fn report_path(&self, rtt: u32, queue: u32, fec: bool) {
		let mut rate = lock_rate(&self.rate);
		rate.peer_fec = fec;
		rate.fast.jammed = lumen_protocol::jammed(&self.native.connection);
		rate.report_path(rtt, queue, Instant::now());
		self.native.telemetry.sync_rate(rate.snapshot());
	}

	pub fn mends(&self) {
		self.mends.store(true, Ordering::Relaxed);
	}

	pub fn takes_repairs(&self) -> bool {
		self.mends.load(Ordering::Relaxed)
	}

	/// The newest picture that the viewer has shown, and the last one that left.
	pub fn seen(&self) -> u32 {
		self.native.ack()
	}

	pub fn sent(&self) -> u32 {
		self.native.sent.load(Ordering::Relaxed)
	}

	/// The viewer has an address as in the same house. If the round trip is short as well, it's near.
	pub fn near(&self) {
		self.at_home.store(true, Ordering::Relaxed);
	}

	/// While nothing happens, asks a link at home whether it's fast, so that the next large picture finds it so. It's sent as the
	/// picture that the viewer has shown last: every viewer throws away what comes again.
	pub async fn probe(&self) {
		let n = &self.native;
		let sent = || n.sent.load(Ordering::Relaxed);
		let idle = || {
			let old = |at: Instant| at.elapsed() >= IDLE;
			let calm = n.telemetry.priority.borrow().received.is_none_or(old);
			calm && self.started() && n.ack() >= sent() && self.asked.lock().unwrap().is_empty()
		};
		let Some(mtu) = n.connection.max_datagram_size().filter(|size| *size >= 600 && idle()) else {
			return;
		};
		let id = n.ack();
		let picture = lumen_protocol::media::Picture {
			id,
			base: id - 1,
			data: &[0; PROBE],
			sent_ms: 0,
		};
		let start = Instant::now();
		let bps = {
			let mut rate = lock_rate(&self.rate);
			if self.look(&mut rate, start) {
				rate.probe(start)
			} else {
				None
			}
		};
		let (audio, mut handed) = ((n.datagram_capacity, n.audio), (0, 0));
		if let Some(bps) = bps {
			let send = picture.send_paced_fec(&n.connection, (mtu, 0), Some((bps, 4_800)), audio, &mut handed, idle);
			let _ = tokio::time::timeout(Duration::from_millis(200), send).await;
			lock_rate(&self.rate).probed(handed.0, start, Instant::now());
			self.probes.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// So many pictures a second at most come from the screen.
	pub fn pictures(&self, fps: u32) {
		lock_rate(&self.rate).pictures(fps);
	}

	/// Returns whether the viewer is near right now.
	fn look(&self, rate: &mut AdaptiveRate, now: Instant) -> bool {
		let connection = &self.native.connection;
		let path = connection.stats().path;
		// The shortest one is the whole session's. Meanwhile the way may have become another one.
		let near = self.at_home.load(Ordering::Relaxed)
			&& path.min_rtt <= lumen_protocol::HOME
			&& path.rtt <= 2 * lumen_protocol::HOME;
		if near {
			let news = rate.fast.near(now);
			self.near.get_or_init(|| (self.start.elapsed(), news));
		}
		// First the round trip, or one of a standstill could come without the standstill itself.
		let trip = connection.rtt();
		rate.fast.jammed = lumen_protocol::jammed(connection);
		rate.passed(trip, lumen_protocol::carried(connection), now);
		rate.filled(lumen_protocol::filled(connection));
		// The fast rate is four fifths of what the link has carried.
		lumen_protocol::proven(connection, rate.fast.rate(now).unwrap_or(0) * 5 / 4);
		rate.recover(now);
		near
	}

	/// The next picture, or none for now. `changed` is 0 for the same screen again. A `part` of a page also waits until the
	/// last one is nearly out and the viewer has shown enough, so that it fits what the link carries by then.
	pub fn next(&self, changed: u32, part: bool) -> Option<Asked> {
		let mut asked = self.asked.lock().unwrap();
		let mut rate = lock_rate(&self.rate);
		let (now, waiting) = (Instant::now(), asked.len());
		self.look(&mut rate, now);
		// One on its way answers every loss until it's out.
		let key = self.force.load(Ordering::Relaxed) && !asked.iter().any(|a| a.key);
		if waiting >= MOST || rate.paced_backlog(waiting, now) || changed == 0 && !key {
			return None;
		}
		let nearly_out = || asked.iter().all(|a| a.leaving) && rate.pace_wait(now) <= PART_AHEAD;
		let (sent, seen) = (self.native.sent.load(Ordering::Relaxed), self.native.ack());
		if part {
			let mut parts = self.parts.lock().unwrap();
			let (room, out) = (parts.room(sent, seen, rate.way(), now), nearly_out());
			parts.waits |= out && !room;
			if !room || !out {
				return None;
			}
		}
		// Less while earlier pictures still wait to leave, also on a slow link. Scrolling right after a new page would stay
		// behind it otherwise.
		let bps = rate.frame_encoder_bps(waiting, now);
		self.native.telemetry.encoder.store(bps.into(), Ordering::Relaxed);
		let next = Asked {
			bps,
			key,
			repair: key && self.takes_repairs() && !self.whole.load(Ordering::Relaxed),
			leaving: false,
			part,
		};
		asked.push_back(next);
		Some(next)
	}

	pub fn loss(&self, first: u32, last: u32) {
		let now = Instant::now();
		let mut rate = lock_rate(&self.rate);
		// From the very first on: the viewer's decoder has failed, and only a key picture helps.
		let whole = first == 1;
		let answer = if whole { &self.keyed } else { &self.recovery };
		// The answer itself may be the viewer's latest: still arriving while an older picture is through. Only the next one shows
		// that it got lost.
		let covered = last <= self.native.ack() || last < answer.load(Ordering::Relaxed) + u32::from(!whole);
		self.whole.fetch_or(whole && !covered, Ordering::Relaxed);
		rate.note_invalidation(now, covered);
		if first <= last && !covered && !self.force.swap(true, Ordering::Relaxed) {
			// The ACKs already show whether the link has just become slow.
			self.look(&mut rate, now);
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

	/// Whether the viewer has shown everything and nothing queues, so that the same picture again would hold up no letter.
	pub fn shown(&self) -> bool {
		self.asked.lock().unwrap().is_empty()
			&& self.native.ack() >= self.native.sent.load(Ordering::Relaxed)
			&& !lock_rate(&self.rate).congested_burst(Instant::now())
	}

	pub fn budget(&self) -> u32 {
		let mut rate = lock_rate(&self.rate);
		let now = Instant::now();
		rate.recover(now);
		let bps = rate.encoder_bps(now);
		self.native.telemetry.encoder.store(bps.into(), Ordering::Relaxed);
		bps | (u32::from(self.force.load(Ordering::Relaxed)) << 31)
	}

	/// The next picture that was asked for has come back. Without data, the encoder left it out. `base` is 0 for a key picture
	/// and the one that a small repair builds on.
	pub fn send(&self, data: &[u8], base: Option<u32>) -> bool {
		let asked = self.asked.lock().unwrap().front().copied();
		if let Some(asked) = asked.filter(|_| !data.is_empty()) {
			let (mut rate, now) = (lock_rate(&self.rate), Instant::now());
			self.look(&mut rate, now);
			let share = rate.share(asked.bps);
			rate.expect(share, now);
			rate.fast.part = asked.part;
			rate.fast.useless = base.is_none() && self.force.load(Ordering::Relaxed);
			if asked.part {
				let id = self.native.sent.load(Ordering::Relaxed) + 1;
				self.parts.lock().unwrap().sent(id, self.native.ack());
			}
		}
		if let Some(asked) = self.asked.lock().unwrap().front_mut() {
			asked.leaving = true;
		}
		let live = data.is_empty() || self.transmit(data, base);
		self.asked.lock().unwrap().pop_front();
		live
	}

	fn transmit(&self, data: &[u8], base: Option<u32>) -> bool {
		let n = &self.native;
		let t = &n.telemetry;
		let id = n.sent.fetch_add(1, Ordering::Relaxed) + 1;
		let key = base == Some(0);
		if id == 1 && !key {
			return false;
		}
		if let Some(base) = base.filter(|_| !key) {
			if !(self.keyed.load(Ordering::Relaxed)..=n.ack()).contains(&base) {
				// Its number stays missing, so the viewer won't take what builds on it.
				self.whole.store(true, Ordering::Relaxed);
				self.force.store(true, Ordering::Relaxed);
				return true;
			}
			self.recovery.store(id, Ordering::Relaxed);
			self.force.store(self.whole.load(Ordering::Relaxed), Ordering::Relaxed);
			self.repairs.fetch_add(1, Ordering::Relaxed);
		}
		t.encoded.fetch_add(1, Ordering::Relaxed);
		t.payload.fetch_add(data.len() as u64, Ordering::Relaxed);
		if key {
			self.recovery.store(id, Ordering::Relaxed);
			self.keyed.store(id, Ordering::Relaxed);
			self.whole.store(false, Ordering::Relaxed);
			let _ = self
				.turn
				.compare_exchange(u32::MAX, id, Ordering::Relaxed, Ordering::Relaxed);
			self.force.store(false, Ordering::Relaxed);
			t.keyframes.fetch_add(1, Ordering::Relaxed);
		}
		let picture = lumen_protocol::media::Picture {
			id,
			base: base.unwrap_or(id - 1),
			data,
			sent_ms: self.start.elapsed().as_millis() as u32,
		};
		// A repair can be nearly as large.
		let pace = base.and_then(|_| lock_rate(&self.rate).key_pace(Instant::now()));
		match n.transmit(picture, (false, false, false), pace, &self.rate) {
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_page_gets_complete_beside_small_changes_and_leaves_a_slower_link_to_letters() {
		// Every 4 ms the app asks for a part, and one takes 60 ms to leave. Every 100 ms a small picture goes first. The
		// viewer's word takes `word`, also when only a queue makes it late.
		for (way, word, within) in [(20, 20, 1_000), (250, 250, 3_000), (600, 600, 5_000), (20, 250, 12_000)] {
			let (start, mut parts, mut sent, mut left) = (Instant::now(), Parts::default(), Vec::new(), Vec::new());
			for at in (0..within).step_by(4) {
				let seen = sent.iter().filter(|&&was| was + word <= at).count() as u32;
				let now = start + Duration::from_millis(at);
				if at % 100 == 0 {
					sent.push(at);
				} else if left.len() < 8 && parts.room(sent.len() as u32, seen, way, now) && at % 60 == 4 {
					sent.push(at);
					parts.sent(sent.len() as u32, seen);
					left.push(at);
				}
			}
			assert_eq!(left.len(), 8, "{way} ms, {word} until the word");
			assert!(word == u64::from(way) || left[2] > 1_000, "{left:?}");
		}
	}
}
