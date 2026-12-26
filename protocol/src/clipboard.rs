//! One reliable, bidirectional QUIC stream carries only fresh UTF-8 selections.
use std::io::{self, ErrorKind};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod wayland;

pub const LIMIT: usize = 64 * 1024;

/// A text to paste, or None if the user pastes their copy, the process whose window gets it, and where the steps go.
pub type Order = (Option<String>, u32, mpsc::Sender<Step>);

/// What the session must do for its order.
pub enum Step {
	/// The clipboard holds the text. Press Ctrl+V, and say whether the same window was active right afterwards. None if
	/// you didn't press it.
	Paste(oneshot::Sender<Option<bool>>),
	/// Whether the program took the text, or whether the user's copy is back.
	Done(bool),
}

pub async fn write(stream: &mut quinn::SendStream, text: &[u8]) -> io::Result<()> {
	stream.write_u32(text.len() as u32).await?;
	stream.write_all(text).await?;
	Ok(())
}

pub async fn read(stream: &mut quinn::RecvStream) -> io::Result<String> {
	let len = stream.read_u32().await? as usize;
	if !(1..=LIMIT).contains(&len) {
		return Err(ErrorKind::InvalidData.into());
	}
	let mut bytes = vec![0; len];
	AsyncReadExt::read_exact(stream, &mut bytes).await?;
	if bytes.contains(&0) {
		return Err(ErrorKind::InvalidData.into());
	}
	String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData.into())
}
