use std::rc::Rc;
use std::sync::{Arc, Mutex};

use super::{Config, Sink, io};
use crate::session::{
	manager::SessionShutdownReason,
	stream::{audio, video},
};
use async_shutdown::ShutdownManager;

pub(super) type Open = unsafe extern "C" fn(*mut std::ffi::c_void, *const Media, *const u8, usize);
type Stop = ShutdownManager<SessionShutdownReason>;

pub struct Media {
	video: video::Sender,
	audio: Mutex<audio::Sender>,
	stop: Stop,
}

#[derive(Default)]
pub(crate) struct Streams(Option<Rc<Sink>>);

impl Streams {
	pub fn start(
		&mut self,
		config: &Config,
		node: &str,
		dest: video::Native,
		stop: &Stop,
	) -> io::Result<(Arc<Media>, Option<Injector>)> {
		let audio = audio::Sender::new(dest.connection.clone()).map_err(io::Error::other)?;
		let media = Arc::new(Media {
			video: video::Sender::new(dest),
			audio: Mutex::new(audio),
			stop: stop.clone(),
		});
		self.0 = Some(config.sink.clone());
		// The app takes one reference. An old callback can address only its original session.
		unsafe {
			(config.open)(
				config.sink.context,
				Arc::into_raw(media.clone()),
				node.as_ptr(),
				node.len(),
			)
		};
		Ok((media.clone(), Some(Injector(config.sink.clone(), 0, media))))
	}

	pub fn stop(self) {
		if let Some(sink) = self.0 {
			sink.emit(8, 0, &[]);
		}
	}
}

pub(crate) struct Injector(Rc<Sink>, i32, Arc<Media>);
impl Injector {
	pub fn native(&mut self, kind: u8, a: u16, b: u16, c: u16) {
		if kind != 5 && (self.2.stop.is_shutdown_triggered() || !self.2.video.started()) {
			return;
		}
		let args = [a.to_be_bytes(), b.to_be_bytes(), c.to_be_bytes()];
		self.1 = self.0.emit(9, kind.into(), args.as_flattened());
	}
	pub fn holding(&self) -> bool {
		self.1 & 1 != 0
	}
	pub fn dragging(&self) -> bool {
		self.1 & 2 != 0
	}
}

impl Drop for Injector {
	fn drop(&mut self) {
		self.native(5, 0, 0, 0);
	}
}

impl Media {
	pub fn report_path(&self, rtt: u32, queue: u32, fec: bool) {
		self.video.report_path(rtt, queue, fec);
	}
	pub fn invalidate_reference_frames(&self, first: u32, last: u32) {
		self.video.loss(first, last);
	}
}

/// # Safety
/// The app must hold the session reference, even when the desktop is still.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_refresh(media: &Media, check_ack: bool) -> bool {
	!media.stop.is_shutdown_triggered() && media.video.needs_key(check_ack)
}

/// # Safety
/// Use one live session on the serial video queue. Zero means stopped. The high bit requests a keyframe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_budget(media: &Media) -> u32 {
	if media.stop.is_shutdown_triggered() {
		return 0;
	}
	media.video.budget()
}

/// # Safety
/// Submit in display order on the serial sender queue. Bytes must remain readable for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_packet(media: &Media, data: *const u8, n: usize, key: bool) -> bool {
	let Ok(_delay) = media.stop.delay_shutdown_token() else {
		return false;
	};
	let picture = unsafe { std::slice::from_raw_parts(data, n) };
	if !media.video.send(picture, key) {
		let _ = media.stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
		return false;
	}
	true
}

/// # Safety
/// Pass interleaved stereo 48 kHz Float32 on one audio queue for a live session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_audio_packet(media: &Media, data: *const f32, frames: usize) {
	let Ok(_delay) = media.stop.delay_shutdown_token() else {
		return;
	};
	let samples = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), frames * 8) };
	media.audio.lock().unwrap().send(samples);
}

/// # Safety
/// Valid as long as the app holds the reference supplied at open.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_media_end(media: &Media, by_user: bool) {
	let _ = media.stop.trigger_shutdown(if by_user {
		SessionShutdownReason::UserStopped
	} else {
		SessionShutdownReason::VideoStopped
	});
}

/// # Safety
/// Release the app's reference exactly once, after the last callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_media_release(media: *const Media) {
	drop(unsafe { Arc::from_raw(media) });
}
