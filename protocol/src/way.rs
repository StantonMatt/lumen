//! The way on: while this computer's own viewer shows another one in front, that one's name, then the one shown there, and so on.
//! It is the host's word and nobody has checked it. A viewer shows it after the name it has verified itself and never
//! decides anything by it. Nothing here is logged or saved.
use std::{
	io::{self, ErrorKind},
	time::Duration,
};

use quinn::SendStream;
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
	sync::watch,
	time::sleep,
};

/// First byte of the stream the viewer opens for it. It writes nothing else.
pub const STREAM: u8 = b'P';
/// First byte on the host's local socket, for its own viewer that says what it shows.
pub const VIEWER: u8 = b'V';
/// How many names at most. The rest of a longer way, or of a circle, is left out.
const MOST: usize = 4;

/// Names as Tailscale has them, one per line, the next computer first. Empty: there is none.
fn valid(names: &str) -> bool {
	let name =
		|name: &str| (1..=63).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-');
	names.is_empty() || names.split('\n').count() <= MOST && names.split('\n').all(name)
}

/// What the local viewer shows: `next`, and then what that computer says itself. Nothing if `next` is no short name, but
/// an address from an old pairing.
pub fn on(next: &str, further: &str) -> String {
	if next.is_empty() || next.contains('\n') || !valid(next) {
		return String::new();
	}
	let names = [next].into_iter().chain(further.lines()).take(MOST);
	names.collect::<Vec<_>>().join("\n")
}

/// A length and the names, always all of them. Four names of 63 letters are just short enough.
pub async fn write(output: &mut (impl AsyncWrite + Unpin), names: &str) -> io::Result<()> {
	output
		.write_all(&[&[names.len() as u8], names.as_bytes()].concat())
		.await
}

pub async fn read(input: &mut (impl AsyncRead + Unpin)) -> io::Result<String> {
	let mut names = vec![0; input.read_u8().await?.into()];
	input.read_exact(&mut names).await?;
	String::from_utf8(names)
		.ok()
		.filter(|names| valid(names))
		.ok_or(ErrorKind::InvalidData.into())
}

/// Tells the viewer now and after every change, until it's gone. A viewer that shows computers in a circle can't start a flood.
pub async fn serve(mut output: SendStream, mut way: watch::Receiver<String>) -> io::Result<()> {
	let mut told = String::new();
	loop {
		let names = way.borrow_and_update().clone();
		if names != told {
			write(&mut output, &names).await?;
			told = names;
		}
		sleep(Duration::from_millis(100)).await;
		tokio::select! {
			changed = way.changed() => if changed.is_err() { return Ok(()) },
			_ = output.stopped() => return Ok(()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn only_a_few_plain_names_pass() {
		let long = "m".repeat(63);
		let full = [long.as_str(); 4].join("\n");
		for names in ["", "macbook", "macbook\nden", &full] {
			let mut bytes = Vec::new();
			write(&mut bytes, names).await.unwrap();
			assert_eq!(read(&mut &bytes[..]).await.unwrap(), names);
		}
		for wrong in [
			"a\nb\nc\nd\ne",
			"mac book",
			"macbook\n",
			"\nden",
			"<b>x</b>",
			"studio ›",
			"a\u{202e}b",
			&"m".repeat(64),
		] {
			let mut bytes = Vec::new();
			write(&mut bytes, wrong).await.unwrap();
			assert!(read(&mut &bytes[..]).await.is_err(), "{wrong:?}");
		}
		assert!(read(&mut &b"\x05mac"[..]).await.is_err());
	}

	#[test]
	fn a_longer_way_loses_its_end() {
		assert_eq!(on("macbook", ""), "macbook");
		assert_eq!(on("macbook", "den\nattic"), "macbook\nden\nattic");
		assert_eq!(on("a", "b\na\nb\na"), "a\nb\na\nb");
		for old in ["", "100.64.0.7", "studio.example.ts.net", "a\nb"] {
			assert_eq!(on(old, "den"), "", "{old:?}");
		}
	}
}
