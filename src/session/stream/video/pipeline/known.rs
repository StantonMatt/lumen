//! What a viewer that keeps its last pictures could show from memory.
//!
//! A window that comes back is sharp in such a picture at once, while the video needs a quarter of a
//! second. This is the host's half: it follows how sharp each 32-pixel tile is in the video, which
//! pictures the viewer would keep, and which tiles of a new picture they already hold. So far nothing is
//! sent. The log gets one line per view with counts and times.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::super::MAX_REFERENCES;
use super::LARGE_CHANGE;

/// Sharpness is the bytes a tile has had. A kept tile is shown from this many on.
const SHARP: u16 = 75;
/// Nobody sees a difference beyond a byte for each pixel.
const MOST: usize = 1024;
/// The largest sharpening picture at 60 Hz and up to 32 Mbps. A kept tile must also be as sharp as the video
/// after one more. Other rates need their own value before a viewer shows kept tiles.
const SHARPENING: usize = 66_000;
/// A screen is kept once it had no large change for this long, just before the first sharpening.
const SETTLED: Duration = Duration::from_millis(39);
/// Pictures the viewer keeps. The host remembers more, so that the log tells whether that is enough.
const KEPT: usize = 12;
const REMEMBERED: usize = 32;

/// A picture as the viewer shows it.
struct Shown {
	order: u64,
	/// The hash of each tile.
	tiles: Rc<Vec<u64>>,
	/// How sharp each tile was in the video, and in what the viewer showed in its place.
	sharp: Vec<[u16; 2]>,
	/// When a large change replaced it.
	left: Cell<Option<Instant>>,
}

impl Shown {
	/// The tiles that are the same here and at least as sharp as `enough`, and how sharp.
	fn usable(&self, tiles: &[u64], enough: &[u16]) -> impl Iterator<Item = (usize, u16)> {
		let both = self.tiles.iter().zip(&self.sharp).zip(tiles.iter().zip(enough));
		both.enumerate().filter_map(|(i, ((old, sharp), (new, enough)))| {
			let fits = old == new && sharp[1] >= *enough;
			fits.then_some((i, sharp[1]))
		})
	}
}

/// What goes back together with the encoder's references when a picture is lost.
struct State {
	shown: Rc<Shown>,
	/// The last large change.
	changed: Instant,
	/// The kept copy of the current screen.
	current: Option<Rc<Shown>>,
	/// The viewer's memory, the picture used last first.
	kept: Vec<Rc<Shown>>,
}

#[derive(Default)]
pub(super) struct Known {
	/// The newest content, whether or not it arrived.
	screen: Rc<Vec<u64>>,
	/// After each of the last pictures, as far back as the encoder can go.
	states: VecDeque<State>,
	/// The viewer's memory when no state is left.
	kept: Vec<Rc<Shown>>,
	pub log: Log,
}

impl Known {
	/// Which tiles of a new picture differ from the last one, if there was one.
	pub fn changed(&self, tiles: &[u64]) -> Option<Vec<u16>> {
		let pairs = self.screen.iter().zip(tiles);
		let changed = (0..).zip(pairs).filter(|(_, (old, new))| old != new);
		(self.screen.len() == tiles.len()).then(|| changed.map(|(i, _)| i).collect())
	}

	/// The encoder got a picture of about `bytes`: `new` tiles and whether input came shortly before, or the
	/// same again, to sharpen it or after a loss.
	pub fn picture(&mut self, order: u64, at: Instant, new: Option<(Vec<u64>, bool)>, bytes: usize) {
		let start = Instant::now();
		let base = self.states.back();
		let mut kept = base.map_or(&self.kept, |b| &b.kept).clone();
		let (mut changed, mut current) = base.map_or((at, None), |b| (b.changed, b.current.clone()));
		let new = new.map(|(tiles, asked)| (std::mem::replace(&mut self.screen, Rc::new(tiles)), asked));
		let tiles = self.screen.clone();
		if tiles.is_empty() {
			return; // Hashing doesn't work here.
		}

		// The video: a changed tile starts again, the others keep what they had.
		let same = |i: usize| base.map(|b| &b.shown).filter(|last| last.tiles[i] == tiles[i]);
		let large = (0..tiles.len()).filter(|&i| same(i).is_none()).count() >= LARGE_CHANGE;
		let had = |i| same(i).map_or(0, |last| last.sharp[i][0]);
		let mut video: Vec<_> = (0..tiles.len()).map(had).collect();
		raise(&mut video, bytes);
		if large {
			changed = at;
			if let Some(old) = current.take() {
				old.left.set(Some(at));
			}
		}
		if let Some((before, asked)) = new {
			self.log.change(at, asked, before, &tiles, &kept);
		}

		let (best, from, used) = remember(&tiles, &video, &kept);
		if !used.is_empty() {
			// The viewer would need about four bytes for each of these pictures, and for each run of tiles one or two.
			let runs = from.chunk_by(|a, b| a == b);
			let bytes = runs.map(|run| 1 + usize::from(run.len() * (used.len() + 1) >= 128));
			self.log.lists.push((4 * used.len() + bytes.sum::<usize>()) as u16);
		}
		for (n, copy) in (1..).zip(used) {
			if from.iter().filter(|&&f| f == n).count() >= LARGE_CHANGE {
				kept.retain(|k| !Rc::ptr_eq(k, &copy));
				kept.insert(0, copy);
			}
		}

		let differs = |k: &Rc<Shown>| (0..tiles.len()).filter(|&i| k.tiles[i] != tiles[i]).count();
		let improves = |k: &Rc<Shown>| (0..tiles.len()).any(|i| k.tiles[i] != tiles[i] || best[i] > k.sharp[i][1]);
		let keep = at.saturating_duration_since(changed) >= SETTLED && current.as_ref().is_none_or(improves);
		if keep {
			// It takes the place of its older copy. Only of one, or a picture the viewer has dropped would
			// move up among those it keeps.
			let older = kept.iter().position(|k| match &current {
				Some(old) => Rc::ptr_eq(old, k),
				None => differs(k) < LARGE_CHANGE,
			});
			if let Some(i) = older {
				kept.remove(i);
			}
		}
		let shown = Rc::new(Shown {
			order,
			tiles,
			sharp: video.into_iter().zip(best).map(|(v, b)| [v, b]).collect(),
			left: Cell::new(None),
		});
		if keep {
			kept.insert(0, shown.clone());
			kept.truncate(REMEMBERED);
			current = Some(shown.clone());
		}
		if self.states.len() == MAX_REFERENCES as usize {
			self.states.pop_front();
		}
		self.states.push_back(State {
			shown,
			changed,
			current,
			kept,
		});
		self.log.finding.push(micros(start));
	}

	/// The encoder goes back to the picture before `first`, or if none `survives`, starts again.
	pub fn back_to(&mut self, first: u64, survives: bool) {
		while let Some(lost) = self.states.pop_back_if(|s| s.shown.order >= first) {
			self.kept = lost.kept;
		}
		if !survives && let Some(last) = self.states.pop_back() {
			self.kept = last.kept;
			self.states.clear();
		}
		self.kept.retain(|k| k.order < first);
	}

	/// The viewer has nothing any more, as at the start. Only the log goes on.
	pub fn forget(&mut self) {
		(self.screen, self.states, self.kept) = Default::default();
	}
}

/// A picture of `bytes` lifts the blurriest tiles to one level, because the encoder codes all of it about equally
/// finely. In whole bytes on purpose: with fractions, kept tiles were up to 1.4 dB worse than the video.
fn raise(sharp: &mut [u16], mut bytes: usize) {
	let mut tiles = [0; MOST];
	sharp.iter().for_each(|&s| tiles[usize::from(s)] += 1);
	let (mut level, mut below) = (0, tiles[0]);
	while level + 1 < MOST && below <= bytes {
		bytes -= below;
		level += 1;
		below += tiles[level];
	}
	sharp.iter_mut().for_each(|s| *s = (*s).max(level as u16));
}

/// How sharp each tile is with the best kept copies, which picture it comes from, counted from one, and
/// these pictures. The one with the most tiles goes first, so that few are needed.
fn remember(tiles: &[u64], video: &[u16], kept: &[Rc<Shown>]) -> (Vec<u16>, Vec<u8>, Vec<Rc<Shown>>) {
	// In tests with 198 window actions, on steady and on changing lines from 1.2 to 20 Mbps, the area that
	// changed was never more than 0.2 dB worse with these rules than in the video.
	let mut enough = video.to_vec();
	raise(&mut enough, SHARPENING);
	for (enough, video) in enough.iter_mut().zip(video) {
		*enough = SHARP.max(*enough).max(video + video / 4);
	}
	let (mut best, mut from, mut used) = (video.to_vec(), vec![0; tiles.len()], Vec::new());
	let copies = kept.iter().take(KEPT).map(|k| (k.usable(tiles, &enough).count(), k));
	let mut copies: Vec<_> = copies.filter(|c| c.0 > 0).collect();
	copies.sort_by_key(|c| Reverse(c.0));
	for (_, copy) in copies {
		let usable: Vec<_> = copy.usable(tiles, &enough).collect();
		if !usable.is_empty() {
			used.push(copy.clone());
		}
		for (i, sharp) in usable {
			(best[i], from[i], enough[i]) = (sharp, used.len() as u8, sharp + 1);
		}
	}
	(best, from, used)
}

/// Large changes close together, judged by the last of them.
struct Change {
	/// The screen and the memory before it. A new window must not find its own first copy.
	before: Rc<Vec<u64>>,
	kept: Vec<Rc<Shown>>,
	/// Whether it followed input, and whether that was the wheel. Memory can hardly help there.
	asked: bool,
	scrolled: bool,
	first: Instant,
	last: Instant,
	pictures: usize,
	tiles: usize,
	/// How many of them the viewer has.
	found: usize,
	/// Kept pictures needed for half of the tiles, and how long ago the last of them left the screen.
	half: Option<(usize, Duration)>,
}

#[derive(Default)]
pub(super) struct Log {
	changes: Vec<Change>,
	/// Whether the last input was the wheel.
	pub scrolled: bool,
	/// Bytes.
	lists: Vec<u16>,
	/// Microseconds.
	pub hashing: Vec<u16>,
	finding: Vec<u16>,
}

impl Log {
	fn change(&mut self, at: Instant, asked: bool, before: Rc<Vec<u64>>, tiles: &[u64], kept: &[Rc<Shown>]) {
		// The first picture of a stream, or after a pause, has nothing before it.
		if before.iter().zip(tiles).filter(|(old, new)| old != new).count() < LARGE_CHANGE {
			return;
		}
		let pause = |c: &mut Change| at.saturating_duration_since(c.last) > Duration::from_millis(300);
		if self.changes.last_mut().is_none_or(pause) {
			if let Some(done) = self.changes.last_mut() {
				(done.before, done.kept) = Default::default();
			}
			self.changes.push(Change {
				before,
				kept: kept.to_vec(),
				asked,
				scrolled: self.scrolled,
				first: at,
				last: at,
				pictures: 0,
				tiles: 0,
				found: 0,
				half: None,
			});
		}
		let Some(change) = self.changes.last_mut() else {
			return;
		};
		let mut missing: Vec<_> = (0..tiles.len()).filter(|&i| change.before[i] != tiles[i]).collect();
		(change.last, change.pictures) = (at, change.pictures + 1);
		(change.tiles, change.found, change.half) = (missing.len(), 0, None);
		for (n, copy) in (1..).zip(&change.kept) {
			missing.retain(|&i| copy.tiles[i] != tiles[i] || copy.sharp[i][1] < SHARP);
			let found = change.tiles - missing.len();
			if n <= KEPT {
				change.found = found;
			}
			if change.half.is_none() && found * 2 >= change.tiles.max(1) {
				let left = copy.left.get().unwrap_or(at);
				change.half = Some((n, at.saturating_duration_since(left)));
			}
		}
	}

	fn line(&self) -> String {
		// How many, how many of them found half of their tiles, and the share of tiles found.
		let mut kinds = [[0; 4]; 5];
		for change in &self.changes {
			let kind = match change.pictures {
				4.. if change.last - change.first > Duration::from_secs(1) => 4,
				_ if !change.asked => 3,
				_ if change.scrolled => 2,
				4.. => 1,
				_ => 0,
			};
			let known = change.half.is_some_and(|half| half.0 <= KEPT);
			let counts = [1, known.into(), change.found, change.tiles];
			kinds[kind].iter_mut().zip(counts).for_each(|(sum, n)| *sum += n);
		}
		let kind = |[all, known, found, tiles]: [usize; 4]| format!("{all}/{known}/{}%", found * 100 / tiles.max(1));
		let [switches, animations, scrolled, unasked, motion] = kinds.map(kind);
		// With how many kept pictures, and since when, a change after a click or key finds half of its tiles.
		let enough = |fits: &dyn Fn(&(usize, Duration)) -> bool| {
			let asked = self.changes.iter().filter(|c| c.asked && !c.scrolled);
			asked.filter(|c| c.half.as_ref().is_some_and(fits)).count()
		};
		let pictures = [1, 2, 4, 8, 12, 16, 24, 32].map(|n| format!("{n}:{}", enough(&|h| h.0 <= n)));
		let seconds = [10, 60, 600, 3600].map(|s| format!("{s}:{}", enough(&|h| h.1.as_secs() < s)));
		let spread = |values: &[u16]| {
			let mut values = values.to_vec();
			values.sort_unstable();
			let at = |percent: usize| (values.len() * percent / 100).min(values.len().max(1) - 1);
			[50, 95, 99, 100]
				.map(|p| values.get(at(p)).unwrap_or(&0).to_string())
				.join("/")
		};
		format!(
			"switches={switches} animations={animations} scrolled={scrolled} unasked={unasked} motion={motion} \
			 pictures={} seconds={} lists={} list_bytes={} hash_us={} find_us={}",
			pictures.join(","),
			seconds.join(","),
			self.lists.len(),
			spread(&self.lists),
			spread(&self.hashing),
			spread(&self.finding)
		)
	}
}

impl Drop for Log {
	fn drop(&mut self) {
		if !self.hashing.is_empty() {
			// Rule 1 counted sharpening pictures, rule 2 counts bytes. Only lines with the same rule compare.
			tracing::info!(target: "lumen::native", "Known screens: rule=2 {}", self.line());
		}
	}
}

pub(super) fn micros(start: Instant) -> u16 {
	start.elapsed().as_micros().try_into().unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
	use super::*;

	const TILES: usize = 2000;

	/// The tiles of `window`, a number, with another content in the first `new`.
	fn tiles(window: u64, new: usize) -> Vec<u64> {
		let tile = |i| window * 10_000 + if i < new as u64 { 5000 } else { i };
		(0..TILES as u64).map(tile).collect()
	}

	struct Host {
		known: Known,
		order: u64,
		now: Instant,
	}

	impl Host {
		fn new() -> Self {
			Self {
				known: Known::default(),
				order: 0,
				now: Instant::now(),
			}
		}

		/// Send a picture with so many bytes for each tile. Returns how many the viewer shows from memory.
		fn send(&mut self, new: Option<Vec<u64>>, bytes: usize) -> usize {
			self.now += Duration::from_millis(45);
			self.order += 1;
			let new = new.map(|tiles| (tiles, true));
			self.known.picture(self.order - 1, self.now, new, bytes * TILES);
			let shown = &self.known.states.back().unwrap().shown;
			shown.sharp.iter().filter(|s| s[1] > s[0]).count()
		}

		/// Show `window`, sharpen it eight times with so many `bytes`, and leave it for a second.
		fn show(&mut self, window: u64, new: usize, bytes: usize) -> usize {
			let found = self.send(Some(tiles(window, new)), 2);
			for _ in 0..8 {
				self.send(None, bytes);
			}
			self.now += Duration::from_secs(1);
			found
		}

		fn kept(&self) -> Vec<u64> {
			let kept = &self.known.states.back().unwrap().kept;
			kept.iter().map(|k| k.order).collect()
		}

		fn line(&self) -> String {
			self.known.log.line()
		}
	}

	#[test]
	fn a_window_that_comes_back_is_known_except_where_it_changed() {
		let mut host = Host::new();
		assert_eq!((host.show(1, 0, 20), host.show(2, 0, 20)), (0, 0));
		assert_eq!(host.kept(), [17, 8]);
		assert_eq!(host.send(Some(tiles(1, 500)), 2), 1500);
		// It stays known until the video is about to be as sharp: 162 bytes against 122 and 33 more.
		let shown: Vec<_> = (0..8).map(|_| host.send(None, 20)).collect();
		assert_eq!(shown, [1500, 1500, 1500, 1500, 1500, 1500, 0, 0]);
		// Two switches. The second found 1500 of its 2000 tiles, in the last picture but one.
		let line = host.line();
		assert!(line.starts_with("switches=2/1/37% animations=0/0/0% "), "{line}");
		assert!(
			line.contains(" pictures=1:0,2:1,4:1,8:1,12:1,16:1,24:1,32:1 seconds=10:1,"),
			"{line}"
		);
	}

	#[test]
	fn a_window_that_opens_and_then_loads_does_not_know_itself() {
		let mut host = Host::new();
		host.show(1, 0, 20);
		host.send(Some(tiles(2, 0)), 2);
		host.send(None, 100);
		host.send(Some(tiles(2, 500)), 2);
		let line = host.line();
		assert!(line.starts_with("switches=1/0/0% "), "{line}");
	}

	#[test]
	fn a_picture_lifts_the_blurriest_tiles_first() {
		for (bytes, expected) in [
			(0, [0, 0, 10, 50]),
			(19, [9, 9, 10, 50]),
			(40, [16, 16, 16, 50]),
			(1_000_000, [1023; 4]),
		] {
			let mut sharp = [0, 0, 10, 50];
			raise(&mut sharp, bytes);
			assert_eq!(sharp, expected, "{bytes}");
		}
	}

	#[test]
	fn a_kept_tile_must_be_sharp_and_stay_ahead_of_the_video() {
		// At least 75 bytes, one more sharpening picture (33 for each tile), or a quarter more.
		for (video, least) in [(2, 75), (100, 133), (200, 250)] {
			for (sharp, shown) in [(least - 1, 0), (least, TILES)] {
				let copy = Rc::new(Shown {
					order: 0,
					tiles: Rc::new(tiles(1, 0)),
					sharp: vec![[0, sharp]; TILES],
					left: Cell::new(None),
				});
				let (_, from, _) = remember(&tiles(1, 0), &[video; TILES], &[copy]);
				assert_eq!(
					from.iter().filter(|&&f| f == 1).count(),
					shown,
					"{sharp} against {video}"
				);
			}
		}
	}

	#[test]
	fn a_lost_picture_takes_back_what_the_viewer_would_have_kept_with_it() {
		let mut host = Host::new();
		host.show(1, 0, 20);
		// The last sharpening is cancelled: the copy before it counts.
		host.known.back_to(8, true);
		host.show(2, 0, 20);
		assert_eq!(host.kept(), [17, 7]);
		assert_eq!(host.show(1, 0, 20), TILES);
		// Window 1 never arrived. Sent again, it is known from the same copy.
		host.known.back_to(18, true);
		assert_eq!(host.send(None, 2), TILES);
		// After a key frame the video starts again, but the viewer still has what it kept until then.
		host.known.back_to(16, false);
		assert_eq!((host.send(None, 2), host.kept()), (TILES, vec![7, 15]));
		// A pause forgets everything, and the picture after it isn't a change.
		let changes = host.known.log.changes.len();
		host.known.forget();
		assert_eq!((host.send(Some(tiles(3, 0)), 2), host.kept()), (0, vec![]));
		assert_eq!(host.known.log.changes.len(), changes);
	}

	#[test]
	fn the_viewer_keeps_twelve_and_the_log_knows_more() {
		for (others, found) in [(10, TILES), (11, TILES), (12, 0)] {
			let mut host = Host::new();
			for window in 0..=others {
				host.show(window, 0, 20);
			}
			assert_eq!(host.show(0, 0, 20), found, "{others} windows later");
			let half = host.known.log.changes.last().unwrap().half.unwrap();
			assert_eq!(half, (others as usize + 1, Duration::from_millis(1405 * others)));
		}
	}

	#[test]
	fn a_picture_the_viewer_dropped_does_not_move_up() {
		let mut host = Host::new();
		// Twelve windows, and the last one twice with 80 tiles between the copies.
		for window in 0..12 {
			host.show(window, 0, 20);
		}
		host.show(11, 80, 20);
		host.show(20, 0, 20);
		let dropped = host.kept()[12];
		// Halfway between the two it is nearly the same as both.
		host.show(11, 40, 20);
		assert!(!host.kept()[..12].contains(&dropped));
	}

	#[test]
	fn changes_are_sorted_by_their_length_and_by_input() {
		let mut host = Host::new();
		let mut window = 0;
		for (n, (pictures, gap, asked)) in [
			(1, 0, true),
			(3, 100, true),
			(4, 16, true),
			(30, 16, true),
			(1, 0, false),
			(70, 16, true),
			(70, 16, false),
			// After the wheel.
			(1, 0, true),
			(30, 16, true),
		]
		.into_iter()
		.enumerate()
		{
			host.known.log.scrolled = n > 6;
			for _ in 0..pictures {
				window += 1;
				host.now += Duration::from_millis(gap);
				host.known
					.picture(window, host.now, Some((tiles(window, 0), asked)), 9000);
			}
			host.now += Duration::from_secs(1);
		}
		// The very first picture isn't a change.
		let line = host.line();
		assert!(
			line.starts_with("switches=1/0/0% animations=2/0/0% scrolled=2/0/0% unasked=1/0/0% motion=2/0/0% "),
			"{line}"
		);
	}
}
