//! Audio: the default sink's monitor, captured through PipeWire and Opus-encoded. Native clients
//! receive sequenced QUIC datagrams. Moonlight expects RTP (after Moonshine's `audio/encoder.rs`),
//! AES-CBC encrypted if requested, with two Reed-Solomon parity packets after every four.
//!
//! The capture stream follows whatever the default sink is and asks for no particular latency, so
//! it never changes the graph's quantum; it gets the sink's buffers at that quantum.

use std::cell::Cell;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use async_shutdown::ShutdownManager;
use fec_rs::ReedSolomon;
use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::{Object, Pod, Value, serialize::PodSerializer};

use crate::crypto::encrypt_cbc;
use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;

const SAMPLE_RATE: u32 = 48_000;
const NATIVE_PACKET_MS: u32 = 10;
const CHANNELS: usize = 2;
/// Moonlight's bitrate for stereo (Sunshine's and Moonshine's normal quality stereo).
pub(crate) const BITRATE: usize = 96_000;
/// Each native packet also carries one sent at least two earlier, so a client that waits that much
/// longer can repair up to two consecutive losses, including when Opus chooses CELT without in-band
/// FEC. Packets kept for that: the largest distance, a power of two so sequence numbers wrap evenly.
const COPIES: usize = 4;
/// Native audio on the wire, 100 packets a second: the 3-byte header, two 120-byte CBR packets
/// and 4 bytes of code-3 framing, plus 87 bytes of QUIC, UDP and IP overhead.
pub(crate) const NATIVE_WIRE_BPS: usize = 100 * (3 + 2 * BITRATE / 800 + 4 + 87) * 8;

const DATA_SHARDS: usize = 4;
const PARITY_SHARDS: usize = 2;
/// The parity rows Moonlight's decoder uses (moonlight-common-c `RtpAudioQueue.c`), which differ
/// from the Reed-Solomon crate's own.
const PARITY_MATRIX: [u8; 8] = [0x77, 0x40, 0x38, 0x0e, 0xc7, 0xa7, 0x0d, 0x6c];
const OPUS_PAYLOAD_TYPE: u8 = 97;
const FEC_PAYLOAD_TYPE: u8 = 127;
/// Most pings read per buffer, so a flood can't hold up the capture.
const MAX_PINGS_PER_BUFFER: usize = 32;

/// The audio stream as the client asked for it in RTSP ANNOUNCE.
#[derive(Clone, Debug)]
pub struct AudioStreamContext {
	/// Length of each Opus packet: 5 or 10 ms.
	pub packet_duration_ms: u32,
	pub qos: bool,
	pub encrypt: bool,
}

/// Numbers Opus payloads into RTP packets and adds a block's parity packets after its fourth.
struct Packetizer {
	sequence: u16,
	/// The next packet's RTP timestamp, in milliseconds as Moonlight's FEC expects.
	timestamp: u32,
	packet_duration_ms: u32,
	/// The current block's payloads.
	block: Vec<Vec<u8>>,
	/// Timestamp of the block's first packet.
	block_timestamp: u32,
	fec: ReedSolomon,
}

impl Packetizer {
	fn new(packet_duration_ms: u32) -> Self {
		let mut fec = ReedSolomon::new(DATA_SHARDS, PARITY_SHARDS).expect("valid shard counts");
		fec.set_parity_matrix(&PARITY_MATRIX).expect("matches the shard counts");
		Self {
			sequence: 0,
			timestamp: 0,
			packet_duration_ms,
			block: Vec::with_capacity(DATA_SHARDS),
			block_timestamp: 0,
			fec,
		}
	}

	/// The packets to send for the next payload. Payloads must all be the same length (constant
	/// bitrate), as Moonlight's FEC requires.
	fn push(&mut self, payload: Vec<u8>, packets: &mut Vec<Vec<u8>>) {
		let (sequence, timestamp) = (self.sequence, self.timestamp);
		self.sequence = sequence.wrapping_add(1);
		self.timestamp = timestamp.wrapping_add(self.packet_duration_ms);
		if self.block.is_empty() {
			self.block_timestamp = timestamp;
		}
		packets.push(rtp(OPUS_PAYLOAD_TYPE, sequence, timestamp, &payload));
		self.block.push(payload);
		if self.block.len() < DATA_SHARDS {
			return;
		}
		let mut parity = vec![vec![0u8; self.block[0].len()]; PARITY_SHARDS];
		if let Err(e) = self.fec.encode_sep(&self.block, &mut parity) {
			tracing::warn!("Failed to compute audio FEC: {e:?}");
		} else {
			let base = sequence.wrapping_sub(DATA_SHARDS as u16 - 1);
			for (index, parity) in parity.iter().enumerate() {
				// FEC header: shard index, the data's payload type, then its base sequence number,
				// timestamp and SSRC.
				let mut fec = vec![index as u8, OPUS_PAYLOAD_TYPE];
				fec.extend(base.to_be_bytes());
				fec.extend(self.block_timestamp.to_be_bytes());
				fec.extend(0u32.to_be_bytes());
				fec.extend(parity);
				packets.push(rtp(FEC_PAYLOAD_TYPE, self.sequence.wrapping_add(index as u16), 0, &fec));
			}
		}
		self.block.clear();
	}
}

/// An RTP packet: version 2, no extensions, SSRC 0.
fn rtp(payload_type: u8, sequence: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
	let mut packet = Vec::with_capacity(12 + payload.len());
	packet.extend([0x80, payload_type]);
	packet.extend(sequence.to_be_bytes());
	packet.extend(timestamp.to_be_bytes());
	packet.extend(0u32.to_be_bytes());
	packet.extend(payload);
	packet
}

/// Ends the audio stream.
#[derive(Clone)]
pub(crate) struct AudioStreamHandle(pw::channel::Sender<()>);

impl AudioStreamHandle {
	pub fn stop(&self) {
		let _ = self.0.send(());
	}
}

/// Capture, encode and send audio to the client on `socket`, on a thread of its own, until
/// stopped. The session holds `stop` open until the thread is done; a failure ends only the audio.
pub(crate) fn start(
	context: AudioStreamContext,
	keys_rx: SessionKeysReceiver,
	socket: UdpSocket,
	client_ip: IpAddr,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<AudioStreamHandle, ()> {
	spawn(stop, move |commands| {
		if !matches!(context.packet_duration_ms, 5 | 10) {
			return Err(format!(
				"Unsupported audio packet duration {} ms",
				context.packet_duration_ms
			));
		}
		socket.set_nonblocking(true).map_err(|e| e.to_string())?;
		if context.qos {
			let _ = socket2::SockRef::from(&socket).set_tos_v4(224);
		}
		let mut sender = Moonlight {
			packetizer: Packetizer::new(context.packet_duration_ms),
			context,
			keys_rx,
			socket,
			client_ip: client_ip.to_canonical(),
			client: None,
		};
		let encoder = Encoder::new(sender.context.packet_duration_ms, opus::Application::LowDelay)?;
		capture(commands, encoder, move |encoder, data| sender.process(encoder, data))
	})
}

/// Send 10 ms of stereo Opus per datagram, without Moonlight's ping, RTP or FEC.
pub(crate) fn start_native(
	connection: quinn::Connection,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<AudioStreamHandle, ()> {
	let on_failure = connection.clone();
	let on_thread_failure = connection.clone();
	spawn(stop, move |commands| {
		let mut native = Native::new(connection);
		Encoder::new(NATIVE_PACKET_MS, opus::Application::Audio)
			.and_then(|encoder| {
				capture(commands, encoder, move |encoder, data| {
					let distance = encoder.copy_distance(data);
					encoder.encode(data, |opus| native.send(opus, distance))
				})
			})
			.inspect_err(|_| notify_failure(&on_thread_failure))
	})
	.inspect_err(|_| notify_failure(&on_failure))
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
}

impl Native {
	fn new(connection: quinn::Connection) -> Self {
		Self {
			connection,
			sequence: 0,
			sent: Default::default(),
			packets: 0,
			blocked: 0,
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
		self.blocked += u64::from(!try_send(&self.connection, packet)?);
		Ok(())
	}
}

impl Drop for Native {
	fn drop(&mut self) {
		tracing::info!(
			"Native audio summary: packets={} blocked={}",
			self.packets,
			self.blocked
		);
	}
}

// Poll once: a full shared queue costs one audio packet, never queued video or capture time.
// Video leaves a 1200-byte reserve for audio, so this only happens when Quinn cannot send at all.
fn try_send(connection: &quinn::Connection, packet: Vec<u8>) -> Result<bool, String> {
	let send = std::pin::pin!(connection.send_datagram_wait(packet.into()));
	match send.poll(&mut Context::from_waker(Waker::noop())) {
		Poll::Ready(Err(e)) => Err(format!("Failed to send audio: {e}")),
		Poll::Ready(Ok(())) => Ok(true),
		Poll::Pending => Ok(false),
	}
}

fn spawn(
	stop: ShutdownManager<SessionShutdownReason>,
	worker: impl FnOnce(pw::channel::Receiver<()>) -> Result<(), String> + Send + 'static,
) -> Result<AudioStreamHandle, ()> {
	let (commands_tx, commands_rx) = pw::channel::channel();
	let delay = stop
		.delay_shutdown_token()
		.map_err(|e| tracing::warn!("The session is stopping: {e:?}"))?;
	std::thread::Builder::new()
		.name("audio".to_string())
		.spawn(move || {
			if let Err(e) = worker(commands_rx) {
				tracing::error!("Audio stream failed: {e}");
			}
			drop(delay);
		})
		.map_err(|e| tracing::error!("Failed to start the audio thread: {e}"))?;
	Ok(AudioStreamHandle(commands_tx))
}

struct Moonlight {
	context: AudioStreamContext,
	keys_rx: SessionKeysReceiver,
	socket: UdpSocket,
	/// The address that launched the session: pings from anywhere else are ignored.
	client_ip: IpAddr,
	/// Where the client's latest ping came from. Audio waits for the first.
	client: Option<SocketAddr>,
	packetizer: Packetizer,
}

struct Encoder {
	encoder: opus::Encoder,
	frame: usize,
	/// Captured samples not encoded yet, interleaved.
	samples: Vec<f32>,
	/// Frames per buffer PipeWire delivered last, for logging changes.
	quantum: usize,
}

impl Encoder {
	fn new(packet_duration_ms: u32, application: opus::Application) -> Result<Self, String> {
		let mut encoder = opus::Encoder::new(SAMPLE_RATE, opus::Channels::Stereo, application)
			.map_err(|e| format!("Failed to create the Opus encoder: {e}"))?;
		// Moonlight's FEC needs packets of one size.
		encoder.set_vbr(false).map_err(|e| e.to_string())?;
		encoder
			.set_bitrate(opus::Bitrate::Bits(BITRATE as i32))
			.map_err(|e| e.to_string())?;
		if application == opus::Application::Audio {
			encoder.set_inband_fec(true).map_err(|e| e.to_string())?;
			encoder.set_packet_loss_perc(3).map_err(|e| e.to_string())?;
		}
		Ok(Self {
			encoder,
			frame: (SAMPLE_RATE / 1000 * packet_duration_ms) as usize * CHANNELS,
			samples: Vec::new(),
			quantum: 0,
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

impl Moonlight {
	fn process(&mut self, encoder: &mut Encoder, data: &[u8]) -> Result<(), String> {
		let mut buffer = [0u8; 64];
		for _ in 0..MAX_PINGS_PER_BUFFER {
			match self.socket.recv_from(&mut buffer) {
				Ok((_, address)) if address.ip().to_canonical() == self.client_ip => self.client = Some(address),
				Ok((_, address)) => tracing::debug!("Ignoring an audio datagram from {address}"),
				Err(_) => break,
			}
		}
		let Some(client) = self.client else {
			return Ok(());
		};
		let keys = self.keys_rx.borrow();
		let mut packets = Vec::new();
		encoder.encode(data, |encoded| {
			let payload = if self.context.encrypt {
				// The IV is the key ID plus the packet's sequence number, big endian.
				let mut iv = [0u8; 16];
				let id = (keys.remote_input_key_id as u32).wrapping_add(u32::from(self.packetizer.sequence));
				iv[..4].copy_from_slice(&id.to_be_bytes());
				match encrypt_cbc(encoded, &keys.remote_input_key, &iv) {
					Ok(payload) => payload,
					Err(e) => {
						tracing::warn!("Failed to encrypt audio: {e}");
						return Ok(());
					},
				}
			} else {
				encoded.to_vec()
			};
			self.packetizer.push(payload, &mut packets);
			Ok(())
		})?;
		for packet in packets {
			if let Err(e) = self.socket.send_to(&packet, client) {
				tracing::debug!("Failed to send audio: {e}");
			}
		}
		Ok(())
	}
}

fn capture(
	commands: pw::channel::Receiver<()>,
	encoder: Encoder,
	mut process: impl FnMut(&mut Encoder, &[u8]) -> Result<(), String> + 'static,
) -> Result<(), String> {
	pw::init();
	let error = |e: pw::Error| format!("PipeWire: {e}");
	let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(error)?;
	let pw_context = pw::context::ContextRc::new(&main_loop, None).map_err(error)?;
	let core = pw_context.connect_rc(None).map_err(error)?;
	let stream = pw::stream::StreamBox::new(
		&core,
		"lumen",
		pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Audio",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_ROLE => "Music",
			*pw::keys::NODE_NAME => "lumen",
			// The default sink's monitor, following the default when it changes.
			*pw::keys::STREAM_CAPTURE_SINK => "true",
		},
	)
	.map_err(error)?;
	let failure = Rc::new(Cell::new(None));
	let fail = {
		let failure = failure.clone();
		let main_loop = main_loop.clone();
		move |error| {
			failure.set(Some(error));
			main_loop.quit();
		}
	};
	let _listener = stream
		.add_local_listener_with_user_data(encoder)
		.state_changed({
			let fail = fail.clone();
			move |_, _, _, state| match state {
				pw::stream::StreamState::Error(e) => fail(format!("PipeWire: {e}")),
				state => tracing::debug!("PipeWire audio stream: {state:?}"),
			}
		})
		.process(move |stream, encoder| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
			if let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset + size))
				&& let Err(e) = process(encoder, bytes)
			{
				fail(e);
			}
		})
		.register()
		.map_err(error)?;

	let mut info = AudioInfoRaw::new();
	info.set_format(AudioFormat::F32LE);
	info.set_rate(SAMPLE_RATE);
	info.set_channels(CHANNELS as u32);
	let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
	position[..2].copy_from_slice(&[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR]);
	info.set_position(position);
	let format = PodSerializer::serialize(
		std::io::Cursor::new(Vec::new()),
		&Value::Object(Object {
			type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
			id: ParamType::EnumFormat.as_raw(),
			properties: info.into(),
		}),
	)
	.expect("serializing to memory does not fail")
	.0
	.into_inner();
	stream
		.connect(
			spa::utils::Direction::Input,
			None,
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut [Pod::from_bytes(&format).expect("serialized above")],
		)
		.map_err(error)?;

	let _commands = commands.attach(main_loop.loop_(), {
		let main_loop = main_loop.clone();
		move |()| main_loop.quit()
	});
	main_loop.run();
	let _ = stream.disconnect();
	failure.take().map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn native_audio_fits_the_video_reserve_carries_copies_and_never_evicts_video() {
		use quinn::{
			ClientConfig, Endpoint, ServerConfig, TransportConfig,
			rustls::{RootCertStore, pki_types::PrivatePkcs8KeyDer},
		};
		use std::time::Duration;
		use tokio::time::timeout;

		let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
		let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
		let mut roots = RootCertStore::empty();
		roots.add(identity.cert.der().clone()).unwrap();
		let mut config = ServerConfig::with_single_cert(vec![identity.cert.into()], key.into()).unwrap();
		let mut limits = TransportConfig::default();
		limits.datagram_send_buffer_size(4206).mtu_discovery_config(None);
		config.transport_config(limits.into());
		let local = "127.0.0.1:0".parse().unwrap();
		let server = Endpoint::server(config, local).unwrap();
		let mut client = Endpoint::client(local).unwrap();
		client.set_default_client_config(ClientConfig::with_root_certificates(roots.into()).unwrap());
		let dial = client.connect(server.local_addr().unwrap(), "localhost").unwrap();
		let (sender, receiver) = tokio::join!(async { server.accept().await.unwrap().await.unwrap() }, dial);
		let receiver = receiver.unwrap();
		let receive = || timeout(Duration::from_secs(2), receiver.read_datagram());

		let mut encoder = Encoder::new(NATIVE_PACKET_MS, opus::Application::Audio).unwrap();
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
		// Without audio, a picture keeps no reserve.
		let video = std::pin::pin!(picture.send(&sender, 970));
		assert!(video.poll(&mut Context::from_waker(Waker::noop())).is_ready());
	}

	#[test]
	fn packets_follow_moonlights_fec_layout() {
		let mut packetizer = Packetizer::new(5);
		packetizer.sequence = u16::MAX - 3; // A block that wraps.
		packetizer.timestamp = 1000;
		let mut packets = Vec::new();
		let payloads: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i; 60]).collect();
		for payload in &payloads {
			packetizer.push(payload.clone(), &mut packets);
		}
		assert_eq!(packets.len(), 6);
		let base = u16::MAX - 3;
		for (i, packet) in packets[..4].iter().enumerate() {
			let sequence = base.wrapping_add(i as u16);
			assert_eq!(packet[..2], [0x80, 97]);
			assert_eq!(packet[2..4], sequence.to_be_bytes());
			assert_eq!(packet[4..8], (1000 + i as u32 * 5).to_be_bytes());
			assert_eq!(packet[12..], payloads[i]);
		}
		let mut shards: Vec<Option<Vec<u8>>> = payloads.iter().cloned().map(Some).collect();
		for (index, packet) in packets[4..].iter().enumerate() {
			assert_eq!(packet[..2], [0x80, 127]);
			assert_eq!(packet[2..4], (index as u16).to_be_bytes()); // After the block, wrapped.
			assert_eq!(packet[12..14], [index as u8, 97]);
			assert_eq!(packet[14..16], base.to_be_bytes());
			assert_eq!(packet[16..20], 1000u32.to_be_bytes());
			assert_eq!(packet.len(), 12 + 12 + 60);
			shards.push(Some(packet[24..].to_vec()));
		}
		// Moonlight recovers two lost payloads from the parity with its matrix.
		shards[0] = None;
		shards[2] = None;
		packetizer.fec.reconstruct(&mut shards).unwrap();
		assert_eq!(shards[0].as_deref(), Some(&payloads[0][..]));
		assert_eq!(shards[2].as_deref(), Some(&payloads[2][..]));
	}
}
