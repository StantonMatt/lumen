//! What else a host can do. The viewer asks once, right after a display message that offers `ASK`.
//! Both sides send entries of type, length and value, and both skip types they don't know, so a new feature needs no
//! further display flag. A type never changes its meaning, and its value only grows at the end.
use std::{
	collections::HashMap,
	io::{self, Error, ErrorKind},
	time::Duration,
};

use quinn::{Connection, RecvStream, SendStream};
use tokio::time::timeout;

/// Display flag of hosts that answer the question.
pub const ASK: u8 = 1 << 7;
/// First byte of the stream that carries it.
pub const QUESTION: u8 = b'?';
/// Type: the list of open windows. The host's value is one byte of `apps::WINDOWS` and its neighbours.
pub const APPS: u8 = 1;
/// Type: a part of the monitor in the viewer's shape. The host's value is one byte, 1.
pub const PART: u8 = 2;
/// Type: how large the viewer draws the whole monitor, in real pixels: width and height, 2 bytes each. It's a wish. The
/// host's value is one byte, 1, if its pictures follow it.
pub const SIZE: u8 = 6;
/// Type: which computer this one's own viewer shows in front, see `way`. The host's value is one byte, 1.
pub const WAY: u8 = 7;
/// Type: the viewer's decoder takes the small repairs of a Mac's encoder, which build on an older picture than the last one.
/// Without a value, and only from viewers.
pub const REPAIRS: u8 = 8;
/// Type: where one types, see `text`. The host's value is one byte, 1.
pub const TEXT: u8 = 9;
const LIMIT: usize = 1024;
/// The host may first wait for a part of itself.
const WAIT: Duration = Duration::from_secs(10);

pub async fn ask(conn: &Connection, size: Option<[u16; 2]>, repairs: bool) -> io::Result<HashMap<u8, Vec<u8>>> {
	let (mut output, mut input) = conn.open_bi().await?;
	// The types this viewer understands. Hosts only use the size and the repairs.
	output.write_all(&[QUESTION, APPS, 0, PART, 0, WAY, 0]).await?;
	if let Some([width, height]) = size.map(|size| size.map(u16::to_be_bytes)) {
		output
			.write_all(&[SIZE, 4, width[0], width[1], height[0], height[1]])
			.await?;
	}
	if repairs {
		output.write_all(&[REPAIRS, 0]).await?;
	}
	output.finish()?;
	parse(&timeout(WAIT, input.read_to_end(LIMIT)).await?.map_err(Error::other)?)
}

/// Answer on the question's stream, after its first byte. Returns what the viewer said.
pub async fn answer(
	mut output: SendStream,
	mut input: RecvStream,
	features: &[u8],
) -> io::Result<HashMap<u8, Vec<u8>>> {
	let question = timeout(WAIT, input.read_to_end(LIMIT)).await?.map_err(Error::other)?;
	output.write_all(features).await?;
	output.finish().map_err(Error::other)?;
	Ok(parse(&question).unwrap_or_default())
}

/// The size in a viewer's question. It comes from outside, so the host still has to keep it within its own limits.
pub fn size(question: &HashMap<u8, Vec<u8>>) -> Option<[u16; 2]> {
	let [a, b, c, d] = *question.get(&SIZE)?.first_chunk()?;
	Some([u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d])]).filter(|size| size.iter().all(|n| *n >= 200))
}

fn parse(mut list: &[u8]) -> io::Result<HashMap<u8, Vec<u8>>> {
	let mut features = HashMap::new();
	while let [kind, length, rest @ ..] = list {
		let (value, next) = rest.split_at_checked((*length).into()).ok_or(ErrorKind::InvalidData)?;
		features.entry(*kind).or_insert(value.to_vec());
		list = next;
	}
	if list.is_empty() {
		Ok(features)
	} else {
		Err(ErrorKind::InvalidData.into())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn unknown_types_are_skipped_and_broken_lists_offer_nothing() {
		let apps = |list: &[u8]| parse(list).ok().map(|f| f.get(&APPS).cloned());
		assert_eq!(apps(&[]), Some(None));
		assert_eq!(apps(&[200, 2, 9, 9, APPS, 1, 3, 201, 0]), Some(Some(vec![3])));
		assert_eq!(apps(&[APPS, 3, 1, 7, 7, APPS, 1, 0]), Some(Some(vec![1, 7, 7]))); // Longer than known, first one wins.
		for broken in [&[APPS][..], &[APPS, 1], &[APPS, 1, 3, 200], &[APPS, 1, 3, 200, 2, 0]] {
			assert_eq!(apps(broken), None, "{broken:?}");
		}
	}

	#[test]
	fn a_size_is_whole_and_not_tiny() {
		let size = |value: &[u8]| size(&HashMap::from([(SIZE, value.to_vec())]));
		assert_eq!(size(&[8, 17, 5, 55]), Some([2065, 1335]));
		assert_eq!(size(&[8, 17, 5, 55, 9]), Some([2065, 1335])); // From a newer viewer.
		for wrong in [&[][..], &[8, 17, 5], &[0, 0, 0, 0], &[8, 17, 0, 199]] {
			assert_eq!(size(wrong), None, "{wrong:?}");
		}
		assert_eq!(super::size(&HashMap::new()), None);
	}
}
