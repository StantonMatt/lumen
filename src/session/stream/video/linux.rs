use super::{Native, pipeline};
use async_shutdown::ShutdownManager;
use pipewire as pw;
use tokio::sync::watch;

use crate::session::manager::SessionShutdownReason;

pub(crate) use pipeline::Command;

/// How long ago a lost frame can be and still be recovered by reference invalidation.
const INVALIDATION_WINDOW_MS: u32 = 150;
const MIN_INVALIDATION_REFERENCES: u32 = 4;
pub(super) const MAX_REFERENCES: u32 = 16;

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

	/// The ceiling on a link that has shown that it carries far more than usual.
	pub fast_bitrate: usize,

	/// Maximum number of reference frames for the video encoder.
	pub max_reference_frames: u32,
}

/// Sends the running video pipeline what the client reports.
#[derive(Clone)]
pub(crate) struct VideoStreamHandle(pw::channel::Sender<Command>, watch::Sender<Option<[i32; 4]>>);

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

	/// The first packet of picture `latest` waited `queue` ms. A standstill held back those up to `held`.
	pub fn learn(&self, latest: u32, queue: u32, held: u32) {
		let _ = self.0.send(Command::Learn(latest, queue, held));
	}

	/// Stop capturing and encoding, or start again with a new picture.
	pub fn pause(&self, paused: bool) {
		let _ = self.0.send(Command::Pause(paused));
	}

	/// Show a part of the output from now on, or all of it, starting with a keyframe of that size.
	pub fn show(&self, part: Option<[i32; 4]>) {
		self.1.send_replace(part);
		let _ = self.0.send(Command::Show);
	}

	/// End the stream.
	pub fn stop(&self) {
		let _ = self.0.send(Command::Stop);
	}
}

/// What the pictures show: a part of the output, or all of it.
#[derive(Clone, Copy, Default)]
pub(crate) struct View {
	/// x, y, width and height on the output.
	pub part: Option<[i32; 4]>,
	/// The same in pixels.
	pub pixels: [u16; 4],
	/// The number of the last picture before this view.
	pub before: u64,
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
	let (part, wanted) = watch::channel(None);
	let handle = VideoStreamHandle(commands_tx.clone(), part);
	let delay = stop
		.delay_shutdown_token()
		.map_err(|e| tracing::warn!("The session is stopping: {e:?}"))?;
	std::thread::Builder::new()
		.name("video-capture".to_string())
		.spawn(move || {
			let _stop_token = stop.trigger_shutdown_token(SessionShutdownReason::VideoStopped);
			if let Err(e) = pipeline::run(&output, context, destination, commands_tx, commands_rx, wanted, &stop) {
				tracing::error!("Video stream failed: {e}");
			}
			drop(delay);
		})
		.map_err(|e| tracing::error!("Failed to start the video thread: {e}"))?;
	Ok(handle)
}
