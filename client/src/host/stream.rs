use std::rc::Rc;
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicU32, Ordering},
};
use std::time::Duration;

use super::{Config, Sink, io, tailnet};
use crate::session::{
	manager::SessionShutdownReason,
	stream::{audio, video},
};
use async_shutdown::ShutdownManager;
#[cfg(target_os = "macos")]
use {lumen_protocol::part::Part, tokio::sync::watch};

pub(super) type Open = unsafe extern "C" fn(*mut std::ffi::c_void, *const Media, *const u8, usize);
pub(super) type Stop = ShutdownManager<SessionShutdownReason>;

pub struct Media {
	video: video::Sender,
	audio: Mutex<audio::Sender>,
	stop: Stop,
	wish: AtomicU32,
	/// What the pictures show: x, y, width and height, in pixels of the size that the viewer was told.
	#[cfg(target_os = "macos")]
	pub view: watch::Sender<Part>,
	#[cfg(target_os = "macos")]
	pub whole: Part,
}

#[derive(Default)]
pub(crate) struct Streams(Option<Rc<Sink>>);

impl Streams {
	pub fn start(
		&mut self,
		config: &Config,
		input: bool,
		node: &str,
		dest: video::Native,
		stop: &Stop,
	) -> io::Result<(Arc<Media>, Option<Injector>)> {
		let audio = audio::Sender::new(dest.connection.clone()).map_err(io::Error::other)?;
		#[cfg(target_os = "macos")]
		let whole = [0, 0, config.shape().0, config.shape().1];
		let viewer = dest.connection.remote_address().ip();
		let media = Arc::new(Media {
			video: video::Sender::new(dest),
			audio: Mutex::new(audio),
			stop: stop.clone(),
			wish: AtomicU32::new(0),
			#[cfg(target_os = "macos")]
			view: watch::Sender::new(whole),
			#[cfg(target_os = "macos")]
			whole,
		});
		// A question of its own, after the viewer has been let in. The session doesn't wait for it.
		if cfg!(target_os = "macos") {
			let media = Arc::downgrade(&media);
			tokio::spawn(async move {
				// After a rest, Tailscale begins with a relay and finds the straight way a moment later.
				let (mut near, pause) = (false, tokio::time::sleep);
				for _ in 0..4 {
					near = tailnet::near(viewer).await;
					match media.upgrade() {
						Some(media) if near => media.video.near(),
						Some(_) => {},
						None => return,
					}
					if near {
						break;
					}
					pause(Duration::from_secs(1)).await;
				}
				while near && let Some(media) = media.upgrade() {
					media.video.probe().await;
					drop(media);
					pause(Duration::from_millis(50)).await;
				}
			});
		}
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
		// Whoever was offered no input can't send any.
		let injector = input.then(|| Injector(config.sink.clone(), 0, media.clone()));
		Ok((media, injector))
	}

	/// The app can't pause yet, and no viewer is offered it.
	pub fn pause(&self, _: bool) {}

	/// Players here aren't told. Without an answer, the viewer holds pictures back itself.
	pub fn later(&self, _: u16) {}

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
		let aims = matches!(kind, 1 | 4) || kind == 2 && c & 0x100 != 0;
		if aims && !self.2.video.settled() {
			return;
		}
		#[cfg(target_os = "macos")]
		let (a, b) = if matches!(kind, 1 | 2) {
			self.2.on_screen(a, b)
		} else {
			(a, b)
		};
		let args = [a.to_be_bytes(), b.to_be_bytes(), c.to_be_bytes()];
		self.1 = self.0.emit(9, kind.into(), args.as_flattened());
	}
	/// Asked after a character. The app types all of them.
	pub fn refused(&self) -> bool {
		false
	}
	/// Called only when the pictures change to another part of the screen.
	pub fn release_buttons(&mut self) {
		self.native(5, 0, 0, 0);
	}
	/// These four are asked only when a clipboard is lent.
	pub fn paste(&mut self) -> Option<bool> {
		None
	}
	pub fn pastes(&self, _: u8, _: u16, _: u16, _: u16) -> bool {
		false
	}
	pub fn active_process(&self) -> u32 {
		0
	}
	pub fn picky_process(&self) -> u32 {
		0
	}
	/// Only a desktop's pictures depend on it.
	pub fn types(&self, _code: u16) -> bool {
		false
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
	#[cfg(target_os = "macos")]
	pub fn stop(&self) -> Stop {
		self.stop.clone()
	}
	/// A place in the pictures, as one on the whole screen.
	#[cfg(target_os = "macos")]
	fn on_screen(&self, a: u16, b: u16) -> (u16, u16) {
		let ([x, y, width, height], [.., w, h]) = (*self.view.borrow(), self.whole);
		let place = |at: u16, from: u16, length: u16, all: u16| {
			let pixel = f64::from(from) + f64::from(at) * f64::from(length - 1) / 65535.0;
			(pixel * 65535.0 / f64::from(all - 1)).round() as u16
		};
		(place(a, x, width, w), place(b, y, height, h))
	}
	/// The viewer takes small repairs.
	pub fn mends(&self) {
		self.video.mends();
	}

	pub fn wish(&self, size: u32) {
		self.wish.store(size, Ordering::Relaxed);
	}
	/// Only sharpening pictures show what the link carries, and an app sends none.
	pub fn learn(&self, _: u32, _: u32, _: u32) {}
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
/// The app must hold the session reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_shown(media: &Media) -> bool {
	media.video.shown()
}

/// The phone was turned, and the next picture is a key picture in the new shape.
/// # Safety
/// Use one live session on the serial sender queue.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_turned(media: &Media) {
	media.video.turned();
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

/// How many pictures a second the screen gives at most. 60 if the app never says it.
/// # Safety
/// The app must hold the session reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_pictures(media: &Media, per_second: u32) {
	media.video.pictures(per_second);
}

/// From the next picture on, which is a key picture, they show this part of the screen, or all of it if the width is 0. In
/// pixels of the size given at the start, and exactly as large as the pictures. False if that can't be.
/// # Safety
/// Use one live session, with no picture underway.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_view(media: &Media, x: u16, y: u16, width: u16, height: u16) -> bool {
	let part = if width == 0 { media.whole } else { [x, y, width, height] };
	if width.min(height) < 2 && width != 0 || !lumen_protocol::part::fits(part, [media.whole[2], media.whole[3]]) {
		return false;
	}
	if *media.view.borrow() != part {
		media.video.turned();
		media.view.send_replace(part);
	}
	true
}

/// How large the viewer shows the pictures: width << 16 | height in its screen's pixels, unchecked. 0 until it says so.
/// # Safety
/// The app must hold the session reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_size(media: &Media) -> u32 {
	media.wish.load(Ordering::Relaxed)
}

#[repr(C)]
pub struct LumenPicture {
	bits_per_second: u32,
	/// The newest picture that the viewer has shown, 0 for none.
	seen: u32,
	key: bool,
	/// Instead of the key picture, one that builds on a picture the viewer has shown will do.
	repair: bool,
}

/// What `lumen_video_budget` says, for an app that encodes the next picture while the last one leaves. 1: encode it now,
/// 0: not now, but as soon as `lumen_video_packet` has returned, -1: the session is over. `changed` is 0 for the same
/// screen again and `u32::MAX` if the system doesn't say.
/// # Safety
/// Use one live session on the serial video queue. Every 1 needs one `lumen_video_packet`, in the same order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_next(media: &Media, changed: u32, picture: &mut LumenPicture) -> i32 {
	next(media, changed, false, picture)
}

/// The same for the next part of a page that would take long to leave. After a 0, ask again a few milliseconds later: it
/// waits for the last part and the viewer. Anything else that changes meanwhile goes through `lumen_video_next`.
/// # Safety
/// As for `lumen_video_next`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_part(media: &Media, picture: &mut LumenPicture) -> i32 {
	next(media, u32::MAX, true, picture)
}

fn next(media: &Media, changed: u32, part: bool, picture: &mut LumenPicture) -> i32 {
	if media.stop.is_shutdown_triggered() {
		return -1;
	}
	let Some(next) = media.video.next(changed, part) else {
		return 0;
	};
	*picture = LumenPicture {
		bits_per_second: next.bps,
		seen: media.video.seen(),
		key: next.key,
		repair: next.repair,
	};
	1
}

/// # Safety
/// Submit in display order on the serial sender queue. Bytes must remain readable for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_packet(media: &Media, data: *const u8, n: usize, key: bool) -> bool {
	unsafe { packet(media, data, n, key.then_some(0)) }
}

/// The same for a small repair. `base` is the picture it builds on, or `u32::MAX` if the app can't tell. If the viewer
/// hasn't shown that one, nothing leaves and a key picture has to follow.
/// # Safety
/// As for `lumen_video_packet`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_repair(media: &Media, data: *const u8, n: usize, base: u32) -> bool {
	unsafe { packet(media, data, n, Some(base)) }
}

/// Whether the viewer has said that its decoder takes small repairs.
/// # Safety
/// The app must hold the session reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_repairs(media: &Media) -> bool {
	media.video.takes_repairs()
}

/// The number of the last picture that left, 0 before the first.
/// # Safety
/// Use one live session on the serial sender queue.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_video_sent(media: &Media) -> u32 {
	media.video.sent()
}

unsafe fn packet(media: &Media, data: *const u8, n: usize, base: Option<u32>) -> bool {
	let Ok(_delay) = media.stop.delay_shutdown_token() else {
		return false;
	};
	let picture = if n > 0 {
		unsafe { std::slice::from_raw_parts(data, n) }
	} else {
		&[]
	};
	if !media.video.send(picture, base) {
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
/// The app must hold the session reference. `buffer` must hold `capacity` bytes.
/// Writes a summary without private data and returns its length. It isn't terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_media_summary(media: &Media, buffer: *mut u8, capacity: usize) -> usize {
	let audio = media.audio.lock().unwrap().summary();
	let summary = format!("{} | sound {audio}", media.video.summary());
	let length = summary.len().min(capacity);
	unsafe { std::ptr::copy_nonoverlapping(summary.as_ptr(), buffer, length) };
	length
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

#[cfg(test)]
mod tests {
	use super::super::shape;
	use super::*;
	use crate::{DISPLAY, HOST_DISCONNECTED, close_reason, connect_error, native, session::manager::Desktop};
	use lumen_protocol::{Listener, connect, features, media, pair::generate_identity};
	use std::cell::{Cell, RefCell};
	use std::ffi::c_void;
	use tokio::time::{sleep, timeout};

	/// Stands in for the app.
	#[derive(Default)]
	struct App {
		media: Cell<usize>,
		input: RefCell<Vec<(u32, Vec<u8>)>>,
		/// What was asked about windows, except for the list.
		asked: RefCell<Vec<(u32, u32)>>,
		/// A question the app takes its time for.
		#[cfg(target_os = "macos")]
		waits: Cell<Option<*mut crate::host::apps::Reply>>,
		/// How bringing the phone's window back ends, or `None` if that takes too long.
		#[cfg(target_os = "macos")]
		front: Cell<Option<u8>>,
	}

	unsafe extern "C" fn open(app: *mut c_void, media: *const Media, _: *const u8, _: usize) {
		unsafe { &*app.cast::<App>() }.media.set(media as usize);
	}

	unsafe extern "C" fn event(app: *mut c_void, kind: u32, seq: u32, data: *const u8, n: usize) -> i32 {
		if kind != 9 {
			return 0;
		}
		let args = unsafe { std::slice::from_raw_parts(data, n) }.to_vec();
		let holding = seq == 3 && args[3] != 0;
		unsafe { &*app.cast::<App>() }.input.borrow_mut().push((seq, args));
		holding.into()
	}

	/// The app knows window 7 of program 3.
	#[cfg(target_os = "macos")]
	unsafe extern "C" fn ask(app: *mut c_void, reply: *mut crate::host::apps::Reply, kind: u32, id: u32) {
		use lumen_protocol::apps::{HERE, List, Window, request};
		let list = List {
			monitors: 1,
			programs: vec![(3, "Notes".into())],
			windows: vec![Window {
				id: 7,
				program: 3,
				title: "To do\n".into(),
				..Window::default()
			}],
			..List::default()
		};
		let kind = kind as u8;
		let answer = match kind {
			0 => list.encode(),
			request::BRING => vec![HERE],
			request::PROGRAMS => lumen_protocol::apps::names(&[(5, "Mail".into())]),
			_ => b"no picture".to_vec(),
		};
		if kind != 0 {
			unsafe { &*app.cast::<App>() }
				.asked
				.borrow_mut()
				.push((kind.into(), id));
		}
		let front = unsafe { &*app.cast::<App>() }.front.get();
		if kind == 6 && front.is_some() {
			return unsafe { crate::host::apps::lumen_host_reply(Box::from_raw(reply), [front.unwrap()].as_ptr(), 1) };
		}
		if kind == request::START || kind == 6 {
			return unsafe { &*app.cast::<App>() }.waits.set(Some(reply));
		}
		if !reply.is_null() {
			unsafe { crate::host::apps::lumen_host_reply(Box::from_raw(reply), answer.as_ptr(), answer.len()) };
		}
	}

	fn record(seq: u8, kind: u8, a: u16, b: u16, c: u16) -> Vec<u8> {
		let fields = [a, b, c].map(u16::to_be_bytes);
		[&[0, 0, 0, seq, kind, 1][..], fields.as_flattened()].concat()
	}

	#[tokio::test]
	async fn a_session_offers_what_the_app_can_do_and_ends_from_its_menu() {
		let ip = std::net::IpAddr::from([127, 0, 0, 1]);
		let (host, viewer) = (generate_identity().unwrap(), Arc::new(generate_identity().unwrap()));
		let mut listener = Listener::bind((ip, 0).into(), &host, ip, viewer.certificate.clone()).unwrap();
		let addr = listener.local_addr().unwrap();
		let app = App::default();
		let sink = Sink {
			callback: event,
			context: std::ptr::from_ref(&app).cast_mut().cast(),
		};
		#[cfg(target_os = "macos")]
		let covered = Arc::<std::sync::atomic::AtomicBool>::default();
		let config = Config {
			shape: Arc::new(shape(640, 480, true).into()),
			audio: true,
			native_peer: None,
			sink: Rc::new(sink),
			open,
			#[cfg(target_os = "macos")]
			ask,
			#[cfg(target_os = "macos")]
			covered: covered.clone(),
		};
		let (desktop, shutdown, mut lending) = (Desktop::default(), ShutdownManager::new(), Default::default());
		let (_grants, mut pins) = tokio::sync::mpsc::channel(1);
		let sessions = native::sessions(
			&mut listener,
			&host,
			&config,
			&desktop,
			&shutdown,
			&mut pins,
			&mut lending,
		);
		let opened = async || {
			while app.media.get() == 0 {
				sleep(Duration::from_millis(1)).await;
			}
			app.media.take()
		};
		let end = |media: usize, menu| unsafe {
			lumen_media_end(&*(media as *const Media), menu);
			// The last line of the log, also when it's too long.
			let mut line = [0; 1024];
			let n = lumen_media_summary(&*(media as *const Media), line.as_mut_ptr(), line.len());
			let text = str::from_utf8(&line[..n]).unwrap();
			assert!(
				text.contains(" near=false probes=0 | parts=") && text.contains(" | sound packets="),
				"{text}"
			);
			assert!(!text.contains("127.0.0.1") && !text.contains(" cap="), "{text}");
			assert_eq!(lumen_media_summary(&*(media as *const Media), line.as_mut_ptr(), 9), 9);
			lumen_media_release(media as *const Media);
		};
		let picture = async |app_side: usize| {
			let send =
				move || unsafe { lumen_video_packet(&*(app_side as *const Media), [7; 3000].as_ptr(), 3000, true) };
			assert!(tokio::task::spawn_blocking(send).await.unwrap());
		};
		let ask = |app_side: usize, changed| {
			let mut next = LumenPicture {
				bits_per_second: 0,
				seen: 0,
				key: false,
				repair: false,
			};
			let answer = unsafe { lumen_video_next(&*(app_side as *const Media), changed, &mut next) };
			(answer, next.key)
		};
		let part = |app_side: usize| {
			let mut next = LumenPicture {
				bits_per_second: 0,
				seen: 0,
				key: false,
				repair: false,
			};
			unsafe { lumen_video_part(&*(app_side as *const Media), &mut next) }
		};
		let left_out =
			|app_side: usize| unsafe { lumen_video_packet(&*(app_side as *const Media), [].as_ptr(), 0, false) };
		let play = async {
			for (menu, reason) in [(true, HOST_DISCONNECTED), (false, DISPLAY)] {
				app.input.borrow_mut().clear();
				let conn = connect(ip, &viewer, addr, &host.certificate).await.unwrap();
				let flags = media::Receiver::start(&conn).await.unwrap().3;
				// No clipboard, cursor shapes or pause.
				let keys = media::INPUT_LEASE | media::INPUT_COPIES;
				assert_eq!(flags, 1 | media::FEC | keys | features::ASK);

				// The viewer says how large it shows the pictures. One from before that must get them as announced.
				let app_side = opened().await;
				let shown = || unsafe { lumen_video_size(&*(app_side as *const Media)) };
				assert_eq!(shown(), 0);
				let (mut question, mut offer) = conn.open_bi().await.unwrap();
				let size = [200, 1, 9, features::SIZE, 4, 8, 17, 5, 55];
				let kinds: &[u8] = if menu {
					&size
				} else {
					&[features::APPS, 0, features::PART, 0]
				};
				question
					.write_all(&[&[features::QUESTION], kinds].concat())
					.await
					.unwrap();
				question.finish().unwrap();
				let offers = [
					features::SIZE,
					1,
					1,
					features::WAY,
					1,
					1,
					features::APPS,
					1,
					7,
					features::PART,
					1,
					1,
				];
				assert_eq!(offer.read_to_end(12).await.unwrap(), offers);
				// Which computer this one's own viewer shows, as soon as it says so.
				desktop.way.send_replace("den".into());
				let (mut opening, mut way) = conn.open_bi().await.unwrap();
				opening.write_all(&[lumen_protocol::way::STREAM]).await.unwrap();
				assert_eq!(lumen_protocol::way::read(&mut way).await.unwrap(), "den");
				while menu && shown() == 0 {
					sleep(Duration::from_millis(1)).await;
				}

				// The first picture has repair data.
				// Two on their way at most, and one key picture answers for both. If the encoder leaves it out, the next is one.
				assert_eq!([1, 2, 3].map(|n| ask(app_side, n)), [(1, true), (1, false), (0, false)]);
				assert!(left_out(app_side));
				assert_eq!(ask(app_side, 4), (1, true));
				assert!(left_out(app_side) && left_out(app_side));
				picture(app_side).await;
				let mut kinds = [0; 3];
				while kinds[1] + kinds[2] < 5 {
					kinds[usize::from(conn.read_datagram().await.unwrap()[0])] += 1;
				}
				assert_eq!(kinds, [0, 3, 2]);
				// The same screen again only answers a loss.
				assert_eq!([0, 1].map(|n| ask(app_side, n)), [(0, false), (1, false)]);
				// A page's next part waits for the last one, and until the viewer has shown all but one.
				assert_eq!(part(app_side), 0);
				assert!(left_out(app_side));
				assert_eq!([part(app_side), part(app_side)], [1, 0]);
				picture(app_side).await;
				assert_eq!([part(app_side), ask(app_side, 1).0], [0, 1]);
				assert!(left_out(app_side));

				// A copy arrives before the record it repeats, which then acts only once.
				let mut keys = conn.open_uni().await.unwrap();
				keys.write_all(b"I").await.unwrap();
				let press = record(1, 3, 30, 1, 0);
				let copy = [&[media::COPY, 0, 0, 0, 0][..], &press].concat();
				conn.send_datagram(copy.into()).unwrap();
				while app.input.borrow().is_empty() {
					sleep(Duration::from_millis(1)).await;
				}
				keys.write_all(&press).await.unwrap();
				let character = record(2, 3, 0xf1, 0, 2); // ñ
				keys.write_all(&character).await.unwrap();
				// A pause that was never offered only lets go.
				keys.write_all(&record(3, 5, media::PAUSE, 0, 0)).await.unwrap();
				while app.input.borrow().len() < 3 {
					sleep(Duration::from_millis(1)).await;
				}
				let input = app.input.take();
				assert_eq!(input[..2], [&press, &character].map(|r| (3, r[6..].to_vec())));
				assert!(input[2..].iter().all(|i| *i == (5, vec![0; 6])), "{input:?}");

				assert_eq!(shown(), if menu { 2065 << 16 | 1335 } else { 0 });
				// An address as in the same house counts from the next picture on, if the round trip is as short.
				let near = || unsafe { (*(app_side as *const Media)).video.summary() };
				assert!(near().contains(" at_home=false near=false "));
				unsafe { (*(app_side as *const Media)).video.near() };
				assert!(near().contains(" at_home=true near=false "));
				ask(app_side, 0);
				let summary = near();
				let trip = summary.split(" min_rtt_ms=").nth(1).unwrap().split(' ').next().unwrap();
				let short = trip.parse::<u128>().unwrap() < lumen_protocol::HOME.as_millis();
				assert_eq!(summary.contains(" at_home=true near=false "), !short, "{summary}");
				// While nothing happens, it asks the link by itself, with the last picture's number and nothing in it.
				if menu && short {
					let shown = [&[0x93][..], &[0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0]].concat();
					conn.send_datagram(shown.into()).unwrap();
					let probe = async {
						while near().contains(" probes=0 ") {
							unsafe { (*(app_side as *const Media)).video.probe().await };
							sleep(Duration::from_millis(20)).await;
						}
						loop {
							let packet = conn.read_datagram().await.unwrap();
							if packet[..5] == [1, 0, 0, 0, 2] && packet[21..].iter().all(|b| *b == 0) {
								break;
							}
						}
					};
					timeout(Duration::from_secs(5), probe).await.unwrap();
				}
				unsafe { lumen_media_end(&*(app_side as *const Media), menu) };
				assert_eq!(ask(app_side, 1).0, -1);
				unsafe { lumen_media_release(app_side as *const Media) };
				assert_eq!(close_reason(&conn.closed().await), reason);
			}

			// A phone was turned and its owner took control away. The next viewer is offered no input, and has none.
			app.input.take();
			config.shape.store(shape(480, 640, false), Ordering::Relaxed);
			let conn = connect(ip, &viewer, addr, &host.certificate).await.unwrap();
			let (_, width, height, flags) = media::Receiver::start(&conn).await.unwrap();
			assert_eq!((width, height, flags), (480, 640, 1 | media::FEC | features::ASK));
			let mut offers: Vec<_> = features::ask(&conn, None, false).await.unwrap().into_keys().collect();
			offers.sort();
			assert_eq!(offers, [features::SIZE, features::WAY]);
			let app_side = opened().await;
			assert!(!unsafe { lumen_video_repairs(&*(app_side as *const Media)) }); // It hasn't said so, as a phone.
			picture(app_side).await;
			let mut keys = conn.open_uni().await.unwrap();
			keys.write_all(&[b"I", &record(1, 3, 30, 1, 0)[..]].concat())
				.await
				.unwrap();
			sleep(Duration::from_millis(50)).await;
			end(app_side, false);
			conn.closed().await;
			assert!(app.input.take().is_empty());
			config.shape.store(shape(640, 480, true), Ordering::Relaxed);

			// After a loss, a viewer whose decoder takes them gets a small repair on a picture it has shown. If the app's one builds
			// on anything else, or the decoder itself has failed, a key picture has to follow.
			let conn = connect(ip, &viewer, addr, &host.certificate).await.unwrap();
			media::Receiver::start(&conn).await.unwrap();
			features::ask(&conn, None, true).await.unwrap();
			let app_side = opened().await;
			let next = || {
				let mut next = LumenPicture {
					bits_per_second: 0,
					seen: 0,
					key: false,
					repair: false,
				};
				assert_eq!(
					unsafe { lumen_video_next(&*(app_side as *const Media), 1, &mut next) },
					1
				);
				(next.seen, next.key, next.repair)
			};
			assert!(unsafe { lumen_video_repairs(&*(app_side as *const Media)) });
			let send = async |base: Option<u32>| {
				let send = move || unsafe {
					let (media, data) = (&*(app_side as *const Media), [7; 3000]);
					assert!(match base {
						Some(base) if base > 0 => lumen_video_repair(media, data.as_ptr(), 3000, base),
						key => lumen_video_packet(media, data.as_ptr(), 3000, key.is_some()),
					});
					lumen_video_sent(media)
				};
				tokio::task::spawn_blocking(send).await.unwrap()
			};
			let owes = || unsafe { lumen_video_refresh(&*(app_side as *const Media), false) };
			let report = |decoded: u32, lost: u32, latest: u32| {
				let numbers = [decoded, lost, latest, 0].map(u32::to_be_bytes).concat();
				conn.send_datagram([&[0x93][..], &numbers].concat().into()).unwrap();
			};
			let says = async |decoded: u32, lost: u32, latest: u32| {
				report(decoded, lost, latest);
				while lost > 0 && !owes()
					|| lost == 0 && unsafe { (*(app_side as *const Media)).video.seen() } < decoded
				{
					sleep(Duration::from_millis(1)).await;
				}
			};
			assert_eq!((next(), send(Some(0)).await), ((0, true, false), 1));
			for id in [2, 3] {
				assert_eq!((next(), send(None).await), ((0, false, false), id));
			}
			says(1, 0, 3).await;
			assert_eq!((next(), send(None).await), ((1, false, false), 4));
			says(1, 4, 4).await;
			assert_eq!((next(), send(Some(1)).await, owes()), ((1, true, true), 5, false));
			// An older picture is through while the repair is still arriving, so the loss is in that report too. It's no news.
			report(2, 4, 5);
			says(3, 0, 5).await;
			assert!(!owes());
			assert_eq!((next(), send(None).await), ((3, false, false), 6));
			says(3, 4, 6).await; // Lost as well.
			assert_eq!((next(), send(Some(4)).await, owes()), ((3, true, true), 7, true));
			assert_eq!((next(), send(Some(0)).await, owes()), ((3, true, false), 8, false));
			says(8, 0, 8).await;
			assert_eq!((next(), send(None).await), ((8, false, false), 9));
			says(8, 1, 9).await;
			assert_eq!((next(), send(Some(0)).await), ((8, true, false), 10));
			let mut bases = std::collections::BTreeMap::new();
			while !bases.contains_key(&10) {
				let packet = conn.read_datagram().await.unwrap();
				if let [1 | 2, id @ .., _] = &packet[..packet.len().min(10)]
					&& id.len() == 8
				{
					let [id, base] = [0, 4].map(|at| u32::from_be_bytes(id[at..at + 4].try_into().unwrap()));
					bases.insert(id, base);
				}
			}
			assert_eq!(
				bases,
				[(1, 0), (2, 1), (3, 2), (4, 3), (5, 1), (6, 5), (8, 0), (9, 8), (10, 0)].into()
			);
			end(app_side, false);
			conn.closed().await;

			// The list lives as long as its stream. The windows wait a little for a viewer that comes back.
			#[cfg(target_os = "macos")]
			{
				use lumen_protocol::apps::{self, FAILED, GONE, HERE, message, request};
				app.asked.take();
				let conn = connect(ip, &viewer, addr, &host.certificate).await.unwrap();
				let app_side = opened().await;
				let (mut requests, mut list) = conn.open_bi().await.unwrap();
				requests.write_all(&[apps::STREAM]).await.unwrap();
				let (kind, windows) = apps::read(&mut list).await.unwrap();
				let windows = apps::List::decode(&windows).unwrap();
				assert_eq!((kind, windows.windows[0].id), (message::WINDOWS, 7));
				assert_eq!(windows.windows[0].title, "To do");
				let result = |request, id, code| (message::RESULT, vec![request, 0, id, code]);
				// Only what this list has sent counts. Program 5 comes with those that can be started, 6 never.
				for (request, id, answer) in [
					(request::BRING, 8, Some(result(request::BRING, 8, GONE))),
					(request::BRING, 7, Some(result(request::BRING, 7, HERE))),
					(request::START, 5, Some(result(request::START, 5, FAILED))),
					(request::ICON, 5, None),
					(
						request::PROGRAMS,
						0,
						Some((message::PROGRAMS, apps::names(&[(5, "Mail".into())]))),
					),
					(request::START, 6, Some(result(request::START, 6, FAILED))),
					(request::ICON, 6, None),
					(request::ICON, 5, Some((message::ICON, vec![0, 5]))), // Not a picture.
					(request::ICON, 3, Some((message::ICON, vec![0, 3]))),
				] {
					requests.write_all(&[request, 0, id]).await.unwrap();
					if let Some(answer) = answer {
						assert_eq!(apps::read(&mut list).await.unwrap(), answer);
					}
				}
				let asked = async |expected: &[(u8, u32)]| {
					while app.asked.borrow().len() < expected.len() {
						sleep(Duration::from_millis(1)).await;
					}
					let expected: Vec<_> = expected.iter().map(|&(kind, id)| (u32::from(kind), id)).collect();
					assert_eq!(app.asked.take(), expected);
				};
				let kinds = [
					(request::BRING, 7),
					(request::PROGRAMS, 0),
					(request::ICON, 5),
					(request::ICON, 3),
				];
				asked(&kinds).await;

				// A second list ends the first one, and with it what that one still waits for.
				let wanted =
					|reply: *mut crate::host::apps::Reply| unsafe { crate::host::apps::lumen_host_wanted(&*reply) };
				let late =
					|reply| unsafe { crate::host::apps::lumen_host_reply(Box::from_raw(reply), [0].as_ptr(), 1) };
				requests.write_all(&[request::START, 0, 5]).await.unwrap();
				asked(&[(request::START, 5)]).await;
				let first = app.waits.take().unwrap();
				assert!(wanted(first));
				let (mut requests, mut list) = conn.open_bi().await.unwrap();
				requests.write_all(&[apps::STREAM]).await.unwrap();
				assert_eq!(apps::read(&mut list).await.unwrap().0, message::WINDOWS);
				assert!(!wanted(first));
				late(first);
				asked(&[(254, 0)]).await;

				// So does closing it.
				requests
					.write_all(&[request::PROGRAMS, 0, 0, request::START, 0, 5])
					.await
					.unwrap();
				asked(&[(request::PROGRAMS, 0), (request::START, 5)]).await;
				let closed = app.waits.take().unwrap();
				assert!(wanted(closed));
				drop((requests, list));
				let taken_back = async {
					while wanted(closed) {
						sleep(Duration::from_millis(1)).await;
					}
				};
				timeout(Duration::from_secs(2), taken_back).await.unwrap(); // A start by itself waits for 10.
				late(closed);
				asked(&[(254, 0)]).await;
				let (mut requests, mut list) = conn.open_bi().await.unwrap();
				requests.write_all(&[apps::STREAM]).await.unwrap();
				assert_eq!(apps::read(&mut list).await.unwrap().0, message::WINDOWS);

				// What the first list was told doesn't count here. Disconnect ends a question at once, before the session is over.
				requests.write_all(&[request::START, 0, 5]).await.unwrap();
				assert_eq!(apps::read(&mut list).await.unwrap(), result(request::START, 5, FAILED));
				requests
					.write_all(&[request::PROGRAMS, 0, 0, request::START, 0, 5])
					.await
					.unwrap();
				asked(&[(request::PROGRAMS, 0), (request::START, 5)]).await;
				let second = app.waits.take().unwrap();
				assert!(wanted(second));
				end(app_side, true);
				assert!(!wanted(second));
				late(second);
				conn.closed().await;
				asked(&[(254, 0), (253, 0), (255, 0)]).await;
			}

			// A phone sees one window in its own shape, and touches count inside it. Another window takes the keyboard meanwhile.
			#[cfg(target_os = "macos")]
			{
				use lumen_protocol::part;
				let conn = connect(ip, &viewer, addr, &host.certificate).await.unwrap();
				let app_side = opened().await;
				let mut keys = conn.open_uni().await.unwrap();
				keys.write_all(b"I").await.unwrap();
				picture(app_side).await;
				let (mut shapes, mut parts) = conn.open_bi().await.unwrap();
				shapes.write_all(&[part::STREAM, 1, 4, 1, 144]).await.unwrap();
				while app.asked.borrow().is_empty() {
					sleep(Duration::from_millis(1)).await;
				}
				assert_eq!(app.asked.take(), [(5, 260 << 16 | 400)]);
				let view = |x, y, w, h| unsafe { lumen_video_view(&*(app_side as *const Media), x, y, w, h) };
				assert!(!view(381, 80, 260, 400) && view(380, 80, 260, 400));
				assert_eq!(part::read(&mut parts).await.unwrap(), [380, 80, 260, 400]);
				// Until the viewer has seen it, a touch would land somewhere else.
				app.input.take();
				keys.write_all(&record(1, 2, 0, 0, 0x101)).await.unwrap();
				keys.write_all(&record(2, 3, 30, 1, 0)).await.unwrap(); // Right behind it.
				while !app.input.borrow().iter().any(|i| i.0 == 3) {
					sleep(Duration::from_millis(1)).await;
				}
				assert!(app.input.take().iter().all(|i| i.0 != 2));
				assert_eq!(ask(app_side, 1), (1, true));
				picture(app_side).await;
				let seen = [&[0x91][..], &[2u32, 0, 2, 0].map(u32::to_be_bytes).concat()].concat(); // It has decoded picture 2.
				conn.send_datagram(seen.into()).unwrap();
				sleep(Duration::from_millis(50)).await;
				let late =
					|reply| unsafe { crate::host::apps::lumen_host_reply(Box::from_raw(reply), [0].as_ptr(), 1) };
				let wanted =
					|reply: *mut crate::host::apps::Reply| unsafe { crate::host::apps::lumen_host_wanted(&*reply) };
				covered.store(true, Ordering::Relaxed);
				// It may not have come back, or nobody knows: no key lands in the other window, and the phone hears it. Only
				// letting go does, without a question. After that it's back: a tap has done just that, and a key lands.
				// If it was there all the time, both do.
				let mut seq = 2;
				for (front, lands, tap) in [
					(Some(3), false, false),
					(None, false, false),
					(Some(0), true, false),
					(Some(1), true, true),
				] {
					app.front.set(front);
					for sent in [
						(2, 0, u16::MAX, 0x101),
						(3, 30, 1, 0),
						(3, 0xf1, 0, 2),
						(6, 47, 0, 0),
						(3, 30, 0, 0),
					] {
						seq += 1;
						keys.write_all(&record(seq, sent.0, sent.1, sent.2, sent.3))
							.await
							.unwrap();
						let lets_go = sent == (3, 30, 0, 0);
						while !lets_go && app.asked.borrow().is_empty() {
							sleep(Duration::from_millis(1)).await;
						}
						let asked = if lets_go { vec![] } else { vec![(6, 0)] };
						assert_eq!(app.asked.take(), asked);
						if let Some(reply) = app.waits.take() {
							while wanted(reply) {
								sleep(Duration::from_millis(1)).await;
							}
							late(reply); // Only after nobody waits for it any more.
						}
						let landed = [sent.1, sent.2, sent.3].map(u16::to_be_bytes).as_flattened().to_vec();
						if sent.0 != 2 && !lands && !lets_go {
							while conn.read_datagram().await.unwrap().as_ref() != media::ELSEWHERE {}
							assert!(app.input.take().iter().all(|i| i.0 == 5), "{front:?} {sent:?}");
						} else if sent.0 != 2 {
							while !app.input.borrow().contains(&(sent.0.into(), landed.clone())) {
								sleep(Duration::from_millis(1)).await;
							}
							let clicked = app.input.take().iter().any(|i| i.0 == 2);
							assert_eq!(clicked, tap && sent == (3, 30, 1, 0), "{front:?} {sent:?}");
						}
					}
				}
				covered.store(false, Ordering::Relaxed);
				app.input.take();
				keys.write_all(&record(40, 2, 0, u16::MAX, 0x101)).await.unwrap();
				let click = |c: u16| [38972u16, 65535, c].map(u16::to_be_bytes).as_flattened().to_vec();
				while !app.input.borrow().contains(&(2, click(0x101))) {
					sleep(Duration::from_millis(1)).await;
				}
				assert!(view(0, 0, 0, 0));
				assert_eq!(part::read(&mut parts).await.unwrap(), [0, 0, 640, 480]);
				end(app_side, true);
				conn.closed().await;
				while app.asked.borrow().last() != Some(&(255, 0)) {
					sleep(Duration::from_millis(1)).await;
				}
				app.asked.take();
			}

			// A viewer goes out of reach with a key held, and then Disconnect is pressed. The key ends with its lease,
			// and once more with the session. When the viewer comes back by itself, it's told.
			let (tell, mut told) = tokio::sync::mpsc::channel(1);
			let (gone, away) = tokio::sync::oneshot::channel();
			let press = record(1, 3, 30, 1, 0);
			let lost = std::thread::spawn({
				let (viewer, pin, press) = (viewer.clone(), host.certificate.clone(), press.clone());
				move || {
					let runtime = tokio::runtime::Builder::new_current_thread()
						.enable_all()
						.build()
						.unwrap();
					let _open = runtime.block_on(async {
						let conn = connect(ip, &viewer, addr, &pin).await.unwrap();
						told.recv().await.unwrap(); // The first picture is out.
						let mut keys = conn.open_uni().await.unwrap();
						keys.write_all(&[b"I", &press[..]].concat()).await.unwrap();
						told.recv().await.unwrap(); // The key is down.
						(conn, keys)
					});
					gone.send(()).unwrap();
					told.blocking_recv();
				}
			});
			let app_side = opened().await;
			app.input.take();
			picture(app_side).await;
			tell.send(()).await.unwrap();
			while app.input.borrow().is_empty() {
				sleep(Duration::from_millis(1)).await;
			}
			tell.send(()).await.unwrap();
			away.await.unwrap();
			// Its last packets arrive. In small steps: on a busy machine one long sleep can be over before they're read.
			for _ in 0..10 {
				sleep(Duration::from_millis(5)).await;
			}
			end(app_side, true);
			let error = connect(ip, &viewer, addr, &host.certificate).await.unwrap_err();
			assert_eq!(connect_error(error), HOST_DISCONNECTED);
			let release = (5, vec![0; 6]);
			assert_eq!(app.input.take(), [(3, press[6..].to_vec()), release.clone(), release]);
			drop(tell);
			lost.join().unwrap();
			// Somebody quits the app, or turns its sharing off.
			let conn = connect(ip, &viewer, addr, &host.certificate).await.unwrap();
			let app_side = opened().await;
			desktop.shared.send_replace(false);
			shutdown.trigger_shutdown(()).unwrap();
			assert_eq!(close_reason(&conn.closed().await), HOST_DISCONNECTED);
			end(app_side, false);
		};
		let both = async { tokio::join!(sessions, play) };
		timeout(Duration::from_secs(20), both).await.unwrap();
	}
}
