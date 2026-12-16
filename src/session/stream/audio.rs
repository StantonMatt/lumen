//! Audio: the default sink's monitor, captured through PipeWire, Opus-encoded and sent the way
//! Moonlight expects (after Moonshine's `audio/encoder.rs`): RTP packets, AES-CBC encrypted if the
//! client asks, with two Reed-Solomon parity packets after every four.
//!
//! The capture stream follows whatever the default sink is and asks for no particular latency, so
//! it never changes the graph's quantum; it gets the sink's buffers at that quantum.

use std::net::{IpAddr, SocketAddr, UdpSocket};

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
const CHANNELS: usize = 2;
/// Moonlight's bitrate for stereo (Sunshine's and Moonshine's normal quality stereo).
pub(crate) const BITRATE: usize = 96_000;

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
	let (commands_tx, commands_rx) = pw::channel::channel();
	let delay = stop
		.delay_shutdown_token()
		.map_err(|e| tracing::warn!("The session is stopping: {e:?}"))?;
	std::thread::Builder::new()
		.name("audio".to_string())
		.spawn(move || {
			if let Err(e) = run(context, keys_rx, socket, client_ip, commands_rx) {
				tracing::error!("Audio stream failed: {e}");
			}
			drop(delay);
		})
		.map_err(|e| tracing::error!("Failed to start the audio thread: {e}"))?;
	Ok(AudioStreamHandle(commands_tx))
}

/// The capture stream's state, used on the PipeWire thread.
struct Sender {
	context: AudioStreamContext,
	keys_rx: SessionKeysReceiver,
	socket: UdpSocket,
	/// The address that launched the session: pings from anywhere else are ignored.
	client_ip: IpAddr,
	/// Where the client's latest ping came from. Audio waits for the first.
	client: Option<SocketAddr>,
	encoder: opus::Encoder,
	packetizer: Packetizer,
	/// Captured samples not encoded yet, interleaved.
	samples: Vec<f32>,
	/// Frames per buffer PipeWire delivered last, for logging changes.
	quantum: usize,
}

impl Sender {
	fn process(&mut self, data: &[u8]) {
		let frames = data.len() / 4 / CHANNELS;
		if frames != self.quantum {
			self.quantum = frames;
			tracing::info!(
				"Capturing the default sink in buffers of {frames} frames ({:.1} ms).",
				frames as f64 * 1000.0 / f64::from(SAMPLE_RATE)
			);
		}
		let mut buffer = [0u8; 64];
		for _ in 0..MAX_PINGS_PER_BUFFER {
			match self.socket.recv_from(&mut buffer) {
				Ok((_, address)) if address.ip().to_canonical() == self.client_ip => self.client = Some(address),
				Ok((_, address)) => tracing::debug!("Ignoring an audio datagram from {address}"),
				Err(_) => break,
			}
		}
		let Some(client) = self.client else {
			return;
		};
		self.samples
			.extend(data.chunks_exact(4).map(|s| f32::from_le_bytes(s.try_into().unwrap())));

		let frame = (SAMPLE_RATE / 1000 * self.context.packet_duration_ms) as usize * CHANNELS;
		let keys = self.keys_rx.borrow();
		let mut encoded = [0u8; 1400];
		let mut packets = Vec::new();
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
			let payload = if self.context.encrypt {
				// The IV is the key ID plus the packet's sequence number, big endian.
				let mut iv = [0u8; 16];
				let id = (keys.remote_input_key_id as u32).wrapping_add(u32::from(self.packetizer.sequence));
				iv[..4].copy_from_slice(&id.to_be_bytes());
				match encrypt_cbc(&encoded[..length], &keys.remote_input_key, &iv) {
					Ok(payload) => payload,
					Err(e) => {
						tracing::warn!("Failed to encrypt audio: {e}");
						continue;
					},
				}
			} else {
				encoded[..length].to_vec()
			};
			self.packetizer.push(payload, &mut packets);
		}
		self.samples.drain(..start);
		for packet in packets {
			if let Err(e) = self.socket.send_to(&packet, client) {
				tracing::debug!("Failed to send audio: {e}");
			}
		}
	}
}

fn run(
	context: AudioStreamContext,
	keys_rx: SessionKeysReceiver,
	socket: UdpSocket,
	client_ip: IpAddr,
	commands: pw::channel::Receiver<()>,
) -> Result<(), String> {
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
	let mut encoder = opus::Encoder::new(SAMPLE_RATE, opus::Channels::Stereo, opus::Application::LowDelay)
		.map_err(|e| format!("Failed to create the Opus encoder: {e}"))?;
	// Moonlight's FEC needs packets of one size.
	encoder.set_vbr(false).map_err(|e| e.to_string())?;
	encoder
		.set_bitrate(opus::Bitrate::Bits(BITRATE as i32))
		.map_err(|e| e.to_string())?;
	let sender = Sender {
		packetizer: Packetizer::new(context.packet_duration_ms),
		context,
		keys_rx,
		socket,
		client_ip: client_ip.to_canonical(),
		client: None,
		encoder,
		samples: Vec::new(),
		quantum: 0,
	};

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
	let _listener = stream
		.add_local_listener_with_user_data(sender)
		.state_changed({
			let main_loop = main_loop.clone();
			move |_, _, _, state| match state {
				pw::stream::StreamState::Error(e) => {
					tracing::error!("PipeWire audio stream failed: {e}");
					main_loop.quit();
				},
				state => tracing::debug!("PipeWire audio stream: {state:?}"),
			}
		})
		.process(|stream, sender| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
			if let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset + size)) {
				sender.process(bytes);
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
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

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
