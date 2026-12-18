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

pub(super) struct StreamEncoder {
	encoder: Encoder,
	max_bitrate: u32,
	refine_bitrate: u32,
	current_bitrate: u32,
}

impl StreamEncoder {
	/// An encoder for the client's stream, with the settings for low latency.
	pub fn new(context: &VideoContext, ctx: &VideoStreamContext, native: bool) -> Result<Self, String> {
		let max_bitrate = (ctx.bitrate as u64).clamp(1, u32::MAX as u64) as u32;
		// Allow spaced static refinement repeats on native streams up to 2x ceiling (max 32 Mbps).
		let refine_bitrate = max_bitrate.max(32_000_000.min(max_bitrate.saturating_mul(1 + u32::from(native))));
		let config = match ctx.video_format {
			VideoFormat::H264 => EncodeConfig::h264(ctx.width, ctx.height),
			VideoFormat::Hevc => EncodeConfig::h265(ctx.width, ctx.height),
			VideoFormat::Av1 => EncodeConfig::av1(ctx.width, ctx.height),
		}
		// On NVIDIA, LowLatency substantially overshoots the target at low bitrates.
		.with_encoder_tuning_mode(EncoderTuningMode::UltraLowLatency)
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
		// Keep the rate-control buffer to one frame interval.
		.with_rate_control(RateControl::Cbr {
			bitrate: refine_bitrate,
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
			.map(|encoder| Self {
				encoder,
				max_bitrate,
				refine_bitrate,
				current_bitrate: refine_bitrate,
			})
			.map_err(|e| format!("Failed to create the {:?} encoder: {e}", ctx.video_format))
	}

	/// Update CBR bitrate in-session without forcing an IDR, clamped to normal or refine ceiling.
	pub fn set_bitrate(&mut self, bitrate: u32, refine: bool) {
		let ceiling = if refine { self.refine_bitrate } else { self.max_bitrate };
		let br = bitrate.clamp(1, ceiling);
		let min_step = (self.current_bitrate / 20).max(50_000);
		if br == self.current_bitrate
			|| (self.current_bitrate <= ceiling && br != ceiling && br.abs_diff(self.current_bitrate) < min_step)
		{
			return;
		}
		if let Err(e) = self.encoder.set_rate_control(RateControl::Cbr { bitrate: br }) {
			tracing::warn!("Failed to update encoder bitrate to {br}: {e}");
		} else {
			let (from, to) = (self.current_bitrate / 1000, br / 1000);
			tracing::debug!("Updated encoder CBR target: {from} -> {to} kbps");
			self.current_bitrate = br;
		}
	}

	pub fn current_bitrate(&self) -> u32 {
		self.current_bitrate
	}

	/// The DRM format modifiers the encoder can import, the ones it reads with no copy first.
	pub fn modifiers(&self) -> Result<Vec<u64>, String> {
		let format = self.encoder.dmabuf_format().map_err(|e| e.to_string())?;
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
		self.encoder.import(&dmabuf).map_err(|e| e.to_string())
	}

	/// Encode a frame.
	pub fn submit(&mut self, image: &DmaBufImage) -> Result<EncodeFuture, PixelForgeError> {
		self.encoder.submit(Frame::external(image))
	}

	/// Encode the last frame again, for a client that waits for a key or recovery frame.
	pub fn repeat(&mut self) -> Result<EncodeFuture, PixelForgeError> {
		self.encoder.repeat()
	}

	/// Make the next frame a key frame.
	pub fn request_idr(&mut self) {
		self.encoder.request_idr();
	}

	/// Stop predicting from the frames from `first_lost_display_order`. False when the next frame
	/// must be a key frame instead.
	pub fn invalidate_reference_frames(&mut self, first_lost_display_order: u64) -> bool {
		self.encoder.invalidate_reference_frames(first_lost_display_order)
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
