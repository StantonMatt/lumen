//! Audio: the default sink's monitor, captured through PipeWire and Opus-encoded into sequenced
//! QUIC datagrams.
//!
//! The capture stream follows whatever the default sink is and asks for no particular latency, so
//! it never changes the graph's quantum; it gets the sink's buffers at that quantum.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use async_shutdown::ShutdownManager;
use lumen_protocol::media::LATER;
use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::{Object, Pod};

use super::outputs::{self, Outputs};
use crate::native::try_send;
use crate::session::manager::SessionShutdownReason;

const SAMPLE_RATE: u32 = 48_000;
const PACKET_MS: u32 = 10;
const CHANNELS: usize = 2;
const BITRATE: usize = 96_000;
/// Each native packet also carries one sent at least two earlier, so a client that waits that much
/// longer can repair up to two consecutive losses. Packets kept for that: the largest distance, a
/// power of two so sequence numbers wrap evenly.
const COPIES: usize = 4;
/// Count at most this much lost sound, in samples per channel. After a longer gap clients start anew.
const MAX_LOST: i64 = SAMPLE_RATE as i64 / 2;
/// Native audio on the wire, 100 packets a second: the 3-byte header, two 120-byte CBR packets
/// and 4 bytes of code-3 framing, plus 87 bytes of QUIC, UDP and IP overhead.
pub(crate) const NATIVE_WIRE_BPS: usize = 100 * (3 + 2 * BITRATE / 800 + 4 + 87) * 8;

enum Command {
	Active(bool),
	Later(u16),
	Stop,
}

/// Switches the audio stream on and off, or ends it.
#[derive(Clone)]
pub(crate) struct AudioStreamHandle(pw::channel::Sender<Command>);

impl AudioStreamHandle {
	pub fn stop(&self) {
		let _ = self.0.send(Command::Stop);
	}

	pub fn pause(&self, paused: bool) {
		let _ = self.0.send(Command::Active(!paused));
	}

	/// Let video players here show their pictures this many ms later.
	pub fn later(&self, ms: u16) {
		let _ = self.0.send(Command::Later(ms));
	}
}

/// Send 10 ms of stereo Opus per QUIC datagram until stopped. A failure ends only the audio.
/// `picture` closes with the first captured picture, or at once if that takes a while.
pub(crate) fn start(
	connection: quinn::Connection,
	stop: ShutdownManager<SessionShutdownReason>,
	picture: mpsc::Receiver<()>,
) -> Result<AudioStreamHandle, ()> {
	let on_failure = connection.clone();
	let on_thread_failure = connection.clone();
	spawn(stop, move |commands| {
		let viewer = connection.clone();
		let mut native = Native::new(connection);
		Encoder::new()
			.and_then(|encoder| {
				capture(commands, viewer, encoder, picture, move |encoder, time, data| {
					native.skip(encoder.lost(time, data));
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

	/// Number on past packets whose sound was never captured. Clients then fill the gap, instead of
	/// playing everything after it that much later.
	fn skip(&mut self, packets: usize) {
		for _ in 0..packets {
			self.sent[usize::from(self.sequence) % COPIES].clear();
			self.sequence = self.sequence.wrapping_add(1);
		}
		self.lost += packets;
	}
}

impl Drop for Native {
	fn drop(&mut self) {
		tracing::info!(
			"Native audio summary: packets={} blocked={} lost={}",
			self.packets,
			self.blocked,
			self.lost
		);
	}
}

fn spawn(
	stop: ShutdownManager<SessionShutdownReason>,
	worker: impl FnOnce(pw::channel::Receiver<Command>) -> Result<(), String> + Send + 'static,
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

struct Encoder {
	encoder: opus::Encoder,
	frame: usize,
	/// Captured samples not encoded yet, interleaved.
	samples: Vec<f32>,
	/// Frames per buffer PipeWire delivered last, for logging changes.
	quantum: usize,
	/// When the last buffer's cycle began, in nanoseconds.
	began: Option<i64>,
	/// Lost samples not numbered yet, less than half a packet either way.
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
			began: None,
			owed: 0,
		})
	}

	/// How many packets are missing before `data`. It holds the sound since the last cycle began, up to
	/// `time`, when this one did. PipeWire skips the cycles that this thread is too late for, starts no new
	/// ones while the output stalls or changes, and drops the rest of a long buffer when cycles get shorter.
	fn lost(&mut self, time: i64, data: &[u8]) -> usize {
		let frames = (data.len() / 4 / CHANNELS) as i64;
		let length = frames * 1_000_000_000 / i64::from(SAMPLE_RATE);
		let gap = time - self.began.replace(time).unwrap_or(time - length) - length;
		let lost = gap.clamp(0, 1_000_000_000) * i64::from(SAMPLE_RATE) / 1_000_000_000;
		if lost < frames / 2 || lost > MAX_LOST {
			return 0;
		}
		// Sound from before the gap can't share a packet with what follows it.
		self.owed += (self.samples.len() / CHANNELS) as i64 + lost;
		self.samples.clear();
		let packet = (self.frame / CHANNELS) as i64;
		let packets = (self.owed + packet / 2) / packet;
		self.owed -= packets * packet;
		packets as usize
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

/// Whether any sound card is open for playback. Bluetooth is not listed there and counts as asleep.
fn card_open() -> bool {
	let inside = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
	inside("/proc/asound".into())
		.flat_map(inside)
		.filter(|pcm| pcm.to_string_lossy().ends_with('p'))
		.flat_map(inside)
		.any(|sub| std::fs::read_to_string(sub.join("status")).is_ok_and(|s| !s.starts_with("closed")))
}

fn capture(
	commands: pw::channel::Receiver<Command>,
	viewer: quinn::Connection,
	encoder: Encoder,
	picture: mpsc::Receiver<()>,
	mut process: impl FnMut(&mut Encoder, i64, &[u8]) -> Result<(), String> + 'static,
) -> Result<(), String> {
	let error = |e: pw::Error| format!("PipeWire: {e}");
	let (main_loop, core) = outputs::connect().map_err(error)?;
	let stream = pw::stream::StreamRc::new(
		core.clone(),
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
			// PipeWire 1.2 and later hand over each cycle's buffer within that cycle, so this is its time.
			let time = stream.time().map_or(0, |time| time.now());
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
			if let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset + size))
				&& let Err(e) = process(encoder, time, bytes)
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
	let format = outputs::pod(Object {
		type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
		id: ParamType::EnumFormat.as_raw(),
		properties: info.into(),
	});
	// PipeWire opens a sleeping sound card on its main thread. That takes about 150 ms, and the first
	// picture would wait behind it. Nothing is playing then, so let the picture go first, if one comes soon.
	if !card_open() {
		let _ = picture.recv_timeout(Duration::from_millis(250));
	}
	stream
		.connect(
			spa::utils::Direction::Input,
			None,
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut [Pod::from_bytes(&format).expect("serialized above")],
		)
		.map_err(error)?;

	let recorder = stream.clone();
	let (outputs, _listener) = Outputs::watch(&core, move || recorder.node_id()).map_err(error)?;
	let commands = commands.attach(main_loop.loop_(), {
		let (main_loop, stream, outputs) = (main_loop.clone(), stream.clone(), outputs.clone());
		let hears = Cell::new(true);
		move |command| match command {
			Command::Active(active) => {
				hears.set(active);
				let _ = stream.set_active(active);
				outputs.tell(0); // Until the next report.
			},
			Command::Later(ms) => {
				let told = outputs.tell(if hears.get() { ms } else { 0 });
				let _ = try_send(&viewer, [&[LATER][..], &told.to_be_bytes()].concat());
			},
			Command::Stop => main_loop.quit(),
		}
	});
	main_loop.run();
	drop(commands); // A last report must not undo this.
	outputs.tell(0);
	let _ = stream.disconnect();
	outputs::settle(&main_loop, &core);
	failure.take().map_or(Ok(()), Err)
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

	#[test]
	fn lost_capture_cycles_count_in_the_numbering() {
		const SECOND: i64 = 1_000_000_000;
		let mut encoder = Encoder::new().unwrap();
		// A buffer is as long as the cycle before it, plus this many milliseconds that it doesn't hold.
		let (mut time, mut elapsed, mut numbered) = (5 * SECOND, 0, 0);
		let mut buffer = |late: f64, frames: i64, counted: bool| {
			time += frames * SECOND / 48_000 + (late * 1e6) as i64;
			elapsed += frames + if counted { (late * 48.0) as i64 } else { 0 };
			let data = vec![0; frames as usize * CHANNELS * 4];
			let lost = encoder.lost(time, &data);
			numbered += lost as i64;
			let count = |_: &[u8]| {
				numbered += 1;
				Ok(())
			};
			encoder.encode(&data, count).unwrap();
			// The numbers follow the clock to within half a packet, besides what waits for a full one.
			let waiting = encoder.samples.len() as i64 / 2;
			assert!(
				(elapsed - 480 * numbered - waiting).abs() <= 256,
				"{elapsed} {numbered} {waiting}"
			);
			lost
		};
		// In time, early or late by a little, and blocks that grow.
		for (late, frames) in [
			(0.0, 1024),
			(3.0, 1024),
			(-3.0, 1024),
			(0.0, 256),
			(0.0, 512),
			(0.0, 2048),
		] {
			assert_eq!(buffer(late, frames, false), 0, "{late} {frames}");
		}
		// The rest of a long block before shorter ones, one, two and nineteen lost blocks, small ones,
		// and an output that takes 300 ms to change.
		for (late, frames) in [
			(21.34, 1024),
			(21.34, 1024),
			(42.67, 1024),
			(405.4, 1024),
			(5.34, 256),
			(16.0, 256),
			(300.0, 1024),
		] {
			buffer(late, frames, true);
			assert_eq!(buffer(0.0, frames, false), 0);
		}
		// A clock that jumps, a time that can't be read, or a longer silence never move the numbers.
		for late in [600.0, 3_600_000.0, -40.0, -3_600_000.0] {
			assert_eq!(buffer(late, 1024, false), 0, "{late}");
			assert_eq!(buffer(0.0, 1024, false), 0);
		}
	}
}
