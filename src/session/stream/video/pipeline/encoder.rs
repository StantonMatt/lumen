//! The pipeline's encoder, pixelforge's Vulkan Video [`Encoder`].
//!
//! The pipeline uses only the calls here, so another backend (NVENC) can take its place.

use std::os::fd::BorrowedFd;
use std::time::Duration;

use pixelforge::{
	ChromaFormat, ColorRange, ColorSpec, DmaBuf, DmaBufImage, DmaBufPlane, EncodeConfig, EncodeFuture, Encoder,
	EncoderTuningMode, Frame, PixelForgeError, RateControl, RgbFormat, RgbSource, Source, StreamColor, VideoContext,
};

use crate::capture::Buffer;
use crate::session::stream::video::VideoStreamContext;

pub(super) struct StreamEncoder {
	encoder: Encoder,
	rates: Rates,
	current_bitrate: u32,
}

/// The highest rates in bits per second: for ordinary pictures, for sharpening, and for both on a fast link.
#[derive(Clone, Copy)]
struct Rates {
	normal: u32,
	refine: u32,
	fast: u32,
}

impl Rates {
	fn new(normal: usize, fast: usize) -> Self {
		let normal = (normal as u64).clamp(1, u32::MAX as u64) as u32;
		Self {
			normal,
			// Allow spaced static refinement repeats on native streams up to 2x ceiling (max 32 Mbps).
			refine: normal.max(32_000_000.min(normal.saturating_mul(2))),
			// Headers take a share of the link's rate.
			fast: (fast as u64 * 9 / 10).min(u32::MAX as u64) as u32,
		}
	}

	/// The encoder refuses more than it was made with. It gets its real rate before the first picture.
	fn made_with(&self) -> u32 {
		self.refine.max(self.fast)
	}

	/// The rate to set for `wanted`, if it differs enough from the `current` one.
	fn next(&self, current: u32, wanted: u32, refine: bool) -> Option<u32> {
		let ceiling = if refine { self.refine } else { self.normal };
		let rate = wanted.clamp(1, ceiling.max(self.fast));
		let min_step = (current / 20).max(50_000);
		let close = (current <= ceiling || rate > ceiling) && rate != ceiling && rate.abs_diff(current) < min_step;
		(rate != current && !close).then_some(rate)
	}
}

impl StreamEncoder {
	/// An encoder for the client's stream, with the settings for low latency.
	pub fn new(context: &VideoContext, ctx: &VideoStreamContext) -> Result<Self, String> {
		let rates = Rates::new(ctx.bitrate, ctx.fast_bitrate);
		let config = EncodeConfig::h265(ctx.width, ctx.height)
			// On NVIDIA, LowLatency substantially overshoots the target at low bitrates.
			.with_encoder_tuning_mode(EncoderTuningMode::UltraLowLatency)
			.with_chroma_format(ChromaFormat::Yuv420)
			.with_bit_depth(pixelforge::BitDepth::Eight)
			// KWin's frames: sRGB, 8 bits, BGRx or BGRA in memory.
			.with_source(Source::Rgb(RgbSource::new(RgbFormat::BGRx, ColorSpec::Srgb)))
			.with_color(StreamColor::Sdr {
				range: ColorRange::Limited,
			})
			// Keep the rate-control buffer to one frame interval.
			.with_rate_control(RateControl::Cbr {
				bitrate: rates.made_with(),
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
				rates,
				current_bitrate: rates.made_with(),
			})
			.map_err(|e| format!("Failed to create the HEVC encoder: {e}"))
	}

	/// Update CBR bitrate in-session without forcing an IDR, clamped to normal or refine ceiling, or on a fast link to its
	/// own. False if the encoder refuses it.
	pub fn set_bitrate(&mut self, bitrate: u32, refine: bool) -> bool {
		let Some(br) = self.rates.next(self.current_bitrate, bitrate, refine) else {
			return true;
		};
		if let Err(e) = self.encoder.set_rate_control(RateControl::Cbr { bitrate: br }) {
			tracing::warn!("Failed to update encoder bitrate to {br}: {e}");
			return false;
		}
		let (from, to) = (self.current_bitrate / 1000, br / 1000);
		tracing::debug!("Updated encoder CBR target: {from} -> {to} kbps");
		self.current_bitrate = br;
		true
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
	pub fn submit(&mut self, frame: Frame<'_>) -> Result<EncodeFuture, PixelForgeError> {
		self.encoder.submit(frame)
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
	/// From the submit to the encoded frame.
	pub wall_latency: Duration,
}

/// The encoded frame, once it is.
pub(super) async fn resolve(future: EncodeFuture) -> Result<EncodedPacket, PixelForgeError> {
	let packet = future.await?;
	Ok(EncodedPacket {
		key_frame: packet.is_key_frame(),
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

#[cfg(test)]
mod tests {
	use super::Rates;

	#[test]
	fn the_encoder_is_made_for_every_rate_it_can_get() {
		let asked = [
			0,
			1,
			2_200_000,
			4_400_000,
			15_900_000,
			16_000_000,
			31_900_000,
			32_000_000,
			60_000_000,
			80_000_000,
			u32::MAX,
		];
		// The configured ceiling of the link: ordinary pictures get four fifths of it, but at most 16 Mbps.
		for ceiling in [500_000, 4_000_000, 20_000_000, 40_000_000, 100_000_000] {
			let rates = Rates::new(ceiling.min(20_000_000) * 4 / 5, ceiling);
			let mut current = rates.made_with();
			for (n, wanted) in asked
				.iter()
				.flat_map(|a| asked.iter().map(move |b| [*a, *b]))
				.flatten()
				.enumerate()
			{
				current = rates.next(current, wanted, n % 3 == 0).unwrap_or(current);
				assert!(current <= rates.made_with(), "{ceiling}: {wanted}");
			}
			// A fast link's pictures really get their rate: four fifths of the link, less a fifth for headers.
			let most = (ceiling * 4 / 5) as u32;
			assert_eq!(rates.next(1, most, false), Some(most), "{ceiling}");
		}
	}

	#[test]
	fn without_a_fast_link_the_rates_stay_as_they_were() {
		let (then, now) = (Rates::new(16_000_000, 0), Rates::new(16_000_000, 100_000_000));
		// Whatever the usual rate control asks for.
		let asked = [
			352_000, 2_200_000, 4_300_000, 4_400_000, 10_560_000, 15_900_000, 16_000_000,
		];
		for refine in [false, true] {
			for current in asked.into_iter().chain([32_000_000]) {
				for wanted in asked.into_iter().chain(refine.then_some(32_000_000)) {
					assert_eq!(then.next(current, wanted, refine), now.next(current, wanted, refine));
				}
			}
		}
	}
}
