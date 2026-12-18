use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use async_shutdown::ShutdownManager;
use pipewire as pw;

use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;

mod gso_socket;
mod packetizer;
mod pipeline;
mod shard_batch;

pub(crate) use gso_socket::UdpGsoSocket;
pub(crate) use pipeline::Command;

/// Smallest accepted packet size. Lower values would leave almost no room for
/// payload after the 16-byte NV video header, so a lower cap is ignored and a
/// smaller client request is rejected.
const MIN_PACKET_SIZE: usize = 200;
/// Largest accepted packet size, so one stream packet fits an IPv6 UDP datagram:
/// 65_535 - 40 (IPv6) - 8 (UDP) - 16 (RTP header and padding) - 32 (encryption prefix). The
/// packetizer sizes its buffers from the client's value, so an unbounded request could
/// exhaust memory.
const MAX_PACKET_SIZE: usize = 65_439;

/// Whether a negotiated packet size is safe to packetize with.
pub(crate) fn valid_packet_size(size: usize) -> bool {
	(MIN_PACKET_SIZE..=MAX_PACKET_SIZE).contains(&size)
}

/// Clamp a client-requested video packet size to `max_packet_size`.
///
/// A client only asks for what it believes it can receive, so a request
/// smaller than the cap is honored; the cap only lowers oversized requests.
/// A cap of `0` disables the limit.
pub(crate) fn clamp_packet_size(max_packet_size: usize, requested: usize) -> usize {
	if max_packet_size == 0 {
		return requested;
	}
	if max_packet_size < MIN_PACKET_SIZE {
		tracing::warn!(
			"max_packet_size {max_packet_size} is below the minimum of {MIN_PACKET_SIZE}, ignoring the cap."
		);
		return requested;
	}
	requested.min(max_packet_size)
}

/// The video bitrate that keeps a stream within `configured` bits per second,
/// as Sunshine computes it from `x-ml-video.configuredBitrateKbps` in
/// `cmd_announce()` (src/rtsp.cpp): take off the FEC parity (unless over 80%),
/// then the audio bitrate (at most a fifth of what's left), then 500 kb/s for
/// packet headers and control traffic (at most a tenth). The caps stop a low
/// bitrate from leaving almost nothing for video.
pub fn video_bitrate_within(configured: usize, fec_percentage: u8, audio_bitrate: usize) -> usize {
	let mut bitrate = configured as u64;
	if fec_percentage <= 80 {
		bitrate = bitrate * (100 - u64::from(fec_percentage)) / 100;
	}
	bitrate -= (audio_bitrate as u64).min(bitrate / 5);
	bitrate -= 500_000.min(bitrate / 10);
	bitrate as usize
}

/// Average frames a keyframe burst spans, FEC included, for sizing the
/// socket's send buffer.
const KEYFRAME_BURST_FRAMES: usize = 8;

/// Send buffer size that fits a keyframe burst at `bitrate` (bits per second)
/// and `fps`.
fn keyframe_burst_bytes(bitrate: usize, fps: u32) -> usize {
	let fps = usize::try_from(fps.max(1)).unwrap_or(usize::MAX);
	bitrate / 8 / fps * KEYFRAME_BURST_FRAMES
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoFormat {
	#[default]
	H264,
	Hevc,
	Av1,
}

impl TryFrom<u32> for VideoFormat {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::H264),
			1 => Ok(Self::Hevc),
			2 => Ok(Self::Av1),
			_ => Err(()),
		}
	}
}

/// The video stream as the client asked for it in RTSP ANNOUNCE. Always SDR 4:2:0: lumen offers
/// clients nothing else.
#[derive(Clone, Debug, Default)]
pub struct VideoStreamContext {
	/// Width of the video stream in pixels.
	pub width: u32,

	/// Height of the video stream in pixels.
	pub height: u32,

	/// Frames per second of the video stream.
	pub fps: u32,

	/// Size of each encoded packet in bytes.
	pub packet_size: usize,

	/// Client-requested total stream bitrate ceiling in bits per second.
	pub configured_bitrate: usize,

	/// Target bitrate for the video stream in bits per second.
	pub bitrate: usize,

	/// Minimum number of FEC packets to include for each frame.
	pub minimum_fec_packets: u32,

	/// Parity packets per frame, as a percentage of its data packets.
	pub fec_percentage: u8,

	/// Whether to apply QoS markings to video stream packets.
	pub qos: bool,

	/// Video format to use for encoding the stream.
	pub video_format: VideoFormat,

	/// Maximum number of reference frames for the video encoder.
	pub max_reference_frames: u32,

	/// Whether the client asked for full-range (0-255) rather than
	/// limited-range (16-235) luma.
	pub full_range: bool,

	/// Whether the client has enabled video encryption.
	pub encrypt_video: bool,
}

/// Sends the running video pipeline what the client asks for.
#[derive(Clone)]
pub(crate) struct VideoStreamHandle(pw::channel::Sender<Command>);

impl VideoStreamHandle {
	/// Request an IDR (key) frame from the encoder.
	pub fn request_idr_frame(&self) {
		let _ = self.0.send(Command::Idr { client: true });
	}

	/// Request reference frame invalidation for the inclusive client frame-index
	/// range `[first, last]` the client reported it could not decode.
	///
	/// The encoder drops the affected references and recovers by predicting from
	/// a surviving reference where possible, falling back to an IDR only when no
	/// reference survives — much cheaper than always re-sending a keyframe.
	pub fn invalidate_reference_frames(&self, first: u32, last: u32) {
		let _ = self.0.send(Command::Invalidate(first, last));
	}

	/// Forward the connected ENet peer’s estimated and smoothed RTT in milliseconds.
	pub fn report_rtt(&self, sample_ms: Option<u32>, smoothed_ms: u32) {
		let _ = self.0.send(Command::Rtt(sample_ms, smoothed_ms));
	}

	pub fn report_path(&self, rtt: u32, forward_queue: u32) {
		let _ = self.0.send(Command::Path(rtt, forward_queue));
	}

	/// End the stream.
	pub fn stop(&self) {
		let _ = self.0.send(Command::Stop);
	}
}

/// Session-local counters shared by the capture, sender and logging tasks.
#[derive(Default)]
pub(crate) struct NativeTelemetry {
	pub captured: AtomicU64,
	pub coalesced: AtomicU64,
	pub encoded: AtomicU64,
	pub sent: AtomicU64,
	pub keyframes: AtomicU64,
	pub invalidations: AtomicU64,
	pub timeouts: AtomicU64,
	pub payload: AtomicU64,
	pub target: AtomicU64,
	pub peak_target: AtomicU64,
	pub estimated_video: AtomicU64,
	pub encoder: AtomicU64,
	pub queue_ms: AtomicU64,
}

impl NativeTelemetry {
	pub fn counts(&self) -> [u64; 8] {
		[
			&self.captured,
			&self.coalesced,
			&self.encoded,
			&self.sent,
			&self.keyframes,
			&self.invalidations,
			&self.timeouts,
			&self.payload,
		]
		.map(|n| n.load(Ordering::Relaxed))
	}

	fn sync_rate(&self, (target, estimated, queue_ms): (u64, u64, u32)) {
		self.target.store(target, Ordering::Relaxed);
		self.peak_target.fetch_max(target, Ordering::Relaxed);
		self.estimated_video.store(estimated, Ordering::Relaxed);
		self.queue_ms.store(u64::from(queue_ms), Ordering::Relaxed);
	}
}

pub(crate) struct Native {
	pub cursor: Option<tokio::sync::watch::Sender<Option<crate::capture::Cursor>>>,
	pub connection: quinn::Connection,
	pub decoded: Arc<AtomicU32>,
	pub sent: Arc<AtomicU32>,
	pub telemetry: Arc<NativeTelemetry>,
	pub runtime: tokio::runtime::Handle,
	/// With audio, the connection's datagram queue's free space when empty: pictures leave audio room.
	pub audio: Option<usize>,
}

pub(crate) enum Destination {
	Moonlight(SessionKeysReceiver, UdpGsoSocket),
	Native(Native),
}

/// Start capturing `output`, encoding and sending to the client on `socket`, on threads of their
/// own. Triggers `stop` when they end, and holds it open until they have.
pub(crate) fn start(
	output: String,
	context: VideoStreamContext,
	destination: Destination,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<VideoStreamHandle, ()> {
	if let Destination::Moonlight(_, socket) = &destination {
		if context.qos {
			let _ = socket.set_tos_v4(160);
		}
		// Room for a keyframe burst, which is several times the average frame.
		socket.grow_send_buffer(keyframe_burst_bytes(context.bitrate, context.fps));
	}

	let (commands_tx, commands_rx) = pw::channel::channel();
	let handle = VideoStreamHandle(commands_tx.clone());
	let delay = stop
		.delay_shutdown_token()
		.map_err(|e| tracing::warn!("The session is stopping: {e:?}"))?;
	std::thread::Builder::new()
		.name("video-capture".to_string())
		.spawn(move || {
			let _stop_token = stop.trigger_shutdown_token(SessionShutdownReason::VideoStopped);
			if let Err(e) = pipeline::run(&output, context, destination, commands_tx, commands_rx, &stop) {
				tracing::error!("Video stream failed: {e}");
			}
			drop(delay);
		})
		.map_err(|e| tracing::error!("Failed to start the video thread: {e}"))?;
	Ok(handle)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn keyframe_burst_scales_with_frame_size() {
		// 80 Mbps at 60 fps: ~166 KB average frames.
		assert_eq!(keyframe_burst_bytes(80_000_000, 60), 166_666 * KEYFRAME_BURST_FRAMES);
		// Doubling the frame rate halves the frames, and the burst.
		assert_eq!(keyframe_burst_bytes(80_000_000, 120), 83_333 * KEYFRAME_BURST_FRAMES);
		// A zero frame rate doesn't divide by zero.
		assert_eq!(keyframe_burst_bytes(8_000, 0), 1_000 * KEYFRAME_BURST_FRAMES);
	}

	#[test]
	fn video_bitrate_leaves_room_for_fec_audio_and_overhead() {
		// Sunshine's numbers for 20 Mb/s, 20% FEC and high-quality stereo.
		assert_eq!(video_bitrate_within(20_000_000, 20, 512_000), 14_988_000);
		// At a low bitrate the caps keep most of it for video.
		assert_eq!(video_bitrate_within(1_000_000, 20, 512_000), 576_000);
		// FEC over 80% isn't taken off.
		assert_eq!(video_bitrate_within(20_000_000, 90, 512_000), 18_988_000);
		// The largest bitrate a client can ask for doesn't overflow.
		let largest = u32::MAX as usize;
		assert!(video_bitrate_within(largest, 0, 0) < largest);
	}

	#[test]
	fn rejects_out_of_range_packet_sizes() {
		assert!(!valid_packet_size(0));
		assert!(!valid_packet_size(MIN_PACKET_SIZE - 1));
		assert!(valid_packet_size(MIN_PACKET_SIZE));
		assert!(valid_packet_size(1392));
		assert!(valid_packet_size(MAX_PACKET_SIZE));
		assert!(!valid_packet_size(MAX_PACKET_SIZE + 1));
	}

	#[test]
	fn packet_size_cap() {
		assert_eq!(clamp_packet_size(0, 1392), 1392);
		assert_eq!(clamp_packet_size(1200, 1024), 1024);
		assert_eq!(clamp_packet_size(1200, 1392), 1200);
		assert_eq!(clamp_packet_size(50, 1392), 1392);
	}
}
