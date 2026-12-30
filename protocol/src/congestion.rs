//! The host encoder reacts to forward delay and lost pictures.
//! Limit outstanding bytes before that feedback can return. Quinn's BBR can
//! stay in startup on paced traffic, growing its window with every ACK.
//! The viewer keeps BBR for input and clipboard traffic.
use std::{
	any::Any,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use quinn::{
	Connection,
	congestion::{Bbr, BbrConfig, Controller, ControllerFactory, ControllerMetrics},
};
use quinn_proto::RttEstimator;

const INITIAL: u64 = 96 * 1024;
const BURST: u64 = 48 * 1024;
/// From here on, silence is a standstill. Even at 1 Mbps an ACK comes about every 20 ms.
const STANDSTILL: Duration = Duration::from_millis(60);
/// On a link of at most `HOME` that is proven fast, less is one too: there Wi-Fi often stops for 50 to 200 ms and then lets
/// everything through at once. A single packet's ACK comes 25 ms late.
const JAM: Duration = Duration::from_millis(30);
const LONG_JAM: Duration = Duration::from_millis(400);
/// The shortest round trip in a house takes 5 to 9 ms by Wi-Fi, and over the internet hardly ever less than 20.
pub const HOME: Duration = Duration::from_millis(15);

/// Packets that leave this close together count as one row, also with the pauses of 13 Mbps in between. A timer may make
/// 3 ms out of 2.
const CLOSE: Duration = Duration::from_millis(4);
/// This many bytes in a row show what the link carries.
pub const ROW: usize = 25_000;
/// A round trip this much longer than the shortest means that packets wait in a queue. A stretch of their ACKs tells the
/// link's pace once it has this many bytes. A trickle needs longer than this for them, and tells nothing. So does a link
/// below 0.8 Mbps.
const WAITS: Duration = Duration::from_millis(30);
const STRETCH: u64 = 20_000;
const TRICKLE: Duration = Duration::from_millis(200);
/// So much of a sharpening picture leaves at once, before it keeps to its pace. Of others and with short pauses it can be
/// 8 kB more, so what a row shows is a little high, by about a tenth at 100 kB. If the link lets packets and ACKs go in
/// bundles, a short row shows only how fast it left. That can be twice what the link carries, so one alone proves nothing.
const HEAD: u64 = 4_800;

pub(super) struct Media;

/// How the link carried a long row of packets.
#[derive(Clone, Copy, PartialEq)]
pub struct Carried {
	/// When the row began.
	pub start: Instant,
	/// Without its first packets: they leave at once and tell nothing.
	pub bytes: u64,
	/// How long these took to leave, and how long their ACKs took to come.
	pub left: Duration,
	pub came: Duration,
}

impl Carried {
	/// Its rate in bits per second, if it took this long.
	pub fn bps(&self, took: Duration) -> u64 {
		(self.bytes as f64 * 8.0 / took.as_secs_f64().max(0.001)) as u64
	}
}

fn window(connection: &Connection) -> Option<Box<Window>> {
	connection.congestion_state().into_any().downcast().ok()
}

/// The last long row, unless a standstill held back its ACKs.
pub fn carried(connection: &Connection) -> Option<Carried> {
	window(connection)?.long_row()
}

/// What the link carried when our packets last filled it, and when that was. Below about 6 Mbps the pauses between packets
/// are too long for a row, so there only this tells.
pub fn filled(connection: &Connection) -> Option<(u64, Instant)> {
	window(connection)?.filled
}

/// The link has proven that it carries `bps`, or nothing any more with 0. The window makes room for that. Large pictures are
/// too rare to show it in a whole interval.
pub fn proven(connection: &Connection, bps: u64) {
	if let Some(w) = window(connection) {
		w.proven.store(bps / 8, Ordering::Relaxed);
	}
}

/// When the path last moved again after a standstill. Everything sent before that arrived at once.
pub fn resumed(connection: &Connection) -> Option<Instant> {
	window(connection)?.resumed
}

/// When a short standstill of a fast link at home last ended. Packets that came late show it. Lost ones don't.
pub fn jammed(connection: &Connection) -> Option<Instant> {
	window(connection)?.jammed
}

/// Whether a fast link at home may be standing still right now: no ACK for a while, and none since the last picture `left`.
pub fn silent(connection: &Connection, left: Instant) -> bool {
	window(connection).is_some_and(|w| w.stands(left, Instant::now()))
}

impl ControllerFactory for Media {
	fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
		Box::new(Window::new(now, mtu))
	}
}

/// The packets that left one right behind the other.
#[derive(Clone)]
struct Row {
	seen: Carried,
	/// When the first one's ACK came, and when after it the last packet left.
	first: Instant,
	last: Duration,
	/// When the last ACK came, and the bytes of it that don't count yet.
	alone: (Instant, u64),
}

/// The ACKs of packets that waited in a queue.
#[derive(Clone)]
struct Waiting {
	/// When the first and the last one came, and the bytes since the first.
	from: Instant,
	last: Instant,
	bytes: u64,
	/// When the first and the last of these packets had left.
	sent: (Instant, Instant),
}

#[derive(Clone)]
struct Window {
	mtu: u16,
	cwnd: u64,
	last_ack: Instant,
	resumed: Option<Instant>,
	jammed: Option<Instant>,
	outstanding: u64,
	since: Instant,
	acked: u64,
	lost: u64,
	heavy_loss: bool,
	min_rtt: Duration,
	next_rtt: Duration,
	peak: u64,
	next_peak: u64,
	/// In bytes per second, as the peaks. Shared with the copies that Quinn hands out.
	proven: Arc<AtomicU64>,
	rotate: Instant,
	backoff: Option<Instant>,
	row: Option<Row>,
	carried: Option<Carried>,
	waiting: Option<Waiting>,
	filled: Option<(u64, Instant)>,
}

impl Window {
	fn new(now: Instant, mtu: u16) -> Self {
		Self {
			mtu,
			cwnd: INITIAL,
			last_ack: now,
			resumed: None,
			jammed: None,
			outstanding: 0,
			since: now,
			acked: 0,
			lost: 0,
			heavy_loss: false,
			min_rtt: Duration::MAX,
			next_rtt: Duration::MAX,
			peak: 0,
			next_peak: 0,
			proven: Arc::default(),
			rotate: now,
			backoff: None,
			row: None,
			carried: None,
			waiting: None,
			filled: None,
		}
	}

	/// How long a fast link at home has been silent.
	fn silent(&self, now: Instant) -> Duration {
		let near = self.min_rtt <= HOME && self.proven.load(Ordering::Relaxed) > 0;
		if near {
			now.saturating_duration_since(self.last_ack)
		} else {
			Duration::ZERO
		}
	}

	fn stands(&self, left: Instant, now: Instant) -> bool {
		self.last_ack < left && (JAM..LONG_JAM).contains(&self.silent(now))
	}

	fn long_row(&self) -> Option<Carried> {
		self.carried
			.filter(|row| self.resumed.max(self.jammed).is_none_or(|at| row.start > at))
	}

	fn in_a_row(&mut self, now: Instant, sent: Instant, bytes: u64) {
		let Some(row) = self.row.as_mut().filter(|r| sent <= r.seen.start + r.last + CLOSE) else {
			self.row = Some(Row {
				seen: Carried {
					start: sent,
					bytes: 0,
					left: Duration::ZERO,
					came: Duration::ZERO,
				},
				first: now,
				last: Duration::ZERO,
				alone: (now, 0),
			});
			return;
		};
		if sent < row.seen.start {
			return;
		}
		row.last = row.last.max(sent - row.seen.start);
		// Quinn answers every second packet at once, but a single one at the end up to 25 ms later. So one counts only
		// together with the next.
		let (at, before) = std::mem::replace(&mut row.alone, (now, bytes));
		row.seen.bytes += before;
		if at != now {
			return;
		}
		row.seen.bytes += bytes;
		row.alone = (now, 0);
		row.seen.left = row.last;
		row.seen.came = now.saturating_duration_since(row.first);
		if row.seen.bytes >= ROW as u64 {
			self.carried = Some(Carried {
				bytes: row.seen.bytes - HEAD,
				..row.seen
			});
		}
	}

	fn waited(&mut self, now: Instant, sent: Instant, bytes: u64) {
		// In a standstill the link carried nothing, and that isn't its pace.
		let still = now.duration_since(self.last_ack) >= STANDSTILL;
		if still || now.duration_since(sent) < self.min_rtt.saturating_add(WAITS) {
			self.waiting = None;
			return;
		}
		let Some(w) = &mut self.waiting else {
			self.waiting = Some(Waiting {
				from: now,
				last: now,
				sent: (sent, sent),
				bytes: 0,
			});
			return;
		};
		// Only whole ACKs, and one can confirm several packets.
		let (came, left) = (w.last - w.from, w.sent.1 - w.sent.0);
		if now > w.last && came >= WAITS && (w.bytes >= STRETCH || came >= TRICKLE) {
			// Others can fill the link too. It's our queue if we sent faster than this, or all we may.
			let ours = came > left * 11 / 10 || self.outstanding + 8 * u64::from(self.mtu) >= self.cwnd;
			if ours && w.bytes >= STRETCH {
				self.filled = Some(((w.bytes as f64 * 8.0 / came.as_secs_f64()) as u64, w.last));
			}
			(w.from, w.sent.0, w.bytes) = (w.last, w.sent.1, 0);
		}
		// Those that came with the first one had no time of their own.
		if now > w.from {
			w.bytes += bytes;
		}
		(w.last, w.sent.1) = (now, w.sent.1.max(sent));
	}

	fn delivered(&mut self, now: Instant, bytes: u64, rtt: Duration) {
		// A slow link differs from a standstill: its ACKs keep trickling in.
		if now.duration_since(self.last_ack) >= STANDSTILL && rtt >= self.min_rtt.saturating_add(STANDSTILL) {
			self.resumed = Some(now);
		}
		// A link that has really become slower does the same again and again. But the last packet before a standstill can
		// look like a short one of its own.
		let (silent, since) = (self.silent(now), |at| now.duration_since(at));
		let alone = self
			.jammed
			.is_none_or(|at| since(at) >= LONG_JAM || 2 * silent >= since(at));
		if alone && silent >= JAM && rtt >= self.min_rtt.saturating_add(JAM) {
			self.jammed = Some(now);
		}
		// A Tailscale route can change without reconnecting. Age out both the
		// previous path's low RTT and its peak delivery rate after two halves.
		let age = now.duration_since(self.rotate);
		if age >= Duration::from_secs(5) {
			(self.peak, self.min_rtt) = if age < Duration::from_secs(10) {
				(self.next_peak, self.next_rtt)
			} else {
				(0, Duration::MAX)
			};
			(self.rotate, self.next_peak, self.next_rtt) = (now, 0, Duration::MAX);
		}
		self.min_rtt = self.min_rtt.min(rtt);
		self.next_rtt = self.next_rtt.min(rtt);
		let elapsed = now.duration_since(self.since);
		// Start a new interval before counting any part of the next ACK batch.
		if elapsed < Duration::from_millis(250) {
			self.acked += bytes;
			return;
		}
		// A recent peak lets a short reverse-path stall drain without halving throughput.
		let rate = (self.acked as f64 / elapsed.as_secs_f64()) as u64;
		self.peak = self.peak.max(rate);
		self.next_peak = self.next_peak.max(rate);
		let peak = self.peak.max(self.proven.load(Ordering::Relaxed));
		let goal = (BURST + (1.5 * peak as f64 * self.min_rtt.as_secs_f64()) as u64).max(INITIAL);
		// A single burst can be a handover. Two intervals above 10% suggest sustained overload.
		let heavy = self.lost > self.acked / 9 && self.lost >= 4 * u64::from(self.mtu);
		if heavy && self.heavy_loss {
			self.reduce(now);
		} else if self.backoff.is_none_or(|t| t <= self.since) {
			self.cwnd = (self.cwnd + self.acked).min(goal);
		}
		self.heavy_loss = heavy;
		(self.since, self.acked, self.lost) = (now, bytes, 0);
	}

	fn reduce(&mut self, now: Instant) {
		self.cwnd = (self.cwnd / 2).max(4 * u64::from(self.mtu));
		self.backoff = Some(now);
	}
}

impl Controller for Window {
	fn on_end_acks(&mut self, now: Instant, in_flight: u64, _: bool, _: Option<u64>) {
		(self.last_ack, self.outstanding) = (now, in_flight);
	}

	fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, _: bool, _: &RttEstimator) {
		self.waited(now, sent, bytes);
		self.delivered(now, bytes, now.duration_since(sent));
		self.in_a_row(now, sent, bytes);
	}

	fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, lost: u64) {
		if persistent {
			*self = Self {
				cwnd: 4 * u64::from(self.mtu),
				resumed: self.resumed,
				jammed: self.jammed,
				proven: self.proven.clone(),
				filled: self.filled,
				..Self::new(now, self.mtu)
			};
		} else if lost == 0 {
			// ECN marks from the same flight count once.
			if self.backoff.is_none_or(|t| sent > t) {
				self.reduce(now);
			}
		} else {
			self.lost += lost;
		}
	}

	fn on_mtu_update(&mut self, mtu: u16) {
		self.mtu = mtu;
		self.cwnd = self.cwnd.max(4 * u64::from(mtu));
	}

	// Don't count sent bytes: Quinn skips on_sent when a batch of unequal packets ends early.
	fn window(&self) -> u64 {
		probe_window(self.cwnd, self.outstanding, self.mtu, self.last_ack.elapsed())
	}

	fn initial_window(&self) -> u64 {
		INITIAL
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}

	fn into_any(self: Box<Self>) -> Box<dyn Any> {
		self
	}
}

// When a peer's address moves, Tailscale searches for it only while something is sent. A full
// window would leave that to Quinn's probes, which come half as often each time. Allow two more
// packets per 100 ms without an ACK. Quinn gives up after 10 s. An idle host gets no ACKs, so
// don't let its window keep growing.
fn probe_window(cwnd: u64, outstanding: u64, mtu: u16, quiet: Duration) -> u64 {
	match (quiet.as_millis() / 100).min(100) {
		0 => cwnd,
		n => cwnd.max(outstanding) + n as u64 * 2 * u64::from(mtu),
	}
}

pub(super) struct Viewer;

impl ControllerFactory for Viewer {
	fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
		let mut config = BbrConfig::default();
		config.initial_window(64 * 1024);
		Box::new(ViewerWindow {
			bbr: Bbr::new(Arc::new(config), mtu),
			mtu,
			last_ack: now,
			outstanding: 0,
		})
	}
}

#[derive(Clone)]
struct ViewerWindow {
	bbr: Bbr,
	mtu: u16,
	last_ack: Instant,
	outstanding: u64,
}

impl Controller for ViewerWindow {
	fn on_sent(&mut self, now: Instant, bytes: u64, last: u64) {
		self.bbr.on_sent(now, bytes, last);
	}

	fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, limited: bool, rtt: &RttEstimator) {
		self.bbr.on_ack(now, sent, bytes, limited, rtt);
	}

	fn on_end_acks(&mut self, now: Instant, in_flight: u64, limited: bool, largest: Option<u64>) {
		// Quinn can skip on_sent when a batch ends early. Use its own count.
		(self.last_ack, self.outstanding) = (now, in_flight);
		self.bbr.on_end_acks(now, in_flight, limited, largest);
	}

	fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, lost: u64) {
		self.bbr.on_congestion_event(now, sent, persistent, lost);
	}

	fn on_mtu_update(&mut self, mtu: u16) {
		self.mtu = mtu;
		self.bbr.on_mtu_update(mtu);
	}

	fn window(&self) -> u64 {
		probe_window(self.bbr.window(), self.outstanding, self.mtu, self.last_ack.elapsed())
	}

	fn initial_window(&self) -> u64 {
		self.bbr.initial_window()
	}

	fn metrics(&self) -> ControllerMetrics {
		self.bbr.metrics()
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}

	fn into_any(self: Box<Self>) -> Box<dyn Any> {
		Box::new(self.bbr)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn viewer_respects_bbr_until_acks_stop() {
		// Even with more data in flight than BBR's four-packet minimum.
		for (ms, expected) in [(99, 4800), (100, 9600), (199, 9600), (200, 12000), (60000, 247200)] {
			assert_eq!(probe_window(4800, 7200, 1200, Duration::from_millis(ms)), expected);
		}
		let now = Instant::now();
		let mut viewer = Arc::new(Viewer).build(now, 1200);
		assert_eq!(viewer.initial_window(), 64 * 1024);
		viewer.on_end_acks(now - Duration::from_secs(11), 80_000, true, None);
		viewer.on_mtu_update(1300);
		assert_eq!(viewer.clone_box().window(), 80_000 + 200 * 1300);
		viewer.on_end_acks(now + Duration::from_secs(60), 80_000, true, None);
		assert_eq!(viewer.window(), viewer.metrics().congestion_window);
		assert_eq!(viewer.window(), 64 * 1024);
	}

	#[test]
	fn paced_delivery_bounds_the_window_and_ages_out_peaks() {
		// Ahead of the real clock, so a slow test machine doesn't look like missing ACKs.
		let mut now = Instant::now() + Duration::from_secs(60);
		let mut w = Window::new(now, 1200);
		w.delivered(now, 500_000, Duration::from_millis(22));
		for _ in 0..80 {
			now += Duration::from_millis(250);
			w.on_congestion_event(now, now, false, 1200);
			w.delivered(now, 500_000, Duration::from_millis(22));
			assert_eq!(w.window(), BURST + 66_000);
		}
		for _ in 0..41 {
			now += Duration::from_millis(250);
			w.delivered(now, 100_000, Duration::from_millis(22));
		}
		assert_eq!(w.window(), INITIAL);
		for i in 1..=41 {
			now += Duration::from_millis(250);
			w.delivered(now, 100_000, Duration::from_millis(180));
			if i == 1 {
				assert_eq!(w.window(), INITIAL);
			}
		}
		assert!(w.window() > INITIAL);
	}

	#[test]
	fn a_full_window_opens_further_the_longer_no_ack_arrives() {
		let now = Instant::now();
		for (silent, outstanding, least) in [
			(150, 0, INITIAL + 2400),
			(150, INITIAL * 2, INITIAL * 2 + 2400),
			(1050, 0, INITIAL + 24_000),
			(60_000, 0, INITIAL + 240_000),
		] {
			let mut w = Window::new(now, 1200);
			w.on_end_acks(now - Duration::from_millis(silent), outstanding, false, None);
			assert!((least..=INITIAL * 2 + 240_000).contains(&w.window()));
			w.on_end_acks(now + Duration::from_secs(60), outstanding, false, None);
			assert_eq!(w.window(), INITIAL);
		}
	}

	#[test]
	fn a_queue_of_ours_tells_the_links_pace_and_others_traffic_does_not() {
		// Pairs of packets that leave every `left` us and come back every `came`, after a round trip of `rtt` ms at first.
		// With `still`, the link stands still for 150 ms after the fifth pair, and the next eight come at once.
		for (left, came, rtt, still, outstanding, carried) in [
			(3_100, 6_600, 80, false, 60_000, Some(3)), // Sent at 6.3 Mbps on a link of 3.
			(6_600, 6_600, 250, false, INITIAL, Some(3)), // The window is full, so ACKs set the pace.
			(6_600, 6_600, 80, false, 40_000, None),    // Somebody else's queue.
			(6_600, 6_600, 22, false, INITIAL, None),   // No queue.
			(40_000, 45_000, 80, false, 60_000, None),  // A trickle.
			(9_900, 19_800, 80, false, 60_000, Some(1)),
			(3_100, 6_600, 80, true, 60_000, None),
		] {
			let (start, us) = (Instant::now(), Duration::from_micros);
			let mut w = Window::new(start, 1200);
			w.delivered(start, 1200, us(20_000));
			for n in 0..if still { 15 } else { 30 } {
				let ends = came * 5 + 150_000;
				let came = match n {
					5..13 if still => ends,
					13.. if still => ends + came * (n - 12),
					_ => came * n,
				};
				let (sent, now) = (start + us(left * n), start + us(rtt * 1_000 + came));
				for _ in 0..2 {
					w.waited(now, sent, 1240);
				}
				w.on_end_acks(now, outstanding, false, None);
				let seen = w.filled.map(|(bps, _)| bps / 1_000_000);
				assert!(
					seen.is_none() || seen == carried,
					"{seen:?}: {left} {came} {rtt} {still}"
				);
			}
			assert_eq!(w.filled.is_some(), carried.is_some(), "{left} {came} {rtt} {still}");
			w.on_congestion_event(start, start, true, 1200);
			assert_eq!(w.filled.is_some(), carried.is_some());
		}
	}

	#[test]
	fn only_a_standstill_counts_as_one() {
		let (now, ms) = (Instant::now(), Duration::from_millis);
		// No ACK for this long, then one with this round trip: a long and a short standstill, two slow links, an idle host.
		for (silent, rtt, held) in [
			(143, 180, true),
			(70, 100, true),
			(45, 180, false),
			(20, 180, false),
			(2000, 35, false),
		] {
			let mut w = Window::new(now, 1200);
			w.delivered(now, 1200, ms(30));
			w.on_end_acks(now + ms(100), 0, false, None);
			w.delivered(now + ms(100 + silent), 1200, ms(rtt));
			assert_eq!(w.resumed.is_some(), held, "{silent} ms");
		}
	}

	#[test]
	fn a_short_standstill_shows_when_late_packets_come_and_a_slower_link_does_not() {
		// Two packets every 1.2 ms, 16 Mbps, for 2 s. The link stands still from the first number on for so long, then takes
		// `each` us for two. From `drops` on it carries 5.5 Mbps, with a buffer of so many ms. When do standstills end?
		let none = (2_000, 0);
		for (way, fast, stops, each, drops, ends) in [
			(3, true, &[(500, 100)][..], 0, none, &[600][..]),
			(3, true, &[(500, 100)], 200, none, &[600]), // The held ones come at the link's own pace.
			(3, true, &[(500, 60)], 200, none, &[560]),
			(3, true, &[(500, 190)], 200, none, &[690]),
			(3, true, &[(500, 25)], 200, none, &[]), // As late as the ACK of a single packet.
			(3, true, &[], 200, (500, 150), &[]),
			(3, true, &[], 200, (500, 20), &[]),
			(3, true, &[(500, 100)], 200, (600, 150), &[600]), // Only the rate control can tell what comes after it.
			(3, false, &[(500, 100)], 200, none, &[]),         // Nothing is proven, so it may be a slow link.
			(20, true, &[(500, 100)], 200, none, &[]),
			(3, true, &[(500, 100), (1_100, 100)], 200, none, &[600, 1_200]),
			(3, true, &[(500, 60), (680, 50)], 200, none, &[560]), // Again and again is a bad link.
		] {
			let (t, us) = (Instant::now(), |n: u64| Duration::from_micros(n));
			let mut w = Window::new(t, 1200);
			w.proven.store(u64::from(fast) * 5_000_000, Ordering::Relaxed);
			let (mut free, mut seen) = (0, vec![]);
			for sent in (0..2_000_000).step_by(1_200) {
				let start = free.max(sent);
				if sent >= drops.0 * 1_000 && start - sent > drops.1 * 1_000 {
					continue; // The buffer is full.
				}
				let stop = stops
					.iter()
					.find(|s| (s.0 * 1_000..(s.0 + s.1) * 1_000).contains(&start));
				let start = stop.map_or(start, |s| (s.0 + s.1) * 1_000);
				free = start + if sent >= drops.0 * 1_000 { 3_490 } else { each };
				let now = t + us(free + 2_000 * way);
				let before = w.jammed;
				w.delivered(now, 2_400, now - (t + us(sent)));
				w.on_end_acks(now, 0, false, None);
				if w.jammed != before {
					seen.push((free / 1_000) as i64);
				}
			}
			let same = seen.len() == ends.len() && seen.iter().zip(ends).all(|(a, b)| (a - b).abs() <= 2);
			assert!(
				same,
				"{seen:?} instead of {ends:?}, {way} ms, {fast}, {stops:?}, {each}, {drops:?}"
			);
		}
	}

	#[test]
	fn only_a_picture_without_any_answer_can_be_held_up() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		// The last picture left so many ms after the last ACK, or before it, and now it's so many ms after that ACK.
		for (left, now, fast, stands) in [
			(10, 130, true, true),
			(10, 25, true, false),
			(10, 130, false, false),
			(10, 450, true, false),  // Too long for a short one.
			(-20, 130, true, false), // Something has come since. So the link works, and what is missing is lost.
		] {
			let mut w = Window::new(t, 1200);
			w.proven.store(u64::from(fast) * 5_000_000, Ordering::Relaxed);
			w.delivered(t, 1200, ms(7));
			w.on_end_acks(t + ms(100), 0, false, None);
			let left = t + ms((100 + left) as u64);
			assert_eq!(w.stands(left, t + ms(100 + now)), stands, "{now} {fast}");
		}
	}

	#[test]
	fn back_off_on_sustained_loss_ecn_and_persistent_congestion() {
		let start = Instant::now() + Duration::from_secs(60);
		let mut w = Window::new(start, 1200);
		w.delivered(start, 100_000, Duration::from_millis(22));
		for i in 1..=2 {
			let now = start + Duration::from_millis(250 * i);
			w.on_congestion_event(now, start, false, 20_000);
			w.delivered(now, 100_000, Duration::from_millis(22));
			assert_eq!(w.window(), INITIAL / i);
		}
		let now = start + Duration::from_millis(750);
		for _ in 0..2 {
			w.on_congestion_event(now, now, false, 0);
			assert_eq!(w.window(), INITIAL / 4);
		}
		w.on_congestion_event(now, now, true, 4800);
		assert_eq!(w.window(), 4800);
		w.delivered(now, 12_000, Duration::from_millis(22));
		w.delivered(now + Duration::from_millis(250), 1200, Duration::from_millis(22));
		assert_eq!(w.window(), 16_800);
	}

	#[test]
	fn a_row_shows_what_the_link_carries_and_a_pause_ends_it() {
		let (t, us) = (Instant::now(), Duration::from_micros);
		// Packets of 1200 bytes, seven at once and then one each `gap`. A link that needs `each` for one, 5 ms away. Two are
		// answered together, and the last one alone, 25 ms later.
		for (gap, each, mbps) in [
			(100, 50, Some(101)),
			(100, 200, Some(45)),
			(700, 100, Some(14)),
			(4500, 100, None),
		] {
			let (mut w, mut free, mut waits) = (Window::new(t, 1200), t, None);
			for n in 0..61_u64 {
				let sent = t + us(gap * n.saturating_sub(7));
				free = free.max(sent) + us(each);
				if let Some(before) = waits.replace(sent) {
					w.in_a_row(free + us(10_000), before, 1200);
					w.in_a_row(free + us(10_000), sent, 1200);
					waits = None;
				}
			}
			w.in_a_row(free + us(35_000), waits.unwrap(), 1200);
			let found = w.long_row().map(|c| c.bps(c.left.max(c.came)) / 1_000_000);
			assert_eq!(found, mbps, "{gap} {each}");
			// It says nothing about what a standstill held back, and only a proven rate widens the window, for as long as it lasts.
			w.resumed = Some(free);
			assert!(w.long_row().is_none());
			let shared = w.proven.clone();
			w.on_congestion_event(t, t, true, 1200);
			for (n, proven) in [(0, 0), (40, 12_500_000), (80, 0)] {
				shared.store(proven, Ordering::Relaxed);
				for n in n..n + 40 {
					w.delivered(t + us(250_000 * n), 12_000, us(10_000));
				}
				let goal = BURST + (1.5 * proven as f64 * 0.01) as u64;
				assert_eq!(w.window(), goal.max(INITIAL));
			}
		}
	}
}
