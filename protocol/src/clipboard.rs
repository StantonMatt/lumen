//! One reliable, bidirectional QUIC stream carries only fresh UTF-8 selections.
use std::io::{self, ErrorKind};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod wayland;

pub const LIMIT: usize = 64 * 1024;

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
