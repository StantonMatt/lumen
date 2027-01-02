//! Where one types, from the picture alone: right after a key a small spot of it changes. A viewer hears of it only while its
//! keyboard is open, and only what it can see anyway. Nothing here knows which letter it was, and no place is ever logged.

use std::{
	collections::VecDeque,
	io,
	time::{Duration, Instant},
};

use lumen_protocol::text::Place;
use quinn::{RecvStream, SendStream};
use tokio::{
	io::{AsyncWrite, AsyncWriteExt},
	sync::{mpsc, watch},
	time::sleep_until,
};

/// How long a program may take to show a letter.
const ANSWER: Duration = Duration::from_millis(250);
/// A picture captured by then can still be on its way through the encoder.
const LATE: Duration = Duration::from_millis(50);
/// What changes later than this after a key could do so without one.
const PROMPT: Duration = Duration::from_millis(60);
/// A tile that changed as recently as that before is part of a movement.
const BUSY: Duration = Duration::from_millis(100);
/// Text is at most two tiles high. The same place this often in a row is a counter in a status line.
const HIGH: i32 = 64;
const COUNTER: u32 = 8;
/// More places at once are never typing. It keeps the search short, which shares its thread with input and network.
const MOST: usize = 32;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Key {
	Letter,
	Enter,
	Tab,
	/// Back, arrows, Home, End and the like.
	Other,
}

impl Key {
	/// A key that was pressed, and whether it writes something. Shift, Ctrl and their like only wait for the next one.
	pub fn of(code: u16, typed: bool) -> Option<Self> {
		match code {
			29 | 42 | 54 | 56 | 58 | 97 | 100 | 125 | 126 => None,
			28 | 96 if typed => Some(Self::Enter),
			15 if typed => Some(Self::Tab),
			14 | 111 => Some(Self::Other),
			_ => Some(if typed { Self::Letter } else { Self::Other }),
		}
	}
}

pub(crate) enum Event {
	Key(Instant, Key),
	Picture(Picture),
	/// The picture of this number has left. Those before it that haven't said so were thrown away.
	Left(u32),
}

pub(crate) struct Picture {
	pub id: u32,
	pub captured_at: Instant,
	/// The part of the monitor it shows: x, y, width and height.
	pub area: [u16; 4],
	/// The number of the picture it was compared with, and its 32-pixel tiles that differ from that one.
	pub before: u32,
	pub tiles: Vec<u16>,
}

pub(crate) type Tap = watch::Sender<Option<mpsc::Sender<Event>>>;

/// Never waits. A lost event only costs the place of one letter.
pub(crate) fn tell(tap: &Tap, event: impl FnOnce() -> Event) {
	let Some(events) = tap.borrow().clone() else {
		return;
	};
	if let Ok(room) = events.try_reserve() {
		room.send(event());
	}
}

/// The right end of a spot, and the middle of its height.
type Spot = (i32, i32);

fn same(a: Spot, b: Spot) -> bool {
	a.0 == b.0 && (a.1 - b.1).abs() < 33
}

/// Whether `new` is further on in the line of `old`.
fn on(old: Spot, new: Spot) -> bool {
	(old.1 - new.1).abs() < 33 && (1..200).contains(&(new.0 - old.0))
}

/// Groups of touching tiles: left, top, right and bottom, from left to right.
fn areas(columns: i32, count: usize, tiles: &[u16]) -> Vec<[i32; 4]> {
	let mut left = vec![false; count];
	tiles.iter().for_each(|&t| left[usize::from(t)] = true);
	let mut areas = Vec::new();
	for &first in tiles {
		if !std::mem::take(&mut left[usize::from(first)]) {
			continue;
		}
		let mut open = vec![i32::from(first)];
		let mut area = [i32::MAX, i32::MAX, 0, 0];
		while let Some(tile) = open.pop() {
			let (row, column) = (tile / columns, tile % columns);
			area = [
				area[0].min(column),
				area[1].min(row),
				area[2].max(column + 1),
				area[3].max(row + 1),
			];
			for row in row - 1..row + 2 {
				for column in (column - 1).max(0)..(column + 2).min(columns) {
					let next = row * columns + column;
					if usize::try_from(next).is_ok_and(|i| left.get_mut(i).is_some_and(std::mem::take)) {
						open.push(next);
					}
				}
			}
		}
		areas.push(area.map(|n| n * 32));
	}
	areas.sort_unstable();
	areas
}

/// One view of the monitor. Another one begins anew.
struct Finder {
	columns: i32,
	/// When each tile changed last.
	tiles: Vec<Option<Instant>>,
	last: Option<Spot>,
	/// The last key, as long as nothing has shown where it went.
	key: Option<(Instant, Key)>,
	pressed: Option<Instant>,
	/// How often a place has changed since the last Enter without moving on.
	count: Vec<(Spot, u32)>,
	/// Where the letters before may have gone, and where this one may.
	may: Vec<Spot>,
	far: Vec<Spot>,
	/// Something large changed as well.
	large: bool,
	/// Rows that changed without a key, and when.
	alone: Vec<(Instant, i32)>,
}

impl Finder {
	fn new(width: u16, height: u16) -> Self {
		let columns = width.div_ceil(32);
		Self {
			columns: columns.into(),
			tiles: vec![None; usize::from(columns) * usize::from(height.div_ceil(32))],
			last: None,
			key: None,
			pressed: None,
			count: Vec::new(),
			may: Vec::new(),
			far: Vec::new(),
			large: false,
			alone: Vec::new(),
		}
	}

	fn press(&mut self, at: Instant, key: Key) {
		(self.key, self.pressed) = (Some((at, key)), Some(at));
		self.far.clear();
		self.large = false;
		if matches!(key, Key::Enter | Key::Tab) {
			self.count.clear();
			self.may.clear();
		}
	}

	/// A picture that says nothing about the last key, only that these tiles have changed just now.
	fn pass(&mut self, at: Instant, tiles: &[u16]) {
		tiles.iter().for_each(|&tile| self.tiles[usize::from(tile)] = Some(at));
	}

	/// The place a key went to, if this picture shows it.
	fn picture(&mut self, at: Instant, tiles: &[u16]) -> Option<Spot> {
		let areas = areas(self.columns, self.tiles.len(), tiles);
		let small = |area: &[i32; 4]| area[3] - area[1] <= HIGH;
		let spot = |area: &[i32; 4]| (area[2], (area[1] + area[3]) / 2);
		// Not what keeps moving anyway.
		let busy = |t: &Option<Instant>| t.is_some_and(|t| at.saturating_duration_since(t) <= BUSY);
		let (columns, before) = (self.columns, &self.tiles);
		let mut fresh = areas.clone();
		fresh.retain(|[left, top, right, bottom]| {
			let mut rows = top / 32..bottom / 32;
			rows.any(|row| (left / 32..right / 32).any(|column| !busy(&before[(row * columns + column) as usize])))
		});
		for area in &areas {
			for row in area[1] / 32..area[3] / 32 {
				let line = (row * columns) as usize;
				self.tiles[line + (area[0] / 32) as usize..line + (area[2] / 32) as usize].fill(Some(at));
			}
		}
		if self.pressed.is_none_or(|t| at.saturating_duration_since(t) > PROMPT) {
			self.alone
				.retain(|(t, _)| at.saturating_duration_since(*t) < Duration::from_secs(2));
			let rows = areas.iter().filter(|a| small(a)).flat_map(|a| a[1] / 32..a[3] / 32);
			let rows: std::collections::BTreeSet<_> = rows.collect();
			self.alone.extend(rows.into_iter().map(|row| (at, row)));
		}
		let large = fresh.len() > 6 || !fresh.iter().all(small);
		let (pressed, key) = self.key?;
		if at < pressed || at - pressed > ANSWER {
			return None;
		}
		if key == Key::Enter {
			let last = self.last?;
			fresh.retain(|area| area[3] > last.1 - 16); // Not what goes on above the line, such as an answer.
			let left = fresh.iter().map(|a| a[0]).min()? + 32;
			let (top, bottom) = (fresh.iter().map(|a| a[1]).min()?, fresh.iter().map(|a| a[3]).max()?);
			let there =
				|a: &[i32; 4]| a[1] - 16 <= last.1 && last.1 <= a[3] + 16 && a[0] - 60 < last.0 && last.0 < a[2] + 60;
			// From this line down: the lowest is the new one. A page that scrolls: the new line stands where the old one stood.
			// Nearly everything: another page, and only a letter tells where one types there.
			let lines = top >= last.1 - 48 && fresh.iter().any(there);
			let scrolls = large && tiles.len() * 4 < self.tiles.len() * 3;
			// Its answer can take two pictures. The second one is right.
			let at = (lines || scrolls).then_some((left, if lines { bottom - 16 } else { last.1 }));
			self.last = at.or(self.last);
			return at;
		}
		let letter = key == Key::Letter;
		self.large |= large;
		let near = |c: &Spot| {
			self.last
				.is_some_and(|l| (c.1 - l.1).abs() < 33 && (-59..140).contains(&(c.0 - l.0)))
		};
		let beside: Vec<_> = areas.iter().filter(|a| small(a)).map(spot).filter(near).collect();
		let mut others: Vec<_> = fresh
			.iter()
			.filter(|a| small(a))
			.map(spot)
			.filter(|c| !beside.contains(c))
			.collect();
		// Beside the last letter comes first, unless that's a counter.
		if let Some(last) = self.last
			&& let Some(&at) = beside.iter().min_by_key(|c| (c.0 - last.0).abs())
		{
			if letter {
				self.tally(&beside);
				self.tally(&others[..others.len().min(MOST)]);
			}
			if self.moves(at) || !others.iter().any(|&c| self.moves(c)) {
				return Some(self.to(at));
			}
		}
		if !letter {
			return None;
		}
		if others.len() > MOST {
			(self.large, others) = (true, Vec::new());
		}
		others.retain(|&c| !self.streams(at, c));
		for &c in &others {
			if self.far.len() == MOST {
				self.large = true;
			} else if !self.far.iter().any(|&o| same(c, o)) {
				self.far.push(c);
			}
		}
		let mut possible: Vec<_> = others.iter().copied().filter(|&c| self.moves(c)).collect();
		if possible.is_empty() && others.len() == 1 && !large {
			possible = others;
		}
		// The next line.
		let under = |c: &&Spot| {
			self.last
				.is_some_and(|l| (1..100).contains(&(c.1 - l.1)) && c.0 < l.0 - 140)
		};
		let mut lines = possible.iter().filter(under);
		if let (Some(&at), None) = (lines.next(), lines.next())
			&& (large || possible.len() == 1)
		{
			return Some(self.to(at));
		}
		// Elsewhere: only when the letter before said the same, and nothing else.
		if let (&[before], &[at], [_]) = (&self.may[..], &possible[..], &self.far[..])
			&& (on(before, at) || !large && same(before, at))
		{
			return Some(self.to(at));
		}
		None
	}

	/// The answer to a letter is over, and nothing stood beside the last one. Of several places, or with something large at
	/// the same time, only the one that moves on counts.
	fn close(&mut self) -> Option<Spot> {
		let (_, key) = self.key.take()?;
		let far = std::mem::take(&mut self.far);
		if key != Key::Letter || far.is_empty() {
			return None;
		}
		self.tally(&far);
		let mut possible: Vec<_> = far.iter().copied().filter(|&c| self.moves(c)).collect();
		if possible.is_empty() && far.len() == 1 && !self.large {
			possible = far;
		}
		let mut sure = possible.iter().filter(|&&c| self.may.iter().any(|&m| on(m, c)));
		if let (Some(&at), None) = (sure.next(), sure.next()) {
			return Some(self.to(at));
		}
		self.may.retain(|&m| !possible.iter().any(|&c| same(m, c)));
		self.may.extend(possible);
		None
	}

	fn to(&mut self, at: Spot) -> Spot {
		(self.last, self.key) = (Some(at), None);
		self.may.clear();
		self.far.clear();
		at
	}

	fn tally(&mut self, spots: &[Spot]) {
		for &spot in spots {
			match self.count.iter_mut().find(|(c, _)| same(*c, spot)) {
				Some((_, n)) => *n += 1,
				None => self.count.push((spot, 1)),
			}
		}
		if self.count.len() > 512 {
			self.count.drain(..256);
		}
	}

	fn moves(&self, spot: Spot) -> bool {
		let known = self.count.iter().find(|(c, _)| same(*c, spot));
		known.is_none_or(|&(_, n)| n < COUNTER)
	}

	/// A line that keeps changing without a key, such as an answer that is being written.
	fn streams(&self, at: Instant, spot: Spot) -> bool {
		let recent = |t: Instant| at.saturating_duration_since(t) < Duration::from_secs(2);
		self.alone
			.iter()
			.filter(|&&(t, row)| row == spot.1 / 32 && recent(t))
			.count() > 5
	}
}

/// Puts keys and pictures in their order. A key waits behind a picture that hasn't left yet, as on a slow link.
struct Search {
	/// What happened before counts for nothing.
	since: Instant,
	area: [u16; 4],
	finder: Finder,
	waiting: VecDeque<Event>,
	/// The last picture that has left, and the last one of them that was looked at.
	left: u32,
	shown: u32,
}

impl Search {
	fn new(since: Instant) -> Self {
		Self {
			since,
			area: [0; 4],
			finder: Finder::new(0, 0),
			waiting: VecDeque::new(),
			left: 0,
			shown: 0,
		}
	}

	fn hear(&mut self, event: Event) -> Option<Place> {
		match event {
			Event::Left(id) => self.left = id,
			Event::Key(at, _) | Event::Picture(Picture { captured_at: at, .. }) if at < self.since => return None,
			event => self.waiting.push_back(event),
		}
		if self.waiting.len() > 256 {
			*self = Self::new(Instant::now()); // Nothing leaves any more.
			return None;
		}
		let mut place = None;
		let waits = |event: &Event, left| matches!(event, Event::Picture(picture) if picture.id > left);
		while self.waiting.front().is_some_and(|event| !waits(event, self.left))
			&& let Some(event) = self.waiting.pop_front()
		{
			let spot = match event {
				Event::Key(at, key) => {
					let spot = self.finder.close();
					self.finder.press(at, key);
					spot
				},
				Event::Picture(picture) => self.look(&picture),
				Event::Left(_) => None,
			};
			place = spot.map(|spot| self.place(spot)).or(place);
		}
		place
	}

	fn look(&mut self, picture: &Picture) -> Option<Spot> {
		if picture.area != self.area {
			self.area = picture.area;
			// What this picture shows can still be the answer to the last key.
			let (key, pressed) = (self.finder.key, self.finder.pressed);
			self.finder = Finder::new(self.area[2], self.area[3]);
			(self.finder.key, self.finder.pressed) = (key, pressed);
		}
		let at = picture.captured_at;
		let late = self.finder.key.is_some_and(|(pressed, _)| at > pressed + ANSWER);
		let spot = if late { self.finder.close() } else { None };
		// Only what the viewer sees change: it got this picture and the one before.
		let seen = picture.id == self.left && picture.before == self.shown;
		if picture.id == self.left {
			self.shown = picture.id;
		}
		if !seen {
			self.finder.pass(at, &picture.tiles);
			return spot;
		}
		self.finder.picture(at, &picture.tiles).or(spot)
	}

	/// When nothing can show the last key any more.
	fn end(&self) -> Option<Instant> {
		let (at, _) = self.finder.key.filter(|_| self.waiting.is_empty())?;
		Some(at + ANSWER + LATE)
	}

	fn close(&mut self) -> Option<Place> {
		self.finder.close().map(|spot| self.place(spot))
	}

	fn place(&self, (x, y): Spot) -> Place {
		let [left, top, width, height] = self.area;
		let on = |from: u16, length: u16, at: i32| from + (at as u16).min(length.saturating_sub(1));
		[on(left, width, x), on(top, height, y)]
	}
}

/// Sends on what it finds while the desktop is certainly `unlocked`. Whatever happened before that, or is still on its way when
/// it ends, is thrown away.
async fn search(
	mut queue: mpsc::Receiver<Event>,
	mut unlocked: watch::Receiver<bool>,
	mut output: impl AsyncWrite + Unpin,
) -> io::Result<()> {
	loop {
		loop {
			tokio::select! {
				biased;
				open = async { unlocked.wait_for(|open| *open).await.is_ok() } => match open {
					true => break,
					false => return Ok(()),
				},
				// Nothing counts meanwhile, but a newer stream may take the place of this one.
				event = queue.recv() => if event.is_none() { return Ok(()) },
			}
		}
		while queue.try_recv().is_ok() {}
		let mut search = Search::new(Instant::now());
		loop {
			let end = search.end();
			let place = tokio::select! {
				biased;
				_ = unlocked.changed() => break,
				event = queue.recv() => match event {
					Some(event) => search.hear(event),
					None => return Ok(()),
				},
				() = sleep_until(end.unwrap_or_else(Instant::now).into()), if end.is_some() => search.close(),
			};
			if let Some(place) = place {
				let place = place.map(u16::to_be_bytes);
				tokio::select! {
					biased;
					// Half a place may be on its way, so this stream ends. The viewer opens another one with its keyboard.
					_ = unlocked.changed() => return Ok(()),
					sent = output.write_all(place.as_flattened()) => sent?,
				}
			}
		}
	}
}

/// Tells the viewer where one types until it ends the stream, but never on a lock screen or when nobody can tell.
pub(crate) async fn serve(tap: &Tap, (output, mut input): (SendStream, RecvStream)) -> io::Result<()> {
	let (events, queue) = mpsc::channel(64);
	// A newer stream takes the place of this one, whose queue ends then.
	tap.send_replace(Some(events));
	let _ = output.set_priority(-1);
	let (lock, unlocked) = watch::channel(false);
	tokio::select! {
		biased;
		() = crate::follow::unlocked(lock) => Ok(()),
		// The viewer says nothing more. This is the end of the stream, or of the session.
		_ = input.read_to_end(0) => Ok(()),
		result = search(queue, unlocked, output) => result,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::AsyncReadExt;

	/// A monitor of 80 by 45 tiles. `l`, `e`, `t` and `o` press a letter, Enter, Tab or Back, 150 ms after the key before.
	/// `row:from-to` is a picture 12 ms later in which these tiles changed, several with commas, `*` nearly all of them.
	/// A dot lets 50 ms pass without a key. Returns column and row of the last place found.
	fn places(steps: &str) -> Vec<(i32, i32)> {
		let mut now = Instant::now();
		let mut finder = Finder::new(2560, 1440);
		let mut found = Vec::new();
		for step in steps.split_whitespace() {
			let key = match step {
				"l" => Some(Key::Letter),
				"e" => Some(Key::Enter),
				"t" => Some(Key::Tab),
				"o" => Some(Key::Other),
				_ => None,
			};
			let spot = if let Some(key) = key {
				now += Duration::from_millis(138);
				let spot = finder.close();
				finder.press(now, key);
				spot
			} else if step == "." {
				now += Duration::from_millis(50);
				None
			} else {
				now += Duration::from_millis(12);
				let mut tiles = Vec::new();
				for part in step.split(',') {
					if part == "*" {
						tiles.extend(80..3600);
						continue;
					}
					let (row, columns) = part.split_once(':').unwrap();
					let (from, to) = columns.split_once('-').unwrap_or((columns, columns));
					let row: u16 = row.parse().unwrap();
					tiles.extend((from.parse().unwrap()..=to.parse::<u16>().unwrap()).map(|column| row * 80 + column));
				}
				finder.picture(now, &tiles)
			};
			found.extend(spot.map(|(x, y)| (x / 32 - 1, y / 32)));
		}
		found.dedup();
		found
	}

	/// What fooled the search in real programs, and what it has to find.
	#[test]
	fn it_finds_the_place_and_nothing_else() {
		let typing = "l 10:5 l 10:5 l 10:5-6 ";
		for (what, steps, expected) in [
			("letters", "", vec![]),
			("Back", "o 10:5-6", vec![]),
			(
				"a counter in the status line",
				"l 10:6,44:70 l 10:6-7,44:70 l 10:7,44:70",
				vec![(7, 10)],
			),
			("the next line", "l 11:1", vec![(1, 11)]),
			("Enter", "e 10:0-6,11:0-3", vec![(0, 11)]),
			("Enter under a streaming answer", "e 4:9,10:1-6", vec![(1, 10)]),
			("Enter closes a dialog: wait", "e *", vec![]),
			(
				"Enter scrolls the page",
				"e 6:3-60,7:3-60,8:3-60,9:3-60,10:3-60",
				vec![(3, 10)],
			),
			("one letter elsewhere", "l 30:40", vec![]),
			("two letters elsewhere", "t l 30:40 l 30:40", vec![(40, 30)]),
			("two places at once", "t l 30:40,44:70 l 30:40,44:70", vec![]),
			(
				"until one of them moves on",
				"t l 30:40,44:70 l 30:40-41,44:70",
				vec![(41, 30)],
			),
			(
				"an answer streams in",
				". 20:3 . 20:4 . 20:5 . 20:6 . 20:7 . 20:8 . 20:9 . 20:10 l 20:11 l 20:12 l 20:13",
				vec![],
			),
			("only a clock", ". . . . . . 0:78", vec![]),
		] {
			let mut all = vec![(6, 10)];
			all.extend(expected);
			let found = places(&format!("t l 10:5 l 10:5 {typing}{steps} l"));
			assert_eq!(found.last(), all.last(), "{what}: {found:?}");
			assert!(found.len() <= all.len() + 1, "{what}: {found:?}");
		}
	}

	const TYPED: Place = [192, 336];

	/// A letter every 150 ms, all in one place, each with its picture: the first is `id`. Nobody knows what the viewer saw before
	/// that one, the second says where it may be, and the third is sure.
	fn letters(id: u32) -> Vec<Event> {
		let start = Instant::now() + Duration::from_millis(150) * id;
		let letter = |i| {
			let at = start + Duration::from_millis(150) * i;
			let picture = Picture {
				id: id + i,
				captured_at: at + Duration::from_millis(12),
				area: [0, 0, 2560, 1440],
				before: id + i - 1,
				tiles: vec![805],
			};
			[
				Event::Key(at, Key::Letter),
				Event::Picture(picture),
				Event::Left(id + i),
			]
		};
		(0..3).flat_map(letter).collect()
	}

	#[test]
	fn only_what_the_viewer_sees_change_counts() {
		let found = |skip: &[usize], order: &[usize]| {
			let mut search = Search::new(Instant::now());
			let mut events: Vec<_> = letters(11).into_iter().chain(letters(14)).map(Some).collect();
			skip.iter().for_each(|&i| events[i] = None);
			let mut all: Vec<_> = order.iter().map(|&i| events[i].take()).collect();
			all.append(&mut events);
			let places: Vec<_> = all
				.into_iter()
				.map(|event| event.and_then(|event| search.hear(event)))
				.collect();
			places.iter().filter(|place| **place == Some(TYPED)).count()
		};
		assert_eq!(found(&[], &[]), 4, "of six letters");
		assert_eq!(
			found(&[], &[0, 1, 3, 4, 6, 7, 2, 5, 8]),
			4,
			"a slow link: typed before the first picture leaves"
		);
		assert_eq!(found(&[2, 5, 8, 11, 14, 17], &[]), 0, "nothing leaves");
		// The fourth picture is thrown away. It may have shown something that is gone again in the fifth.
		assert_eq!(found(&[11], &[]), 2, "neither the fourth nor the fifth letter");
		assert_eq!(found(&[10], &[]), 2, "the same if only the word about it is lost");

		// Pictures with thousands of places are no typing, and are over quickly.
		let mut finder = Finder::new(3840, 2160);
		let scattered: Vec<_> = (0..68 * 120).filter(|i| i % 2 == 0 && i / 120 % 2 == 0).collect();
		let start = Instant::now();
		for i in 0..10 {
			let at = start + Duration::from_millis(200) * i;
			finder.press(at, Key::Letter);
			// Some at a time, and then all at once.
			for tiles in scattered.chunks(20).take(5).chain([&scattered[..]]) {
				assert_eq!(finder.picture(at, tiles), None);
				assert!(finder.far.len() <= MOST);
			}
			assert_eq!(finder.close(), None);
		}
		assert!(start.elapsed() < Duration::from_millis(500), "{:?}", start.elapsed());
	}

	#[tokio::test]
	async fn a_lock_comes_before_whatever_is_in_the_queue() {
		let (events, queue) = mpsc::channel(64);
		let (lock, open) = watch::channel(true);
		let (output, mut heard) = tokio::io::duplex(64);
		let type_at = |id| {
			letters(id)
				.into_iter()
				.for_each(|event| events.try_send(event).unwrap())
		};
		let turn = || tokio::time::sleep(Duration::from_millis(20));
		let steps = async {
			let mut place = [0; 4];
			turn().await;
			type_at(11);
			heard.read_exact(&mut place).await.unwrap();
			assert_eq!(place, *TYPED.map(u16::to_be_bytes).as_flattened());
			type_at(14);
			lock.send_replace(false);
			turn().await;
			type_at(17); // On the lock screen.
			lock.send_replace(true);
			turn().await;
			type_at(20); // Another lock and its end, both before anybody looks.
			lock.send_replace(false);
			lock.send_replace(true);
			let nothing = tokio::time::timeout(Duration::from_millis(50), heard.read_u8()).await;
			assert!(nothing.is_err(), "{nothing:?}");
			type_at(23);
			heard.read_exact(&mut place).await.unwrap();
		};
		let run = async {
			tokio::select! {
				_ = search(queue, open, output) => panic!("it ended"),
				() = steps => {},
			}
		};
		tokio::time::timeout(Duration::from_secs(5), run).await.unwrap();

		// The viewer takes only half of a place. The lock doesn't wait for the rest, and the stream ends there.
		let (events, queue) = mpsc::channel(64);
		let (lock, open) = watch::channel(true);
		let (output, mut heard) = tokio::io::duplex(2);
		let steps = async {
			turn().await;
			letters(11)
				.into_iter()
				.for_each(|event| events.try_send(event).unwrap());
			turn().await;
			lock.send_replace(false);
			turn().await;
			let mut rest = Vec::new();
			heard.read_to_end(&mut rest).await.unwrap();
			rest.len()
		};
		let both = async { tokio::join!(search(queue, open, output), steps) };
		let (ended, rest) = tokio::time::timeout(Duration::from_secs(5), both).await.unwrap();
		assert!(ended.is_ok() && rest == 2, "{ended:?} {rest}");

		// A newer stream takes the place of one that waits for the unlock.
		let (events, queue) = mpsc::channel(64);
		let (_lock, open) = watch::channel(false);
		drop(events);
		let ended = tokio::time::timeout(Duration::from_secs(5), search(queue, open, tokio::io::sink())).await;
		assert!(ended.unwrap().is_ok());
	}
}
