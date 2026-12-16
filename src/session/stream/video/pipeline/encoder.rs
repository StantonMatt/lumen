//! The pipeline's encoder, pixelforge's Vulkan Video [`Encoder`].
//!
//! The pipeline uses only the calls here, so another backend (NVENC) can take its place.

use std::os::fd::BorrowedFd;
use std::time::Duration;

use pixelforge::{
	ChromaFormat, Codec, ColorRange, ColorSpec, DmaBuf, DmaBufImage, DmaBufPlane, EncodeConfig, EncodeFuture, Encoder,
	EncoderTuningMode, Frame, PixelForgeError, RateControl, RgbFormat, RgbSource, Source, StreamColor, VideoContext,
};

use crate::capture::Buffer;
use crate::session::stream::video::{VideoFormat, VideoStreamContext};

pub(super) struct StreamEncoder(Encoder);

impl StreamEncoder {
	/// An encoder for the client's stream, with the settings for low latency.
	pub fn new(context: &VideoContext, ctx: &VideoStreamContext) -> Result<Self, String> {
		let config = match ctx.video_format {
			VideoFormat::H264 => EncodeConfig::h264(ctx.width, ctx.height),
			VideoFormat::Hevc => EncodeConfig::h265(ctx.width, ctx.height),
			VideoFormat::Av1 => EncodeConfig::av1(ctx.width, ctx.height),
		}
		.with_encoder_tuning_mode(EncoderTuningMode::LowLatency)
		.with_chroma_format(ChromaFormat::Yuv420)
		.with_bit_depth(pixelforge::BitDepth::Eight)
		// KWin's frames: sRGB, 8 bits, BGRx or BGRA in memory.
		.with_source(Source::Rgb(RgbSource::new(RgbFormat::BGRx, ColorSpec::Srgb)))
		.with_color(StreamColor::Sdr {
			range: if ctx.full_range {
				ColorRange::Full
			} else {
				ColorRange::Limited
			},
		})
		// The 1-frame VBV below caps every frame.
		.with_rate_control(RateControl::Cbr {
			bitrate: ctx.bitrate as u32,
		})
		.with_frame_rate(ctx.fps, 1)
		.with_gop_size(0) // Infinite GOP, we'll request IDR frames manually
		.with_max_reference_frames(ctx.max_reference_frames)
		// Each reference predicted from costs encode time; invalidation recovers from the whole
		// window either way.
		.with_active_reference_frames(1)
		.with_virtual_buffer_size_ms(1000 / ctx.fps)
		.with_initial_virtual_buffer_size_ms(0);
		Encoder::new(context.clone(), config)
			.map(Self)
			.map_err(|e| format!("Failed to create the {:?} encoder: {e}", ctx.video_format))
	}

	/// The DRM format modifiers the encoder can import, the ones it reads with no copy first.
	pub fn modifiers(&self) -> Result<Vec<u64>, String> {
		let format = self.0.dmabuf_format().map_err(|e| e.to_string())?;
		let mut modifiers: Vec<_> = format.modifiers.iter().filter(|m| m.importable).collect();
		modifiers.sort_by_key(|m| !m.zero_copy);
		Ok(modifiers.iter().map(|m| m.modifier).collect())
	}

	/// Make a captured buffer readable by the encoder. Done once per buffer.
	pub fn import(&self, buffer: &Buffer) -> Result<DmaBufImage, String> {
		// SAFETY: the buffer's fd stays open while the frame is handled.
		let fd = unsafe { BorrowedFd::borrow_raw(buffer.fd) }
			.try_clone_to_owned()
			.map_err(|e| e.to_string())?;
		let dmabuf = DmaBuf {
			fd,
			width: buffer.width,
			height: buffer.height,
			format: buffer.format,
			modifier: buffer.modifier,
			planes: buffer
				.planes
				.iter()
				.map(|&(offset, stride)| DmaBufPlane { offset, stride })
				.collect(),
		};
		self.0.import(&dmabuf).map_err(|e| e.to_string())
	}

	/// Encode a frame.
	pub fn submit(&mut self, image: &DmaBufImage) -> Result<EncodeFuture, PixelForgeError> {
		self.0.submit(Frame::external(image))
	}

	/// Encode the last frame again, for a client that waits for a key or recovery frame.
	pub fn repeat(&mut self) -> Result<EncodeFuture, PixelForgeError> {
		self.0.repeat()
	}

	/// Make the next frame a key frame.
	pub fn request_idr(&mut self) {
		self.0.request_idr();
	}

	/// Stop predicting from the frames from `first_lost_display_order`. False when the next frame
	/// must be a key frame instead.
	pub fn invalidate_reference_frames(&mut self, first_lost_display_order: u64) -> bool {
		self.0.invalidate_reference_frames(first_lost_display_order)
	}
}

/// An encoded frame.
pub(super) struct EncodedPacket {
	pub data: Vec<u8>,
	pub key_frame: bool,
	pub recovery_frame: bool,
	/// From the submit to the encoded frame.
	pub wall_latency: Duration,
}

/// The encoded frame, once it is.
pub(super) async fn resolve(future: EncodeFuture) -> Result<EncodedPacket, PixelForgeError> {
	let packet = future.await?;
	Ok(EncodedPacket {
		key_frame: packet.is_key_frame(),
		recovery_frame: packet.is_recovery_frame,
		wall_latency: Duration::from_nanos(packet.stats.wall_latency_ns),
		data: packet.data,
	})
}

/// Wait on the CPU until every frame submitted so far is done reading `image`.
pub(super) fn wait_released(context: &VideoContext, image: &DmaBufImage) -> Result<(), String> {
	let points = image.released();
	if points.is_empty() {
		return Ok(());
	}
	let semaphores: Vec<_> = points.iter().map(|p| p.semaphore).collect();
	let values: Vec<_> = points.iter().map(|p| p.value).collect();
	let info = ash::vk::SemaphoreWaitInfo::default()
		.semaphores(&semaphores)
		.values(&values);
	// SAFETY: the semaphores are the encoder's, which outlives this call.
	unsafe { context.device().wait_semaphores(&info, 1_000_000_000) }
		.map_err(|e| format!("Waiting for the encoder to read a frame failed: {e}"))
}

/// pixelforge's codec for a stream.
pub(super) fn codec(format: VideoFormat) -> Codec {
	match format {
		VideoFormat::H264 => Codec::H264,
		VideoFormat::Hevc => Codec::H265,
		VideoFormat::Av1 => Codec::AV1,
	}
}
