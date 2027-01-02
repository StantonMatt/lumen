//! The rate on a link that has shown that it carries far more than usual. Until then, and at the first sign of a queue or a
//! loss, the usual rate control goes on as if this didn't exist.

use std::time::{Duration, Instant};

use lumen_protocol::Carried;

/// A question of its own needs about this long, until the next picture begins to be encoded. A picture that comes later than
/// `APART` may be the start of a movement.
const NEEDS: Duration = Duration::from_millis(30);
const APART: Duration = Duration::from_millis(100);
/// A viewer that hasn't been near for so long has left the house.
const LEFT: Duration = Duration::from_secs(3);
/// Below this, a link gets the usual rates.
pub(super) const FAST: u64 = 20_000_000;
/// What sharpening at its usual pace of 13 Mbps shows only on a link with room to spare.
const HINT: u64 = 11_000_000;
/// An app has no sharpening. So the later parts of a page ask for the hint, at that pace and in this size: they leave a queue
/// of about 45 ms on a link of 5.5 Mbps. Never the first part, as that may be the start of a movement.
const SMALL: u64 = 13_000_000;
const SMALL_BYTES: usize = 50_000;
/// A smaller picture gets no answer: headers and the first and last packets don't count for a row.
pub(super) const SMALLEST: usize = lumen_protocol::ROW + 3_500;
/// The pace of the first question, so far above `FAST` that bundled ACKs don't hide the answer.
const FIRST: u64 = 30_000_000;
/// No question with sharpening takes longer than this at its own pace, until twice `FAST` is proven. A link of 12 to 14 Mbps
/// then has a queue of about 20 ms after the first one, and one that has just dropped not much more after the second. An
/// app's ordinary pictures ask in the size they have: a page of 200 kB leaves about 70 ms on a link of 13 Mbps.
const SHORT: Duration = Duration::from_millis(16);
/// On a fast link, so many bytes of ours may be on their way when the next question goes out before the last one is answered.
/// Several in a row would overfill a router's buffer. An answer takes a round trip and `BACK`, then it doesn't count any more.
const UNANSWERED: f64 = 120_000.0;
const BACK: Duration = Duration::from_millis(20);
/// Forward queue in ms at which it's over, and one that is more than ordinary delay noise, also on Wi-Fi.
const QUEUE: u32 = 25;
const RISING: u32 = 12;
/// A round trip this much longer than before is another route. A queue of ours ends the rate sooner.
const MOVED: Duration = Duration::from_millis(40);
/// Wi-Fi and the lab's link let packets and ACKs go in bundles of up to this long.
const BUNDLED: Duration = Duration::from_millis(5);
/// A question that was too much for the link shows it within this time and a round trip.
const ANSWERED: Duration = Duration::from_millis(300);
/// So long after a standstill, reports still tell of pictures from before it.
const SETTLES: Duration = Duration::from_millis(50);
/// And so long it may go on after that without a sign that the link is as fast as before.
const PROOF: Duration = Duration::from_millis(400);
/// Jitter hardly ever lasts this long.
const LASTS: Duration = Duration::from_millis(200);
/// Two losses this close together aren't chance.
const SOON: Duration = Duration::from_secs(1);
/// After this time without a new measurement, only half of it counts.
const STALE: Duration = Duration::from_secs(60);
/// After this time without one, the link may already be another one at the same distance. The next picture is then no
/// larger than at this rate. Sharpening waits once more is on its way than that carries in a round trip, or than this many
/// bytes on a short way.
const RESTED: Duration = Duration::from_secs(8);
const CAREFUL: u64 = 36_000_000;
const UNSURE: f64 = 55_000.0;
/// The time until the next question after some that showed nothing new, after one that was too much, and after an end.
/// Doubled each time.
const AGAIN: Duration = Duration::from_secs(2);
const LONGEST: Duration = Duration::from_secs(60);
/// A fast rate that ends this soon was probably never there: a slow link can let a lot through at once after a pause.
/// Then the wait is longer, and three times as long each time it happens again.
const WRONG: Duration = Duration::from_secs(5);
const LONGER: Duration = Duration::from_secs(10);

/// Why a fast rate ended.
#[derive(Clone, Copy, Debug)]
enum End {
	Queue,
	Loss,
	/// Not even half of what we sent came through.
	Slow,
	Route,
}

pub(super) struct Fast {
	ceiling: u64,
	/// The most that an app sends at. There any large picture may ask what the link carries, not only sharpening.
	pub(super) app: Option<u64>,
	/// A key picture is due, so the viewer can't show a Mac's next one any more. It mustn't hold the key picture up. A phone
	/// as host doesn't say which picture it was asked for, so there it's never set.
	pub(super) useless: bool,
	/// The app's next picture goes on with a page.
	pub(super) part: bool,
	/// Once somebody has said that the viewer is in the same house: how many questions in a row were too much there.
	pub(super) near: Option<u32>,
	/// Since when it has been elsewhere.
	away: Option<Instant>,
	/// There, a row that came back too slowly after a question. A single one can be late by chance.
	tardy: Option<Instant>,
	/// What the link has carried, and when a row of packets last came through.
	pub(super) carried: u64,
	at: Instant,
	/// When sharpening may next ask for more, how long it waits after that, and how often it has asked in vain.
	next: Instant,
	/// The last question: when, and its pace.
	asked: Option<(Instant, u64)>,
	wait: Duration,
	vain: u32,
	/// The last fall, also of a question that asked too much, and the wait after the next one. When a fast rate last ended.
	fell: (Option<Instant>, Duration),
	/// Until then it doesn't ask again after the last one.
	wait_until: Instant,
	over: Option<(Instant, End)>,
	/// The round trip of the last link that has carried twice `FAST`.
	proven: Option<Duration>,
	/// For the session log: when the session began, how long until it was first fast, when it last became fast, how long it was
	/// before that, the most a link has carried, and the ends by reason.
	new: Instant,
	first: Option<Duration>,
	began: Instant,
	fast: Duration,
	most: u64,
	ends: [u32; 4],
	/// When the link last let everything through again after a standstill. What comes right after that tells nothing about its
	/// pace.
	pub(super) jammed: Option<Instant>,
	/// The standstill that would have ended the fast rate, until the link shows that it's still fast.
	trial: Option<Instant>,
	/// The last row, and how many before it came back slower than they left.
	last: Option<Carried>,
	behind: u32,
	/// The last row that left faster than `carried`. Two together tell what the link carries. Any single one can be early or
	/// late by chance.
	row: Option<Carried>,
	/// When a sharpening burst last found the link full.
	full: Option<Instant>,
	/// The shortest round trip since nothing was proven.
	way: Duration,
	/// Rows from before this say nothing any more.
	since: Instant,
	/// Reports in a row with a rising queue.
	rising: u32,
	/// What was sent lately, fading, as of then.
	load: (Instant, f64),
	/// The last picture, and how long it came after the one before.
	drew: (Instant, Duration),
	/// The same for only the pictures that are large enough to show what the link carries.
	large: (Instant, f64),
	/// Since when there has been a queue and the last report of it, when the rate last went down a little, and when a picture last got lost.
	waits: Option<(Instant, Instant)>,
	lowered: Instant,
	lost: Option<Instant>,
}

impl Fast {
	pub fn new(ceiling: u64, now: Instant) -> Self {
		Self {
			ceiling,
			app: None,
			useless: false,
			part: false,
			near: None,
			away: None,
			tardy: None,
			carried: 0,
			at: now,
			next: now,
			asked: None,
			wait: AGAIN,
			vain: 0,
			fell: (None, AGAIN),
			wait_until: now,
			over: None,
			proven: None,
			new: now,
			first: None,
			began: now,
			fast: Duration::ZERO,
			most: 0,
			ends: [0; 4],
			jammed: None,
			trial: None,
			last: None,
			behind: 0,
			row: None,
			full: None,
			way: Duration::MAX,
			since: now,
			rising: 0,
			load: (now, 0.0),
			drew: (now, Duration::ZERO),
			large: (now, 0.0),
			waits: None,
			lowered: now,
			lost: None,
		}
	}

	/// The viewer is in the same house. So the next large picture asks at once, and again after each end once the wait is over:
	/// on a calm screen nothing else would. A link there that has never been fast is only asked twice. What was before the first
	/// time says nothing: a relay may have carried it. True if that's news.
	pub fn near(&mut self, now: Instant) -> bool {
		let news = self.near.is_none() && self.carried < HINT;
		let bad = *self.near.get_or_insert(0);
		self.away = None;
		if self.carried < HINT && (bad < 2 || self.first.is_some()) {
			(self.carried, self.since, self.asked, self.row, self.tardy) = (HINT, now, None, None, None);
		}
		if news {
			(self.waits, self.lost) = (None, None);
			(self.next, self.wait_until, self.wait, self.vain) = (now, now, AGAIN, 0);
			self.fell = (None, AGAIN);
		}
		news
	}

	/// The viewer isn't near right now. Once it has left the house, a hint that only `near` has given doesn't count any more.
	pub fn away(&mut self, now: Instant) {
		self.away.get_or_insert(now);
		if self.near.is_some() && !self.is_home(now) && self.carried == HINT {
			self.carried = 0;
		}
	}

	/// Whether the rules for a link at home count. A disturbance there makes the way longer too, but not for long.
	fn is_home(&self, now: Instant) -> bool {
		self.near.is_some() && self.away.is_none_or(|at| now.saturating_duration_since(at) < LEFT)
	}

	/// The rate for everything on a fast link. A fifth stays free for others.
	pub fn rate(&self, now: Instant) -> Option<u64> {
		let old = now.saturating_duration_since(self.at) > STALE;
		(self.carried >= FAST)
			.then(|| (self.carried * 4 / 5).min(self.app.unwrap_or(self.ceiling)) / if old { 2 } else { 1 })
	}

	/// The same for the size of a picture.
	pub fn size_rate(&self, now: Instant) -> Option<u64> {
		self.rate(now)
			.map(|bps| if self.rested(now) { bps.min(CAREFUL) } else { bps })
	}

	fn rested(&self, now: Instant) -> bool {
		now.saturating_duration_since(self.at) > RESTED
	}

	/// Whether sharpening has to wait for the first row after a rest. A spinner's small pictures never bring one.
	pub fn unsure(&self, now: Instant) -> bool {
		let most = (CAREFUL as f64 / 8.0 * self.way.as_secs_f64()).max(UNSURE);
		self.carried >= FAST && self.rested(now) && self.decayed(self.large, now) >= most
	}

	/// The pace of a question that goes out by itself, with data that the viewer throws away. Only at home, so that the link is
	/// known to be fast before something large comes. Not any more after a few that were too much or showed nothing new, until a
	/// picture has asked.
	pub fn probe(&self, now: Instant) -> Option<u64> {
		let most = if self.first.is_some() { 5 } else { 2 };
		let waits = if self.hopes(now) { 4 * AGAIN } else { AGAIN };
		// Between two pictures of an animation, or once it has ended. The next one would cut it off.
		let (since, gap) = (now.saturating_duration_since(self.drew.0), self.drew.1);
		let calm = if gap > APART {
			since >= APART - NEEDS
		} else {
			since + NEEDS <= gap || since >= gap + NEEDS
		};
		let open = (HINT..2 * FAST).contains(&self.carried) && self.wait <= waits;
		let open = open && calm && self.near.is_some_and(|bad| bad < most);
		self.ask(now).filter(|_| open)
	}

	/// Whether `row` tells something about a question asked after `at`.
	pub fn answers(&self, row: &Carried, at: Instant) -> bool {
		self.asked.is_some_and(|(asked, _)| asked > at && row.start >= asked)
	}

	/// Near, and not known to be fast.
	fn hopes(&self, now: Instant) -> bool {
		self.is_home(now) && (HINT..FAST).contains(&self.carried)
	}

	/// The pace of a sharpening picture that asks whether the link carries more: first a little, then twice as much.
	pub fn ask(&self, now: Instant) -> Option<u64> {
		let open = |(t, _)| self.at < t && now.saturating_duration_since(t) < self.way.saturating_add(BACK);
		if self.carried >= FAST && self.asked.is_some_and(open) && self.loaded(now) > UNANSWERED {
			return None;
		}
		let more = match self.carried {
			..HINT => self.app.map(|_| SMALL)?,
			HINT..FAST => FIRST,
			_ => self.carried * 2,
		};
		let more = more.min(self.ceiling);
		(self.ceiling >= FAST && now >= self.next && more >= self.carried * 5 / 4).then_some(more)
	}

	/// The most bytes for a sharpening picture at `bps`. Only a question has a limit.
	pub fn room(&self, bps: u64, now: Instant) -> u64 {
		if self.carried < 2 * FAST && self.ask(now) == Some(bps) {
			bps / 8 * SHORT.as_millis() as u64 / 1000
		} else {
			u64::MAX
		}
	}

	/// Whether an app's picture of `bytes` may ask at `bps`.
	pub fn fits(&self, bps: u64, bytes: usize, now: Instant) -> bool {
		let small = bytes <= SMALL_BYTES;
		bytes >= SMALLEST
			&& (bps > SMALL && (small || (self.near.is_none_or(|bad| bad == 0) || !self.is_home(now)))
				|| self.part && small)
	}

	/// A sharpening burst has found the link full at `bps`. One that is full below `FAST` gets no question for a while: it
	/// could be on its way just when the link drops, and its queue would cost the usual rate a cut. Only a short while the
	/// first time, as a single queue can be Wi-Fi's. The one after a question is its own.
	pub fn full(&mut self, bps: u64, now: Instant) {
		let within = |t: Option<Instant>, d| t.is_some_and(|t| now.saturating_duration_since(t) <= d);
		let answered = ANSWERED.saturating_add(self.way);
		if bps >= FAST || self.carried >= FAST {
			return;
		}
		if within(self.fell.0, answered) || within(self.asked.map(|(t, _)| t), answered) {
			return;
		}
		if within(self.full, LASTS) {
			return; // Still the same queue.
		}
		let again = within(self.full.replace(now), LONGEST);
		// At home a link that was fast is rather disturbed.
		let wait = match again {
			_ if self.is_home(now) && self.first.is_some() => AGAIN,
			true => LONGEST,
			false => LONGER,
		};
		self.wait_until = self.wait_until.max(now + wait);
		self.next = self.next.max(self.wait_until);
	}

	/// One has asked.
	pub fn asked(&mut self, now: Instant) {
		self.asked = self.ask(now).map(|bps| (now, bps)).or(self.asked);
		self.vain += 1;
		if self.vain >= 4 {
			// Without even the hint it's a slow link, and that isn't asked with every page.
			let (wait, longer) = if self.carried < HINT {
				(self.wait.max(LONGER), LONGEST)
			} else {
				(self.wait, self.wait * 2)
			};
			(self.next, self.vain, self.wait) = (now + wait, 0, longer.min(LONGEST));
		}
	}

	/// The round trip is `rtt` now. True if a fast rate ends with that: Tailscale can take another route at any time, such as
	/// mobile data instead of Wi-Fi, and what was proven doesn't count there. The sound shows it even while the screen rests.
	/// Right after we have sent something it's rather a queue of ours, which must not end the wait after a question in vain.
	pub fn moves(&mut self, rtt: Duration, now: Instant) -> bool {
		self.way = if self.carried < HINT { rtt } else { self.way.min(rtt) };
		let why = if self.loaded(now) < 10_000.0 {
			End::Route
		} else {
			End::Queue
		};
		if self.trial.is_some_and(|at| now.saturating_duration_since(at) >= PROOF) {
			// Who has hardly sent anything couldn't show it either. Then it's like any other rest.
			if matches!(why, End::Queue) {
				self.jammed = None; // Another one doesn't give it more time.
				return self.falls(why, now);
			}
			self.trial = None;
		}
		// It's an average, so after a standstill it stays longer for a while.
		let stood = self.jammed.is_some_and(|at| now.saturating_duration_since(at) < LASTS);
		rtt > self.way + MOVED && !stood && self.falls(why, now)
	}

	/// A row of packets has passed the link. The same one can come again with more of its packets. True if it ends a fast
	/// rate.
	pub fn learn(&mut self, row: Carried, now: Instant) -> bool {
		if self.ceiling < FAST || row.start <= self.since || self.row == Some(row) {
			return false;
		}
		// Not even half of what we send: every further picture would only make the queue longer.
		let late = row.came > row.left + Duration::from_millis(u64::from(QUEUE));
		if late && self.rate(now).is_some_and(|rate| row.bps(row.came) < rate / 2) {
			return self.falls(End::Slow, now);
		}
		self.at = self.at.max(row.start);
		if self
			.rate(now)
			.is_some_and(|rate| row.bps(row.left.max(row.came)) >= rate / 2)
		{
			self.trial = None;
		}
		// A slow local network. The viewer reports a queue only with the next picture, as it measures at the first packet. Wi-Fi
		// can hold up a short row by as much, but hardly two.
		let answers = self.asked.is_some_and(|(at, _)| row.start >= at) && row.bps(row.left) >= HINT;
		if self.hopes(now) && answers {
			let tardy = (row.bps(row.came) < HINT).then_some(row.start);
			let last = std::mem::replace(&mut self.tardy, tardy);
			if tardy.is_some() && (late || last.is_some_and(|at| at != row.start)) {
				return self.falls(End::Slow, now);
			}
		}
		// Row after row came back slower than it left: the link carries less than was proven, and the next pictures would wait.
		// ACKs that come bundled can make a link look faster than it is.
		if let Some(last) = self.last.replace(row).filter(|last| last.start != row.start) {
			let slower =
				last.came > last.left + BUNDLED && self.rate(now).is_some_and(|rate| last.bps(last.came) < rate);
			self.behind = if slower { self.behind + 1 } else { 0 };
			if self.behind >= 2 {
				self.lower(now);
			}
		}
		if row.bps(row.left) < self.carried * 11 / 10 {
			return false;
		}
		let Some(last) = self.row.replace(row).filter(|last| last.start != row.start) else {
			return false;
		};
		let both = Carried {
			start: row.start,
			bytes: last.bytes + row.bytes,
			left: last.left + row.left,
			came: last.came + row.came,
		};
		// Short rows leave faster than they should, because the sender makes up for short pauses later. None proves more than
		// what was asked, and none makes it fast without a question.
		let asked = self.asked.map_or(FAST - 1, |(_, bps)| bps);
		let bps = both.bps(both.left.max(both.came)).min(asked);
		if bps >= HINT.max(self.carried * 23 / 20) {
			self.most = self.most.max(bps);
			if bps >= 2 * FAST {
				// The minutes for a wrong rate before that don't count for it, but only this once.
				if !self.is_proven() {
					self.fell.1 = AGAIN;
				}
				self.proven = Some(self.way);
			}
			if self.carried < FAST && bps >= FAST {
				self.began = now;
				self.first.get_or_insert(now - self.new);
				self.near = self.near.map(|_| 0);
				tracing::debug!(target: "lumen::native", "Fast link: {} kbps", bps / 1000);
			}
			// It answers the last question, so the next one may follow at once. The first sign of room answers nothing.
			if self.asked.is_some() {
				(self.next, self.wait, self.vain) = (self.wait_until.max(now), AGAIN, 0);
			}
			(self.carried, self.since, self.row) = (bps, row.start, None);
		}
		false
	}

	pub fn drew(&mut self, now: Instant) {
		self.drew = (now, now.saturating_duration_since(self.drew.0));
	}

	pub fn sent(&mut self, bytes: usize, now: Instant) {
		self.load = (now, self.loaded(now) + bytes as f64);
		if bytes >= lumen_protocol::ROW {
			self.large = (now, self.decayed(self.large, now) + bytes as f64);
		}
	}

	/// The bytes of about the last 0.1 s, and of a round trip more: a report is that much older than what it tells.
	fn loaded(&self, now: Instant) -> f64 {
		self.decayed(self.load, now)
	}

	fn decayed(&self, (at, bytes): (Instant, f64), now: Instant) -> f64 {
		let since = now.saturating_duration_since(at).as_secs_f64();
		bytes * (-since / (0.1 + self.way.as_secs_f64())).exp()
	}

	/// The queue is `queue` ms long. True if a fast rate ends with that.
	pub fn waits(&mut self, queue: u32, now: Instant) -> bool {
		// It can only be ours if we have just sent nearly half a picture.
		let ours = self
			.size_rate(now)
			.is_none_or(|rate| self.loaded(now) >= rate as f64 / 1200.0);
		// Reports come only with pictures. Two that are far apart don't show what was in between.
		let since = match self.waits {
			Some((since, last)) if now.saturating_duration_since(last) <= LASTS => since,
			_ => now,
		};
		self.waits = Some((since, now));
		if queue < RISING && ours && !self.settles(now) {
			self.trial = None;
		}
		if queue < QUEUE {
			self.waits = None;
		} else if ours || now.saturating_duration_since(since) >= LASTS {
			return self.falls(End::Queue, now);
		}
		self.rising = if queue >= RISING && ours { self.rising + 1 } else { 0 };
		if self.rising >= 3 {
			self.lower(now);
		}
		false
	}

	/// A picture got lost while the queue was `queue` ms long. On Wi-Fi a packet gets lost now and then without any reason
	/// to send much less. True if a fast rate ends with that.
	pub fn loses(&mut self, queue: u32, now: Instant) -> bool {
		if self.settles(now) {
			return self.falls(End::Loss, now);
		}
		let again = self
			.lost
			.replace(now)
			.is_some_and(|t| now.saturating_duration_since(t) < SOON);
		// While it isn't fast yet, our question may have been too much.
		if again || queue >= RISING || self.carried < FAST {
			return self.falls(End::Loss, now);
		}
		self.lower(now);
		false
	}

	/// What we send may be a little too much.
	fn lower(&mut self, now: Instant) {
		if self.carried >= FAST && now >= self.lowered + LASTS {
			// Less than an app sends at, or it would change nothing the first time.
			let carried = self.app.map_or(self.carried, |most| self.carried.min(most * 5 / 4));
			(self.carried, self.lowered) = ((carried * 4 / 5).max(FAST), now);
			(self.rising, self.behind, self.row, self.next) = (0, 0, None, self.next.max(now + AGAIN));
		}
	}

	/// Whether this is still the link that has carried twice `FAST`. The shortest round trip since it got faster tells, as a
	/// queue or a short jam doesn't change it.
	fn is_proven(&self) -> bool {
		self.proven.is_some_and(|way| self.way <= way.saturating_add(MOVED))
	}

	/// The link stood still a moment ago. That says nothing about what it carries.
	fn settles(&self, now: Instant) -> bool {
		self.rate(now).is_some()
			&& self
				.jammed
				.is_some_and(|at| now.saturating_duration_since(at) < SETTLES)
	}

	fn falls(&mut self, why: End, now: Instant) -> bool {
		if self.settles(now) {
			self.trial = self.trial.or(self.jammed);
			return false;
		}
		self.trial = None;
		// Only what follows a question soon is an answer to it. Anything else must not make it wait, or wait longer.
		let answered = ANSWERED.saturating_add(self.way);
		let answer = |(t, _)| now.saturating_duration_since(t) <= answered;
		let tried = self.hopes(now) && !matches!(why, End::Route);
		if tried {
			// Nothing has been tried yet, or Wi-Fi has lost something long after it, so it was no answer.
			if self.asked.is_none() || matches!(why, End::Loss) && !self.asked.is_some_and(answer) {
				return false;
			}
			self.near = self.near.map(|bad| bad + 1);
		}
		if self.carried < HINT && !self.asked.is_some_and(answer) {
			return false;
		}
		let carried = self.carried;
		let was = carried >= FAST;
		// What is still on its way was sent too fast to say anything.
		(self.carried, self.since, self.row, self.rising, self.waits) = (0, now, None, 0, None);
		(self.last, self.behind) = (None, 0);
		if !(self.asked.take().is_some_and(answer) || was || tried) {
			if matches!(why, End::Route) {
				(self.next, self.wait_until, self.wait, self.vain) = (now, now, AGAIN, 0);
			}
			return false;
		}
		// A link that was fast for a while may be asked again soon, unless it often ends. One that never was gets more time.
		// After three questions in vain it's minutes, as the letters behind them come late. But no burst of a slow link looks
		// like twice `FAST`: a rate on one that has carried that much was only disturbed, however soon it ended.
		// At home it's hardly ever the link either.
		let home = self.is_home(now);
		let real = was && (self.is_proven() || home);
		let short = !real && (!was || now.saturating_duration_since(self.began) < WRONG);
		let (least, most, more) = if short && !matches!(why, End::Route) {
			(LONGER, 4 * LONGEST, 3)
		} else {
			(AGAIN, LONGEST, 2)
		};
		// At home only bad answers in a row make it wait longer, and Wi-Fi loses something every now and then.
		let (wait, later) = match (self.near.filter(|_| tried), self.fell) {
			(Some(bad), (_, later)) => ((AGAIN * (1 << (bad - 1).min(5))).min(LONGEST), later),
			(_, (_, later)) if home && was && matches!(why, End::Loss) => (AGAIN, later),
			(_, (Some(at), wait)) if now.saturating_duration_since(at) < 2 * wait.max(LONGEST) => {
				let wait = wait.max(least).min(most);
				(wait, (wait * more).min(most))
			},
			_ => (least, (least * more).min(most)),
		};
		self.fell = (Some(now), later);
		self.wait_until = self.wait_until.max(now + wait);
		(self.next, self.wait, self.vain) = (self.wait_until, AGAIN, 0);
		if was {
			self.over = Some((now, why));
			self.ends[why as usize] += 1;
			self.fast += now.saturating_duration_since(self.began);
			tracing::debug!(target: "lumen::native", "Fast link: over ({why:?}, {} kbps)", carried / 1000);
		}
		was
	}

	/// For the session log.
	pub fn summary(&self, now: Instant) -> String {
		let running = self.rate(now).map_or(Duration::ZERO, |_| now - self.began);
		let [queue, loss, slow, route] = self.ends;
		format!(
			"fast_s={:.1} most_kbps={} ends: queue={queue} loss={loss} slow={slow} route={route} first_s={:.1}",
			(self.fast + running).as_secs_f64(),
			self.most / 1000,
			self.first.map_or(f64::NAN, |after| after.as_secs_f64())
		)
	}

	/// Whether a fast rate has ended since `at`.
	pub fn over_since(&self, at: Instant) -> bool {
		self.over.is_some_and(|(over, _)| over >= at)
	}

	/// Whether a full link ended the last one.
	pub fn over_by_queue(&self) -> bool {
		matches!(self.over, Some((_, End::Queue | End::Slow)))
	}
}

#[cfg(test)]
mod tests {
	use super::super::adaptive::AdaptiveRate;
	use super::*;

	/// A minute with a movement of 15 pictures every 2 s and sharpening after it, on a link that carries `mbps` at a time.
	/// Returns every decision, and the largest budget for a picture.
	fn session(ceiling: u64, mbps: impl Fn(u64) -> u64) -> (Vec<(u32, Option<u32>, u64)>, u32) {
		let (t0, ms) = (Instant::now(), Duration::from_millis);
		let mut rate = AdaptiveRate::new(20_000_000, 16_000_000, 60, t0);
		rate.fast = Fast::new(ceiling, t0);
		let (mut log, mut most, mut free, mut id, mut last) = (Vec::new(), 0, t0, 0, None);
		for n in 0..3750 {
			let now = t0 + ms(16 * n);
			// What came back in the meantime.
			rate.passed(Duration::from_millis(12), last, now);
			let queue = free.saturating_duration_since(now).as_millis() as u32;
			rate.report_path(12, queue, now);
			rate.learn(id, queue, 0, now);
			let (moving, sharpening) = (n % 125 < 15, (18..26).contains(&(n % 125)));
			let video = rate.encoder_bps(now);
			let refine = rate.refine_encoder_bps(now, true).filter(|_| sharpening);
			log.push((video, refine, rate.snapshot().0));
			let Some(bps) = refine.or(moving.then_some(video)) else {
				continue;
			};
			most = most.max(video);
			id += 1;
			let bytes = bps as usize / 480 * 9 / 10;
			let wire = bytes * 21 / 20;
			let (_, _, (pace, _)) = rate.plan_native_frame(
				(bytes / 1150 + 1, wire),
				|_| wire,
				(false, sharpening, sharpening),
				None,
				[0; 3],
				now,
			);
			if sharpening {
				rate.begin_optional(id, now);
				rate.charge_optional((wire, 1), (wire, 1), (pace, now));
			}
			let took = |bytes: usize, bps: u64| Duration::from_secs_f64(bytes as f64 * 8.0 / bps as f64);
			free = free.max(now) + took(wire, mbps(n / 62) * 1_000_000);
			// The first packets leave without a pause and don't count.
			let counted = wire.saturating_sub(8_400);
			let left = took(counted, pace);
			last = (wire >= lumen_protocol::ROW).then_some(Carried {
				start: now,
				bytes: counted as u64,
				left,
				came: left.max(free - now),
			});
		}
		(log, most)
	}

	#[test]
	fn slow_links_never_notice() {
		for mbps in [2, 3, 5, 6, 8, 10, 12] {
			assert!(session(100_000_000, |_| mbps) == session(0, |_| mbps), "{mbps} Mbps");
		}
		// Neither does one that changes.
		assert!(
			session(100_000_000, |s| [12, 3, 6][s as usize / 5 % 3]) == session(0, |s| [12, 3, 6][s as usize / 5 % 3])
		);
	}

	#[test]
	fn an_app_that_only_shows_new_pages_finds_a_fast_link_and_leaves_a_slow_one_alone() {
		for (mbps, fast) in [(80, true), (30, true), (14, false), (8, false), (5, false), (3, false)] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut rate = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			rate.fast = Fast::new(44_000_000, t);
			rate.fast.app = Some(24_000_000);
			let (mut free, mut last, mut asked, mut now) = (t, None, 0, t);
			// Five pages in ten seconds, each in parts.
			for n in 0..20 {
				now = now.max(t + ms(2000 * (n / 4)));
				rate.passed(ms(12), last, now);
				rate.report_path(12, free.saturating_duration_since(now).as_millis() as u32, now);
				let wire = 35_000;
				rate.fast.part = n % 4 > 0;
				let (.., (pace, _)) =
					rate.plan_native_frame((30, wire), |_| wire, (false, false, false), None, [0; 3], now);
				asked += u32::from(rate.fast.asked.is_some_and(|(at, _)| at == now));
				let took = |bytes: usize, bps| Duration::from_secs_f64(bytes as f64 * 8.0 / bps as f64);
				free = free.max(now) + took(wire, mbps * 1_000_000);
				let left = took(wire - 8_400, pace);
				last = Some(Carried {
					start: now,
					bytes: 26_600,
					left,
					came: left.max(free - now),
				});
				now += left.max(free.saturating_duration_since(now)) + ms(12);
			}
			assert_eq!(rate.fast.most >= FAST, fast, "{mbps} Mbps");
			assert!(mbps > 8 || asked <= 4, "{mbps} Mbps: {asked} questions");
		}
	}

	#[test]
	fn a_near_viewer_gets_a_question_with_the_first_large_picture_and_only_one_if_that_was_too_much() {
		for (mbps, near, asks) in [
			(80, true, vec![0, 1]),
			(5, true, vec![0]),
			(80, false, vec![]),
			(5, false, vec![]),
		] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut rate = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			rate.fast = Fast::new(44_000_000, t);
			rate.fast.app = Some(24_000_000);
			if near {
				assert!(rate.fast.near(t));
			}
			let (mut free, mut last, mut asked) = (t, None, vec![]);
			// The first pictures of a movement. The viewer measures at the first packet of each.
			for n in 0..8 {
				let now = t + ms(100 * n + 100);
				let queue = free.saturating_duration_since(now).as_millis() as u32;
				rate.passed(ms(12), last, now);
				let wire = 70_000;
				let (.., (pace, _)) =
					rate.plan_native_frame((60, wire), |_| wire, (false, false, false), None, [0; 3], now);
				if rate.fast.asked.is_some_and(|(at, _)| at == now) && rate.fast.carried < FAST {
					asked.push(n);
				}
				free = free.max(now) + Duration::from_secs_f64(wire as f64 * 8e-6 / mbps as f64);
				rate.report_path(12, queue, now + ms(20));
				let left = Duration::from_secs_f64((wire - 8_400) as f64 * 8.0 / pace as f64);
				last = Some(Carried {
					start: now,
					bytes: wire as u64 - 8_400,
					left,
					came: left.max(free - now),
				});
			}
			assert_eq!(
				(asked, rate.fast.most >= FAST),
				(asks, near && mbps == 80),
				"{mbps} Mbps, near: {near}"
			);
			// Tailscale's answer may come only now. It counts if nothing has been asked for that reason yet.
			assert_eq!(rate.fast.near(t + ms(900)), !near);
		}
	}

	#[test]
	fn only_an_answer_to_a_question_counts_against_a_near_viewer() {
		// What happens before and after somebody says that it's near: l: a loss, q: a long queue, s: a small question on the
		// way, p: a large picture. Whether the first and the second large picture after it ask, and whether it's still near.
		for (before, after, asks, near) in [
			("", "pp", [true, true], true),
			("l", "pp", [true, true], true), // In the very first picture, before the address was known.
			("lq", "pp", [true, true], true), // On a relay.
			("s", "pp", [true, true], true),
			("sl", "pp", [true, true], true), // That was too much there.
			("sq", "plp", [true, false], false),
			("", "lpp", [true, true], true), // Nothing has been tried yet.
			("", "qlpp", [true, true], true),
			("", "plp", [true, false], false),
			("", "pqp", [true, false], false),
			("l", "p-qp", [true, false], false), // The bad answer comes late.
		] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut rate = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			rate.fast = Fast::new(44_000_000, t);
			rate.fast.app = Some(24_000_000);
			let mut now = t + ms(50);
			let mut asked = vec![];
			for (way, events) in [(250, before), (8, after)] {
				if way == 8 {
					assert!(rate.fast.near(now));
				}
				for event in events.chars() {
					rate.passed(ms(way), None, now);
					match event {
						'l' => rate.report_frame_loss(now),
						'q' => rate.report_path(way as u32, 80, now),
						's' => rate.fast.asked = Some((now, SMALL)),
						'p' => {
							rate.report_path(way as u32, 0, now);
							let kind = (false, false, false);
							rate.plan_native_frame((60, 70_000), |_| 70_000, kind, None, [0; 3], now);
							asked.push(rate.fast.asked.is_some_and(|(at, _)| at == now));
						},
						_ => now += ms(700),
					}
					now += ms(40);
				}
			}
			assert_eq!(asked, asks, "{before} | {after}");
			assert_eq!(rate.fast.near, Some(u32::from(!near)), "{before} | {after}");
		}
	}

	#[test]
	fn a_calm_link_at_home_is_asked_again_after_an_end_and_left_alone_if_it_has_become_slow() {
		// Whether the viewer is near, whether the link was fast before the end, how long the ACKs of the questions after it take
		// longer than those leave, how many questions go out within 5 minutes, and whether it's fast then.
		for (near, fast, late, asks, again) in [
			(true, true, 2, 2, true),
			(true, true, 60, 5, false),
			(true, false, 60, 2, false),
			(false, true, 2, 0, false),
		] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut rate = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
			rate.fast = Fast::new(44_000_000, t);
			(rate.fast.app, rate.fast.way) = (Some(24_000_000), ms(6));
			assert!(!near || rate.fast.near(t));
			if fast {
				(rate.fast.carried, rate.fast.first) = (44_000_000, Some(ms(500)));
				rate.report_path(6, 0, t);
				rate.fast.sent(200_000, t);
				rate.report_path(6, 132, t);
				assert!(rate.fast.rate(t).is_none() && rate.fast.over_by_queue());
			}
			let (mut last, mut times, mut cut) = (None, vec![], 0);
			for n in 1..3_000 {
				let now = t + ms(100 * n);
				if near {
					rate.fast.near(now);
				}
				rate.passed(ms(6), last, now);
				if let Some(bps) = rate.probe(now) {
					// The next picture has cut the first ones off. They haven't asked anything.
					if cut < 20 {
						cut += 1;
						rate.probed(20_000, now, now + ms(6));
						continue;
					}
					rate.probed(48_000, now, now + ms(13));
					times.push(n);
					let left = Duration::from_secs_f64(43_200.0 * 8.0 / bps as f64);
					last = Some(Carried {
						start: now,
						bytes: 43_200,
						left,
						came: left + ms(late),
					});
				}
			}
			let case = format!("near: {near}, fast: {fast}, {late} ms late: {times:?}");
			assert_eq!(rate.fast.rate(t + ms(300_000)).is_some(), again, "{case}");
			assert!(times.len() == asks || again && times.len() >= asks, "{case}");
			assert!(!fast || times.first().is_none_or(|&n| n == 40), "{case}");
			// The next large picture asks, unless the link was never fast.
			let kind = (false, false, false);
			let now = t + ms(300_000);
			rate.plan_native_frame((30, 35_000), |_| 35_000, kind, None, [0; 3], now);
			let asked = rate.fast.asked.is_some_and(|(at, _)| at == now);
			assert_eq!(asked, near && fast, "{case}");
		}
	}

	#[test]
	fn sharpening_that_finds_a_link_full_puts_the_question_off_for_less_at_home() {
		for (near, fast, waits) in [(true, true, [2, 2]), (true, false, [10, 60]), (false, true, [10, 60])] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut link = Fast::new(100_000_000, t);
			link.first = fast.then_some(ms(500));
			assert!(!near || link.near(t));
			let waits_for = [1_000, 30_000].map(|at| {
				let now = t + ms(at);
				link.full(6_000_000, now);
				(link.wait_until - now).as_secs()
			});
			assert_eq!(waits_for, waits, "near: {near}, fast before: {fast}");
		}
	}

	#[test]
	fn losses_at_home_put_the_question_off_for_two_seconds() {
		for (near, waits) in [(true, [2, 2, 2, 2]), (false, [2, 4, 8, 16])] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut link = Fast::new(100_000_000, t);
			(link.proven, link.way) = (Some(ms(6)), ms(6));
			assert!(!near || link.near(t));
			let waits_for = [1, 2, 3, 4].map(|n| {
				let now = t + ms(20_000 * n);
				(link.carried, link.first, link.began) = (50_000_000, Some(ms(500)), now - ms(10_000));
				link.lost = Some(now - ms(100));
				assert!(link.loses(0, now));
				(link.wait_until - now).as_secs()
			});
			assert_eq!(waits_for, waits, "near: {near}");
		}
		// It takes nothing from the waits after a queue. And once the viewer has left the house, they're as they always were.
		for (away, waits) in [
			(None, [2, 4, 2, 8]),
			(Some(2_000), [2, 4, 2, 8]),
			(Some(4_000), [2, 4, 8, 16]),
		] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut link = Fast::new(100_000_000, t);
			(link.proven, link.way) = (Some(ms(6)), ms(6));
			assert!(link.near(t));
			let waits_for = [End::Queue, End::Queue, End::Loss, End::Queue].map(|why| {
				let now = link.began + ms(20_000);
				(link.carried, link.first, link.began) = (50_000_000, Some(ms(500)), now);
				link.away = away.map(|away| now - ms(away));
				assert!(link.falls(why, now));
				(link.wait_until - now).as_secs()
			});
			assert_eq!(waits_for, waits, "away for {away:?} ms");
		}
		// Then a hint only counts if the link itself has shown it.
		for (hint, after, left) in [(HINT, 2_000, HINT), (HINT, 3_000, 0), (HINT + 1, 3_000, HINT + 1)] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut link = Fast::new(100_000_000, t);
			assert!(link.near(t));
			link.carried = hint;
			link.away(t);
			link.away(t + ms(after));
			assert_eq!(link.carried, left, "{hint}, away for {after} ms");
		}
		// One long after a question is no answer to it.
		for (after, bad) in [(100, 1), (5_000, 0)] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut link = Fast::new(100_000_000, t);
			(link.first, link.way) = (Some(ms(500)), ms(6));
			assert!(link.near(t));
			link.asked(t);
			link.loses(0, t + ms(after));
			assert_eq!(link.near, Some(bad), "{after} ms");
		}
	}

	#[test]
	fn a_probe_finds_its_place_between_two_pictures_or_waits_until_they_have_ended() {
		// Pictures come this far apart. How long after the last one a probe may begin, and no sooner than when if none follows.
		for (apart, room, ended) in [
			(100, 70, 130),
			(59, 29, 89),
			(33, 3, 63),
			(17, 0, 47),
			(143, 0, 70),
			(5_000, 0, 70),
		] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut link = Fast::new(44_000_000, t);
			(link.app, link.first) = (Some(24_000_000), Some(ms(500)));
			assert!(link.near(t));
			let last = t + ms(20 * apart);
			(1..=20).for_each(|n| link.drew(t + ms(n * apart)));
			let may: Vec<_> = (1..200).filter(|&at| link.probe(last + ms(at)).is_some()).collect();
			let all: Vec<_> = (1..=room).chain(ended..200).collect();
			assert_eq!(may, all, "{apart} ms apart");
		}
	}

	#[test]
	fn one_late_row_is_no_answer_at_home() {
		for (late, bad) in [(&[12, 12][..], 1), (&[12, 0, 12], 0), (&[40], 1)] {
			let (t, ms) = (Instant::now(), Duration::from_millis);
			let mut fast = Fast::new(44_000_000, t);
			(fast.app, fast.way) = (Some(24_000_000), ms(6));
			assert!(fast.near(t));
			for (n, late) in late.iter().enumerate() {
				let now = t + ms(100 * n as u64 + 100);
				fast.asked(now);
				// 12 Mbps on time, as anything faster would already be an answer.
				let row = Carried {
					start: now,
					bytes: 21_000,
					left: ms(14),
					came: ms(14 + late),
				};
				fast.learn(row, now + ms(50));
				// The same one, with one more packet.
				fast.learn(Carried { bytes: 21_100, ..row }, now + ms(60));
			}
			assert_eq!(fast.near, Some(bad), "{late:?} ms");
		}
	}

	#[test]
	fn a_fast_link_gets_its_pictures_and_a_slower_one_not_too_much() {
		for (mbps, least) in [(200, 60_000_000), (100, 50_000_000), (40, 20_000_000)] {
			let (log, most) = session(100_000_000, |_| mbps);
			assert!(most >= least, "{mbps} Mbps: {most}");
			assert!(
				most as u64 <= (mbps * 1_000_000).min(100_000_000),
				"{mbps} Mbps: {most}"
			);
			// It may fall back when it asks for too much, but not often.
			let enough = log.iter().filter(|x| x.0 >= least / 2).count();
			assert!(enough * 10 >= log.len() * 8, "{mbps} Mbps: {enough} of {}", log.len());
		}
		// The configured ceiling counts here too.
		assert!(session(30_000_000, |_| 200).1 <= 30_000_000);
	}

	/// A link of 128 Mbps that has proven itself, and the time then.
	fn proven() -> (AdaptiveRate, Instant) {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let mut rate = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		rate.fast = Fast::new(100_000_000, t);
		rate.fast.asked = Some((t, 200_000_000));
		for n in 1..=8u64 {
			let start = t + ms(20 * n);
			rate.passed(ms(12), Some(row(start, 16 << (n / 2).min(3), 5)), start + ms(15));
		}
		assert!(rate.encoder_bps(t + ms(300)) > 50_000_000);
		(rate, t + ms(300))
	}

	/// 100 kB that leave at so many Mbps.
	fn row(start: Instant, mbps: u64, came: u64) -> Carried {
		Carried {
			start,
			bytes: 100_000,
			left: Duration::from_secs_f64(0.8 / mbps as f64),
			came: Duration::from_millis(came),
		}
	}

	#[test]
	fn a_queue_a_loss_a_slow_row_or_another_route_leaves_a_new_session_and_a_queue_its_cut() {
		let ms = Duration::from_millis;
		for how in 0..4 {
			let (mut rate, now) = proven();
			// In the middle of a movement, or while the screen rests.
			for n in 0..if how == 3 { 0 } else { 6 } {
				rate.expect(120_000, now);
				rate.plan_native_frame(
					(110, 130_000),
					|_| 130_000,
					(false, false, false),
					None,
					[0; 3],
					now - ms(96 - 16 * n),
				);
			}
			match how {
				0 => rate.report_path(12, 25, now),
				1 => {
					rate.report_frame_loss(now - ms(500));
					rate.report_frame_loss(now);
				},
				2 => rate.passed(ms(12), Some(row(now, 70, 80)), now),
				_ => {
					// Not a longer way than any before, but than since the proof.
					rate.passed(ms(60), None, now);
				},
			}
			let summary = rate.fast.summary(now + ms(1000));
			let ends = [0, 1, 2, 3].map(|n| u32::from(n == how));
			assert_eq!(rate.fast.ends, ends, "{summary}");
			assert!(summary.starts_with("fast_s=0.2 most_kbps=128000"), "{summary}");
			// After a queue, half of it at first, and all of it again soon after.
			let queue = matches!(how, 0 | 2);
			assert_eq!(
				rate.budget_left(150_000, now - ms(5), now),
				if queue { 4_583 } else { 9_166 }
			);
			rate.recover(now + ms(100));
			assert_eq!(
				rate.encoder_bps(now + ms(100)),
				if queue { 2_200_000 } else { 4_400_000 }
			);
			let since = now + ms(if queue { 1900 } else { 100 });
			rate.recover(since);
			assert_eq!(rate.budget_left(150_000, now + ms(5), now + ms(5)), 150_000);
			// From here on, everything as in a session that has just begun.
			let mut new = AdaptiveRate::new(20_000_000, 16_000_000, 60, now);
			for n in 0..100 {
				let t = since + ms(16 * n);
				let seen = [&mut rate, &mut new].map(|r| {
					r.report_path(12, [0, 18, 30][n as usize / 20 % 3], t);
					let plan = r.plan_native_frame((9, 10_000), |_| 10_000, (false, false, false), None, [0; 3], t);
					(r.encoder_bps(t), r.refine_encoder_bps(t, false), r.snapshot(), plan)
				});
				assert!(seen[0] == seen[1], "{how} {n}: {:?} {:?}", seen[0], seen[1]);
			}
		}
	}

	#[test]
	fn a_standstill_leaves_the_rate_alone_unless_the_link_is_slower_after_it() {
		// A picture every 16 ms. The link stands still for 100 ms and `queue` tells how long a picture has waited that comes so
		// many ms after the end. `lost`: a picture got lost with it. After how many ms is the fast rate over, if at all?
		type Queue = fn(u32) -> u32;
		let (gone, slower): (Queue, Queue) = (|ms| 100u32.saturating_sub(ms * 10), |ms| 100 + ms);
		let rested: Queue = |ms| if ms < 20 { 100 } else { 15 };
		for (known, queue, lost, rows, over) in [
			(true, gone, false, false, None),
			(true, (|ms| 100u32.saturating_sub(ms * 3)) as Queue, false, false, None), // They come one after the other.
			(true, gone, true, false, None),
			(false, gone, false, false, Some(0..=0)),
			(true, slower, false, false, Some(48..=64)),
			(true, rested, false, false, Some(400..=416)), // Hardly anything shows the drop, and nothing the opposite.
			(true, rested, false, true, None),
		] {
			let ms = |n: u32| Duration::from_millis(u64::from(n));
			let (mut rate, now) = proven();
			rate.fast.jammed = known.then_some(now);
			let mut ended = None;
			let picture = |rate: &mut AdaptiveRate, t| {
				rate.expect(120_000, t);
				rate.plan_native_frame((110, 130_000), |_| 130_000, (false, false, false), None, [0; 3], t);
			};
			(1..=6).rev().for_each(|n| picture(&mut rate, now - ms(16 * n)));
			for at in (0..800).step_by(16) {
				let t = now + ms(at);
				let row = (rows && at == 208).then(|| row(t - ms(20), 100, 10));
				rate.passed(ms(12), row, t);
				picture(&mut rate, t);
				if lost && at == 0 {
					rate.report_frame_loss(t);
				}
				rate.report_path(12, queue(at), t);
				if rate.fast.rate(t).is_none() {
					ended = ended.or(Some(at));
				}
			}
			let right = over
				.as_ref()
				.map_or(ended.is_none(), |over| ended.is_some_and(|at| over.contains(&at)));
			assert!(
				right,
				"{ended:?} instead of {over:?}, {known} {} {lost} {rows}",
				queue(32)
			);
		}
	}

	#[test]
	fn the_round_trips_of_a_standstill_are_no_other_route() {
		// Only the sound goes on. The average takes a while to come down again, or stays as it is on another route.
		for (route, over) in [(false, None), (true, Some(208))] {
			let ms = Duration::from_millis;
			let (mut rate, now) = proven();
			rate.fast.jammed = Some(now);
			let ended = (0..800).step_by(16).find(|&at| {
				let trip = if route { 80 } else { 80 - at.min(200) / 3 };
				rate.passed(ms(trip), None, now + ms(at));
				rate.fast.rate(now + ms(at)).is_none()
			});
			assert_eq!(ended, over);
		}
	}

	#[test]
	fn a_letter_long_after_a_standstill_leaves_as_without_one() {
		let ms = Duration::from_millis;
		let seen = [false, true].map(|stood| {
			let (mut rate, now) = proven();
			let picture = |rate: &mut AdaptiveRate, bytes: usize, t| {
				rate.passed(ms(12), None, t);
				rate.expect(bytes, t);
				let plan = rate.plan_native_frame(
					(bytes.div_ceil(1200), bytes),
					|_| bytes,
					(false, false, false),
					None,
					[0; 3],
					t,
				);
				(plan.0, plan.1, plan.2.0, plan.2.1 - t)
			};
			(1..=6)
				.rev()
				.for_each(|n| _ = picture(&mut rate, 130_000, now - ms(16 * n)));
			rate.fast.jammed = stood.then_some(now);
			rate.report_path(12, if stood { 100 } else { 0 }, now);
			// Nothing has followed that could show whether the link is still fast.
			assert_eq!(rate.fast.trial.is_some(), stood);
			let t = now + ms(3_000);
			let letter = picture(&mut rate, 900, t);
			(
				letter,
				rate.encoder_bps(t),
				rate.snapshot(),
				rate.congested_burst(t),
				rate.fast.ends,
			)
		});
		assert_eq!(seen[0].0, seen[1].0);
		assert_eq!(
			(seen[0].1, seen[0].2.0, seen[0].3, seen[0].4),
			(seen[1].1, seen[1].2.0, seen[1].3, seen[1].4)
		);
	}

	#[test]
	fn a_queue_of_a_single_picture_counts_as_ours_far_away_too() {
		let ms = Duration::from_millis;
		for way in [12, 100, 250] {
			let (mut rate, now) = proven();
			let later = now + ms(way + 30);
			rate.plan_native_frame((180, 200_000), |_| 200_000, (false, false, false), None, [0; 3], now);
			rate.fast.way = ms(way);
			rate.report_path(way as u32, 30, later);
			assert_eq!(rate.encoder_bps(later), 2_200_000, "{way}");
		}
	}

	#[test]
	fn after_a_rest_little_goes_out_until_a_row_has_passed() {
		let ms = Duration::from_millis;
		// The round trip, the bytes that went out after the rest, and whether sharpening waits.
		for (way, bytes, waits) in [
			(4, 50_000, false),
			(4, 60_000, true),
			(40, 150_000, false),
			(40, 190_000, true),
		] {
			let (mut rate, now) = proven();
			rate.fast.way = ms(way);
			assert!(!rate.fast.unsure(now + ms(8_500)));
			for (later, waits) in [(100, false), (8_500, waits)] {
				let at = now + ms(later);
				rate.fast.large = (at, bytes as f64);
				assert_eq!(rate.fast.unsure(at), waits, "{way} {bytes} {later}");
			}
			// It ends with the first row, or if none ever comes.
			let at = now + ms(8_500);
			assert!(!rate.fast.unsure(at + ms(300)));
			rate.passed(ms(way), Some(row(at, 64, 12)), at + ms(20));
			assert!(!rate.fast.unsure(at + ms(20)));
		}
		// A spinner alone never holds it up, one larger picture beside it does.
		let (mut rate, now) = proven();
		(0..1000).for_each(|n| rate.fast.sent(9_000, now + ms(10 * n)));
		assert!(!rate.fast.unsure(now + ms(9_990)));
		rate.fast.sent(62_000, now + ms(9_990));
		assert!(rate.fast.unsure(now + ms(9_990)));
		// The queue of a single smaller picture is ours too, on the fastest link.
		let (mut rate, now) = proven();
		rate.fast.sent(62_000, now + ms(8_500));
		rate.report_path(12, 25, now + ms(8_520));
		assert!(rate.fast.rate(now + ms(8_520)).is_none());
	}

	#[test]
	fn a_delay_in_a_sharpening_burst_hides_no_later_rows() {
		let (mut rate, now) = proven();
		let ms = Duration::from_millis;
		for id in 1..=3 {
			let at = now + ms(4 * u64::from(id));
			rate.begin_optional(id, at);
			rate.charge_optional((25_000, 20), (25_000, 20), (100_000_000, at));
		}
		rate.report_path(12, 25, now + ms(400));
		rate.learn(3, 25, 0, now + ms(400));
		// A film that never gets sharpened keeps its size.
		for n in 1..=100 {
			let at = now + ms(400 + 100 * n);
			rate.passed(ms(12), Some(row(at, 64, 12)), at + ms(20));
		}
		assert_eq!(rate.fast.size_rate(now + ms(10_420)), rate.fast.rate(now));
	}

	#[test]
	fn after_an_end_it_waits_before_it_asks_again() {
		let ms = Duration::from_millis;
		let (mut rate, now) = proven();
		// The usual pace shows room to spare again soon, on another route too.
		let again = |rate: &mut AdaptiveRate, now: Instant| {
			// The usual pace shows more and more: it's 14 Mbps at first, then 18.
			for n in 1..=4 {
				rate.passed(
					ms(60),
					Some(row(now + ms(60 * n), 14 + (n - 1) / 2 * 4, 50)),
					now + ms(60 * n + 55),
				);
			}
			let asks = |later: &u64| rate.fast.ask(now + ms(*later)).is_some();
			[300, 1900, 2100, 3900, 4100, 9900, 10_100]
				.iter()
				.find(|&later| asks(later))
				.copied()
		};
		rate.fast.began = now - WRONG;
		rate.report_frame_loss(now - ms(500));
		rate.report_frame_loss(now);
		assert_eq!(again(&mut rate, now), Some(2100));
		// A question that was too much for the link. Without one, a loss has nothing to do with it.
		for (asked, later) in [(true, 10_100), (false, 300)] {
			let next = now + ms(if asked { 3000 } else { 14_000 });
			if asked {
				rate.fast.asked(next - ms(100));
			}
			rate.report_frame_loss(next);
			assert_eq!(again(&mut rate, next), Some(later));
		}
	}

	#[test]
	fn small_events_while_it_waits_dont_make_the_wait_longer() {
		let ms = Duration::from_millis;
		let (mut rate, now) = proven();
		let end = |rate: &mut AdaptiveRate, at: Instant| {
			rate.fast.began = at - WRONG;
			rate.report_frame_loss(at - ms(500));
			rate.report_frame_loss(at);
			assert!(rate.fast.rate(at).is_none());
		};
		let signs = |rate: &mut AdaptiveRate, at: Instant| {
			for n in 1..=2 {
				rate.passed(ms(12), Some(row(at + ms(60 * n), 16, 50)), at + ms(60 * n + 55));
			}
			assert!(rate.fast.carried >= HINT);
		};
		// Ends that follow each other: 2, 4 and 8 s. In the last wait, losses and queues, each after new signs of speed.
		end(&mut rate, now);
		let mut at = now;
		for wait in [2000, 4000] {
			signs(&mut rate, at + ms(wait - 500));
			rate.fast.carried = 64_000_000;
			at += ms(wait + 100);
			end(&mut rate, at);
		}
		for (later, queue) in [(1000, false), (3000, true), (5000, false), (7000, true)] {
			signs(&mut rate, at + ms(later));
			if queue {
				rate.report_path(12, 25, at + ms(later + 200));
			} else {
				rate.report_frame_loss(at + ms(later + 200));
			}
			assert_eq!(rate.fast.carried, 0);
		}
		signs(&mut rate, at + ms(7500));
		assert!(rate.fast.ask(at + ms(7900)).is_none() && rate.fast.ask(at + ms(8001)).is_some());
	}

	#[test]
	fn small_pictures_get_what_they_get_without_a_fast_link() {
		let (mut fast, t) = proven();
		let mut usual = AdaptiveRate::new(20_000_000, 16_000_000, 60, t);
		assert!(
			fast.idle_burst_bps(false, t).is_none() && fast.idle_burst_bps(true, t) >= usual.idle_burst_bps(true, t)
		);
		// A small video that fills every picture, on the fast link with a large one in between now and then.
		let plan = |rate: &mut AdaptiveRate, bytes: usize, now| {
			rate.expect(bytes, now);
			let wire = bytes * 106 / 100;
			rate.plan_native_frame(
				(bytes / 1_130 + 1, wire),
				|_| wire,
				(false, false, false),
				None,
				[0; 3],
				now,
			);
		};
		for n in 0..900 {
			let now = t + Duration::from_micros(16_667 * n);
			for rate in [&mut fast, &mut usual] {
				rate.report_path(12, 0, now);
				let bytes = rate.usual_encoder_bps() as usize / 480 * 104 / 100;
				plan(rate, bytes, now);
			}
			if n % 40 == 0 {
				plan(&mut fast, 100_000, now);
			}
			assert!(fast.usual_encoder_bps() >= usual.usual_encoder_bps(), "{n}");
		}
		let end = t + Duration::from_secs(15);
		assert!(fast.fast.rate(end).is_some());
		assert_eq!(usual.usual_encoder_bps(), usual.most_encoder_bps());
		// Two lost pictures don't take that away, a queue does: the link may just have dropped.
		for (queue, bps) in [(false, 16_000_000), (true, 2_200_000)] {
			(fast.fast.carried, fast.fast.began) = (64_000_000, t);
			if queue {
				plan(&mut fast, 100_000, end);
				fast.report_path(12, 25, end);
			} else {
				fast.report_frame_loss(end);
				fast.report_frame_loss(end);
			}
			assert!(fast.fast.rate(end).is_none());
			assert_eq!(fast.usual_encoder_bps(), bps);
		}
	}

	#[test]
	fn a_link_that_was_never_fast_is_left_alone_for_longer_and_longer() {
		let (secs, mut now) = (Duration::from_secs, Instant::now());
		let mut fast = Fast::new(100_000_000, now);
		for (held, why, wait) in [
			(1, End::Queue, 10),
			(1, End::Slow, 30),
			(4, End::Loss, 90),
			(4, End::Queue, 240),
			(4, End::Queue, 240),
			// One that was right, soon after them, and another route.
			(6, End::Queue, 60),
			(1, End::Route, 60),
			(200, End::Queue, 2),
		] {
			(fast.carried, fast.began) = (64_000_000, now);
			now += secs(held);
			assert!(fast.falls(why, now));
			assert_eq!(fast.wait_until, now + secs(wait));
			now += secs(wait);
		}
		// Another route says nothing about the link, and neither does an end after a while.
		for (held, why) in [(1, End::Route), (6, End::Queue)] {
			let mut fast = Fast::new(100_000_000, now);
			(fast.carried, fast.began) = (64_000_000, now);
			assert!(fast.falls(why, now + secs(held)));
			assert_eq!(fast.wait_until, now + secs(held) + AGAIN);
		}
		// One found full gets no question for a minute, whatever ends in between. A fast one, or one full at a fast rate, does.
		for (carried, bps, wait) in [
			(HINT, 8_000_000, 60),
			(0, 8_000_000, 60),
			(HINT, FAST, 10),
			(FAST, 8_000_000, 10),
		] {
			let mut fast = Fast::new(100_000_000, now);
			fast.carried = carried;
			fast.full(bps, now - secs(1));
			fast.full(bps, now);
			fast.carried = HINT;
			fast.asked = Some((now, FIRST));
			assert!(!fast.falls(End::Queue, now));
			assert_eq!(fast.next, now + secs(wait), "{carried} {bps}");
		}
		// One queue alone can be Wi-Fi's, and the queue of a question is its own.
		let mut fast = Fast::new(100_000_000, now);
		for ago in [61_000, 200, 0] {
			fast.full(8_000_000, now - Duration::from_millis(ago));
		}
		assert_eq!(fast.next, now + LONGER - Duration::from_millis(200));
		let mut fast = Fast::new(100_000_000, now);
		(fast.carried, fast.way) = (HINT, Duration::from_millis(12));
		fast.asked(now);
		fast.full(8_000_000, now);
		assert!(!fast.falls(End::Queue, now));
		fast.full(8_000_000, now);
		assert_eq!(fast.next, now + LONGER);
		// A question's own queue makes the round trip longer too.
		let mut fast = Fast::new(100_000_000, now);
		fast.moves(Duration::from_millis(12), now);
		fast.carried = HINT;
		fast.asked(now);
		fast.sent(60_000, now);
		let later = now + Duration::from_millis(80);
		assert!(!fast.moves(Duration::from_millis(60), later));
		assert_eq!((fast.carried, fast.next), (0, later + LONGER));
		// Before it's fast there too: only the old route had to wait.
		(fast.carried, fast.wait_until) = (HINT, now + secs(500));
		assert!(!fast.falls(End::Route, now + secs(100)));
		assert_eq!((fast.next, fast.wait_until), (now + secs(100), now + secs(100)));
	}

	#[test]
	fn rows_that_come_back_slower_than_they_left_lower_it() {
		let ms = Duration::from_millis;
		// How long the ACKs of each row took, which left in 12.5 ms, and what is left of the 128 Mbps.
		for (came, left) in [
			([30, 12, 30, 12, 30], 128),
			([17, 17, 17, 17, 17], 128),
			([12, 30, 30, 12, 12], 102),
			([30, 30, 30, 30, 30], 81),
		] {
			let (mut rate, now) = proven();
			for (n, came) in (0..).zip(came) {
				let start = now + ms(250 * n);
				rate.passed(ms(12), Some(row(start, 64, came)), start + ms(40));
				rate.passed(ms(12), Some(row(start, 64, came)), start + ms(50));
			}
			assert_eq!(rate.fast.carried / 1_000_000, left, "{came:?}");
		}
		// The first one already counts in an app, which sends at less than the link has carried.
		let now = Instant::now();
		let mut fast = Fast::new(44_000_000, now);
		(fast.app, fast.carried) = (Some(24_000_000), 44_000_000);
		assert!(!fast.loses(0, now + LASTS));
		assert_eq!(fast.rate(now), Some(19_200_000));
	}

	#[test]
	fn a_link_that_has_carried_much_is_asked_again_soon() {
		// A real Wi-Fi: found, over after 0.3 s, found again, over after 0.9 s, and then nothing for 2 minutes.
		let (ms, mut now) = (Duration::from_millis, Instant::now());
		let mut fast = Fast::new(100_000_000, now);
		let mut ends = |way, held, bps| {
			fast.moves(ms(way), now);
			(fast.carried, fast.began, fast.asked) = (24_000_000, now, Some((now, bps)));
			for n in 1..=2 {
				fast.learn(row(now + ms(20 * n), 128, 5), now + ms(20 * n + 15));
			}
			assert_eq!(fast.carried, bps);
			now += ms(held);
			assert!(fast.falls(End::Queue, now));
			let wait = fast.wait_until - now;
			now += wait;
			wait.as_secs()
		};
		assert_eq!(ends(10, 330, 24_000_000), 10);
		assert_eq!(ends(10, 910, 77_507_000), 2);
		assert_eq!([0; 2].map(|_| ends(10, 700, 24_000_000)), [4, 8]);
		// A much longer way is another link, whether or not it was noticed when it changed.
		assert_eq!([0; 2].map(|_| ends(60, 700, 24_000_000)), [16, 48]);
		// Back on the first one: the minutes are only forgotten when a link proves itself for the first time.
		assert_eq!(ends(10, 700, 77_507_000), 60);
		assert_eq!(ends(60, 700, 77_507_000), 2);
	}

	#[test]
	fn a_fast_link_gets_no_further_question_while_much_is_unanswered() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let ask = |carried, bytes, answered, later| {
			let mut fast = Fast::new(100_000_000, t);
			(fast.carried, fast.way) = (carried, ms(40));
			fast.asked(t);
			fast.sent(bytes, t);
			fast.at = if answered { t } else { t - ms(1) };
			fast.ask(t + ms(later)).is_some()
		};
		assert!(!ask(FAST, 150_000, false, 17));
		// Little on its way, an answer, and one that never comes.
		assert!(ask(FAST, 100_000, false, 17) && ask(FAST, 150_000, true, 17) && ask(FAST, 900_000, false, 60));
		// The first proof takes two questions right after each other.
		assert!(ask(HINT, 150_000, false, 17));
	}

	#[test]
	fn only_a_question_makes_it_fast_and_no_row_proves_more() {
		let ms = Duration::from_millis;
		let t = Instant::now();
		let mut fast = Fast::new(100_000_000, t);
		let rows = |fast: &mut Fast, at: u64| {
			for n in 0..2 {
				let start = t + ms(at + 20 * n);
				fast.learn(row(start, 128, 5), start + ms(15));
			}
			fast.carried
		};
		assert_eq!(rows(&mut fast, 100), FAST - 1);
		fast.asked(t + ms(200));
		assert_eq!(rows(&mut fast, 200), FIRST);
		fast.asked(t + ms(300));
		assert_eq!(rows(&mut fast, 300), 2 * FIRST);
		// Up to the ceiling, and there again after a lost picture.
		for at in [400, 500] {
			fast.asked(t + ms(at));
			assert_eq!(rows(&mut fast, at), 100_000_000);
		}
		assert_eq!(fast.ask(t + ms(600)), None);
		fast.loses(0, t + ms(600));
		assert_eq!((fast.carried, fast.ask(t + ms(2700))), (80_000_000, Some(100_000_000)));
		// An old question doesn't count after an end.
		assert!(fast.falls(End::Queue, t + ms(3000)));
		assert_eq!(rows(&mut fast, 3100), FAST - 1);
	}

	#[test]
	fn a_chance_loss_doesnt_undo_the_wait_after_questions_in_vain() {
		let ms = Duration::from_millis;
		let t = Instant::now();
		let mut fast = Fast::new(100_000_000, t);
		let signs = |fast: &mut Fast, at: u64| {
			for n in 0..2 {
				let start = t + ms(at + 60 * n);
				fast.learn(row(start, 16, 50), start + ms(55));
			}
			assert!(fast.carried >= HINT);
		};
		fast.moves(ms(12), t);
		signs(&mut fast, 100);
		// 2 s after four, then 4 s after another four.
		for at in [300, 2400] {
			(0..4).for_each(|n| fast.asked(t + ms(at + n)));
		}
		fast.loses(0, t + ms(4000));
		signs(&mut fast, 4100);
		// The usual pace shows still more. That answers no question either.
		for n in 0..2 {
			let start = t + ms(4300 + 60 * n);
			fast.learn(row(start, 19, 40), start + ms(55));
		}
		assert!(fast.carried > 18_000_000);
		assert!(fast.ask(t + ms(6300)).is_none() && fast.ask(t + ms(6500)).is_some());
	}

	#[test]
	fn jitter_only_lowers_it_time_halves_it_and_a_rest_limits_the_next_picture() {
		let ms = Duration::from_millis;
		let (mut rate, now) = proven();
		let full = rate.encoder_bps(now);
		// ACKs that come late now and then, the same row again and again, and a round trip that varies.
		for (left, came) in [(64, 24), (96, 10), (128, 20)] {
			let start = now + ms(came);
			(0..5).for_each(|n| rate.passed(ms(12 + 6 * n), Some(row(start, left, came)), start + ms(40 + n)));
			assert_eq!(rate.encoder_bps(now), full);
		}
		let last = now + ms(30);
		(0..30).for_each(|n| rate.passed(ms(12), Some(row(last, 128, 20)), last + ms(100 * n)));
		assert_eq!(rate.encoder_bps(last + ms(8_000)), full);
		// The same row again says nothing new. After a rest the next picture is smaller, but leaves as fast.
		let rested = last + ms(8_100);
		rate.passed(ms(12), Some(row(last, 128, 20)), rested);
		assert_eq!(rate.fast.size_rate(rested), Some(CAREFUL));
		assert_eq!(rate.fast.rate(rested), rate.fast.rate(last));
		assert_eq!(
			rate.fast.rate(last + ms(70_000)),
			rate.fast.rate(last).map(|bps| bps / 2)
		);
		rate.passed(ms(12), Some(row(rested, 128, 12)), rested + ms(30));
		assert!(rate.fast.size_rate(rested + ms(30)) > Some(2 * CAREFUL));
		// The queue in ms at each time, or a loss. Without having sent much, a queue isn't ours unless it lasts.
		type Steps<'a> = &'a [(u64, Option<u32>)];
		let cases: [(bool, Steps, u32); 10] = [
			(false, &[(0, Some(14)), (10, Some(14)), (20, Some(14))], 80_000_000),
			(true, &[(0, Some(14)), (10, Some(14)), (20, Some(14))], 65_536_000),
			(
				true,
				&[(0, Some(14)), (10, Some(5)), (20, Some(14)), (30, Some(14))],
				80_000_000,
			),
			(
				false,
				&[(0, Some(40)), (100, Some(30)), (190, Some(5)), (250, Some(30))],
				80_000_000,
			),
			(false, &[(0, Some(40)), (110, Some(30)), (210, Some(30))], 2_200_000),
			(false, &[(0, Some(40)), (500, Some(30)), (1000, Some(30))], 80_000_000),
			(true, &[(0, Some(25))], 2_200_000),
			(true, &[(0, None), (1500, None)], 52_428_800),
			(true, &[(0, None), (900, None)], 4_400_000),
			(true, &[(0, Some(14)), (10, None)], 4_400_000),
		];
		for (sent, steps, left) in cases {
			let (mut rate, now) = proven();
			if sent {
				rate.plan_native_frame((110, 130_000), |_| 130_000, (false, false, false), None, [0; 3], now);
			}
			for &(later, what) in steps {
				match what {
					Some(queue) => rate.report_path(12, queue, now + ms(later)),
					None => rate.report_frame_loss(now + ms(later)),
				}
			}
			assert_eq!(rate.encoder_bps(now + ms(2000)), left, "{sent} {steps:?}");
		}
	}
}
