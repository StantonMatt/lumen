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
const LIMIT: usize = 1024;
/// The host may first wait for a part of itself.
const WAIT: Duration = Duration::from_secs(10);

pub async fn ask(conn: &Connection) -> io::Result<HashMap<u8, Vec<u8>>> {
	let (mut output, mut input) = conn.open_bi().await?;
	// The types this viewer understands. Hosts don't use them yet.
	output.write_all(&[QUESTION, APPS, 0, PART, 0]).await?;
	output.finish()?;
	parse(&timeout(WAIT, input.read_to_end(LIMIT)).await?.map_err(Error::other)?)
}

/// Answer on the question's stream, after its first byte.
pub async fn answer(mut output: SendStream, mut input: RecvStream, features: &[u8]) -> io::Result<()> {
	timeout(WAIT, input.read_to_end(LIMIT)).await?.map_err(Error::other)?;
	output.write_all(features).await?;
	output.finish().map_err(Error::other)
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
}
