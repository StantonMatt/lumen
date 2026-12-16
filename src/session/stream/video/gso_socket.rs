use std::mem::MaybeUninit;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use quinn_udp::{Transmit, UdpSockRef, UdpSocketState};

use super::shard_batch::ShardBatch;

/// Most datagrams read per call, so a flood can't hold up the stream.
const MAX_PINGS_PER_CALL: usize = 32;

/// Maximum payload of one UDP datagram (65535 minus IPv4/UDP headers).
/// A GSO batch is still one datagram: the kernel rejects anything larger
/// with EMSGSIZE before segmenting. IPv6 allows 20 more bytes; the IPv4
/// value is safe for both.
const MAX_UDP_PAYLOAD: usize = 65507;

/// Ethernet, IP and UDP headers per datagram, excluding any outer tunnel.
fn wire_overhead(addr: SocketAddr) -> usize {
	if addr.is_ipv6() { 62 } else { 42 }
}

pub(crate) fn batch_wire_bytes(batch: &ShardBatch, addr: SocketAddr) -> usize {
	let s = batch.shard_size();
	if s == 0 {
		0
	} else {
		batch.as_bytes().len() + (batch.as_bytes().len() / s) * wire_overhead(addr)
	}
}

/// Number of shards per GSO send: the kernel's segment-count cap or the
/// datagram-size cap, whichever binds first. Never zero, even for a shard
/// larger than a datagram (such a chunk fails at send time and falls back
/// to per-shard sends, which fail visibly instead of silently).
fn gso_segments_per_send(max_gso_segments: usize, shard_size: usize) -> usize {
	max_gso_segments
		.min(MAX_UDP_PAYLOAD.checked_div(shard_size).unwrap_or(0))
		.max(1)
}

/// The usable size of a send buffer whose `SO_SNDBUF` reads as `reported`:
/// the kernel reports double, keeping the other half for bookkeeping.
fn usable_send_buffer(reported: usize) -> usize {
	reported / 2
}

/// Send to where a datagram came from, if it came from the client.
fn take_ping(client: &mut Option<SocketAddr>, client_ip: IpAddr, address: Option<SocketAddr>) {
	match address {
		Some(address) if address.ip().to_canonical() == client_ip => {
			if client.is_none() {
				tracing::debug!("Video client is at {address}");
			}
			*client = Some(address);
		},
		address => tracing::debug!("Ignoring a video datagram from {address:?}"),
	}
}

/// UDP socket for the video stream, with Generic Segmentation Offload.
///
/// A blocking socket for the thread that sends the frames. Shard batches go out
/// as GSO super-packets sized to the kernel's segment-count and datagram-size
/// caps; chunks the kernel rejects fall back to per-shard sends. Without GSO
/// support, the socket sends everything per-shard. The client's `PING`s on the
/// same socket say where to send.
pub(crate) struct UdpGsoSocket {
	socket: std::net::UdpSocket,
	udp_state: UdpSocketState,
	/// The address that launched the session: datagrams from anywhere else are ignored.
	client_ip: IpAddr,
	/// Where the client's last `PING` came from.
	client: Option<SocketAddr>,
}

/// Set an integer socket option.
fn set_option(
	socket: &std::net::UdpSocket,
	level: libc::c_int,
	name: libc::c_int,
	value: libc::c_int,
) -> std::io::Result<()> {
	// SAFETY: the option is a C int, passed with its size.
	let result = unsafe {
		libc::setsockopt(
			socket.as_raw_fd(),
			level,
			name,
			(&raw const value).cast(),
			size_of::<libc::c_int>() as libc::socklen_t,
		)
	};
	if result == 0 {
		Ok(())
	} else {
		Err(std::io::Error::last_os_error())
	}
}

impl UdpGsoSocket {
	/// Bind a socket to `address:port` for the client at `client_ip`, and initialize its GSO state.
	pub fn new(address: &str, port: u16, client_ip: IpAddr) -> Result<Self, ()> {
		let socket = std::net::UdpSocket::bind((address, port))
			.map_err(|e| tracing::error!("Failed to bind to UDP socket: {e}"))?;
		let udp_state = UdpSocketState::new(UdpSockRef::from(&socket))
			.map_err(|e| tracing::error!("Failed to initialize UDP socket state: {e}"))?;
		// quinn-udp forbids fragmentation. Let the kernel fragment instead: a client that asks for
		// packets larger than the path's MTU (Moonlight's 1392 bytes over Tailscale's 1280) then
		// still gets them, where unfragmentable ones would fail with EMSGSIZE.
		let mut fragment = set_option(&socket, libc::IPPROTO_IP, libc::IP_MTU_DISCOVER, libc::IP_PMTUDISC_DONT);
		if socket.local_addr().is_ok_and(|a| a.is_ipv6()) {
			fragment = fragment
				.and_then(|()| {
					set_option(
						&socket,
						libc::IPPROTO_IPV6,
						libc::IPV6_MTU_DISCOVER,
						libc::IPV6_PMTUDISC_DONT,
					)
				})
				.and_then(|()| set_option(&socket, libc::IPPROTO_IPV6, libc::IPV6_DONTFRAG, 0));
		}
		fragment.map_err(|e| tracing::error!("Failed to allow fragmenting video packets: {e}"))?;
		// quinn-udp makes the socket non-blocking; this thread blocks on it, up to a second per send.
		socket
			.set_nonblocking(false)
			.and_then(|()| socket.set_write_timeout(Some(Duration::from_secs(1))))
			.map_err(|e| tracing::error!("Failed to configure the video socket: {e}"))?;
		if udp_state.max_gso_segments() > 1 {
			tracing::debug!("GSO enabled, max segments: {}", udp_state.max_gso_segments());
		} else {
			tracing::debug!("GSO not available, using per-shard sends");
		}
		Ok(Self {
			socket,
			udp_state,
			client_ip: client_ip.to_canonical(),
			client: None,
		})
	}

	/// Apply QoS marking (IPv4 ToS) to sent packets.
	pub fn set_tos_v4(&self, tos: u32) -> std::io::Result<()> {
		socket2::SockRef::from(&self.socket).set_tos_v4(tos)
	}

	/// Grow the send buffer to `size` bytes if it is smaller, so a frame burst
	/// fits without the sender waiting for the socket to drain.
	///
	/// Best effort: a buffer the host already made larger is kept, and the
	/// kernel caps the request at `net.core.wmem_max`. Logs what it grants.
	pub fn grow_send_buffer(&self, size: usize) {
		let socket = socket2::SockRef::from(&self.socket);
		let current = match socket.send_buffer_size() {
			Ok(reported) => usable_send_buffer(reported),
			Err(e) => {
				tracing::warn!("Failed to read video socket send buffer size: {e}");
				return;
			},
		};
		if current >= size {
			tracing::debug!("Video socket send buffer: {} KiB", current / 1024);
			return;
		}
		if let Err(e) = socket.set_send_buffer_size(size) {
			tracing::warn!("Failed to set video socket send buffer size: {e}");
			return;
		}
		match socket.send_buffer_size().map(usable_send_buffer) {
			Ok(granted) if granted < size => tracing::info!(
				"Video socket send buffer capped at {} KiB (requested {} KiB); raise net.core.wmem_max so \
				 large frames don't wait for the socket to drain.",
				granted / 1024,
				size / 1024
			),
			Ok(granted) => tracing::debug!("Video socket send buffer: {} KiB", granted / 1024),
			Err(e) => tracing::warn!("Failed to read video socket send buffer size: {e}"),
		}
	}

	/// The client's address, from its latest `PING`. Waits up to `timeout` for the first one, or
	/// until `stopped`.
	pub fn client(&mut self, timeout: Duration, stopped: impl Fn() -> bool) -> Option<SocketAddr> {
		let socket = socket2::SockRef::from(&self.socket);
		let mut buf = [MaybeUninit::<u8>::uninit(); 64];
		// Take the pings that came since the last frame, without waiting.
		for _ in 0..MAX_PINGS_PER_CALL {
			let Ok((_, address)) = socket.recv_from_with_flags(&mut buf, libc::MSG_DONTWAIT) else {
				break;
			};
			take_ping(&mut self.client, self.client_ip, address.as_socket());
		}
		let deadline = Instant::now() + timeout;
		if self.client.is_none() {
			let _ = self.socket.set_read_timeout(Some(Duration::from_millis(100)));
		}
		while self.client.is_none() && Instant::now() < deadline && !stopped() {
			// Timeouts and interruptions just go round again.
			if let Ok((_, address)) = socket.recv_from(&mut buf) {
				take_ping(&mut self.client, self.client_ip, address.as_socket());
			}
		}
		self.client
	}

	/// Send a shard batch, pacing small GSO chunks when `plan` is `Some((bps, earliest))`,
	/// or unpaced at full GSO width when `None`. Returns chunks that fell back to per-shard sends.
	pub fn send_paced(
		&self,
		batch: &ShardBatch,
		addr: SocketAddr,
		plan: Option<(u64, Instant)>,
		pace_clock: &mut Instant,
		stopped: impl Fn() -> bool,
	) -> u32 {
		let shard_size = batch.shard_size();
		if shard_size == 0 {
			return 0;
		}
		let max_gso = self.udp_state.max_gso_segments();
		let plan = plan.filter(|&(bps, _)| bps > 0);
		let segs = match plan {
			None => {
				*pace_clock = Instant::now();
				if max_gso <= 1 {
					self.send_shards(batch.as_bytes(), shard_size, addr);
					return 0;
				}
				gso_segments_per_send(max_gso, shard_size)
			},
			Some((bps, earliest)) => {
				let now = Instant::now();
				*pace_clock = (*pace_clock)
					.max(now.max(earliest))
					.min(now + Duration::from_millis(120));
				let max_burst = if bps >= 12_000_000 { 3_600 } else { 2_400 };
				(max_burst / shard_size)
					.clamp(1, 3)
					.min(gso_segments_per_send(max_gso.max(1), shard_size))
			},
		};
		let overhead = wire_overhead(addr);
		let mut failed_chunks = 0u32;
		for chunk in batch.as_bytes().chunks(segs * shard_size) {
			if plan.is_some() {
				while let Some(wait) = pace_clock.checked_duration_since(Instant::now()) {
					if stopped() {
						return failed_chunks;
					}
					std::thread::sleep(wait.min(Duration::from_millis(20)));
				}
				if stopped() {
					return failed_chunks;
				}
			}
			if max_gso > 1 {
				let transmit = Transmit {
					destination: addr,
					ecn: None,
					contents: chunk,
					segment_size: Some(shard_size),
					src_ip: None,
				};
				if let Err(e) = self.udp_state.try_send(UdpSockRef::from(&self.socket), &transmit) {
					failed_chunks += 1;
					tracing::debug!("GSO send failed ({e}), falling back to per-shard sends for this chunk");
					self.send_shards(chunk, shard_size, addr);
				}
			} else {
				self.send_shards(chunk, shard_size, addr);
			}
			if let Some((bps, _)) = plan {
				let wire = (chunk.len() + (chunk.len() / shard_size) * overhead) as u128;
				*pace_clock += Duration::from_nanos((wire * 8_000_000_000 / u128::from(bps)) as u64);
			}
		}
		failed_chunks
	}

	/// Send a contiguous buffer of equal-sized shards as individual UDP packets.
	fn send_shards(&self, bytes: &[u8], shard_size: usize, addr: SocketAddr) {
		for shard in bytes.chunks(shard_size) {
			if let Err(e) = self.socket.send_to(shard, addr) {
				tracing::warn!("Failed to send packet to client: {e}");
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn usable_send_buffer_size(socket: &UdpGsoSocket) -> usize {
		usable_send_buffer(socket2::SockRef::from(&socket.socket).send_buffer_size().unwrap())
	}

	#[test]
	fn grow_send_buffer_never_shrinks() {
		let socket = UdpGsoSocket::new("127.0.0.1", 0, [127, 0, 0, 1].into()).unwrap();
		let initial = usable_send_buffer_size(&socket);

		socket.grow_send_buffer(initial / 2);
		assert_eq!(usable_send_buffer_size(&socket), initial);

		// The kernel may cap the growth, but never below what we had.
		socket.grow_send_buffer(initial * 4);
		assert!(usable_send_buffer_size(&socket) >= initial);
	}

	#[test]
	fn gso_segment_count_cap_binds() {
		// Payload cap (65507 / 100 = 655) is looser than the segment cap.
		assert_eq!(gso_segments_per_send(8, 100), 8);
	}

	#[test]
	fn gso_payload_cap_binds() {
		// 65507 / 2000 = 32, tighter than the kernel's 64-segment cap.
		assert_eq!(gso_segments_per_send(64, 2000), 32);
	}

	#[test]
	fn gso_boundary_shard_sizes() {
		assert_eq!(gso_segments_per_send(64, MAX_UDP_PAYLOAD), 1);
		assert_eq!(gso_segments_per_send(64, MAX_UDP_PAYLOAD - 1), 1);
		// A shard that cannot fit a datagram at all still yields 1, not 0.
		assert_eq!(gso_segments_per_send(64, MAX_UDP_PAYLOAD + 1), 1);
		assert_eq!(gso_segments_per_send(64, 0), 1);
	}

	#[test]
	fn gso_chunks_respect_kernel_limits() {
		// Shard counts chosen to force a partial final chunk.
		for (shard_count, shard_size) in [(250usize, 1404usize), (47, 1404), (100, 733)] {
			let segments = gso_segments_per_send(64, shard_size);
			let data = vec![0u8; shard_count * shard_size];
			for chunk in data.chunks(segments * shard_size) {
				assert_eq!(chunk.len() % shard_size, 0, "chunk must hold whole shards");
				assert!(chunk.len() <= MAX_UDP_PAYLOAD, "chunk must fit one datagram");
				assert!(chunk.len() / shard_size <= 64, "chunk must respect segment cap");
			}
		}
	}

	#[test]
	fn paced_send_delivers_all_shards_in_order_and_respects_stop() {
		let recv = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
		recv.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
		let dst = recv.local_addr().unwrap();
		let sender = UdpGsoSocket::new("127.0.0.1", 0, [127, 0, 0, 1].into()).unwrap();
		let mut buf = super::super::shard_batch::ShardBuf::new(6, 1000, 0);
		for i in 0..6 {
			buf.shard_mut(i)[0] = i as u8;
		}
		let batch = buf.into_batch();
		assert_eq!(batch_wire_bytes(&batch, dst), 6 * (1000 + 42));
		let (mut clock, mut pkt) = (Instant::now(), [0u8; 1024]);
		sender.send_paced(&batch, dst, Some((8_000_000, clock)), &mut clock, || false);
		for expected in 0..6u8 {
			assert_eq!((recv.recv(&mut pkt).unwrap(), pkt[0]), (1000, expected));
		}
		let start = Instant::now();
		let mut future = start + Duration::from_secs(1);
		sender.send_paced(&batch, dst, Some((8_000_000, start)), &mut future, || true);
		recv.set_nonblocking(true).unwrap();
		assert_eq!(recv.recv(&mut pkt).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
	}
}
