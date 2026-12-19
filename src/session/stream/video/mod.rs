use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use async_shutdown::ShutdownManager;
use pipewire as pw;

use crate::session::manager::SessionShutdownReason;

mod pipeline;

pub(crate) use pipeline::Command;

/// How long ago a lost frame can be and still be recovered by reference invalidation.
const INVALIDATION_WINDOW_MS: u32 = 150;
const MIN_INVALIDATION_REFERENCES: u32 = 4;
const MAX_REFERENCES: u32 = 16;

/// Reference frames held so invalidation can reach back to a frame before a loss.
pub(crate) fn reference_frames(fps: u32) -> u32 {
	(fps * INVALIDATION_WINDOW_MS)
		.div_ceil(1000)
		.clamp(MIN_INVALIDATION_REFERENCES, MAX_REFERENCES)
}

/// Parameters for a native HEVC SDR 4:2:0 video stream.
#[derive(Clone, Debug)]
pub struct VideoStreamContext {
	/// Width of the video stream in pixels.
	pub width: u32,

	/// Height of the video stream in pixels.
	pub height: u32,

	/// Frames per second of the video stream.
	pub fps: u32,

	/// Total stream bitrate ceiling in bits per second.
	pub configured_bitrate: usize,

	/// Target bitrate for the video stream in bits per second.
	pub bitrate: usize,

	/// Maximum number of reference frames for the video encoder.
	pub max_reference_frames: u32,
}

/// Sends the running video pipeline what the client reports.
#[derive(Clone)]
pub(crate) struct VideoStreamHandle(pw::channel::Sender<Command>);

impl VideoStreamHandle {
	/// Request reference frame invalidation for the inclusive client frame-index
	/// range `[first, last]` the client reported it could not decode.
	///
	/// The encoder drops the affected references and recovers by predicting from
	/// a surviving reference where possible, falling back to an IDR only when no
	/// reference survives — much cheaper than always re-sending a keyframe.
	pub fn invalidate_reference_frames(&self, first: u32, last: u32) {
		let _ = self.0.send(Command::Invalidate(first, last));
	}

	pub fn report_path(&self, rtt: u32, forward_queue: u32, fec: bool) {
		let _ = self.0.send(Command::Path(rtt, forward_queue, fec));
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
	pub audio: bool,
	pub datagram_capacity: usize,
}

/// Start capturing `output`, encoding and sending to the client, on threads of their
/// own. Triggers `stop` when they end, and holds it open until they have.
pub(crate) fn start(
	output: String,
	context: VideoStreamContext,
	destination: Native,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<VideoStreamHandle, ()> {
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
	fn reference_frames_hold_the_invalidation_window() {
		assert_eq!(reference_frames(24), 4);
		assert_eq!(reference_frames(60), 9);
		assert_eq!(reference_frames(120), 16);
	}
}
