//! The first host stream describes the display. Media uses QUIC datagrams so a late
//! picture never delays audio, input, or a later independently decodable picture.
use std::{
	io::{self, Error, ErrorKind},
	time::{Duration, Instant},
};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use quinn::Connection;
use tokio::time::timeout;

const VIDEO: u8 = 1;
const HEADER: usize = 21;
const FEEDBACK: u8 = 0x91;
const MAX_FRAME: usize = 16 << 20;
/// Datagram buffer kept free for audio: three 247-byte packets plus Quinn's 32 bytes each.
const AUDIO_RESERVE: usize = 1200;

pub async fn display(conn: &Connection, width: u16, height: u16, flags: u8) -> io::Result<()> {
	let mut stream = conn.open_uni().await?;
	stream
		.write_all(&[&width.to_be_bytes()[..], &height.to_be_bytes(), &[flags]].concat())
		.await?;
	stream.finish().map_err(Error::other)
}

pub struct Picture<'a> {
	pub id: u32,
	/// Last frame the decoder needs. Zero means a keyframe.
	pub base: u32,
	pub data: &'a [u8],
	pub sent_ms: u32,
}

impl Picture<'_> {
	pub fn wire_size(&self, mtu: usize) -> usize {
		// QUIC short header, tag, DATAGRAM framing, UDP and IPv6.
		self.data.len() + self.data.len().div_ceil(mtu.saturating_sub(HEADER).max(1)) * (HEADER + 38 + 48)
	}

	pub async fn send(&self, conn: &Connection, mtu: usize) -> io::Result<()> {
		self.send_paced(conn, mtu, None, None).await
	}

	/// Send a picture over QUIC datagrams, pacing bytes beyond `free_burst` at `pace_bps`. Quinn
	/// sends datagrams in order without priority. With audio, given the datagram queue's free space
	/// when empty, leave room for a whole audio callback and queue at most one burst or 4 ms of the
	/// pace ahead of it.
	pub async fn send_paced(
		&self,
		conn: &Connection,
		mtu: usize,
		pace: Option<(u64, usize)>,
		audio: Option<usize>,
	) -> io::Result<()> {
		let size = mtu
			.checked_sub(HEADER)
			.filter(|s| (512..=1200).contains(s))
			.ok_or(ErrorKind::InvalidInput)?;
		if self.data.is_empty() || self.data.len() > MAX_FRAME {
			return Err(ErrorKind::InvalidInput.into());
		}
		let chunks = self.data.len().div_ceil(size);
		let mut packet = BytesMut::with_capacity(self.data.len() + chunks * HEADER);
		let (mut sent_wire, mut slice_wire, mut pace_at) = (0usize, 0usize, Instant::now());
		let slice_limit = pace.map_or(usize::MAX, |(bps, _)| {
			((bps / 8) * 3 / 1000).clamp(4_800, 12_000) as usize
		});
		let backlog = pace.map_or(usize::MAX, |(bps, burst)| burst.max(bps as usize / 2000));
		for (index, chunk) in self.data.chunks(size).enumerate() {
			packet.put_u8(VIDEO);
			packet.put_u32(self.id);
			packet.put_u32(self.base);
			packet.put_u32(self.sent_ms);
			packet.put_u32(self.data.len() as u32);
			packet.put_u16(size as u16);
			packet.put_u16(index as u16);
			packet.extend_from_slice(chunk);
			while let Some(empty) = audio
				&& conn.close_reason().is_none()
			{
				let space = conn.datagram_send_buffer_space();
				if space >= packet.len() + AUDIO_RESERVE && space.saturating_add(backlog) >= empty {
					break;
				}
				tokio::time::sleep(Duration::from_millis(1)).await;
			}
			conn.send_datagram_wait(packet.split().freeze())
				.await
				.map_err(Error::other)?;
			if let Some((bps, free_burst)) = pace.filter(|&(b, _)| b > 0 && index + 1 < chunks) {
				let wire = chunk.len() + HEADER + 38 + 48;
				sent_wire += wire;
				if sent_wire <= free_burst {
					pace_at = Instant::now();
					continue;
				}
				slice_wire += wire;
				if slice_wire >= slice_limit {
					pace_at += Duration::from_secs_f64((slice_wire as f64 * 8.0) / bps as f64);
					slice_wire = 0;
					let wait = pace_at.saturating_duration_since(Instant::now());
					if wait >= Duration::from_millis(1) {
						tokio::time::sleep(wait).await;
					}
				}
			}
		}
		Ok(())
	}
}

#[derive(Default, Debug)]
pub struct Feedback {
	pub decoded: u32,
	/// When nonzero, the encoder must invalidate references from this frame.
	pub lost: u32,
	pub latest: u32,
	/// Arrival minus sender time, including the constant offset between clocks.
	pub delay_ms: i32,
}

impl Feedback {
	pub fn parse(mut data: &[u8]) -> Option<Self> {
		if data.len() != 17 || data.get_u8() != FEEDBACK {
			return None;
		}
		Some(Self {
			decoded: data.get_u32(),
			lost: data.get_u32(),
			latest: data.get_u32(),
			delay_ms: data.get_i32(),
		})
	}

	fn send(&self, connection: &Connection) {
		let mut packet = BytesMut::with_capacity(17);
		packet.put_u8(FEEDBACK);
		packet.put_u32(self.decoded);
		packet.put_u32(self.lost);
		packet.put_u32(self.latest);
		packet.put_i32(self.delay_ms);
		let _ = connection.send_datagram(packet.freeze());
	}
}

#[derive(Default)]
struct Assembly {
	chunk: usize,
	seen: Vec<bool>,
	left: usize,
	data: Vec<u8>,
}

#[derive(Default)]
struct Video {
	current: Assembly,
	submitted: u32,
	status: Feedback,
}

impl Video {
	// Each new id supersedes the previous incomplete picture. Within an access
	// unit, accept out-of-order chunks and count every chunk only once.
	fn push(&mut self, mut packet: Bytes, now_ms: u32) -> Option<u32> {
		if packet.len() < HEADER - 1 {
			return None;
		}
		let (id, base, sent, length) = (
			packet.get_u32(),
			packet.get_u32(),
			packet.get_u32(),
			packet.get_u32() as usize,
		);
		let (chunk, index) = (packet.get_u16() as usize, packet.get_u16() as usize);
		let offset = chunk * index;
		if !(512..=1200).contains(&chunk)
			|| length > MAX_FRAME
			|| offset >= length
			|| packet.len() != (length - offset).min(chunk)
			|| base >= id
			|| id < self.status.latest
			|| id <= self.submitted
		{
			return None;
		}
		if id > self.status.latest {
			self.current.left = 0;
			self.status.latest = id;
			self.status.delay_ms = now_ms.wrapping_sub(sent) as i32;
			if base > self.submitted || (self.status.lost != 0 && base >= self.status.lost) {
				if self.status.lost == 0 {
					self.status.lost = self.submitted + 1;
				}
				return None;
			}
			self.current.chunk = chunk;
			self.current.seen.clear();
			self.current.seen.resize(length.div_ceil(chunk), false);
			self.current.left = length;
			self.current.data.resize(length, 0);
		}
		let current = &mut self.current;
		if current.left == 0
			|| current.data.len() != length
			|| current.chunk != chunk
			|| current.seen[index]
			|| (self.status.lost == 1 && base != 0)
		{
			return None;
		}
		current.seen[index] = true;
		current.data[offset..offset + packet.len()].copy_from_slice(&packet);
		current.left -= packet.len();
		if current.left > 0 {
			return None;
		}
		self.submitted = id;
		self.status.lost = 0;
		Some(id)
	}
}

pub enum Event<'a> {
	Video { id: u32, data: &'a [u8] },
	Audio { seq: u16, data: Bytes },
	AudioUnavailable,
}

pub struct Receiver {
	conn: Connection,
	epoch: Instant,
	video: Video,
}

impl Receiver {
	pub async fn start(conn: &Connection) -> io::Result<(Self, u16, u16, u8)> {
		let info = timeout(Duration::from_secs(5), async {
			conn.accept_uni().await?.read_to_end(5).await.map_err(Error::other)
		})
		.await??;
		if info.len() != 5 {
			return Err(ErrorKind::InvalidData.into());
		}
		let mut data = &info[..];
		let (width, height, flags) = (data.get_u16(), data.get_u16(), data.get_u8());
		if width == 0 || height == 0 {
			return Err(ErrorKind::InvalidData.into());
		}
		Ok((
			Self {
				conn: conn.clone(),
				epoch: Instant::now(),
				video: Video::default(),
			},
			width,
			height,
			flags,
		))
	}

	pub async fn next(&mut self) -> io::Result<Event<'_>> {
		loop {
			let mut packet = self.conn.read_datagram().await?;
			if packet.is_empty() {
				continue;
			}
			match packet.get_u8() {
				VIDEO => {
					let prev = self.video.status.latest;
					if let Some(id) = self.video.push(packet, self.epoch.elapsed().as_millis() as u32) {
						return Ok(Event::Video {
							id,
							data: &self.video.current.data,
						});
					}
					if self.video.status.latest != prev && self.video.current.left == 0 && self.video.status.lost != 0 {
						self.video.status.send(&self.conn);
					}
				},
				0x80 if packet.len() > 2 => {
					return Ok(Event::Audio {
						seq: packet.get_u16(),
						data: packet,
					});
				},
				0x81 => return Ok(Event::AudioUnavailable),
				_ => {},
			}
		}
	}

	pub fn decoded(&mut self, id: u32, success: bool) {
		let status = &mut self.video.status;
		if id <= status.decoded || id > self.video.submitted {
			return;
		}
		if success {
			status.decoded = id;
		} else {
			status.lost = 1; // A decoder failure requires a fresh parameter set and IDR.
		}
		status.send(&self.conn);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn fragment(id: u32, base: u32, idx: u16) -> Bytes {
		let mut buf = BytesMut::new();
		for n in [id, base, 30, 513] {
			buf.put_u32(n);
		}
		buf.put_u16(512);
		buf.put_u16(idx);
		buf.resize(buf.len() + if idx == 0 { 512 } else { 1 }, idx as u8);
		buf.freeze()
	}

	#[test]
	fn loss_skips_dependents_until_a_decodable_reference_arrives() {
		let mut video = Video::default();
		for index in [1, 1, 2] {
			assert!(video.push(fragment(1, 0, index), 40).is_none());
		}
		assert_eq!(video.push(fragment(1, 0, 0), 42), Some(1));
		let data = &video.current.data;
		assert_eq!((data.len(), data[512]), (513, 1));
		assert_eq!(video.status.delay_ms, 10);
		assert!(video.push(fragment(2, 1, 0), 43).is_none());
		assert!(video.push(fragment(3, 2, 0), 44).is_none());
		assert_eq!(video.status.lost, 2);
		assert!(video.push(fragment(2, 1, 1), 45).is_none());
		assert!(video.push(fragment(4, 1, 0), 46).is_none());
		assert_eq!(video.push(fragment(4, 1, 1), 47), Some(4));
		assert_eq!(video.status.lost, 0);

		// A previous picture can fail asynchronously during reassembly.
		assert!(video.push(fragment(5, 4, 0), 48).is_none());
		video.status.lost = 1;
		assert!(video.push(fragment(5, 4, 1), 49).is_none());
		assert_eq!(video.status.lost, 1);

		// Reassembly reuses buffers across varying frame sizes without leaking bytes.
		let mut small = BytesMut::new();
		for n in [6u32, 0, 30, 10] {
			small.put_u32(n);
		}
		small.put_u16(512);
		small.put_u16(0);
		small.extend_from_slice(&[7u8; 10]);
		assert_eq!(video.push(small.freeze(), 50), Some(6));
		assert_eq!(video.current.data, [7u8; 10]);
	}
}
