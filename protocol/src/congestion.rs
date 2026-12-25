//! The host encoder reacts to forward delay and lost pictures.
//! Limit outstanding bytes before that feedback can return. Quinn's BBR can
//! stay in startup on paced traffic, growing its window with every ACK.
//! The viewer keeps BBR for input and clipboard traffic.
use std::{
	any::Any,
	sync::Arc,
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

pub(super) struct Media;

/// When the path last moved again after a standstill. Everything sent before that arrived at once.
pub fn resumed(connection: &Connection) -> Option<Instant> {
	connection
		.congestion_state()
		.into_any()
		.downcast::<Window>()
		.ok()?
		.resumed
}

impl ControllerFactory for Media {
	fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
		Box::new(Window::new(now, mtu))
	}
}

#[derive(Clone)]
struct Window {
	mtu: u16,
	cwnd: u64,
	last_ack: Instant,
	resumed: Option<Instant>,
	outstanding: u64,
	since: Instant,
	acked: u64,
	lost: u64,
	heavy_loss: bool,
	min_rtt: Duration,
	next_rtt: Duration,
	peak: u64,
	next_peak: u64,
	rotate: Instant,
	backoff: Option<Instant>,
}

impl Window {
	fn new(now: Instant, mtu: u16) -> Self {
		Self {
			mtu,
			cwnd: INITIAL,
			last_ack: now,
			resumed: None,
			outstanding: 0,
			since: now,
			acked: 0,
			lost: 0,
			heavy_loss: false,
			min_rtt: Duration::MAX,
			next_rtt: Duration::MAX,
			peak: 0,
			next_peak: 0,
			rotate: now,
			backoff: None,
		}
	}

	fn delivered(&mut self, now: Instant, bytes: u64, rtt: Duration) {
		// A slow link differs from a standstill: its ACKs keep trickling in.
		if now.duration_since(self.last_ack) >= STANDSTILL && rtt >= self.min_rtt.saturating_add(STANDSTILL) {
			self.resumed = Some(now);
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
		let goal = (BURST + (1.5 * self.peak as f64 * self.min_rtt.as_secs_f64()) as u64).max(INITIAL);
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
		self.delivered(now, bytes, now.duration_since(sent));
	}

	fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, lost: u64) {
		if persistent {
			*self = Self {
				cwnd: 4 * u64::from(self.mtu),
				resumed: self.resumed,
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
}
