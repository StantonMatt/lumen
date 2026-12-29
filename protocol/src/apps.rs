//! "Open apps": the desktop's windows, sent while a viewer shows the list. Titles are private: never log or store them.
//! The viewer sends requests of a kind and an id. The host sends messages of a kind, a length and content.
use std::io::{self, Error};

use bytes::{Buf, BufMut};
use quinn::{RecvStream, SendStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// First byte of the stream. It stays open for as long as the list is on screen.
pub const STREAM: u8 = b'W';

/// What a host offers, added together.
pub const WINDOWS: u8 = 1;
pub const STARTS: u8 = 2;
pub const ICONS: u8 = 4;

/// 3 bytes: the kind and an id. Hosts ignore other kinds.
pub mod request {
	pub const BRING: u8 = 1;
	pub const START: u8 = 2;
	pub const ICON: u8 = 3;
	pub const PROGRAMS: u8 = 4;
	/// A phone's shape, see `part`, with a number in place of the id. Sent right before `BRING` and `START`, because
	/// a window must not come before its shape is known.
	pub const WIDTH: u8 = 5;
	pub const HEIGHT: u8 = 6;
}

/// Viewers skip other kinds.
pub mod message {
	pub const WINDOWS: u8 = 1;
	pub const PROGRAMS: u8 = 2;
	pub const ICON: u8 = 3;
	/// The request and one of the codes below.
	pub const RESULT: u8 = 4;
}

pub const DONE: u8 = 0;
pub const HERE: u8 = 1;
pub const GONE: u8 = 2;
pub const FAILED: u8 = 3;

/// How many windows and programs to start a host sends at most.
pub const MOST_WINDOWS: usize = 200;
pub const MOST_PROGRAMS: usize = 500;
const TITLE: usize = 200;
const NAME: usize = 60;
/// A PNG of 96 by 96 pixels starts like this.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x60\0\0\0\x60";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Window {
	pub id: u16,
	pub program: u16,
	/// Counted from the left.
	pub monitor: u8,
	/// 1 minimized, 2 on another desktop, 4 active, 8 wants attention.
	pub flags: u8,
	pub title: String,
}

/// Windows by last use, and the programs they belong to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct List {
	/// The desktop is locked. Nothing else is told.
	pub locked: bool,
	pub monitors: u8,
	/// The monitor on the stream, 255 if it is none of them.
	pub seen: u8,
	pub programs: Vec<(u16, String)>,
	pub windows: Vec<Window>,
}

impl List {
	/// 1 byte: 1 if locked, and then nothing else. Monitors (1), seen (1), number of programs (2), each with id (2),
	/// length (1) and name. Then windows to the end: id (2), program (2), monitor (1), flags (1), length (1), title.
	pub fn encode(&self) -> Vec<u8> {
		let mut out = vec![self.locked.into()];
		if self.locked {
			return out;
		}
		out.put_slice(&[self.monitors, self.seen]);
		out.put_u16(self.programs.len() as u16);
		out.extend(names(&self.programs));
		for w in &self.windows {
			out.put_u16(w.id);
			out.put_u16(w.program);
			out.put_slice(&[w.monitor, w.flags]);
			put_text(&mut out, &w.title, TITLE);
		}
		out
	}

	pub fn decode(mut data: &[u8]) -> Option<Self> {
		let mut list = Self {
			locked: data.try_get_u8().ok()? & 1 != 0,
			..Self::default()
		};
		if list.locked {
			return Some(list);
		}
		(list.monitors, list.seen) = (data.try_get_u8().ok()?, data.try_get_u8().ok()?);
		for _ in 0..data.try_get_u16().ok()? {
			get_name(&mut data, &mut list.programs, MOST_WINDOWS)?;
		}
		while !data.is_empty() {
			let window = Window {
				id: data.try_get_u16().ok()?,
				program: data.try_get_u16().ok()?,
				monitor: data.try_get_u8().ok()?,
				flags: data.try_get_u8().ok()?,
				title: get_text(&mut data)?,
			};
			let known = list.programs.iter().any(|p| p.0 == window.program);
			let twice = list.windows.iter().any(|w| w.id == window.id);
			if !known || twice || list.windows.len() == MOST_WINDOWS {
				return None;
			}
			list.windows.push(window);
		}
		Some(list)
	}
}

/// Id (2), length (1) and name of each.
pub fn names(programs: &[(u16, String)]) -> Vec<u8> {
	let mut out = Vec::new();
	for (id, name) in programs {
		out.put_u16(*id);
		put_text(&mut out, name, NAME);
	}
	out
}

/// What `names` has written.
pub fn read_names(mut data: &[u8]) -> Option<Vec<(u16, String)>> {
	let mut names = Vec::new();
	while !data.is_empty() {
		get_name(&mut data, &mut names, MOST_PROGRAMS)?;
	}
	Some(names)
}

/// An app uses ids as keys, so none may come twice.
fn get_name(data: &mut &[u8], names: &mut Vec<(u16, String)>, most: usize) -> Option<()> {
	let name = (data.try_get_u16().ok()?, get_text(data)?);
	let fits = names.len() < most && !names.iter().any(|known| known.0 == name.0);
	fits.then(|| names.push(name))
}

/// Any program or web page can choose a title. Keep it on one line and in its own direction.
fn put_text(out: &mut Vec<u8>, text: &str, limit: usize) {
	let breaks_or_turns = |c: char| {
		c.is_control()
			|| matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
	};
	let mut text: String = text.chars().filter(|&c| !breaks_or_turns(c)).collect();
	text.truncate(text.floor_char_boundary(limit));
	out.put_u8(text.len() as u8);
	out.put_slice(text.as_bytes());
}

fn get_text(data: &mut &[u8]) -> Option<String> {
	let length = data.try_get_u8().ok()?.into();
	String::from_utf8(data.split_off(..length)?.to_vec()).ok()
}

/// Check a message from the host for the app. `None` means skip it. Rows keep the places they have in `order` while the
/// list is open, and new windows go first.
pub fn check(kind: u8, mut data: Vec<u8>, order: &mut Vec<u16>) -> Option<Vec<u8>> {
	match kind {
		message::WINDOWS => {
			let mut list = List::decode(&data)?;
			if !list.locked {
				order.retain(|id| list.windows.iter().any(|w| w.id == *id));
			}
			let new = list.windows.iter().map(|w| w.id).filter(|id| !order.contains(id));
			let new: Vec<_> = new.collect();
			order.splice(..0, new);
			list.windows.sort_by_key(|w| order.iter().position(|id| *id == w.id));
			return Some(list.encode());
		},
		message::PROGRAMS => {
			return Some(names(&read_names(&data)?));
		},
		message::ICON if data.len() >= 2 => {
			if !data[2..].starts_with(PNG) {
				data.truncate(2);
			}
		},
		message::RESULT if data.len() == 4 => {},
		_ => return None,
	}
	Some(data)
}

pub async fn write(output: &mut SendStream, kind: u8, content: &[u8]) -> io::Result<()> {
	let mut message = vec![kind];
	message.put_u16(content.len() as u16);
	message.put_slice(content);
	AsyncWriteExt::write_all(output, &message).await
}

pub async fn read(input: &mut RecvStream) -> io::Result<(u8, Vec<u8>)> {
	let kind = input.read_u8().await?;
	let mut content = vec![0; input.read_u16().await?.into()];
	input.read_exact(&mut content).await.map_err(Error::other)?;
	Ok((kind, content))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn list(rows: &[(u16, &str)]) -> List {
		let window = |&(id, title): &(u16, &str)| Window {
			id,
			program: 7,
			monitor: 2,
			flags: 5,
			title: title.into(),
		};
		List {
			locked: false,
			monitors: 3,
			seen: 0,
			programs: vec![(7, "Photos".into())],
			windows: rows.iter().map(window).collect(),
		}
	}

	#[test]
	fn a_list_arrives_as_sent_with_clean_titles() {
		let sent = list(&[(1, "North coast.jpg"), (2, "")]);
		assert_eq!(List::decode(&sent.encode()), Some(sent.clone()));
		let locked = List { locked: true, ..sent };
		assert_eq!(locked.encode(), [1]); // No title leaves a locked desktop.
		let long = "é".repeat(150);
		for (title, shown) in [("a\u{202e}gpj\u{2028}.exe\n\t\0", "agpj.exe"), (&long, &long[..200])] {
			assert_eq!(
				List::decode(&list(&[(1, title)]).encode()).unwrap().windows[0].title,
				shown
			);
		}
	}

	#[test]
	fn broken_messages_never_reach_the_app() {
		let good = list(&[(1, "one"), (2, "two")]).encode();
		let whole = |n| [14, 24, 34].contains(&n); // After the programs and after each window.
		for n in 0..=good.len() {
			assert_eq!(
				check(message::WINDOWS, good[..n].to_vec(), &mut vec![]).is_some(),
				whole(n),
				"{n}"
			);
		}
		let stranger = |mut data: Vec<u8>| {
			data[5] = 9; // The program's id.
			data
		};
		let icon = |data: &[u8]| [&[0, 7], data].concat();
		for (kind, data, shown) in [
			(message::WINDOWS, stranger(good.clone()), None),
			(message::WINDOWS, [&good[..good.len() - 1], &[0xff]].concat(), None),
			(
				message::PROGRAMS,
				vec![0, 7, 2, b'o', b'k'],
				Some(vec![0, 7, 2, b'o', b'k']),
			),
			(message::PROGRAMS, vec![0, 7, 3, b'o', b'k'], None),
			(message::PROGRAMS, vec![0, 7, 0, 0, 7, 0], None), // The same id twice.
			(message::WINDOWS, list(&[(1, ""), (1, "")]).encode(), None),
			(
				message::WINDOWS,
				list(&(0..=200).map(|id| (id, "")).collect::<Vec<_>>()).encode(),
				None,
			),
			(message::ICON, icon(PNG), Some(icon(PNG))),
			(message::ICON, icon(b"GIF89a"), Some(icon(b""))),
			(message::ICON, vec![0], None),
			(message::RESULT, vec![1, 0, 1, DONE], Some(vec![1, 0, 1, DONE])),
			(message::RESULT, vec![1, 0, 1], None),
			(99, vec![], None),
		] {
			assert_eq!(check(kind, data, &mut vec![]), shown, "{kind}");
		}
	}

	#[test]
	fn rows_stay_in_place_while_the_list_is_open() {
		let mut order = Vec::new();
		for (sent, shown) in [
			(&[1, 2, 3][..], &[1, 2, 3][..]),
			(&[3, 1, 2], &[1, 2, 3]),       // Used again.
			(&[4, 3, 5, 1], &[4, 5, 1, 3]), // Two new ones, one gone.
			(&[2, 1], &[2, 1]),             // It was gone, so it's new.
		] {
			let rows: Vec<_> = sent.iter().map(|&id| (id, "")).collect();
			let data = check(message::WINDOWS, list(&rows).encode(), &mut order).unwrap();
			let ids: Vec<_> = List::decode(&data).unwrap().windows.iter().map(|w| w.id).collect();
			assert_eq!(ids, shown);
		}
	}
}
