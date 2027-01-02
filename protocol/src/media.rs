//! The first host stream describes the display. Media uses QUIC datagrams so a late
//! picture never delays audio, input, or a later independently decodable picture.
use std::{
	io::{self, Error, ErrorKind},
	sync::OnceLock,
	time::{Duration, Instant},
};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use quinn::Connection;
use tokio::time::timeout;

/// Hosts offering this display flag accept leased input records (byte 5 set).
pub const INPUT_LEASE: u8 = 1 << 4;
/// Renew existing holds only. A late datagram must never press anything.
pub const HELD: &[u8] = &[0x94];
/// Hosts offering this display flag accept the newest input records again in a datagram: COPY,
/// the number of the record before the first, then each record as on the stream.
pub const INPUT_COPIES: u8 = 1 << 6;
pub const COPY: u8 = 0x96;

/// Hosts offering this display flag accept `PAUSE` and `RESUME` as the first field of a release record (kind 5).
pub const PAUSABLE: u8 = 1 << 5;
pub const PAUSE: u16 = 1;
pub const RESUME: u16 = 2;
/// The active app ignored a typed character. Older viewers ignore this.
pub const REFUSED: &[u8] = &[0x95];
/// A key was dropped, because another window than the one a phone shows may have the keyboard. Older viewers take it for `REFUSED`.
pub const ELSEWHERE: &[u8] = &[0x95, 1];

const VIDEO: u8 = 1;
const VIDEO_PARITY: u8 = 2;
const HEADER: usize = 21;
// QUIC short header, tag, DATAGRAM framing, UDP and IPv6.
const WIRE_OVERHEAD: usize = HEADER + 38 + 48;
const FEEDBACK: u8 = 0x91;
const FEEDBACK_FEC: u8 = 0x93;
/// Offer parity in the display flags. A peer gets it once it returns FEEDBACK_FEC, and before that
/// only with the first picture. Peers without parity ignore those packets.
pub const FEC: u8 = 1 << 3;
pub const QUALITY: u8 = 0x92;
/// Both ways, then 2 bytes: how many ms later the desktop's video players should show their pictures, so that the
/// viewer sees them when it hears their sound. A picture's own way to the viewer's screen is left out already. The
/// host answers with what its players have really been told.
pub const LATER: u8 = 0x97;
const MAX_FRAME: usize = 16 << 20;
/// Maximum data shards in one FEC-protected picture (`MAX_FEC_DATA + MAX_FEC_PARITY == 256` in GF(2^8)).
pub const MAX_FEC_DATA: usize = 240;
/// Maximum parity shards per picture, bounding receiver state and matrix inversion.
pub const MAX_FEC_PARITY: usize = 16;
/// Keep ~1 MTU free in Quinn's shared 16 KiB datagram buffer for non-blocking audio callbacks.
const AUDIO_HEADROOM: usize = 1200;

pub async fn display(conn: &Connection, width: u16, height: u16, flags: u8) -> io::Result<()> {
	let mut stream = conn.open_uni().await?;
	stream
		.write_all(&[&width.to_be_bytes()[..], &height.to_be_bytes(), &[flags]].concat())
		.await?;
	stream.finish().map_err(Error::other)
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStats {
	pub frames_delivered: u64,
	pub frames_recovered: u64,
	pub frames_unrepaired: u64,
	pub shards_recovered: u64,
	pub redundant_parity: u64,
	pub late_packets: u64,
	pub bad_packets: u64,
}

pub struct Picture<'a> {
	pub id: u32,
	/// Last frame the decoder needs. Zero means a keyframe.
	pub base: u32,
	pub data: &'a [u8],
	pub sent_ms: u32,
}

impl Picture<'_> {
	pub fn data_shards(&self, mtu: usize) -> usize {
		self.data.len().div_ceil(mtu.saturating_sub(HEADER).max(1))
	}

	pub fn wire_size(&self, mtu: usize) -> usize {
		self.wire_size_with_parity(mtu, 0)
	}

	pub fn wire_size_with_parity(&self, mtu: usize, parity: usize) -> usize {
		let chunk = mtu.saturating_sub(HEADER).max(1);
		let chunks = self.data.len().div_ceil(chunk);
		let p = usize::from(chunks <= MAX_FEC_DATA) * parity.min(MAX_FEC_PARITY);
		self.data.len() + chunks * WIRE_OVERHEAD + p * (self.data.len().min(chunk) + WIRE_OVERHEAD)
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
		let audio = (audio.unwrap_or_default(), audio.is_some());
		self.send_paced_fec(conn, (mtu, 0), pace, audio, &mut (0, 0), || true)
			.await
			.map(|_| ())
	}

	/// Send data and up to `parity` Cauchy shards. Capture `empty` before queuing any media.
	/// Count accepted wire bytes and shards even if the caller interrupts a pacing wait.
	pub async fn send_paced_fec(
		&self,
		conn: &Connection,
		(mtu, parity): (usize, usize),
		pace: Option<(u64, usize)>,
		(empty, audio): (usize, bool),
		handed: &mut (usize, usize),
		mut proceed: impl FnMut() -> bool,
	) -> io::Result<u16> {
		let size = mtu
			.checked_sub(HEADER)
			.filter(|s| (512..=1200).contains(s))
			.ok_or(ErrorKind::InvalidInput)?;
		if self.data.is_empty() || self.data.len() > MAX_FRAME {
			return Err(ErrorKind::InvalidInput.into());
		}
		let chunks = self.data.len().div_ceil(size);
		let parity = usize::from(chunks <= MAX_FEC_DATA) * parity.min(MAX_FEC_PARITY);
		let (total, shard_len) = (chunks + parity, self.data.len().min(size));
		let mut packet = BytesMut::with_capacity(self.data.len() + parity * shard_len + total * HEADER);
		let mut parity_buf = vec![0u8; usize::from(parity > 0) * shard_len];
		let (t0, mut sent_ms) = (Instant::now(), self.sent_ms);
		let (mut sent_wire, mut slice_wire, mut pace_at, mut waits) = (0usize, 0usize, t0, 0u16);
		let slice_limit = pace.map_or(usize::MAX, |(b, _)| ((b / 8) * 2 / 1000).clamp(3_200, 5_200) as usize);
		let backlog = pace.map_or(usize::MAX, |(bps, burst)| burst.max(bps as usize / 2000));
		for index in 0..total {
			let (kind, shard_idx, payload): (u8, usize, &[u8]) = if index < chunks {
				let off = index * size;
				(VIDEO, index, &self.data[off..(off + size).min(self.data.len())])
			} else {
				fec::encode_parity(self.data, size, index - chunks, &mut parity_buf);
				(VIDEO_PARITY, index - chunks, &parity_buf)
			};
			// Quinn packs small datagrams together. Let each copy leave the queue
			// before sending the next when both could fit in one packet.
			let need = if index > 0 && self.data.len() * 2 <= mtu {
				empty
			} else if audio {
				(HEADER + payload.len() + AUDIO_HEADROOM).max(empty.saturating_sub(backlog))
			} else {
				0
			};
			if need > 0 && wait_for_space(conn, need).await {
				(waits, pace_at) = (waits.saturating_add(1), Instant::now());
			}
			if index == 0 {
				sent_ms = self.sent_ms.wrapping_add(t0.elapsed().as_millis() as u32);
			}
			packet.put_u8(kind);
			for n in [self.id, self.base, sent_ms, self.data.len() as u32] {
				packet.put_u32(n);
			}
			packet.put_u16(size as u16);
			packet.put_u16(shard_idx as u16);
			packet.extend_from_slice(payload);
			if !proceed() {
				break;
			}
			conn.send_datagram_wait(packet.split().freeze())
				.await
				.map_err(Error::other)?;
			handed.0 += payload.len() + WIRE_OVERHEAD;
			handed.1 += 1;
			if let Some((bps, free_burst)) = pace.filter(|&(b, _)| b > 0 && index + 1 < total) {
				let wire = payload.len() + WIRE_OVERHEAD;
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
		Ok(waits)
	}
}

async fn wait_for_space(conn: &Connection, need: usize) -> bool {
	let ready = || conn.datagram_send_buffer_space() >= need;
	if ready() {
		return false;
	}
	while conn.close_reason().is_none() && !ready() {
		tokio::time::sleep(Duration::from_millis(1)).await;
	}
	true
}

#[derive(Default, Debug)]
pub struct Feedback {
	pub fec: bool,
	pub decoded: u32,
	/// When nonzero, the encoder must invalidate references from this frame.
	pub lost: u32,
	pub latest: u32,
	/// Arrival minus sender time, including the constant offset between clocks.
	pub delay_ms: i32,
}

impl Feedback {
	pub fn parse(mut data: &[u8]) -> Option<Self> {
		if data.len() != 17 {
			return None;
		}
		Some(Self {
			fec: match data.get_u8() {
				FEEDBACK => false,
				FEEDBACK_FEC => true,
				_ => return None,
			},
			decoded: data.get_u32(),
			lost: data.get_u32(),
			latest: data.get_u32(),
			delay_ms: data.get_i32(),
		})
	}

	fn send(&self, connection: &Connection) {
		let mut packet = BytesMut::with_capacity(17);
		packet.put_u8(if self.fec { FEEDBACK_FEC } else { FEEDBACK });
		packet.put_u32(self.decoded);
		packet.put_u32(self.lost);
		packet.put_u32(self.latest);
		packet.put_i32(self.delay_ms);
		let _ = connection.send_datagram(packet.freeze());
	}
}

#[derive(Default)]
struct Assembly {
	base: u32,
	chunk: usize,
	seen: Vec<bool>,
	left: usize,
	data: Vec<u8>,
	parity_mask: u16,
	parity: Vec<(u8, Bytes)>,
}

#[derive(Default)]
struct Video {
	current: Assembly,
	submitted: u32,
	status: Feedback,
	stats: VideoStats,
}

impl Video {
	/// Another decoder takes over, and it knows none of the pictures before. Go on with the next complete one.
	fn restart(&mut self) {
		(self.current.left, self.status.lost) = (0, 1);
	}

	#[cfg(test)]
	fn push(&mut self, packet: Bytes, now_ms: u32) -> Option<u32> {
		self.push_packet(false, packet, now_ms)
	}

	fn bad(&mut self) -> Option<u32> {
		self.stats.bad_packets += 1;
		None
	}

	// Each new id supersedes the previous incomplete picture. Within an access
	// unit, accept out-of-order data and parity shards and count each shard once.
	fn push_packet(&mut self, parity: bool, mut packet: Bytes, now_ms: u32) -> Option<u32> {
		if packet.len() < HEADER - 1 {
			return self.bad();
		}
		let [id, base, sent, len32] = [0; 4].map(|_| packet.get_u32());
		let (length, chunk, index) = (len32 as usize, packet.get_u16() as usize, packet.get_u16() as usize);
		let (data_shards, offset) = (length.div_ceil(chunk.max(1)), chunk * index);
		let valid = (512..=1200).contains(&chunk)
			&& length > 0
			&& length <= MAX_FRAME
			&& base < id
			&& if parity {
				data_shards <= MAX_FEC_DATA && index < MAX_FEC_PARITY && packet.len() == length.min(chunk)
			} else {
				offset < length && packet.len() == (length - offset).min(chunk)
			};
		if !valid {
			return self.bad();
		}
		if id <= self.submitted || id < self.status.latest {
			if parity && id == self.submitted {
				self.stats.redundant_parity += 1;
			} else {
				self.stats.late_packets += 1;
			}
			return None;
		}
		if id > self.status.latest {
			let abandoned = self.current.left > 0 && (self.status.lost != 1 || self.current.base == 0);
			self.stats.frames_unrepaired += u64::from(abandoned);
			(self.current.left, self.status.latest, self.status.delay_ms) = (0, id, now_ms.wrapping_sub(sent) as i32);
			if base > self.submitted || (self.status.lost != 0 && base >= self.status.lost) {
				if self.status.lost == 0 {
					self.status.lost = self.submitted + 1;
					self.stats.frames_unrepaired += u64::from(!abandoned);
				}
				return None;
			}
			let c = &mut self.current;
			(c.base, c.chunk, c.left, c.parity_mask) = (base, chunk, data_shards, 0);
			c.parity.clear();
			c.seen.clear();
			c.seen.resize(data_shards, false);
			c.data.resize(length, 0);
		}
		let c = &mut self.current;
		if c.left == 0 || (self.status.lost == 1 && base != 0) {
			return None;
		}
		if c.data.len() != length || c.chunk != chunk || c.base != base {
			return self.bad();
		}
		if !parity {
			if c.seen[index] {
				return None;
			}
			c.seen[index] = true;
			c.data[offset..offset + packet.len()].copy_from_slice(&packet);
			c.left -= 1;
			if c.left == 0 {
				(self.submitted, self.status.lost) = (id, 0);
				self.stats.frames_delivered += 1;
				return Some(id);
			}
		} else {
			let bit = 1u16 << index;
			if c.parity_mask & bit != 0 {
				return None;
			}
			c.parity_mask |= bit;
			c.parity.push((index as u8, packet));
		}
		if c.left > c.parity.len() {
			return None;
		}
		let rec = fec::reconstruct(&mut c.data, c.chunk, &c.seen, &c.parity).ok()?;
		(c.left, self.submitted, self.status.lost) = (0, id, 0);
		self.stats.frames_delivered += 1;
		self.stats.frames_recovered += 1;
		self.stats.shards_recovered += rec as u64;
		Some(id)
	}
}

/// Loss is directional. Only the desktop can report the loss of its outgoing packets.
pub async fn report_quality(conn: &Connection, sent: u64, lost: u64) {
	if sent == 0 || conn.datagram_send_buffer_space() < AUDIO_HEADROOM + 37 {
		return;
	}
	let mut packet = BytesMut::with_capacity(5);
	packet.put_u8(QUALITY);
	packet.put_u16(conn.rtt().as_millis().min(u16::MAX.into()) as u16);
	packet.put_u16((lost.saturating_mul(1000) / sent).min(1000) as u16);
	let _ = timeout(Duration::from_millis(1), conn.send_datagram_wait(packet.freeze())).await;
}

pub enum Event<'a> {
	Video { id: u32, data: &'a [u8] },
	Audio { seq: u16, data: Bytes },
	AudioUnavailable,
	Refused { elsewhere: bool },
	Quality { rtt_ms: u16, loss_per_mille: u16 },
	Later { ms: u16 },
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
		let mut video = Video::default();
		video.status.fec = flags & FEC != 0;
		Ok((
			Self {
				conn: conn.clone(),
				epoch: Instant::now(),
				video,
			},
			width,
			height,
			flags,
		))
	}

	pub fn restart(&mut self) {
		self.video.restart();
	}

	pub fn stats(&self) -> VideoStats {
		self.video.stats
	}

	pub async fn next(&mut self) -> io::Result<Event<'_>> {
		loop {
			let mut packet = self.conn.read_datagram().await?;
			if packet.is_empty() {
				continue;
			}
			match packet.get_u8() {
				kind @ (VIDEO | VIDEO_PARITY) if kind == VIDEO || self.video.status.fec => {
					let prev = self.video.status.latest;
					if let Some(id) =
						self.video
							.push_packet(kind == VIDEO_PARITY, packet, self.epoch.elapsed().as_millis() as u32)
					{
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
				0x95 => {
					return Ok(Event::Refused {
						elsewhere: *packet == ELSEWHERE[1..],
					});
				},
				LATER if packet.len() == 2 => return Ok(Event::Later { ms: packet.get_u16() }),
				QUALITY if packet.len() == 4 => {
					return Ok(Event::Quality {
						rtt_ms: packet.get_u16(),
						loss_per_mille: packet.get_u16(),
					});
				},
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

/// Systematic GF(2^8) Cauchy RS erasure coding (poly 0x11d, RFC 5510); row 0 is pure XOR.
mod fec {
	use super::{Bytes, MAX_FEC_DATA, MAX_FEC_PARITY, OnceLock};

	fn gf() -> &'static ([u8; 510], [u8; 256]) {
		static GF: OnceLock<([u8; 510], [u8; 256])> = OnceLock::new();
		GF.get_or_init(|| {
			let (mut exp, mut log, mut x) = ([0u8; 510], [0u8; 256], 1u16);
			for i in 0..255usize {
				(exp[i], exp[i + 255], log[x as usize]) = (x as u8, x as u8, i as u8);
				x = (x << 1) ^ if x & 0x80 != 0 { 0x11d } else { 0 };
			}
			(exp, log)
		})
	}

	fn coeff(p: usize, i: usize) -> u8 {
		let ((exp, log), y) = (gf(), (MAX_FEC_PARITY + i) as u8);
		if p == 0 {
			1
		} else {
			exp[log[y as usize] as usize + 255 - log[(p as u8 ^ y) as usize] as usize]
		}
	}

	fn mul_xor(c: u8, src: &[u8], dst: &mut [u8]) {
		let (exp, log) = gf();
		let lc = log[c as usize] as usize;
		for (d, &s) in dst.iter_mut().zip(src) {
			if c == 1 {
				*d ^= s;
			} else if c != 0 && s != 0 {
				*d ^= exp[lc + log[s as usize] as usize];
			}
		}
	}

	pub(super) fn encode_parity(data: &[u8], chunk: usize, p: usize, out: &mut [u8]) {
		out.fill(0);
		for (i, shard) in data.chunks(chunk).enumerate() {
			mul_xor(coeff(p, i), shard, &mut out[..shard.len()]);
		}
	}

	pub(super) fn reconstruct(
		data: &mut [u8],
		chunk: usize,
		seen: &[bool],
		parity: &[(u8, Bytes)],
	) -> Result<usize, ()> {
		let miss: Vec<usize> = seen
			.iter()
			.enumerate()
			.filter_map(|(i, &ok)| (!ok).then_some(i))
			.collect();
		let (e, w, len) = (miss.len(), data.len().min(chunk), data.len());
		if e == 0 || e > parity.len() || seen.len() > MAX_FEC_DATA || parity[..e].iter().any(|(_, b)| b.len() != w) {
			return Err(());
		}
		let mut rhs: Vec<Vec<u8>> = parity[..e].iter().map(|(_, b)| b.to_vec()).collect();
		let mut mat = [[0u8; MAX_FEC_PARITY]; MAX_FEC_PARITY];
		for (r, &(p, _)) in parity[..e].iter().enumerate() {
			for (c, &d) in miss.iter().enumerate() {
				mat[r][c] = coeff(p as usize, d);
			}
			for (i, _) in seen.iter().enumerate().filter(|(_, ok)| **ok) {
				let s = &data[i * chunk..(i * chunk + chunk).min(len)];
				mul_xor(coeff(p as usize, i), s, &mut rhs[r][..s.len()]);
			}
		}
		let (exp, log) = gf();
		for col in 0..e {
			let piv = (col..e).find(|&r| mat[r][col] != 0).ok_or(())?;
			mat.swap(col, piv);
			rhs.swap(col, piv);
			let ls = (255 - log[mat[col][col] as usize] as usize) % 255;
			if ls != 0 {
				for v in mat[col][col..e].iter_mut().chain(rhs[col].iter_mut()) {
					if *v != 0 {
						*v = exp[ls + log[*v as usize] as usize];
					}
				}
			}
			let (pr, pb) = (mat[col], std::mem::take(&mut rhs[col]));
			for r in 0..e {
				let f = mat[r][col];
				if r != col && f != 0 {
					mul_xor(f, &pr[col..e], &mut mat[r][col..e]);
					mul_xor(f, &pb, &mut rhs[r]);
				}
			}
			rhs[col] = pb;
		}
		for (c, &i) in miss.iter().enumerate() {
			let out = &mut data[i * chunk..(i * chunk + chunk).min(len)];
			out.copy_from_slice(&rhs[c][..out.len()]);
		}
		Ok(e)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn shard(id: u32, base: u32, len: usize, chunk: u16, idx: u16, payload: &[u8]) -> Bytes {
		let mut b = BytesMut::with_capacity(HEADER - 1 + payload.len());
		for n in [id, base, 30, len as u32] {
			b.put_u32(n);
		}
		b.put_u16(chunk);
		b.put_u16(idx);
		b.extend_from_slice(payload);
		b.freeze()
	}

	fn fragment(id: u32, base: u32, idx: u16) -> Bytes {
		let p = vec![idx as u8; if idx == 0 { 512 } else { 1 }];
		shard(id, base, 513, 512, idx, &p)
	}

	fn packetize(id: u32, base: u32, data: &[u8], chunk: usize, parity: usize) -> Vec<(bool, Bytes)> {
		let mut out: Vec<_> = data
			.chunks(chunk)
			.enumerate()
			.map(|(i, s)| (false, shard(id, base, data.len(), chunk as u16, i as u16, s)))
			.collect();
		let mut pbuf = vec![0u8; data.len().min(chunk)];
		for p in 0..parity {
			fec::encode_parity(data, chunk, p, &mut pbuf);
			out.push((true, shard(id, base, data.len(), chunk as u16, p as u16, &pbuf)));
		}
		out
	}

	#[test]
	fn a_probe_changes_nothing() {
		let probe = |id: u32, video: &mut Video, now: u32| {
			let before = format!(
				"{:?} {:?} {:?} {}",
				video.status, video.current.data, video.current.seen, video.submitted
			);
			for index in [0u16, 1, 17, 38] {
				let mut p = BytesMut::new();
				for n in [id, id - 1, 0, 44_000] {
					p.put_u32(n);
				}
				p.put_u16(1150);
				p.put_u16(index);
				p.extend_from_slice(&[0; 1150][..if index == 38 { 300 } else { 1150 }]);
				assert!(video.push(p.freeze(), now).is_none());
			}
			let after = format!(
				"{:?} {:?} {:?} {}",
				video.status, video.current.data, video.current.seen, video.submitted
			);
			assert_eq!(before, after);
		};
		let mut video = Video::default();
		for index in [1, 0] {
			video.push(fragment(1, 0, index), 40);
		}
		assert_eq!((video.submitted, video.status.delay_ms), (1, 10));
		probe(1, &mut video, 90_000);
		// A picture begins, and the rest of the probe comes in the middle of it.
		assert!(video.push(fragment(2, 1, 0), 43).is_none());
		probe(1, &mut video, 90_001);
		assert_eq!(video.push(fragment(2, 1, 1), 45), Some(2));
		// The decoder has failed, or another one takes over.
		video.status.lost = 1;
		probe(2, &mut video, 90_002);
		video.restart();
		probe(2, &mut video, 90_003);
		assert_eq!(video.stats.late_packets, 16);
		assert_eq!(video.stats.bad_packets, 0);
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

	#[test]
	fn after_a_restart_only_a_complete_picture_starts_again() {
		let mut video = Video::default();
		let picture = |video: &mut Video, id, base| {
			assert!(video.push(fragment(id, base, 0), 0).is_none());
			video.push(fragment(id, base, 1), 0)
		};
		assert_eq!(
			(picture(&mut video, 1, 0), picture(&mut video, 2, 1)),
			(Some(1), Some(2))
		);
		assert!(video.push(fragment(3, 2, 0), 0).is_none());
		video.restart(); // Half of picture 3 is there, and 4 was sent before the desktop knew.
		assert!(video.push(fragment(3, 2, 1), 0).is_none());
		assert!(picture(&mut video, 4, 3).is_none());
		assert_eq!(
			(picture(&mut video, 5, 0), picture(&mut video, 6, 5)),
			(Some(5), Some(6))
		);
	}

	#[test]
	fn fec_recovers_exact_bytes_and_rejects_malformed_parity() {
		let mut v = Video::default();
		let k60: Vec<usize> = (60..65)
			.rev()
			.chain((0..60).filter(|i| ![0, 15, 30, 45, 59].contains(i)))
			.chain([65])
			.collect();
		for (id, base, len, chunk, parity, order) in [
			(1, 0, 333, 512, 1, &[1][..]),
			(2, 1, 3089, 512, 3, &[9, 7, 5, 2, 4, 1, 3, 8]),
			(3, 2, 2011, 600, 4, &[7, 5, 4, 6]),
			(4, 0, 59_419, 1000, 6, &k60),
		] {
			let exp: Vec<u8> = (0..len)
				.map(|i| (((i * 37) ^ (i >> 3) ^ id as usize) & 0xff) as u8)
				.collect();
			let pkts = packetize(id, base, &exp, chunk, parity);
			let got: Vec<_> = order
				.iter()
				.filter_map(|&i| v.push_packet(pkts[i].0, pkts[i].1.clone(), 50 + id))
				.collect();
			assert!(got == [id] && v.current.data == exp);
		}
		let s = v.stats;
		assert!(s.frames_delivered == 4 && s.frames_recovered == 4 && s.shards_recovered == 12);
		assert!(s.redundant_parity == 2 && s.frames_unrepaired == 0);
		let (mut v, exp) = (Video::default(), vec![0x5au8; 1613]);
		let (el, pkts) = (exp.len(), packetize(1, 0, &exp, 512, 2));
		assert!(v.push_packet(false, pkts[0].1.clone(), 40).is_none());
		assert!(v.push_packet(false, pkts[1].1.clone(), 40).is_none());
		assert!(v.push_packet(true, Bytes::from_static(&[0; 5]), 41).is_none());
		for (id, base, len, ch, idx, plen) in [
			(1, 0, 0, 512, 0, 0),
			(1, 0, MAX_FEC_DATA * 512 + 1, 512, 0, 512),
			(1, 0, el, 512, MAX_FEC_PARITY as u16, 512),
			(1, 0, el, 512, 0, 511),
			(1, 0, el, 511, 0, 511),
			(1, 0, el, 600, 0, 600),
			(2, 2, el, 512, 0, 512),
		] {
			assert!(
				v.push_packet(true, shard(id, base, len, ch, idx, &vec![0xaa; plen]), 41)
					.is_none()
			);
		}
		assert!(v.stats.bad_packets == 8 && v.push_packet(true, pkts[4].1.clone(), 42).is_none());
		assert!(v.push_packet(true, pkts[4].1.clone(), 42).is_none());
		assert!(v.push_packet(true, pkts[5].1.clone(), 43) == Some(1) && v.current.data == exp);
		let next = packetize(2, 1, &exp, 512, 1);
		assert!(
			[0, 1, 4]
				.iter()
				.all(|&i| v.push_packet(next[i].0, next[i].1.clone(), 44).is_none())
		);
		let p3 = packetize(3, 2, &exp, 512, 0)[0].1.clone();
		assert!(v.push_packet(false, p3, 45).is_none() && v.push_packet(false, next[2].1.clone(), 46).is_none());
		assert!(v.status.lost == 2 && v.stats.frames_unrepaired == 1 && v.stats.late_packets == 1);
	}

	#[tokio::test]
	async fn send_paced_fec_reserves_audio_headroom_and_old_peer_skips_parity() {
		use std::net::{IpAddr, Ipv4Addr};
		use std::task::{Context, Poll, Waker};
		let id = |sn: u64| {
			let key = rcgen::KeyPair::generate().unwrap();
			let mut p = rcgen::CertificateParams::new(vec![crate::SERVER_NAME.into()]).unwrap();
			p.serial_number = Some(sn.into());
			crate::Identity {
				certificate: p.self_signed(&key).unwrap().into(),
				key: quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
			}
		};
		let (ip, host, cli) = (IpAddr::V4(Ipv4Addr::LOCALHOST), id(1), id(2));
		let lis = crate::Listener::bind((ip, 0).into(), &host, ip, cli.certificate.clone()).unwrap();
		let (tx, rx) = tokio::join!(async { lis.request().await.unwrap().admit().await.unwrap() }, async {
			crate::connect(ip, &cli, lis.local_addr().unwrap(), &host.certificate)
				.await
				.unwrap()
		});
		let mtu = tx.max_datagram_size().unwrap();
		let payload: Vec<u8> = (0..18_000).map(|i| (i % 251) as u8).collect();
		let pic = Picture {
			id: 1,
			base: 0,
			data: &payload,
			sent_ms: 10,
		};
		assert!(pic.wire_size_with_parity(mtu, 2) > pic.wire_size(mtu));
		let empty = tx.datagram_send_buffer_space();
		while tx.datagram_send_buffer_space() >= mtu + AUDIO_HEADROOM {
			tx.send_datagram_wait(vec![0; mtu].into()).await.unwrap();
		}
		let mut blocked = std::pin::pin!(wait_for_space(&tx, mtu + AUDIO_HEADROOM));
		let mut cx = Context::from_waker(Waker::noop());
		assert!(
			matches!(blocked.as_mut().poll(&mut cx), Poll::Pending)
				&& tx.datagram_send_buffer_space() >= AUDIO_HEADROOM
		);
		let audio = std::pin::pin!(tx.send_datagram_wait(vec![0x80; 247].into()));
		assert!(matches!(audio.poll(&mut cx), Poll::Ready(Ok(()))));
		while timeout(Duration::from_secs(2), rx.read_datagram())
			.await
			.unwrap()
			.unwrap()[0]
			!= 0x80
		{}
		assert!(blocked.await);
		pic.send_paced_fec(&tx, (mtu, 2), None, (empty, true), &mut (0, 0), || true)
			.await
			.unwrap();
		let (mut old, mut skipped, mut got) = (Video::default(), 0, false);
		for _ in 0..(pic.data_shards(mtu) + 2) {
			let mut p = timeout(Duration::from_secs(2), rx.read_datagram())
				.await
				.unwrap()
				.unwrap();
			match p.get_u8() {
				VIDEO if old.push(p, 20) == Some(1) => got = old.current.data == payload,
				VIDEO => {},
				VIDEO_PARITY => skipped += 1,
				k => panic!("unexpected datagram kind {k}"),
			}
		}
		assert!(got && skipped == 2);

		// A single UDP loss must not erase a tiny picture and its repair together.
		let small = Picture { data: &[7; 333], ..pic };
		let before = tx.stats().udp_tx.datagrams;
		small
			.send_paced_fec(&tx, (mtu, 1), None, (empty, false), &mut (0, 0), || true)
			.await
			.unwrap();
		for kind in [VIDEO, VIDEO_PARITY] {
			assert_eq!(
				timeout(Duration::from_secs(2), rx.read_datagram())
					.await
					.unwrap()
					.unwrap()[0],
				kind
			);
		}
		assert!(tx.stats().udp_tx.datagrams >= before + 2);

		// A new receiver must keep the old feedback wire format until the host offers parity.
		for flags in [7, 7 | FEC] {
			display(&tx, 1280, 720, flags).await.unwrap();
			let (mut receiver, ..) = Receiver::start(&rx).await.unwrap();
			pic.send(&tx, mtu).await.unwrap();
			assert!(matches!(receiver.next().await.unwrap(), Event::Video { id: 1, .. }));
			receiver.decoded(1, true);
			let ack = timeout(Duration::from_secs(2), tx.read_datagram())
				.await
				.unwrap()
				.unwrap();
			assert_eq!((ack.len(), ack[0]), (17, if flags == 7 { 0x91 } else { 0x93 }));
			let report = Feedback::parse(&ack).unwrap();
			assert_eq!((report.decoded, report.fec), (1, flags & FEC != 0));

			// Interrupt a repeat after one shard, then predict the response from picture 1.
			for (id, data) in [(2, pic.data), (3, small.data)] {
				let frame = Picture {
					id,
					base: 1,
					data,
					..pic
				};
				let mut handed = (0, 0);
				let mut first = true;
				let once = || std::mem::take(&mut first);
				frame
					.send_paced_fec(&tx, (mtu, 1), None, (empty, true), &mut handed, once)
					.await
					.unwrap();
				assert_eq!(handed, (data.len().min(mtu - HEADER) + WIRE_OVERHEAD, 1));
			}
			let next = timeout(Duration::from_secs(2), receiver.next()).await.unwrap().unwrap();
			assert!(matches!(next, Event::Video { id: 3, data } if data == small.data));
			receiver.decoded(3, true);
			let ack = timeout(Duration::from_secs(2), tx.read_datagram())
				.await
				.unwrap()
				.unwrap();
			let report = Feedback::parse(&ack).unwrap();
			assert_eq!((report.decoded, report.lost), (3, 0));
		}
		assert!(Feedback::parse(&[0x92; 17]).is_none());
	}
}
