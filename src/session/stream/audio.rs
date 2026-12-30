//! Shared 10 ms stereo Opus encoder and non-blocking datagram sender.
use crate::native::try_send;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

const SAMPLE_RATE: u32 = 48_000;
const PACKET_MS: u32 = 10;
const CHANNELS: usize = 2;
const BITRATE: usize = 96_000;
/// Each native packet also carries one sent at least two earlier, so a client that waits that much
/// longer can repair up to two consecutive losses. Packets kept for that: the largest distance, a
/// power of two so sequence numbers wrap evenly.
const COPIES: usize = 4;
/// Native audio on the wire, 100 packets a second: the 3-byte header, two 120-byte CBR packets
/// and 4 bytes of code-3 framing, plus 87 bytes of QUIC, UDP and IP overhead.
pub(crate) const NATIVE_WIRE_BPS: usize = 100 * (3 + 2 * BITRATE / 800 + 4 + 87) * 8;

#[cfg(not(target_os = "linux"))]
pub(crate) struct Sender(Encoder, Native);

#[cfg(not(target_os = "linux"))]
impl Sender {
	pub fn new(connection: quinn::Connection) -> Result<Self, String> {
		Ok(Self(Encoder::new()?, Native::new(connection)))
	}
	pub fn send(&mut self, data: &[u8]) {
		let distance = self.0.copy_distance(data);
		if self.0.encode(data, |opus| self.1.send(opus, distance)).is_err() {
			notify_failure(&self.1.connection);
		}
	}
	pub fn summary(&self) -> String {
		self.1.summary()
	}
}

fn notify_failure(connection: &quinn::Connection) {
	let _ = try_send(connection, vec![0x81]);
}

struct Native {
	connection: quinn::Connection,
	sequence: u16,
	/// The last packets sent, by sequence number modulo their number.
	sent: [Vec<u8>; COPIES],
	packets: u64,
	blocked: u64,
	lost: usize,
}

impl Native {
	fn new(connection: quinn::Connection) -> Self {
		Self {
			connection,
			sequence: 0,
			sent: Default::default(),
			packets: 0,
			blocked: 0,
			lost: 0,
		}
	}

	fn send(&mut self, opus: &[u8], distance: u16) -> Result<(), String> {
		let earlier = &self.sent[usize::from(self.sequence.wrapping_sub(distance)) % COPIES];
		let mut packet = Vec::with_capacity(3 + 4 + opus.len() + earlier.len());
		packet.push(0x80);
		packet.extend(self.sequence.to_be_bytes());
		if !lumen_protocol::audio::wrap(opus, distance as u8, earlier, &mut packet) {
			packet.extend(opus);
		}
		let latest = &mut self.sent[usize::from(self.sequence) % COPIES];
		latest.clear();
		latest.extend_from_slice(opus);
		self.sequence = self.sequence.wrapping_add(1);
		self.packets += 1;
		let sent = try_send(&self.connection, packet).map_err(|e| format!("Failed to send audio: {e}"))?;
		self.blocked += u64::from(!sent);
		Ok(())
	}
}

impl Native {
	fn summary(&self) -> String {
		// Only Linux counts what the capture has lost here.
		let lost = Some(self.lost).filter(|_| cfg!(target_os = "linux"));
		let lost = lost.map_or(String::new(), |lost| format!(" lost={lost}"));
		format!("packets={} blocked={}{lost}", self.packets, self.blocked)
	}
}

impl Drop for Native {
	fn drop(&mut self) {
		tracing::info!("Native audio summary: {}", self.summary());
	}
}

struct Encoder {
	encoder: opus::Encoder,
	frame: usize,
	/// Captured samples not encoded yet, interleaved.
	samples: Vec<f32>,
	/// Frames per buffer PipeWire delivered last, for logging changes.
	quantum: usize,
	/// When the last buffer's cycle began, in nanoseconds.
	#[cfg(target_os = "linux")]
	began: Option<i64>,
	/// Lost samples not numbered yet, less than half a packet either way.
	#[cfg(target_os = "linux")]
	owed: i64,
}

impl Encoder {
	fn new() -> Result<Self, String> {
		// 2.5 ms of look-ahead instead of 6.5. In-band FEC would need the other modes, and at this rate
		// it puts speech and films into Opus's speech codec, which is noisier and can play a film up to
		// 3 dB too quietly. The copies repair losses.
		let mut encoder = opus::Encoder::new(SAMPLE_RATE, opus::Channels::Stereo, opus::Application::LowDelay)
			.map_err(|e| format!("Failed to create the Opus encoder: {e}"))?;
		// Constant 120-byte packets for predictable datagram sizing.
		encoder.set_vbr(false).map_err(|e| e.to_string())?;
		encoder
			.set_bitrate(opus::Bitrate::Bits(BITRATE as i32))
			.map_err(|e| e.to_string())?;
		// Most packets give volumes as changes to the packet before, so after a gap the sound comes back
		// too quiet. The more loss Opus expects, the more packets stand on their own.
		encoder.set_packet_loss_perc(20).map_err(|e| e.to_string())?;
		Ok(Self {
			encoder,
			frame: (SAMPLE_RATE / 1000 * PACKET_MS) as usize * CHANNELS,
			samples: Vec::new(),
			quantum: 0,
			#[cfg(target_os = "linux")]
			began: None,
			#[cfg(target_os = "linux")]
			owed: 0,
		})
	}

	/// Quinn may pack every packet from one capture buffer into one UDP datagram, so copy from an
	/// earlier buffer: as many packets back as a buffer of this length yields, at least two.
	fn copy_distance(&self, data: &[u8]) -> u16 {
		(data.len() / 4).div_ceil(self.frame).clamp(2, COPIES) as u16
	}

	fn encode(&mut self, data: &[u8], mut send: impl FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
		let frames = data.len() / 4 / CHANNELS;
		if frames != self.quantum {
			self.quantum = frames;
			tracing::info!(
				"Capturing the default sink in buffers of {frames} frames ({:.1} ms).",
				frames as f64 * 1000.0 / f64::from(SAMPLE_RATE)
			);
		}
		self.samples
			.extend(data.chunks_exact(4).map(|s| f32::from_le_bytes(s.try_into().unwrap())));

		let frame = self.frame;
		let mut encoded = [0u8; 1400];
		let mut start = 0;
		while self.samples.len() - start >= frame {
			let pcm = &self.samples[start..start + frame];
			start += frame;
			let length = match self.encoder.encode_float(pcm, &mut encoded) {
				Ok(length) => length,
				Err(e) => {
					tracing::warn!("Failed to encode audio: {e}");
					continue;
				},
			};
			send(&encoded[..length])?;
		}
		self.samples.drain(..start);
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::task::{Context, Waker};

	#[tokio::test]
	async fn native_audio_fits_the_video_reserve_carries_copies_and_never_evicts_video() {
		use quinn::{ClientConfig, Endpoint, ServerConfig, TransportConfig, rustls::RootCertStore};
		use std::time::Duration;
		use tokio::time::timeout;

		let identity = lumen_protocol::pair::generate_identity().unwrap();
		let mut roots = RootCertStore::empty();
		roots.add(identity.certificate.clone()).unwrap();
		let mut config = ServerConfig::with_single_cert(vec![identity.certificate], identity.key).unwrap();
		let mut limits = TransportConfig::default();
		limits.datagram_send_buffer_size(4206).mtu_discovery_config(None);
		config.transport_config(limits.into());
		let local = "127.0.0.1:0".parse().unwrap();
		let server = Endpoint::server(config, local).unwrap();
		let mut client = Endpoint::client(local).unwrap();
		client.set_default_client_config(ClientConfig::with_root_certificates(roots.into()).unwrap());
		let dial = client
			.connect(server.local_addr().unwrap(), lumen_protocol::SERVER_NAME)
			.unwrap();
		let (sender, receiver) = tokio::join!(async { server.accept().await.unwrap().await.unwrap() }, dial);
		let receiver = receiver.unwrap();
		let receive = || timeout(Duration::from_secs(2), receiver.read_datagram());

		let mut encoder = Encoder::new().unwrap();
		let mut native = Native::new(sender.clone());
		native.sequence = u16::MAX;
		let mut sent = Vec::new();
		let mut process = |data: &[u8], sent: &mut Vec<Vec<u8>>| {
			let distance = encoder.copy_distance(data);
			encoder
				.encode(data, |opus| {
					sent.push(opus.to_vec());
					native.send(opus, distance)
				})
				.unwrap();
			native.blocked
		};
		// Exactly three 970-byte video datagrams leave one MTU for audio. A fourth fits only
		// if it spends that reserve. Poll once without yielding to Quinn's sender.
		let picture = lumen_protocol::media::Picture {
			id: 1,
			base: 0,
			data: &[42; 4 * 949],
			sent_ms: 0,
		};
		let empty = Some(sender.datagram_send_buffer_space());
		let mut video = std::pin::pin!(picture.send_paced(&sender, 970, None, empty));
		assert!(
			video
				.as_mut()
				.poll(&mut Context::from_waker(Waker::noop()))
				.is_pending()
		);
		let pcm: Vec<_> = (0..2048)
			.flat_map(|i| (0.2 * (i as f32 * 0.05).sin()).to_le_bytes())
			.collect();
		for _ in 0..5 {
			process(&pcm[..128], &mut sent);
			assert_eq!(process(&pcm[128..3840], &mut sent), 0);
		}
		// A sixth finds the queue full: that packet is dropped, never queued video.
		assert_eq!(process(&pcm[..3840], &mut sent), 1);
		for _ in 0..3 {
			assert_eq!(receive().await.unwrap().unwrap()[0], 1);
		}
		let mut decoder = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
		let mut plain = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
		let (mut out, mut expected) = ([0.0; 960], [0.0; 960]);
		for n in 0..5 {
			let packet = receive().await.unwrap().unwrap();
			assert_eq!(packet[0], 0x80);
			assert_eq!(&packet[1..3], &u16::MAX.wrapping_add(n as u16).to_be_bytes());
			// Old clients decode the copy-carrying packet exactly like the plain one.
			let opus = &packet[3..];
			assert_eq!(decoder.decode_float(opus, &mut out, false).unwrap(), 480);
			assert_eq!(plain.decode_float(&sent[n], &mut expected, false).unwrap(), 480);
			assert_eq!(out, expected);
			let copy = lumen_protocol::audio::copy(opus);
			assert_eq!(copy, (n >= 2).then(|| (2, &sent[n - 2][..])));
			assert_eq!(packet.len(), if n >= 2 { NATIVE_WIRE_BPS / 800 - 87 } else { 123 });
		}
		timeout(Duration::from_secs(2), video).await.unwrap().unwrap();
		assert_eq!(receive().await.unwrap().unwrap()[0], 1);
		// A 1024-frame capture buffer yields up to three packets, which Quinn packs into one UDP
		// datagram. Their copies ride in later buffers, so losing that datagram loses no frame.
		let mut buffers = Vec::new();
		for _ in 0..10 {
			let (datagrams, start) = (sender.stats().udp_tx.datagrams, sent.len());
			assert_eq!(process(&pcm[..8192], &mut sent), 1);
			for n in start..sent.len() {
				let packet = receive().await.unwrap().unwrap();
				let (distance, copy) = lumen_protocol::audio::copy(&packet[3..]).unwrap();
				let earlier = n - usize::from(distance);
				assert!(copy == sent[earlier] && earlier < start);
			}
			buffers.push((sent.len() - start, sender.stats().udp_tx.datagrams - datagrams));
		}
		assert!(buffers.contains(&(3, 1)), "{buffers:?}");
		#[cfg(target_os = "linux")]
		{
			// Two packets of sound were never captured: later ones number past them, and none copies them.
			let gap = sent.len();
			native.skip(2);
			for _ in 0..2 {
				encoder
					.encode(&pcm[..8192], |opus| {
						sent.push(opus.to_vec());
						native.send(opus, 3)
					})
					.unwrap();
			}
			for n in gap..sent.len() {
				let packet = receive().await.unwrap().unwrap();
				assert_eq!(&packet[1..3], &u16::MAX.wrapping_add(n as u16 + 2).to_be_bytes());
				let copy = [Some(gap - 1), None, None].get(n - gap).copied().unwrap_or(Some(n - 3));
				assert_eq!(
					lumen_protocol::audio::copy(&packet[3..]),
					copy.map(|n| (3, &sent[n][..]))
				);
			}
		}
		// Without audio, a picture keeps no reserve.
		let video = std::pin::pin!(picture.send(&sender, 970));
		assert!(video.poll(&mut Context::from_waker(Waker::noop())).is_ready());
	}

	#[test]
	fn sound_is_back_at_its_level_soon_after_a_gap() {
		use std::f32::consts::{PI, TAU};
		// Three syllables a second.
		let sound = (0..72_000).flat_map(|i| {
			let t = i as f32 / 48_000.0;
			let voice: f32 = (1..9).map(|k| (TAU * 150.0 * k as f32 * t).sin() / k as f32).sum();
			[voice * (0.05 + 0.95 * (PI * 3.0 * t).sin().powi(2)) * 0.1; CHANNELS]
		});
		let sound: Vec<u8> = sound.flat_map(f32::to_le_bytes).collect();
		let mut packets = Vec::new();
		let collect = |opus: &[u8]| {
			packets.push(opus.to_vec());
			Ok(())
		};
		Encoder::new().unwrap().encode(&sound, collect).unwrap();
		// The power of the third packet after 250 ms of loss, and without the loss.
		let [after, whole] = [25, 0].map(|lost| {
			let mut decoder = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
			let mut pcm = [0.0; 960];
			for (n, packet) in packets[..128].iter().enumerate() {
				let lost = (100..100 + lost).contains(&n);
				let packet = if lost { &[] } else { &packet[..] };
				decoder.decode_float(packet, &mut pcm, false).unwrap();
			}
			pcm.iter().map(|x| x * x).sum::<f32>()
		});
		assert!(after > 0.6 * whole, "{after} of {whole}");
	}
}
