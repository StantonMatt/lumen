//! One worker and one set of queues per Lumen.h session. The caller owns reconnects.
use std::{
	collections::VecDeque,
	ffi::{CStr, c_char, c_void},
	io::{self, ErrorKind},
	net::SocketAddr,
	ptr, slice,
	sync::{
		Arc, Mutex, OnceLock,
		atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering},
		mpsc::{Receiver as Packets, SyncSender, sync_channel},
	},
	thread,
	time::{Duration, Instant},
};

#[cfg(not(target_os = "android"))]
use aws_lc_rs::digest;
use bytes::{BufMut, Bytes, BytesMut};
use lumen_protocol::{
	Identity, apps, features,
	media::{self, Event, LATER, QUALITY, Receiver},
	pair, part,
	tailnet::{self, PORT},
	text, way,
};
use quinn::{
	Connection, ConnectionError,
	rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use tokio::{
	io::AsyncReadExt,
	runtime::Builder,
	select,
	sync::{mpsc, watch},
	time::{sleep, sleep_until, timeout},
};
use zeroize::{Zeroize, Zeroizing};

#[cfg(target_os = "android")]
use lumen_protocol::connect;
#[cfg(not(target_os = "android"))]
use lumen_protocol::tailnet::{Device, Network};
#[cfg(not(target_os = "android"))]
use lumen_protocol::{availability, look, open, status};
#[cfg(any(target_os = "android", test))]
mod android;
mod audio;
#[cfg(any(target_os = "macos", target_os = "android"))]
#[path = "../../src/grants.rs"]
mod grants;
#[cfg(any(target_os = "macos", target_os = "android"))]
mod host;
#[cfg(any(target_os = "macos", target_os = "android"))]
#[path = "../../src/native.rs"]
mod native;
#[cfg(any(target_os = "macos", target_os = "android"))]
#[path = "../../src/session/mod.rs"]
mod session;
use audio::{Arrival, Later, Playout};

use lumen_protocol::clipboard::{self, LIMIT as MAX_TEXT};
const NATIVE_CLIPBOARD: bool = cfg!(all(target_os = "linux", feature = "wayland"));
const NO_TAILNET: u32 = 1;
const LOST: u32 = 2;
const BUSY: u32 = 3;
// Android already distinguishes a takeover by whether the stream was admitted.
const TAKEN_OVER: u32 = if cfg!(target_os = "android") { BUSY } else { 13 };
const IDENTITY: u32 = 4;
const DECLINED: u32 = 5;
const EXPIRED: u32 = 6;
const DISPLAY: u32 = 7;
const PAIRING: u32 = 11;
#[cfg(not(target_os = "android"))]
const OFFLINE: u32 = 12;
#[cfg(not(target_os = "android"))]
const OFFER_EXPIRED: u32 = 14;
/// Declined, and that by somebody. The other device then ignores this one for a minute.
const DENIED: u32 = 15;
const HOST_DISCONNECTED: u32 = 17;

type Callback = unsafe extern "C" fn(*mut c_void, u32, u32, *const u8, usize) -> i32;

struct Sink {
	callback: Callback,
	context: *mut c_void,
}

// SAFETY: lumen_start transfers exclusive callback use to the worker until lumen_stop joins it.
unsafe impl Send for Sink {}

impl Sink {
	fn emit(&self, kind: u32, seq: u32, data: &[u8]) -> i32 {
		unsafe { (self.callback)(self.context, kind, seq, data.as_ptr(), data.len()) }
	}
}

struct Peer(Identity, CertificateDer<'static>);

impl Drop for Peer {
	fn drop(&mut self) {
		self.0.key.zeroize();
	}
}

impl Peer {
	fn encode(identity: &Identity, pin: &CertificateDer<'_>) -> Zeroizing<Vec<u8>> {
		let fields: [&[u8]; 3] = [&identity.certificate, identity.key.secret_der(), pin];
		let mut out = Zeroizing::new(Vec::with_capacity(fields.iter().map(|field| 4 + field.len()).sum()));
		for field in fields {
			out.put_u32(field.len() as u32);
			out.extend_from_slice(field);
		}
		out
	}

	/// This device's certificate and key, and the certificate of the other one.
	fn fields(mut data: &[u8]) -> Option<[&[u8]; 3]> {
		let mut field = || {
			let (size, rest) = data.split_at_checked(4)?;
			let len = u32::from_be_bytes(size.try_into().ok()?) as usize;
			let (value, tail) = rest.split_at_checked(len)?;
			data = tail;
			(!value.is_empty()).then_some(value)
		};
		let fields = [field()?, field()?, field()?];
		data.is_empty().then_some(fields)
	}

	fn parse(data: &[u8]) -> Option<Self> {
		let [cert, key, pin] = Self::fields(data)?;
		Some(Self(
			Identity {
				certificate: cert.to_vec().into(),
				key: PrivatePkcs8KeyDer::from(key.to_vec()).into(),
			},
			pin.to_vec().into(),
		))
	}
}

struct Controls {
	lease: bool,
	seq: AtomicU32,
	required: AtomicU32,
	motion: watch::Sender<Bytes>,
	ordered: mpsc::Sender<Bytes>,
	clipboard: mpsc::Sender<Vec<u8>>,
	copies: AtomicU16,
	decoded: mpsc::Sender<(u32, bool)>,
	/// Never full, or the list could stay open behind a closed app.
	apps: mpsc::UnboundedSender<(u8, u16)>,
	paused: std::sync::atomic::AtomicBool,
	pauses: tokio::sync::Notify,
	/// The shape of the monitor's part the app wants to see, zeros for the whole monitor.
	shape: watch::Sender<part::Shape>,
	/// Whether the app's keyboard is open.
	typing: watch::Sender<bool>,
}

pub struct Session {
	#[cfg(not(target_os = "android"))]
	confirm: Mutex<Option<tokio::sync::oneshot::Sender<[u8; 32]>>>,
	commands: Arc<OnceLock<Controls>>,
	/// How large the app draws the whole monitor: width << 16 | height, zero if it never said.
	size: Arc<AtomicU32>,
	cancel: watch::Sender<bool>,
	worker: thread::JoinHandle<()>,
	audio: Arc<Output>,
}

/// The worker queues received audio. Only the output device's render thread plays it.
struct Output {
	timing: AtomicU64,
	/// The device's own delay in milliseconds, a very long one until it's known.
	device: AtomicU64,
	/// How long sound stays in the playout, a usual value until some has played, in milliseconds.
	sound: AtomicU64,
	/// How long the desktop's players wait for all that, in milliseconds.
	waited: AtomicU64,
	epoch: Instant,
	/// Packets the worker received, and those it could not queue.
	arrived: AtomicU64,
	dropped: AtomicU64,
	state: Mutex<(Packets<Arrival>, Option<Playout>)>,
}

impl Output {
	fn new(queued: Packets<Arrival>) -> Self {
		Self {
			epoch: Instant::now(),
			timing: AtomicU64::new(0),
			device: AtomicU64::new(u64::MAX),
			sound: AtomicU64::new(100),
			waited: AtomicU64::new(0),
			arrived: AtomicU64::new(0),
			dropped: AtomicU64::new(0),
			state: Mutex::new((queued, None)),
		}
	}

	fn admit(&self, packets: &SyncSender<Arrival>, seq: u16, data: &[u8]) {
		self.arrived.fetch_add(1, Ordering::Relaxed);
		// A full queue means the device is not playing; drop rather than wait.
		let packet = Arrival::new(seq, data, self.epoch.elapsed().as_secs_f64());
		if packet.is_none_or(|packet| packets.try_send(packet).is_err()) {
			self.dropped.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// Seconds that heard sound took in here, without what the desktop's players wait for. That can be more.
	fn rest(&self) -> f64 {
		let sample = self.timing.load(Ordering::Relaxed);
		let age = (self.epoch.elapsed().as_millis() as u32).wrapping_sub((sample >> 32) as u32);
		if age >= 50 {
			return 0.0;
		}
		sample as u32 as f64 / 1e6 - self.waited.load(Ordering::Relaxed) as f64 / 1e3
	}

	/// One line without private data, if any audio arrived, whether or not the device played it.
	fn summary(&self) -> Option<String> {
		let arrived = self.arrived.load(Ordering::Relaxed);
		let state = self.state.lock().ok()?;
		let stats = &state.1.as_ref().filter(|_| arrived > 0)?.stats;
		let dropped = self.dropped.load(Ordering::Relaxed);
		Some(format!("arrived={arrived} dropped={dropped} {}", stats.summary()))
	}
}

#[cfg(not(target_os = "android"))]
#[derive(PartialEq)]
enum Request {
	Start,
	Check,
	Offer,
}

/// # Safety
/// Provide a NUL-terminated address and readable credentials for the given length.
/// The callback and context must stay valid for worker use until lumen_stop returns.
#[unsafe(no_mangle)]
#[cfg(not(target_os = "android"))]
pub unsafe extern "C" fn lumen_start(
	address: *const c_char,
	credentials: *const u8,
	length: usize,
	event: Option<Callback>,
	context: *mut c_void,
) -> *mut Session {
	unsafe { start(address, credentials, length, event, context, Request::Start) }
}

/// The face of a paired computer for client/faces.h, or -1. Three shapes and eight sets of colours from the digest that
/// the phone already uses as the computer's id, so it is the same on every device. Never copies the private key.
///
/// # Safety
/// The credentials must be readable for the given length.
#[unsafe(no_mangle)]
#[cfg(not(target_os = "android"))]
pub unsafe extern "C" fn lumen_face(credentials: *const u8, length: usize) -> i32 {
	if credentials.is_null() {
		return -1;
	}
	Peer::fields(unsafe { slice::from_raw_parts(credentials, length) }).map_or(-1, |[_, _, pin]| face(pin))
}

#[cfg(not(target_os = "android"))]
fn face(pin: &[u8]) -> i32 {
	let id = digest::digest(&digest::SHA256, pin);
	i32::from(((id.as_ref()[0] % 3) << 3) | (id.as_ref()[1] % 8))
}

/// # Safety
/// As lumen_start, with credentials. Reports one status and never opens a session.
#[unsafe(no_mangle)]
#[cfg(not(target_os = "android"))]
pub unsafe extern "C" fn lumen_check(
	address: *const c_char,
	credentials: *const u8,
	length: usize,
	event: Option<Callback>,
	context: *mut c_void,
) -> *mut Session {
	unsafe { start(address, credentials, length, event, context, Request::Check) }
}

/// # Safety
/// As lumen_check. Only opens after confirmation on this handle.
#[unsafe(no_mangle)]
#[cfg(not(target_os = "android"))]
pub unsafe extern "C" fn lumen_offer(
	address: *const c_char,
	credentials: *const u8,
	length: usize,
	event: Option<Callback>,
	context: *mut c_void,
) -> *mut Session {
	unsafe { start(address, credentials, length, event, context, Request::Offer) }
}

#[cfg(not(target_os = "android"))]
unsafe fn start(
	address: *const c_char,
	credentials: *const u8,
	length: usize,
	event: Option<Callback>,
	context: *mut c_void,
	request: Request,
) -> *mut Session {
	let Some(callback) = event else { return ptr::null_mut() };
	if request != Request::Start && length == 0 {
		return ptr::null_mut();
	}
	if address.is_null() || length > 3 * (4 + 65536) || (length != 0 && credentials.is_null()) {
		return ptr::null_mut();
	}
	let Ok(address) = unsafe { CStr::from_ptr(address) }.to_str() else {
		return ptr::null_mut();
	};
	if (address.is_empty() && length != 0) || address.len() > 254 {
		return ptr::null_mut();
	}
	let address = address.to_owned();
	let credentials = (length != 0)
		.then(|| Peer::parse(unsafe { slice::from_raw_parts(credentials, length) }).ok_or(IDENTITY))
		.transpose();
	launch(Sink { callback, context }, length, (address, credentials, request))
}

fn launch(
	sink: Sink,
	length: usize,
	#[cfg(not(target_os = "android"))] (address, credentials, request): (String, Result<Option<Peer>, u32>, Request),
	#[cfg(target_os = "android")] operation: android::Operation,
) -> *mut Session {
	let commands = Arc::new(OnceLock::new());
	let outbox = commands.clone();
	let size = Arc::new(AtomicU32::new(0));
	let shown = size.clone();
	let (packets, queued) = sync_channel(64);
	let audio = Arc::new(Output::new(queued));
	let output = audio.clone();
	// Either change stops the worker. Only a queue failure needs a disconnect event.
	let (cancel, mut stop) = watch::channel(false);
	#[cfg(not(target_os = "android"))]
	let (confirm, answer) = (request == Request::Offer).then(tokio::sync::oneshot::channel).unzip();
	let worker = thread::Builder::new().spawn(move || {
		let Ok(runtime) = Builder::new_current_thread().enable_all().build() else {
			sink.emit(7, LOST, &[]);
			return;
		};
		let result = runtime.block_on(async {
			let mut active = None;
			#[cfg(not(target_os = "android"))]
			let mut resolved = None;
			#[cfg(not(target_os = "android"))]
			let check = request == Request::Check;
			#[cfg(not(target_os = "android"))]
			let setup = async {
				let peer = credentials?;
				let net = Network::read().await.map_err(|_| NO_TAILNET)?;
				if address.is_empty() {
					return discover(net, &sink).await.map(|_| None);
				}
				let device = destination(&net, &address, peer.is_some()).await;
				let device = device.ok_or(if check { OFFLINE } else { LOST })?;
				let host = SocketAddr::new(device.ip, PORT);
				let Some(peer) = peer else {
					if !device.can_host() {
						return Err(LOST);
					}
					return enroll(device, host, &sink).await.map(|_| None);
				};
				if check {
					let answer = timeout(
						Duration::from_secs(3),
						look(device.local, &peer.0, host, &peer.1, false),
					);
					let result = answer.await.map_err(|_| LOST)?.map_err(|e| match e.kind() {
						// Status 1 means unknown on Home. An older host still supports Connect.
						ErrorKind::Unsupported => 1,
						_ => connect_error(e),
					});
					if !address.contains('/')
						&& (device.matches(&address, true) || matches!(result, Ok(_) | Err(BUSY | PAIRING)))
					{
						resolved = Some(device.token());
					} else if matches!(result, Ok((_, true))) {
						resolved = Some("laptop".into());
					}
					return result.map(|_| None);
				}
				let mut offer = None;
				if let Some(answer) = answer {
					let expires = tokio::time::Instant::now() + Duration::from_secs(30);
					let ticket = availability(device.local, &peer.0, host, &peer.1, true)
						.await
						.map_err(connect_error)?
						.ok_or(0u32)?;
					sink.emit(15, 0, &ticket);
					// A plain status never replaces the outstanding offer.
					let watch = async {
						loop {
							sleep(Duration::from_secs(2)).await;
							match status(device.local, &peer.0, host, &peer.1).await {
								Ok(()) => return 0,
								Err(e) if e.kind() == ErrorKind::ResourceBusy => {},
								Err(e) => return connect_error(e),
							}
						}
					};
					select! {
						biased;
						code = watch => return Err(code),
						_ = tokio::time::sleep_until(expires) => return Err(OFFER_EXPIRED),
						key = answer => if key.ok() != Some(ticket) { return Err(OFFER_EXPIRED) },
					}
					let current = Network::read().await.map_err(|_| NO_TAILNET)?;
					if destination(&current, &address, true).await != Some(device) {
						return Err(NO_TAILNET);
					}
					if tokio::time::Instant::now() >= expires {
						return Err(OFFER_EXPIRED);
					}
					offer = Some(ticket);
				}
				open(device.local, &peer.0, host, &peer.1, offer.as_ref())
					.await
					.map(Some)
					.map_err(|e| match connect_error(e) {
						BUSY if offer.is_some() => OFFER_EXPIRED,
						reason => reason,
					})
			};
			#[cfg(target_os = "android")]
			let setup = operation.begin(&sink);
			let attempt = async {
				let Some(conn) = setup.await? else { return Ok(()) };
				let conn = active.insert(conn);
				let reason = match stream(conn, &outbox, &shown, &sink, &output, packets).await {
					Err(e) if e.kind() == ErrorKind::InvalidData => DISPLAY,
					_ => LOST,
				};
				Err(conn.close_reason().as_ref().map_or(reason, close_reason))
			};
			let result = select! {
				biased;
				_ = stop.changed() => if *stop.borrow() { Err(LOST) } else { Ok(()) },
				// A check reports exactly one status unless cancelled.
				result = attempt => match result {
					#[cfg(not(target_os = "android"))]
					result if check => {
						sink.emit(12, result.err().unwrap_or(0), resolved.as_deref().unwrap_or_default().as_bytes());
						Ok(())
					},
					result => result,
				},
			};
			if let Some(conn) = active {
				conn.close(0u32.into(), b"");
			}
			// Also allow Quinn to close an attempt cancelled between open and ready.
			if length != 0 {
				sleep(Duration::from_millis(5)).await;
			}
			result
		});
		runtime.shutdown_background();
		if let Err(reason) = result {
			sink.emit(7, reason, &[]);
		}
	});
	match worker {
		Ok(worker) => Box::into_raw(Box::new(Session {
			#[cfg(not(target_os = "android"))]
			confirm: Mutex::new(confirm),
			commands,
			size,
			cancel,
			worker,
			audio,
		})),
		Err(_) => ptr::null_mut(),
	}
}

/// # Safety
/// Use a live handle, never concurrently with lumen_stop. Nonempty data must be readable.
/// Serialize input and clipboard events (kinds 1–7) on one thread to preserve their order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_send(
	session: *mut Session,
	kind: u32,
	a: i32,
	b: i32,
	c: i32,
	data: *const u8,
	length: usize,
) -> i32 {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return -1;
	};
	#[cfg(not(target_os = "android"))]
	if kind == 10 && length == 32 && !data.is_null() {
		let Some(tx) = session.confirm.lock().unwrap().take() else {
			return -1;
		};
		return tx.send(unsafe { *data.cast::<[u8; 32]>() }).map_or(-1, |()| 0);
	}
	if *session.cancel.borrow() || (length != 0 && (kind != 7 || length > MAX_TEXT || data.is_null())) {
		return -1;
	}
	if let (14, 200..=65535, 200..=65535, 0) = (kind, a, b, c) {
		session.size.store((a as u32) << 16 | b as u32, Ordering::Relaxed);
		return 0;
	}
	let Some(tx) = session.commands.get() else { return -1 };
	let sent = match (kind, a, b, c) {
		(1, 0..=65535, 0..=65535, 0) => {
			let mut packet = BytesMut::with_capacity(13);
			packet.put_u8(0x90);
			packet.put_u32(tx.seq.fetch_add(1, Ordering::Relaxed));
			packet.put_u16(a as u16);
			packet.put_u16(b as u16);
			packet.put_u32(tx.required.load(Ordering::Relaxed));
			tx.motion.send(packet.freeze()).is_ok()
		},
		(2, 0..=65535, 0..=65535, 1..=3 | 0x101..=0x103)
		| (3, 1..=65535, 0 | 1, 0)
		| (3, 58, 0 | 1, 1)
		| (3, 0..=65535, 0, 2..=18)
		| (4, -32768..=32767, -32768..=32767, _)
		| (5, 0..=2, 0, 0)
		| (6, 30 | 44..=47, 0, 0)
		| (6, 44 | 47, 1, 0) => {
			let seq = tx.seq.fetch_add(1, Ordering::Relaxed);
			// A faster motion datagram must wait for preceding clicks and scrolls on the stream.
			if kind == 5 && a != 0 {
				tx.paused.store(a == i32::from(media::PAUSE), Ordering::Relaxed);
				tx.pauses.notify_one();
			}
			if matches!(kind, 2 | 4 | 5) {
				tx.required.store(seq, Ordering::Relaxed);
			}
			let mut packet = BytesMut::with_capacity(14);
			packet.put_u32(seq);
			packet.put_slice(&[kind as u8, u8::from(tx.lease)]);
			packet.put_u16(a as u16);
			packet.put_u16(b as u16);
			if kind == 4 {
				packet.put_i32(c);
			} else if kind == 6 && a == 47 {
				// A paste can overtake text on the separate clipboard stream.
				packet.put_u16(tx.copies.load(Ordering::Relaxed));
			} else {
				packet.put_u16(c as u16);
			}
			tx.ordered.try_send(packet.freeze()).is_ok()
		},
		(9, 0, 0, 0) if NATIVE_CLIPBOARD && length == 0 => tx.clipboard.try_send(Vec::new()).is_ok(),
		(7, 0, 0, 0) if !NATIVE_CLIPBOARD && length != 0 => {
			let text = unsafe { slice::from_raw_parts(data, length) };
			if text.contains(&0) || str::from_utf8(text).is_err() || tx.clipboard.try_send(text.to_vec()).is_err() {
				return -1;
			}
			tx.copies.fetch_add(1, Ordering::Relaxed);
			true
		},
		(13, 0..=1000, 0, 0) => {
			session.audio.device.store(a as u64, Ordering::Relaxed);
			true
		},
		(8, _, 0 | 1, 0) => tx.decoded.try_send((a as u32, b == 0)).is_ok(),
		(11, 0..=5, 0..=65535, 0) => tx.apps.send((a as u8, b as u16)).is_ok(),
		(12, 0, 0, 0) | (12, 200..=65535, 200..=65535, 0) => tx.shape.send([a as u16, b as u16]).is_ok(),
		(15, 0 | 1, 0, 0) => tx.typing.send(a == 1).is_ok(),
		_ => return -1,
	};
	if !sent && matches!(kind, 2..=6 | 8) {
		// Never silently lose a release or decoder feedback under congestion.
		let _ = session.cancel.send(true);
	}
	if sent { 0 } else { -1 }
}

/// # Safety
/// Call only from the audio render thread with a live handle, and stop that thread before
/// lumen_stop. Both buffers must hold `frames` floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_audio(session: *mut Session, frames: u32, left: *mut f32, right: *mut f32) {
	if left.is_null() || right.is_null() {
		return;
	}
	let (left, right) = unsafe {
		(
			slice::from_raw_parts_mut(left, frames as usize),
			slice::from_raw_parts_mut(right, frames as usize),
		)
	};
	// Only this thread plays, and the worker locks once at stream start.
	if let Some(audio) = unsafe { session.as_ref() }.map(|s| &s.audio)
		&& let Ok(mut state) = audio.state.try_lock()
		&& let (packets, Some(playout)) = &mut *state
	{
		let elapsed = audio.epoch.elapsed();
		// The picture has to wait here only for what the desktop's players don't wait for.
		let waited = audio.waited.load(Ordering::Relaxed) as f64;
		playout.output = (audio.device.load(Ordering::Relaxed) as f64 - waited) / 1e3;
		playout.render(packets.try_iter(), left, right, elapsed.as_secs_f64());
		if playout.stats.played > 50 {
			let ms = playout.stats.target * 1e3;
			audio.sound.store(ms as u64, Ordering::Relaxed);
		}
		if cfg!(any(target_os = "macos", target_os = "android")) {
			let sample = playout.audible_delay(left, right).map_or(0, |delay| {
				((elapsed.as_millis() as u64) << 32) | (delay * 1e6) as u32 as u64
			});
			audio.timing.store(sample, Ordering::Relaxed);
		}
	} else {
		left.fill(0.0);
		right.fill(0.0);
	}
}

/// # Safety
/// Read only while the session is alive. Zero means no recent audible output. What the desktop's players wait for
/// already is left out, so the rest can be below zero.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_audio_delay(session: *mut Session) -> f64 {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return 0.0;
	};
	session.audio.rest()
}

/// # Safety
/// Use a live handle after stopping the render thread. `buffer` must hold `capacity` bytes.
/// Writes a NUL-terminated summary without private data and returns its length, zero if none.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_audio_summary(session: *mut Session, buffer: *mut u8, capacity: usize) -> usize {
	let Some(summary) = (unsafe { session.as_ref() })
		.filter(|_| !buffer.is_null() && capacity > 0)
		.and_then(|session| session.audio.summary())
	else {
		return 0;
	};
	let length = summary.len().min(capacity - 1);
	unsafe {
		ptr::copy_nonoverlapping(summary.as_ptr(), buffer, length);
		*buffer.add(length) = 0;
	}
	length
}

/// # Safety
/// Consume a live handle exactly once outside its callback, after the last send.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_stop(session: *mut Session) {
	if !session.is_null() {
		let session = unsafe { Box::from_raw(session) };
		let _ = session.cancel.send(false);
		let _ = session.worker.join();
	}
}

#[cfg(not(target_os = "android"))]
async fn destination<'a>(net: &'a Network, address: &str, saved: bool) -> Option<&'a Device> {
	let legacy = saved && !address.contains('/');
	let selected = net
		.peers
		.iter()
		.filter(|d| d.matches(address, saved))
		.min_by_key(|d| d.ip.is_ipv6());
	if selected.is_some() || !legacy {
		return selected;
	}
	// A saved hostname may be an alias. Only the pinned session may use DNS,
	// and the resolved address must still belong to an eligible Tailscale peer.
	let mut addrs = timeout(Duration::from_secs(3), tokio::net::lookup_host((address, PORT)))
		.await
		.ok()?
		.ok()?;
	addrs.find_map(|addr| net.peers.iter().find(|d| d.ip == addr.ip()))
}

#[cfg(not(target_os = "android"))]
async fn discover(net: Network, sink: &Sink) -> Result<(), u32> {
	let hosts = net.peers.into_iter().filter(Device::can_host);
	let (phones, computers): (Vec<_>, Vec<_>) = hosts.partition(|d| d.os == "android");
	let probe = |device: Device| async move {
		let answer = pair::probe(device.local, (device.ip, PORT).into()).await;
		answer.ok().map(|_| device)
	};
	let report = |found: &mut Vec<Device>, more: u32| {
		found.sort_by_key(|d| (d.name.clone(), d.ip.is_ipv6()));
		found.dedup_by(|a, b| a.id == b.id);
		let row = |d: &Device| d.token() + if d.os == "android" { "/phone" } else { "" };
		let tokens = found.iter().map(row).collect::<Vec<_>>().join("\n");
		sink.emit(10, more, tokens.as_bytes());
	};
	// A phone is often asleep and answers late or never. It must not hold up the computers.
	let mut late: tokio::task::JoinSet<_> = phones.into_iter().map(probe).collect();
	let mut found = Vec::new();
	let mut peers = computers.into_iter();
	let mut probes = tokio::task::JoinSet::new();
	loop {
		for device in peers.by_ref().take(8 - probes.len()) {
			probes.spawn(probe(device));
		}
		let Some(result) = probes.join_next().await else { break };
		found.extend(result.ok().flatten());
	}
	if !late.is_empty() {
		report(&mut found, 1);
	}
	while let Some(result) = late.join_next().await {
		found.extend(result.ok().flatten());
	}
	report(&mut found, 0);
	Ok(())
}

fn close_reason(error: &ConnectionError) -> u32 {
	match error {
		ConnectionError::ApplicationClosed(close) => match close.error_code.into_inner() {
			1 => BUSY,
			4 => TAKEN_OVER,
			2 if close.reason == lumen_protocol::HOST_DISCONNECTED => HOST_DISCONNECTED,
			2 => DISPLAY,
			3 => IDENTITY,
			_ => LOST,
		},
		// QUIC maps TLS alerts to the 0x100 range.
		ConnectionError::TransportError(error) if (0x100..0x200).contains(&u64::from(error.code)) => IDENTITY,
		ConnectionError::ConnectionClosed(close) if (0x100..0x200).contains(&u64::from(close.error_code)) => IDENTITY,
		_ => LOST,
	}
}

fn connect_error(error: io::Error) -> u32 {
	match error.kind() {
		ErrorKind::ResourceBusy => BUSY,
		ErrorKind::WouldBlock => PAIRING,
		ErrorKind::PermissionDenied => IDENTITY,
		ErrorKind::AddrNotAvailable | ErrorKind::NetworkUnreachable => NO_TAILNET,
		_ => match error.get_ref() {
			Some(cause) if cause.is::<quinn::rustls::Error>() => IDENTITY,
			Some(cause) => cause.downcast_ref().map_or(LOST, close_reason),
			None => LOST,
		},
	}
}

#[cfg(not(target_os = "android"))]
async fn enroll(device: &Device, host: SocketAddr, sink: &Sink) -> Result<(), u32> {
	let tcp = pair::dial(device.local, host).await.map_err(|_| LOST)?;
	let remote = tcp.peer_addr().map_err(|_| LOST)?;
	let local = tcp.local_addr().map_err(|_| LOST)?.ip();
	let verify = async || {
		if tailnet::identify(local, remote, "tcp").await.as_ref().ok() != Some(device) {
			return Err(io::Error::from(ErrorKind::NetworkUnreachable));
		}
		Ok(())
	};
	verify().await.map_err(|_: io::Error| NO_TAILNET)?;
	pair_device(tcp, device.os != "linux", sink, verify).await
}

// Event 16 reads only this request's local decision. The protocol still
// watches the same TLS connection and enforces the original approval deadline.
async fn wait_for_comparison(sink: &Sink) -> io::Result<()> {
	loop {
		match sink.emit(16, 0, &[]) {
			1 => return Ok(()),
			0 => sleep(Duration::from_millis(100)).await,
			_ => return Err(ErrorKind::PermissionDenied.into()),
		}
	}
}

#[cfg(not(target_os = "android"))]
async fn pair_device(
	tcp: tokio::net::TcpStream,
	compare: bool,
	sink: &Sink,
	verify: impl AsyncFnOnce() -> io::Result<()>,
) -> Result<(), u32> {
	let mut pending = false;
	let mut failure = None;
	let stage = async |identity: &Identity, pin: &CertificateDer<'static>| {
		if compare {
			wait_for_comparison(sink).await?;
		}
		verify().await?;
		let reply = sink.emit(11, 0, &Peer::encode(identity, pin));
		if reply != 0 {
			failure = (reply == 9).then_some(9);
			return Err(ErrorKind::ConnectionAborted.into());
		}
		Ok(())
	};
	let later = |later: bool| {
		sink.emit(25, later.into(), &[]);
	};
	let result = if compare {
		pair::enroll_code(
			tcp,
			|digits| {
				pending = true;
				sink.emit(1, 0, &digits);
			},
			later,
			stage,
		)
		.await
	} else {
		pair::enroll(
			tcp,
			|binding, replacing| {
				pending = true;
				sink.emit(1, replacing.into(), binding.as_slice().as_flattened());
			},
			later,
			stage,
		)
		.await
	};
	let (identity, pin) = result.map_err(|e| match e.kind() {
		ErrorKind::NetworkUnreachable => NO_TAILNET,
		_ if failure.is_some() => failure.unwrap(),
		ErrorKind::PermissionDenied if e.get_ref().is_some_and(|e| e.is::<pair::Denied>()) => DENIED,
		ErrorKind::PermissionDenied | ErrorKind::ResourceBusy => DECLINED,
		ErrorKind::TimedOut if pending => EXPIRED,
		_ => LOST,
	})?;
	let peer = Peer(identity, pin);
	sink.emit(2, 0, &Peer::encode(&peer.0, &peer.1));
	Ok(())
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
async fn paste_count(requests: &mpsc::Sender<tokio::sync::oneshot::Sender<bool>>, copies: &AtomicU16) -> Option<u16> {
	let (reply, wait) = tokio::sync::oneshot::channel();
	match requests.try_send(reply) {
		// Without sync, allow the host's own clipboard at the last accepted count.
		Err(mpsc::error::TrySendError::Closed(_)) => {},
		Err(mpsc::error::TrySendError::Full(_)) => return None,
		Ok(()) => {
			if !matches!(timeout(Duration::from_secs(2), wait).await, Ok(Ok(true))) {
				return None;
			}
		},
	}
	Some(copies.load(Ordering::Relaxed))
}

/// One lost packet holds up the input stream for a round trip or more. Repeat the newest records
/// beside it through a short outage, and through a longer one until the desktop is heard.
struct Copies {
	before: u32,
	recent: VecDeque<(Instant, Bytes)>,
	due: Option<Instant>,
	/// The rhythm allows no copy before this.
	turn: Instant,
	received: u64,
	heard: Instant,
}

impl Copies {
	const FIRST: Duration = Duration::from_millis(3);
	const NEXT: Duration = Duration::from_millis(25);
	/// At most 60 copies a second while input goes on, one to spare. So a key after a rest is still quick.
	const RHYTHM: Duration = Duration::from_micros(16_667);
	/// Covers an outage of 0.2 s. Packets that are only held up arrive no later than their copies.
	const KEEP: Duration = Duration::from_millis(200);
	const SILENCE: Duration = Duration::from_millis(100);

	fn new(now: Instant) -> Self {
		Self {
			before: 0,
			recent: VecDeque::new(),
			due: None,
			turn: now,
			received: 0,
			heard: now,
		}
	}

	fn forget(&mut self) {
		if let Some((_, record)) = self.recent.pop_front() {
			self.before = u32::from_be_bytes(record[..4].try_into().unwrap());
		}
	}

	fn add(&mut self, record: Bytes, now: Instant) {
		if self.recent.is_empty() {
			self.heard = now;
		}
		// Together they must fit in one datagram.
		if self.recent.len() == 64 {
			self.forget();
		}
		self.recent.push_back((now, record));
		let first = self.turn.max(now + Self::FIRST);
		self.due = Some(self.due.map_or(first, |due| due.min(first)));
	}

	/// Call when due, with the number of packets received so far.
	fn next(&mut self, received: u64, now: Instant) -> Option<Bytes> {
		self.turn = now.max(self.turn + Self::RHYTHM);
		if received != self.received {
			if now - self.heard >= Self::SILENCE {
				self.recent.iter_mut().for_each(|(at, _)| *at = now); // None of it may have arrived.
			}
			(self.received, self.heard) = (received, now);
		}
		let silent = now - self.heard;
		while silent < Self::SILENCE && self.recent.front().is_some_and(|(at, _)| now - *at >= Self::KEEP) {
			self.forget();
		}
		let long = silent >= 3 * Self::SILENCE;
		let next = if long { Self::SILENCE } else { Self::NEXT };
		self.due = (!self.recent.is_empty()).then(|| now + next);
		self.due?;
		let mut copy = BytesMut::with_capacity(5 + 14 * self.recent.len());
		copy.put_u8(media::COPY);
		copy.put_u32(self.before);
		for (_, record) in &self.recent {
			copy.extend_from_slice(record);
		}
		Some(copy.freeze())
	}
}

/// Send pointer moves. Nothing would correct a lost last one, so repeat it twice, and for as long as
/// the desktop is silent. A repeat keeps the number of the original, so the host uses only one of them.
async fn point(
	moves: &mut watch::Receiver<Bytes>,
	required: &AtomicU32,
	received: impl Fn() -> u64,
	idle: impl Fn() -> bool,
	send: impl AsyncFn(Bytes) -> bool,
) {
	use tokio::time::Instant;
	let (mut left, mut heard, mut again) = (0u32, 0, Instant::now());
	loop {
		let packet = select! {
			moved = moves.changed() => {
				if moved.is_err() {
					break;
				}
				(left, again) = (2, Instant::now() + Duration::from_millis(30));
				moves.borrow_and_update().clone()
			},
			_ = sleep_until(again), if left > 0 => {
				again = Instant::now() + Duration::from_millis(120);
				let (new, packet) = {
					let position = moves.borrow();
					(position.has_changed(), position.clone())
				};
				// One that arrives just now goes out by itself and gets repeats of its own.
				if new {
					continue;
				}
				// A later click or scroll brought its own position.
				if packet[9..] != required.load(Ordering::Relaxed).to_be_bytes() {
					left = 0;
					continue;
				}
				// Something waits for the congestion window, perhaps the original itself.
				if !idle() {
					continue;
				}
				let count = received();
				left = (left - 1).max(u32::from(count == heard));
				heard = count;
				packet
			},
		};
		if !send(packet).await {
			break;
		}
	}
}

async fn stream(
	conn: &Connection,
	commands: &OnceLock<Controls>,
	size: &AtomicU32,
	sink: &Sink,
	output: &Output,
	packets: SyncSender<Arrival>,
) -> io::Result<()> {
	let (receiver, width, height, flags) = Receiver::start(conn).await?;
	let mut input = conn.open_uni().await?;
	input.set_priority(1).map_err(io::Error::other)?;
	input.write_all(b"I").await?;
	let (ordered, mut records) = mpsc::channel(128);
	let (motion, mut moves) = watch::channel(Bytes::new());
	let (decoded, feedback) = mpsc::channel(32);
	let (clipboard, mut text) = mpsc::channel(2);
	let (list, taps) = mpsc::unbounded_channel();
	let (shape, shapes) = watch::channel([0; 2]);
	let (typing, typed) = watch::channel(false);
	if flags & 2 == 0 {
		text.close();
	}
	let _ = commands.set(Controls {
		lease: flags & media::INPUT_LEASE != 0,
		seq: AtomicU32::new(1),
		required: AtomicU32::new(0),
		copies: AtomicU16::new(0),
		motion,
		ordered,
		decoded,
		clipboard,
		apps: list,
		paused: false.into(),
		pauses: Default::default(),
		shape,
		typing,
	});
	let Controls { paused, pauses, .. } = commands.get().unwrap();
	sink.emit(3, u32::from(width) << 16 | u32::from(height), &[flags]);
	let stopped = input.stopped();
	#[cfg(all(target_os = "linux", feature = "wayland"))]
	let (paste, requests) = mpsc::channel(1);
	#[cfg(all(target_os = "linux", feature = "wayland"))]
	let copies = &commands.get().unwrap().copies;
	let received = || conn.stats().udp_rx.datagrams;
	let room = conn.datagram_send_buffer_space();
	let idle = || conn.datagram_send_buffer_space() >= room;
	let keys = async {
		let mut held = std::collections::HashSet::new();
		let mut repeats = Copies::new(Instant::now());
		loop {
			// Keep the lease alive while a Wayland paste waits for the current selection.
			#[cfg(not(all(target_os = "linux", feature = "wayland")))]
			let mut next = std::pin::pin!(records.recv());
			#[cfg(all(target_os = "linux", feature = "wayland"))]
			let mut next = std::pin::pin!(async {
				loop {
					let packet = records.recv().await?;
					if flags & 2 != 0 && packet[4] == 6 && packet[7] == 47 {
						let Some(required) = paste_count(&paste, copies).await else {
							continue;
						};
						let mut packet = BytesMut::from(&packet[..]);
						packet[10..].copy_from_slice(&required.to_be_bytes());
						return Some(packet.freeze());
					}
					return Some(packet);
				}
			});
			let mut pulse = Instant::now() + Duration::from_millis(90);
			let packet = loop {
				select! {
					packet = &mut next => break packet,
					_ = sleep_until(pulse.into()), if !held.is_empty() => {
						let beat = conn.send_datagram_wait(Bytes::from_static(media::HELD));
						let _ = timeout(Duration::from_millis(10), beat).await;
						pulse = Instant::now() + Duration::from_millis(90);
					}
					_ = sleep_until(repeats.due.unwrap_or(pulse).into()), if repeats.due.is_some() => {
						// Skip a copy while the congestion window holds anything back.
						let copy = repeats.next(received(), Instant::now());
						if let Some(copy) = copy.filter(|_| idle()) {
							let _ = conn.send_datagram(copy);
						}
					}
				}
			};
			let Some(packet) = packet else { break };
			timeout(Duration::from_secs(1), input.write_all(&packet)).await??;
			if flags & media::INPUT_COPIES != 0 {
				repeats.add(packet.clone(), Instant::now());
			}
			if packet[5] != 0 {
				let (code, down) = match packet[4] {
					2 => (u16::from(packet[11]), packet[10] != 0),
					// Synchronizing Caps Lock is a state update, not a held key.
					3 if packet[11] == 0 => (u16::from_be_bytes([packet[6], packet[7]]), packet[9] != 0),
					5 => {
						held.clear();
						continue;
					},
					_ => continue,
				};
				if down {
					held.insert((packet[4], code));
				} else {
					held.remove(&(packet[4], code));
				}
			}
		}
		Ok(())
	};
	let required = &commands.get().unwrap().required;
	let pointer = point(&mut moves, required, received, idle, async |packet| {
		let sent = timeout(Duration::from_millis(10), conn.send_datagram_wait(packet)).await;
		!matches!(sent, Ok(Err(_)))
	});
	let sync = async {
		if flags & 2 != 0 {
			#[cfg(all(target_os = "linux", feature = "wayland"))]
			if text.recv().await.is_some_and(|message| message.is_empty()) {
				let pastes = clipboard::wayland::Pastes { requests, copies };
				let _ = clipboard::wayland::viewer(conn, pastes).await;
			}
			#[cfg(not(all(target_os = "linux", feature = "wayland")))]
			let _ = sync_text(conn, text, sink).await;
			if conn.close_reason().is_none() {
				sink.emit(8, 2, &[]);
			}
		}
		std::future::pending::<()>().await
	};
	// A clipboard write can fill the window. Repeating Quinn's default limit
	// wakes it to check for new space without sending a heartbeat.
	let wake = async {
		loop {
			sleep(Duration::from_millis(100)).await;
			conn.set_max_concurrent_uni_streams(100u32.into());
		}
	};
	// Older hosts ignore the request. Never infer video loss from the return path.
	let quality = async {
		let mut later = Later::default();
		loop {
			sleep(Duration::from_secs(1)).await;
			if paused.load(Ordering::Relaxed) {
				continue;
			}
			let _ = timeout(
				Duration::from_millis(1),
				conn.send_datagram_wait(Bytes::from_static(&[QUALITY])),
			)
			.await;
			let device = output.device.load(Ordering::Relaxed);
			if device != u64::MAX {
				let ms = later.next(output.sound.load(Ordering::Relaxed) as u32, device as u32);
				let packet = [&[LATER][..], &(ms as u16).to_be_bytes()].concat();
				let _ = timeout(Duration::from_millis(1), conn.send_datagram_wait(packet.into())).await;
			}
		}
	};
	select! {
		biased;
		_ = conn.closed() => Ok(()),
		() = silence(conn, sink, paused), if cfg!(target_os = "android") => unreachable!(),
		_ = stopped => Ok(()),
		result = keys => result,
		_ = pointer => Ok(()),
		_ = sync => Ok(()),
		_ = async {
			if flags & 4 != 0 {
				let _ = cursors(conn, sink).await;
				sink.emit(9, 0, &[]);
			}
			std::future::pending::<()>().await
		} => unreachable!(),
		result = play(receiver, feedback, pauses, flags, sink, output, packets) => result,
		() = wake => unreachable!(),
		() = quality => unreachable!(),
		() = extras(conn, (flags, size), taps, (shapes, typed), [width, height], sink) => unreachable!(),
	}
}

/// Event 19 says what the desktop offers, 0 if nothing, as an older one. lumen_send then refuses kinds 11 and 12.
async fn extras(
	conn: &Connection,
	(flags, size): (u8, &AtomicU32),
	taps: mpsc::UnboundedReceiver<(u8, u16)>,
	(shapes, typing): (watch::Receiver<part::Shape>, watch::Receiver<bool>),
	monitor: [u16; 2],
	sink: &Sink,
) {
	let features = match flags & features::ASK {
		0 => Default::default(),
		_ => {
			let size = size.load(Ordering::Relaxed);
			let size = (size != 0).then_some([(size >> 16) as u16, size as u16]);
			// Every viewer's decoder has been tried with a Mac's small repairs: the Mac's own, Intel's and NVIDIA's on the desktop,
			// and Qualcomm's on a phone.
			features::ask(conn, size, true).await.unwrap_or_default()
		},
	};
	let offered = |kind| {
		features
			.get(&kind)
			.and_then(|value| value.first().copied())
			.unwrap_or(0)
	};
	let (apps, part) = (offered(features::APPS) & 7, offered(features::PART) & 1);
	sink.emit(19, u32::from(apps | part << 3), &[]);
	let shape = (part != 0).then(|| shapes.clone());
	let list = async {
		if apps != 0 {
			open_apps(conn, taps, shape, sink).await;
		}
	};
	let look = async {
		if part != 0 {
			let _ = show_part(conn, shapes, monitor, sink).await;
		}
	};
	let way = async {
		if offered(features::WAY) & 1 != 0 {
			let _ = follow_way(conn, sink).await;
			sink.emit(24, 0, &[]);
		}
	};
	let text = async {
		if offered(features::TEXT) & 1 != 0 {
			let _ = follow_text(conn, typing, monitor, sink).await;
		}
	};
	tokio::join!(list, look, way, text);
	std::future::pending().await
}

/// Event 24 says which computer that one's own viewer shows in front, if any.
async fn follow_way(conn: &Connection, sink: &Sink) -> io::Result<()> {
	let (mut output, mut input) = conn.open_bi().await?;
	output.write_all(&[way::STREAM]).await?;
	loop {
		sink.emit(24, 0, way::read(&mut input).await?.as_bytes());
		sleep(Duration::from_millis(50)).await; // A host that sends them without end has to wait.
	}
}

/// Event 26 says where one types, from when kind 15 says that the app's keyboard is open until it's closed.
async fn follow_text(
	conn: &Connection,
	mut typing: watch::Receiver<bool>,
	[width, height]: [u16; 2],
	sink: &Sink,
) -> io::Result<()> {
	while typing.wait_for(|open| *open).await.is_ok() {
		let (mut output, mut input) = conn.open_bi().await?;
		output.write_all(&[text::STREAM]).await?;
		let places = async {
			while let Ok(place @ [x, y]) = part::read(&mut input).await as io::Result<text::Place>
				&& x < width && y < height
			{
				sink.emit(26, 0, place.map(u16::to_be_bytes).as_flattened());
				sleep(Duration::from_millis(20)).await; // A host that sends them without end has to wait.
			}
			// The host has ended it, or sends nonsense. The next time the keyboard opens, there's a new one.
			let _ = output.finish();
			std::future::pending::<()>().await
		};
		select! {
			() = places => {},
			_ = typing.wait_for(|open| !*open) => {},
		}
	}
	Ok(())
}

/// Kind 12 says which shape the app wants, event 21 which part of the monitor the pictures show from now on.
async fn show_part(
	conn: &Connection,
	mut shapes: watch::Receiver<part::Shape>,
	monitor: [u16; 2],
	sink: &Sink,
) -> io::Result<()> {
	if shapes.wait_for(|shape| *shape != [0; 2]).await.is_err() {
		return Ok(());
	}
	let (mut output, mut input) = conn.open_bi().await?;
	output.write_all(&[part::STREAM]).await?;
	let (newest, mut parts) = watch::channel([0; 4]);
	let send = async {
		loop {
			let shape = *shapes.borrow_and_update();
			part::write(&mut output, shape).await?;
			if shapes.changed().await.is_err() {
				return Ok(());
			}
		}
	};
	let receive = async {
		loop {
			let part: part::Part = part::read(&mut input).await?;
			if !part::fits(part, monitor) {
				return Err(ErrorKind::InvalidData.into());
			}
			newest.send_replace(part);
			tokio::task::yield_now().await;
		}
	};
	// An app moves its whole view for each. A desktop that sends them without end has to wait, and only the newest counts.
	let tell = async {
		while parts.changed().await.is_ok() {
			let part = *parts.borrow_and_update();
			let bytes: Vec<u8> = part.into_iter().flat_map(u16::to_be_bytes).collect();
			sink.emit(21, 0, &bytes);
			sleep(Duration::from_millis(100)).await;
		}
	};
	select! {
		result = send => result,
		result = receive => result,
		() = tell => Ok(()),
	}
}

/// The app opens and closes the list with kind 11.
async fn open_apps(
	conn: &Connection,
	mut requests: mpsc::UnboundedReceiver<(u8, u16)>,
	shape: Option<watch::Receiver<part::Shape>>,
	sink: &Sink,
) {
	while let Some((request, _)) = requests.recv().await {
		if request == 5 && show_apps(conn, &mut requests, &shape, sink).await.is_err() {
			sink.emit(20, 0, &[]);
		}
	}
}

async fn show_apps(
	conn: &Connection,
	requests: &mut mpsc::UnboundedReceiver<(u8, u16)>,
	shape: &Option<watch::Receiver<part::Shape>>,
	sink: &Sink,
) -> io::Result<()> {
	use apps::request::{BRING, HEIGHT, ICON, START, WIDTH};
	let (mut output, mut input) = conn.open_bi().await?;
	output.write_all(&[apps::STREAM]).await?;
	// Results and icons pass only while a question waits for them, so a desktop can't flood the app with them.
	let (results, icons) = (AtomicU32::new(0), AtomicU32::new(0));
	let send = async {
		while let Some((request @ 1.., id)) = requests.recv().await {
			match request {
				BRING | START => _ = results.fetch_add(1, Ordering::Relaxed),
				ICON => _ = icons.fetch_add(1, Ordering::Relaxed),
				_ => {},
			}
			let shape = shape.as_ref().map_or([0; 2], |shape| *shape.borrow());
			if shape != [0; 2] && matches!(request, BRING | START) {
				for (request, length) in [(WIDTH, shape[0]), (HEIGHT, shape[1])] {
					output
						.write_all(&[&[request][..], &length.to_be_bytes()].concat())
						.await?;
				}
			}
			if request < 5 {
				output.write_all(&[&[request][..], &id.to_be_bytes()].concat()).await?;
			}
		}
		Ok(())
	};
	let receive = async {
		let mut order = Vec::new();
		// An app builds a whole page from each list. A desktop that sends them without end has to wait.
		let mut next = Instant::now();
		loop {
			let (kind, content) = apps::read(&mut input).await?;
			if let Some(content) = apps::check(kind, content, &mut order) {
				let open = match kind {
					apps::message::RESULT => Some(&results),
					apps::message::ICON => Some(&icons),
					_ => None,
				};
				let wanted = if let Some(open) = open {
					open.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
						.is_ok()
				} else {
					sleep(next.saturating_duration_since(Instant::now())).await;
					next = Instant::now() + Duration::from_millis(100);
					true
				};
				if wanted {
					sink.emit(20, kind.into(), &content);
				}
			}
			tokio::task::yield_now().await; // Let input run between buffered messages.
		}
	};
	select! {
		result = send => result,
		result = receive => result,
	}
}

/// Report event 17 when nothing arrives for half a second, and when packets return. A still picture
/// can be silent too, so ask for an acknowledgement first. Hosts ignore the empty datagram.
async fn silence(conn: &Connection, sink: &Sink, paused: &std::sync::atomic::AtomicBool) {
	let (mut seen, mut last, mut silent) = (0, Instant::now(), false);
	loop {
		sleep(Duration::from_millis(100)).await;
		let received = conn.stats().udp_rx.datagrams;
		if received != seen || paused.load(Ordering::Relaxed) {
			(seen, last) = (received, Instant::now());
		} else if last.elapsed() >= Duration::from_millis(150) {
			let _ = conn.send_datagram(Bytes::new());
		}
		if silent != (last.elapsed() >= Duration::from_millis(500)) {
			silent = !silent;
			sink.emit(17, silent.into(), &[]);
		}
	}
}

async fn play(
	mut receiver: Receiver,
	mut feedback: mpsc::Receiver<(u32, bool)>,
	pauses: &tokio::sync::Notify,
	flags: u8,
	sink: &Sink,
	output: &Output,
	packets: SyncSender<Arrival>,
) -> io::Result<()> {
	let mut audio = flags & 1 != 0
		&& Playout::new().is_some_and(|playout| output.state.lock().map(|mut s| s.1 = Some(playout)).is_ok());
	if flags & 1 != 0 && !audio {
		sink.emit(8, 1, &[]);
	}
	// The app queues these for its main thread, so a host must not be able to flood it.
	let (mut quality, mut refused) = (Instant::now(), Instant::now());
	let due = |last: &mut Instant| {
		let due = last.elapsed() >= Duration::from_millis(400);
		if due {
			*last = Instant::now();
		}
		due
	};
	loop {
		let frame = select! {
			biased;
			Some((id, success)) = feedback.recv() => {
				receiver.decoded(id, success);
				continue;
			},
			() = pauses.notified() => {
				receiver.restart(); // The viewer's decoder doesn't outlive a pause.
				continue;
			},
			frame = receiver.next() => frame?,
		};
		match frame {
			Event::Video { id, data } => {
				if sink.emit(4, id, data) != 0 {
					receiver.decoded(id, false);
				}
			},
			Event::Audio { seq, data } if audio => output.admit(&packets, seq, &data),
			Event::Audio { .. } => {},
			Event::Quality { rtt_ms, loss_per_mille } if due(&mut quality) => {
				sink.emit(13, u32::from(rtt_ms) << 16 | u32::from(loss_per_mille), &[]);
			},
			Event::Later { ms } => output.waited.store(ms.into(), Ordering::Relaxed),
			Event::Refused { elsewhere } if due(&mut refused) => {
				sink.emit(18, elsewhere.into(), &[]);
			},
			Event::Quality { .. } | Event::Refused { .. } => {},
			Event::AudioUnavailable => {
				if std::mem::take(&mut audio) {
					sink.emit(8, 1, &[]);
				}
			},
		}
	}
}

// Cursor shapes are independent of both the video stream and input. An empty
// shape restores the local arrow when the remote pointer leaves the display.
async fn cursors(conn: &Connection, sink: &Sink) -> io::Result<()> {
	let mut input = conn.accept_uni().await?;
	let mut shape = Vec::new();
	loop {
		let len = input.read_u32().await? as usize;
		if len > 8 + 256 * 256 * 4 {
			return Err(ErrorKind::InvalidData.into());
		}
		shape.resize(len, 0);
		AsyncReadExt::read_exact(&mut input, &mut shape).await?;
		sink.emit(9, 0, &shape);
	}
}

#[cfg(not(all(target_os = "linux", feature = "wayland")))]
async fn sync_text(conn: &Connection, mut text: mpsc::Receiver<Vec<u8>>, sink: &Sink) -> io::Result<()> {
	let (mut output, mut input) = conn.open_bi().await?;
	output.write_all(b"C").await?;
	let stopped = output.stopped();
	let send = async {
		while let Some(value) = text.recv().await {
			clipboard::write(&mut output, &value).await?;
		}
		Ok(())
	};
	let receive = async {
		loop {
			let text = clipboard::read(&mut input).await?;
			if conn.close_reason().is_some() {
				return Ok(());
			}
			sink.emit(6, 0, text.as_bytes());
			tokio::task::yield_now().await; // Let input run between buffered copies.
		}
	};
	select! {
		_ = stopped => Ok(()),
		result = send => result,
		result = receive => result,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use pair::generate_identity;

	static NO_SIZE: AtomicU32 = AtomicU32::new(0);

	#[tokio::test]
	async fn comparison_waits_for_both_and_observes_withdrawal() {
		#[derive(Default)]
		struct View {
			digits: Vec<u8>,
			events: Vec<u32>,
			decisions: std::collections::VecDeque<i32>,
			waiting: Arc<tokio::sync::Notify>,
		}
		unsafe extern "C" fn event(ctx: *mut c_void, kind: u32, _: u32, data: *const u8, n: usize) -> i32 {
			let view = unsafe { &mut *ctx.cast::<View>() };
			view.events.push(kind);
			if kind == 1 {
				view.digits = unsafe { slice::from_raw_parts(data, n) }.to_vec();
			}
			if kind == 16 {
				view.waiting.notify_one();
				return view.decisions.pop_front().unwrap_or(0);
			}
			0
		}
		let ip = "127.0.0.1".parse().unwrap();
		let host = generate_identity().unwrap();
		let socket = pair::bind((ip, 0).into()).unwrap();
		// Viewer first, host first, viewer cancels, host denies after Allow.
		for (decisions, expected) in [
			(vec![1], Ok(())),
			(vec![0, 1], Ok(())),
			(vec![-1], Err(DECLINED)),
			(vec![], Err(DENIED)),
		] {
			let deny = decisions.is_empty();
			let mut view = View {
				decisions: decisions.into(),
				..Default::default()
			};
			let waiting = view.waiting.clone();
			let sink = Sink {
				callback: event,
				context: ptr::from_mut(&mut view).cast(),
			};
			let client = pair::dial(ip, socket.local_addr().unwrap()).await.unwrap();
			let (mut tcp, _) = socket.accept().await.unwrap();
			let mut digits = [0; 6];
			let mut saved = false;
			let answer = async {
				assert_eq!(pair::enrolling(&mut tcp).await.unwrap(), Some(true));
				pair::request(
					tcp,
					&host,
					false,
					true,
					async |proof, _| {
						let pair::Approval::Compare(code) = proof else { panic!() };
						digits = code;
						Ok(Some(async {
							if deny {
								waiting.notified().await;
								return true;
							}
							std::future::pending().await
						}))
					},
					async || Ok(()),
					async |_| {
						saved = true;
						Ok(())
					},
				)
				.await
			};
			let (viewer, host) = tokio::join!(pair_device(client, true, &sink, async || Ok(())), answer);
			assert_eq!(view.digits, digits);
			assert_eq!(viewer, expected);
			assert_eq!((host.is_ok(), saved), (viewer.is_ok(), viewer.is_ok()));
			assert_eq!(view.events.contains(&11), saved);
			assert_eq!(view.events.contains(&2), saved);
			assert!(view.decisions.is_empty());
		}
	}

	/// AccessTest.kt checks the same three certificates on the phone.
	#[test]
	fn a_computer_has_the_same_face_everywhere() {
		let faces = [&b"pin"[..], b"studio", b"certificate"].map(|pin| {
			let identity = Identity {
				certificate: vec![1].into(),
				key: PrivatePkcs8KeyDer::from(vec![2]).into(),
			};
			let bytes = Peer::encode(&identity, &pin.to_vec().into());
			unsafe { lumen_face(bytes.as_ptr(), bytes.len()) }
		});
		assert_eq!(faces, [12, 21, 6]);
		assert_eq!(unsafe { lumen_face(b"no".as_ptr(), 2) }, -1);
	}

	#[test]
	fn desktop_close_reasons() {
		for (code, message, expected) in [
			(1u32, "", BUSY),
			(2, "session ended", DISPLAY),
			(2, "disconnected by host", HOST_DISCONNECTED),
			(4, "", 13),
			(5, "", LOST),
			(6, "disconnected by host", LOST),
		] {
			let close = quinn::ApplicationClose {
				error_code: code.into(),
				reason: Bytes::from_static(message.as_bytes()),
			};
			assert_eq!(close_reason(&ConnectionError::ApplicationClosed(close)), expected);
		}
	}

	#[test]
	fn takeover_confirmation_is_handle_local_and_single_use() {
		let (tx, mut rx) = tokio::sync::oneshot::channel();
		let mut handle = Session {
			confirm: Mutex::new(Some(tx)),
			commands: Arc::default(),
			size: Default::default(),
			cancel: watch::channel(false).0,
			worker: thread::spawn(|| ()),
			audio: Arc::new(Output::new(sync_channel(1).1)),
		};
		let mut ticket = [17; 32];
		let mut send = |data, len| unsafe { lumen_send(&mut handle, 10, 0, 0, 0, data, len) };
		assert_eq!(send(ptr::null(), 32), -1);
		assert_eq!(send(ticket.as_ptr(), 31), -1);
		assert_eq!(send(ticket.as_ptr(), 32), 0);
		ticket.fill(0);
		assert_eq!(send(ticket.as_ptr(), 32), -1);
		assert_eq!(rx.try_recv().unwrap(), [17; 32]);
		handle.worker.join().unwrap();
	}

	#[test]
	fn keychain_blob_requires_all_three_fields() {
		let peer = Peer(generate_identity().unwrap(), generate_identity().unwrap().certificate);
		let mut blob = Peer::encode(&peer.0, &peer.1);
		let parsed = Peer::parse(&blob).unwrap();
		assert!(parsed.0.key == peer.0.key && parsed.0.certificate == peer.0.certificate && parsed.1 == peer.1);
		for len in 0..blob.len() {
			assert!(Peer::parse(&blob[..len]).is_none());
		}
		blob.push(0);
		assert!(Peer::parse(&blob).is_none());
	}

	fn handle(commands: Controls) -> (*mut Session, watch::Receiver<bool>) {
		let (cancel, stopped) = watch::channel(false);
		let session = Session {
			#[cfg(not(target_os = "android"))]
			confirm: Mutex::new(None),
			commands: Arc::new(OnceLock::from(commands)),
			size: Default::default(),
			cancel,
			worker: thread::spawn(|| ()),
			audio: Arc::new(Output::new(sync_channel(1).1)),
		};
		(Box::into_raw(Box::new(session)), stopped)
	}

	#[tokio::test(flavor = "current_thread")]
	async fn the_host_hears_how_late_the_sound_is_and_its_signals_arrive() {
		/// Remembers why a key wasn't typed.
		unsafe extern "C" fn event(why: *mut c_void, kind: u32, seq: u32, _: *const u8, _: usize) -> i32 {
			if kind == 18 {
				unsafe { &*why.cast::<AtomicU32>() }.store(seq, Ordering::Relaxed);
			}
			0
		}
		let why = AtomicU32::new(9);
		let sink = Sink {
			callback: event,
			context: ptr::from_ref(&why).cast_mut().cast(),
		};
		let ip = "127.0.0.1".parse().unwrap();
		let (host, viewer) = (generate_identity().unwrap(), generate_identity().unwrap());
		let listener = lumen_protocol::Listener::bind((ip, 0).into(), &host, ip, viewer.certificate.clone()).unwrap();
		let (desktop, conn) = tokio::join!(
			async { listener.request().await.unwrap().admit().await.unwrap() },
			lumen_protocol::connect(ip, &viewer, listener.local_addr().unwrap(), &host.certificate)
		);
		media::display(&desktop, 1280, 720, 1).await.unwrap();
		let (conn, commands, (packets, queued)) = (conn.unwrap(), OnceLock::new(), sync_channel(1));
		let output = Output::new(queued);
		output.device.store(183, Ordering::Relaxed);
		let ms = |ms: u16| [&[LATER][..], &ms.to_be_bytes()].concat();
		let answer = async {
			while desktop.read_datagram().await.unwrap() != ms(100 + 183 - 30) {}
			desktop.send_datagram(ms(270).into()).unwrap();
			while output.waited.load(Ordering::Relaxed) != 270 {
				sleep(Duration::from_millis(1)).await;
			}
			for (reason, signal) in [(0, media::REFUSED), (1, media::ELSEWHERE)] {
				while why.load(Ordering::Relaxed) != reason {
					desktop.send_datagram(signal.into()).unwrap();
					sleep(Duration::from_millis(50)).await;
				}
			}
		};
		select! {
			_ = stream(&conn, &commands, &NO_SIZE, &sink, &output, packets) => panic!("the session ended"),
			done = timeout(Duration::from_secs(5), answer) => done.unwrap(),
		}
	}

	#[test]
	fn the_picture_waits_only_for_what_the_desktop_has_not_taken_over() {
		let output = Output::new(sync_channel(1).1);
		output.timing.store(110_000, Ordering::Relaxed); // Heard just now, 110 ms after it arrived.
		// Older hosts take over nothing. With Bluetooth it's more than the sound takes in here.
		for (waited, rest) in [(0, 0.11), (100, 0.01), (280, -0.17)] {
			output.waited.store(waited, Ordering::Relaxed);
			assert!((output.rest() - rest).abs() < 1e-9);
		}
	}

	#[test]
	fn audio_summary_counts_what_arrived_even_if_never_played() {
		let (packets, queued) = sync_channel(1);
		let output = Output::new(queued);
		output.state.lock().unwrap().1 = Playout::new();
		assert_eq!(output.summary(), None);
		for seq in 0..3 {
			output.admit(&packets, seq, &[0xfc, 0xff, 0xfe]);
		}
		let s = output.summary().unwrap();
		assert!(s.starts_with("arrived=3 dropped=2 seconds=0 received=0 "), "{s}");
	}

	#[cfg(all(target_os = "linux", feature = "wayland"))]
	#[tokio::test(flavor = "current_thread")]
	async fn paste_after_clipboard_failure_uses_the_last_accepted_count() {
		let copies = AtomicU16::new(0);
		let (requests, mut queue) = mpsc::channel(1);
		for accepted in [false, true] {
			let (count, ()) = tokio::join!(paste_count(&requests, &copies), async {
				let reply = queue.recv().await.unwrap();
				if accepted {
					copies.fetch_add(1, Ordering::Relaxed);
				}
				reply.send(accepted).unwrap();
			});
			assert_eq!(count, accepted.then_some(1));
		}
		requests.try_send(tokio::sync::oneshot::channel().0).unwrap();
		assert_eq!(paste_count(&requests, &copies).await, None);
		drop(queue);
		for n in [0, 3, u16::MAX] {
			copies.store(n, Ordering::Relaxed);
			assert_eq!(paste_count(&requests, &copies).await, Some(n));
		}
	}

	#[test]
	fn congestion_replaces_motion_and_closes_on_lost_release() {
		let (motion, position) = watch::channel(Bytes::new());
		let (ordered, mut keys) = mpsc::channel(1);
		let (clipboard, _text) = mpsc::channel(1);
		let (decoded, mut feedback) = mpsc::channel(1);
		let (session, stop) = handle(Controls {
			lease: false,
			seq: AtomicU32::new(1),
			required: AtomicU32::new(0),
			copies: AtomicU16::new(0),
			motion,
			ordered,
			clipboard,
			decoded,
			apps: mpsc::unbounded_channel().0,
			paused: false.into(),
			pauses: Default::default(),
			shape: watch::channel([0; 2]).0,
			typing: Default::default(),
		});
		let send = |kind, a, b, c| unsafe { lumen_send(session, kind, a, b, c, ptr::null(), 0) };
		let copy = |data: &[u8]| unsafe { lumen_send(session, 7, 0, 0, 0, data.as_ptr(), data.len()) };
		assert_eq!(
			[(2065, 1335), (0, 0), (65536, 1335)].map(|(w, h)| send(14, w, h, 0)),
			[0, -1, -1]
		);
		assert_eq!(copy(&[0xff]), -1);
		if NATIVE_CLIPBOARD {
			assert_eq!(copy(b"ok"), -1);
			assert_eq!(send(9, 0, 0, 0), 0);
		} else {
			assert_eq!(send(9, 0, 0, 0), -1);
			assert_eq!(copy(b"ok"), 0);
		}
		assert_eq!(copy(b"slow"), -1);
		for x in 1..=512 {
			assert_eq!(send(1, x, 9, 0), 0);
		}
		assert_eq!(position.borrow().as_ref(), &[0x90, 0, 0, 2, 0, 2, 0, 0, 9, 0, 0, 0, 0]);
		for (kind, x, y, button, required) in [(2, 512, 9, 0x101, 513u32), (2, 512, 9, 1, 515), (5, 0, 0, 0, 517)] {
			assert_eq!(send(kind, x, y, button), 0);
			let record = keys.try_recv().unwrap();
			assert_eq!(&record[..4], &required.to_be_bytes());
			assert_eq!(send(1, 2, 3, 0), 0);
			assert_eq!(&position.borrow()[9..], &required.to_be_bytes());
		}
		assert_eq!(send(4, -120, 120, 0x12345678), 0);
		assert_eq!(send(1, 200, 50, 0), 0);
		assert_eq!(&position.borrow()[9..], &519u32.to_be_bytes());
		assert_eq!(
			&keys.try_recv().unwrap()[6..],
			&[0xff, 0x88, 0, 120, 0x12, 0x34, 0x56, 0x78]
		);
		assert_eq!(send(3, 0xf600, 0, 3), 0);
		assert_eq!(&keys.try_recv().unwrap()[4..], &[3, 0, 0xf6, 0, 0, 0, 0, 3]);
		assert_eq!(send(3, 0, 0, 19), -1);
		assert_eq!(send(6, 47, 0, 0), 0);
		assert_eq!(send(8, -1, 1, 0), 0);
		assert_eq!(feedback.try_recv().unwrap(), (u32::MAX, false));
		assert!(!*stop.borrow());
		assert_eq!(send(5, 0, 0, 0), -1);
		assert!(*stop.borrow());
		assert_eq!(&keys.try_recv().unwrap()[10..], &[0, u8::from(!NATIVE_CLIPBOARD)]); // Starting sync is not a copy.
		assert_eq!(send(3, 30, 1, 0), -1);
		unsafe { lumen_stop(session) };
	}

	#[test]
	fn copies_outlast_a_gap_and_stop_once_the_desktop_answers() {
		let start = Instant::now();
		let record = |seq: u32| [&seq.to_be_bytes()[..], &[3, 1, 0, 30, 0, 1, 0, 0]].concat();
		// Play until nothing is due. The desktop is heard until the first time given and again from the second.
		let play = |copies: &mut Copies, from: u64, silent: std::ops::Range<u64>| {
			let mut sent = Vec::new();
			while let Some(due) = copies.due {
				let ms = (due - start).as_millis() as u64;
				let received = if silent.contains(&ms) { silent.start } else { ms };
				sent.extend(copies.next(received, due).map(|copy| (ms - from, copy)));
			}
			sent
		};
		let mut copies = Copies::new(start);
		copies.add(record(7).into(), start);
		let sent = play(&mut copies, 0, 0..0);
		assert_eq!(
			sent.iter().map(|c| c.0).collect::<Vec<_>>(),
			[3, 28, 53, 78, 103, 128, 153, 178]
		);
		assert!(
			sent.iter()
				.all(|c| c.1[..5] == [media::COPY, 0, 0, 0, 0] && c.1[5..] == record(7))
		);

		// Nothing arrives from 1000 to 3000 ms. Copies continue, further apart, and go on for a while after that.
		copies.add(record(9).into(), start + Duration::from_millis(1000));
		let sent = play(&mut copies, 1000, 1000..3000);
		let after: Vec<_> = sent.iter().filter(|c| c.0 >= 2000).collect();
		assert!(sent.len() < 40 && after.len() == 8 && after[0].0 <= 2100 && after[7].0 < 2300);
		assert!(
			after
				.iter()
				.all(|c| c.1[1..5] == 7u32.to_be_bytes() && c.1[5..] == record(9))
		);

		// Keep one datagram's worth, always without a hole.
		let now = start + Duration::from_secs(5);
		(100..200).for_each(|seq| copies.add(record(seq).into(), now));
		let copy = copies.next(0, now).unwrap();
		assert_eq!((copy.len(), &copy[1..5]), (5 + 64 * 12, &135u32.to_be_bytes()[..]));
		assert!(copy[5..].chunks(12).zip(136..200).all(|(r, seq)| r == record(seq)));
	}

	#[test]
	fn a_key_after_a_rest_gets_a_quick_copy_and_constant_scrolling_sixty_a_second() {
		// Typing, scrolling at 60 and at 120 a second: the longest wait for a first copy, in microseconds.
		for (step, longest) in [(70_000, 3_000), (16_667, 3_000), (8_333, 17_000)] {
			let start = Instant::now();
			let at = |micros: u64| start + Duration::from_micros(micros);
			let (mut copies, mut waiting, mut sent, mut wait) = (Copies::new(start), VecDeque::new(), 0u64, 0);
			for n in 0..3_000_000 / step {
				let now = n * step;
				while let Some(due) = copies.due.filter(|&due| due <= at(now)) {
					sent += u64::from(copies.next(sent, due).is_some());
					let due = (due - start).as_micros() as u64;
					wait = waiting.drain(..).map(|from| due - from).max().unwrap_or(0).max(wait);
				}
				copies.add(vec![0; 12].into(), at(now));
				waiting.push_back(now);
			}
			assert!(sent <= 181 && wait <= longest, "{step}: {sent} copies, {wait} us");
		}
	}

	#[tokio::test(start_paused = true)]
	async fn a_resting_pointer_repeats_its_newest_position_and_never_an_older_one() {
		use std::cell::{Cell, RefCell};
		// Chance decides between two things due at the same moment. Meet both.
		for _ in 0..30 {
			let start = tokio::time::Instant::now();
			let until = |ms| tokio::time::sleep_until(start + Duration::from_millis(ms));
			let (hand, mut moves) = watch::channel(Bytes::new());
			let (required, sent) = (AtomicU32::new(0), RefCell::new(Vec::new()));
			let (busy, silent, count) = (Cell::new(false), Cell::new(false), Cell::new(1));
			let at = |n: u8, required: u8| Bytes::from(vec![0x90, 0, 0, 0, n, 0, n, 0, n, 0, 0, 0, required]);
			let received = || {
				count.set(count.get() + u64::from(!silent.get()));
				count.get()
			};
			let play = async {
				hand.send_replace(at(1, 0));
				until(150).await; // The last repeat of 1 is due as well.
				hand.send_replace(at(2, 0));
				until(1000).await;
				hand.send_replace(at(3, 0));
				until(1010).await;
				required.store(4, Ordering::Relaxed); // A click brings its own position.
				until(2000).await;
				hand.send_replace(at(5, 4));
				until(2010).await;
				busy.set(true); // The first repeat has to wait.
				until(2100).await;
				busy.set(false);
				until(3000).await;
				silent.set(true); // The link is down for a second.
				hand.send_replace(at(6, 4));
				until(4000).await;
				silent.set(false);
				until(5000).await;
			};
			let send = async |packet| {
				sent.borrow_mut().push((start.elapsed().as_millis(), packet));
				true
			};
			select! {
				() = point(&mut moves, &required, received, || !busy.get(), send) => unreachable!(),
				() = play => {},
			}
			let sent = sent.borrow();
			let times = |packet: Bytes| sent.iter().filter(|s| s.1 == packet).map(|s| s.0).collect::<Vec<_>>();
			assert!(times(at(1, 0)).starts_with(&[0, 30]));
			assert_eq!(times(at(2, 0)), [150, 180, 300]);
			assert_eq!((times(at(3, 0)), times(at(5, 4))), (vec![1000], vec![2000, 2150, 2270]));
			assert!(times(at(6, 4)).len() >= 10 && times(at(6, 4)).ends_with(&[3990, 4110]));
			assert!(sent.is_sorted_by_key(|s| s.1[4]));
		}
	}

	#[tokio::test]
	async fn a_held_key_stays_held_while_copies_go_out_and_older_hosts_get_none() {
		unsafe extern "C" fn event(_: *mut c_void, _: u32, _: u32, _: *const u8, _: usize) -> i32 {
			0
		}
		let ip = "127.0.0.1".parse().unwrap();
		let (host, viewer) = (generate_identity().unwrap(), generate_identity().unwrap());
		let listener = lumen_protocol::Listener::bind((ip, 0).into(), &host, ip, viewer.certificate.clone()).unwrap();
		for flags in [media::INPUT_LEASE, media::INPUT_LEASE | media::INPUT_COPIES] {
			let (desktop, conn) = tokio::join!(
				async { listener.request().await.unwrap().admit().await.unwrap() },
				lumen_protocol::connect(ip, &viewer, listener.local_addr().unwrap(), &host.certificate)
			);
			media::display(&desktop, 1280, 720, flags).await.unwrap();
			let (conn, commands, (packets, queued)) = (conn.unwrap(), OnceLock::new(), sync_channel(1));
			let output = Output::new(queued);
			let sink = Sink {
				callback: event,
				context: ptr::null_mut(),
			};
			let press = [0, 0, 0, 1, 3, 1, 0, 30, 0, 1, 0, 0];
			let hold = async {
				while commands.get().is_none() {
					sleep(Duration::from_millis(1)).await;
				}
				let commands: &Controls = commands.get().unwrap();
				commands.ordered.send(Bytes::copy_from_slice(&press)).await.unwrap();
				let (start, mut sign, mut longest, mut copies) = (Instant::now(), Instant::now(), Duration::ZERO, 0);
				while start.elapsed() < Duration::from_millis(600) {
					let packet = desktop.read_datagram().await.unwrap();
					if packet == media::HELD {
						(longest, sign) = (longest.max(sign.elapsed()), Instant::now());
					} else if packet[0] == media::COPY {
						assert!(packet[1..5] == [0; 4] && packet[5..] == press);
						copies += 1;
					}
				}
				(longest.max(sign.elapsed()), copies)
			};
			let (longest, copies) = select! {
				_ = stream(&conn, &commands, &NO_SIZE, &sink, &output, packets) => panic!("the session ended"),
				result = hold => result,
			};
			// The desktop lets go after 300 ms without a sign of life.
			assert!(
				!longest.is_zero() && longest < Duration::from_millis(250),
				"{longest:?}"
			);
			assert_eq!(copies > 0, flags & media::INPUT_COPIES != 0);
		}
	}

	#[tokio::test]
	async fn a_still_picture_is_not_a_silent_link() {
		unsafe extern "C" fn event(ctx: *mut c_void, kind: u32, seq: u32, _: *const u8, _: usize) -> i32 {
			unsafe { &mut *ctx.cast::<Vec<(u32, u32)>>() }.push((kind, seq));
			0
		}
		let ip = "127.0.0.1".parse().unwrap();
		let (host, viewer) = (generate_identity().unwrap(), generate_identity().unwrap());
		let (pin, guest) = (host.certificate.clone(), viewer.certificate.clone());
		let (bound, address) = std::sync::mpsc::channel();
		let server = thread::spawn(move || {
			let runtime = Builder::new_current_thread().enable_all().build().unwrap();
			runtime.block_on(async {
				let listener = lumen_protocol::Listener::bind((ip, 0).into(), &host, ip, guest).unwrap();
				bound.send(listener.local_addr().unwrap()).unwrap();
				let _session = listener.request().await.unwrap().admit().await.unwrap();
				sleep(Duration::from_millis(1200)).await; // Sends no media, but answers.
				thread::sleep(Duration::from_millis(900)); // Answers nothing.
				sleep(Duration::from_millis(700)).await;
			});
		});
		let conn = lumen_protocol::connect(ip, &viewer, address.recv().unwrap(), &pin).await;
		let mut events: Vec<(u32, u32)> = Vec::new();
		let sink = Sink {
			callback: event,
			context: ptr::from_mut(&mut events).cast(),
		};
		let _ = timeout(
			Duration::from_millis(2600),
			silence(&conn.unwrap(), &sink, &false.into()),
		)
		.await;
		server.join().unwrap();
		// Only the 0.9 s without answers counts.
		assert_eq!(events, [(17, 1), (17, 0)]);
	}

	#[tokio::test]
	async fn the_list_of_windows_lives_from_open_to_close_and_a_part_follows_its_shape() {
		type Events = Mutex<Vec<(u32, u32, Vec<u8>)>>;
		unsafe extern "C" fn event(ctx: *mut c_void, kind: u32, seq: u32, data: *const u8, len: usize) -> i32 {
			let data = unsafe { slice::from_raw_parts(data, len) }.to_vec();
			unsafe { &*ctx.cast::<Events>() }
				.lock()
				.unwrap()
				.push((kind, seq, data));
			0
		}
		let ip = "127.0.0.1".parse().unwrap();
		let (host, viewer) = (generate_identity().unwrap(), generate_identity().unwrap());
		let listener = lumen_protocol::Listener::bind((ip, 0).into(), &host, ip, viewer.certificate.clone()).unwrap();
		let address = listener.local_addr().unwrap();
		let list = apps::List::default().encode();
		let next = tokio::sync::Notify::new();
		let desktop = async {
			let session = listener.request().await.unwrap().admit().await.unwrap();
			let (output, mut input) = session.accept_bi().await.unwrap();
			assert_eq!(input.read_u8().await.unwrap(), features::QUESTION);
			let offer = [features::APPS, 1, 7, features::PART, 1, 1, features::TEXT, 1, 1];
			let question = features::answer(output, input, &offer).await.unwrap();
			assert_eq!(features::size(&question), Some([2065, 1335]));
			let (mut output, mut input) = session.accept_bi().await.unwrap();
			assert_eq!(input.read_u8().await.unwrap(), apps::STREAM);
			apps::write(&mut output, 99, b"from a newer desktop").await.unwrap();
			apps::write(&mut output, apps::message::WINDOWS, &list).await.unwrap();
			let mut request = [0; 3];
			input.read_exact(&mut request).await.unwrap();
			assert_eq!(request, [apps::request::BRING, 1, 2]);
			let result = [apps::request::BRING, 1, 2, apps::DONE];
			for _ in 0..3 {
				apps::write(&mut output, apps::message::RESULT, &result).await.unwrap(); // Only one was asked for.
				apps::write(&mut output, apps::message::ICON, &[0, 1]).await.unwrap(); // And none of these.
			}
			for _ in 0..4 {
				apps::write(&mut output, apps::message::WINDOWS, &list).await.unwrap();
			}
			assert_eq!(input.read_to_end(8).await.unwrap(), b""); // Closed by the viewer.
			drop(output);
			let (output, mut input) = session.accept_bi().await.unwrap();
			assert_eq!(input.read_u8().await.unwrap(), apps::STREAM);
			drop((output, input)); // Ended by the desktop.
			let (mut output, mut input) = session.accept_bi().await.unwrap();
			assert_eq!(input.read_u8().await.unwrap(), part::STREAM);
			assert_eq!(part::read(&mut input).await.unwrap(), [540, 890]);
			part::write(&mut output, [2020, 550, 540, 890]).await.unwrap();
			assert_eq!(part::read(&mut input).await.unwrap(), [890, 540]);
			for x in 0..50 {
				part::write(&mut output, [x, 0, 540, 890]).await.unwrap(); // The app hears of only a few of these.
			}
			part::write(&mut output, [1670, 900, 890, 540]).await.unwrap();
			// The shape comes right before the window, on the same stream.
			let (_output, mut input) = session.accept_bi().await.unwrap();
			let mut requests = [0; 10];
			input.read_exact(&mut requests).await.unwrap();
			assert_eq!(requests, [apps::STREAM, 5, 3, 122, 6, 2, 28, 1, 0, 7]);
			next.notify_one();
			// The keyboard opens three times. The second time a place lies outside of the monitor.
			let mut ends = Vec::new();
			for places in [[[2559, 1439], [7, 300]], [[8, 1], [2560, 0]], [[9, 1], [9, 2]]] {
				let (mut output, mut input) = session.accept_bi().await.unwrap();
				assert_eq!(input.read_u8().await.unwrap(), text::STREAM);
				for place in places {
					part::write(&mut output, place).await.unwrap();
				}
				ends.push(input.read_to_end(0).await.is_ok());
				next.notify_one();
			}
			assert_eq!(ends, [true; 3]);
			session.close(0u32.into(), b"");
		};
		let events = Events::default();
		let sink = Sink {
			callback: event,
			context: ptr::from_ref(&events).cast_mut().cast(),
		};
		let app = async {
			let conn = lumen_protocol::connect(ip, &viewer, address, &host.certificate)
				.await
				.unwrap();
			let (requests, queue) = mpsc::unbounded_channel();
			let (shape, shapes) = watch::channel([0; 2]);
			let (typing, typed) = watch::channel(false);
			let seen = async |count| {
				while events.lock().unwrap().len() < count {
					sleep(Duration::from_millis(2)).await;
				}
			};
			let taps = async {
				seen(1).await;
				for request in [(1, 9), (5, 0), (1, 0x102)] {
					requests.send(request).unwrap(); // The first one comes before the list is open.
				}
				seen(3).await;
				let flood = Instant::now();
				seen(7).await;
				assert!(flood.elapsed() >= Duration::from_millis(300));
				requests.send((0, 0)).unwrap();
				requests.send((5, 0)).unwrap();
				seen(8).await;
				shape.send([540, 890]).unwrap();
				seen(9).await;
				shape.send([890, 540]).unwrap();
				while events.lock().unwrap().last() != Some(&(21, 0, vec![6, 134, 3, 132, 3, 122, 2, 28])) {
					sleep(Duration::from_millis(2)).await;
				}
				assert!(events.lock().unwrap().len() < 9 + 9);
				requests.send((5, 0)).unwrap();
				requests.send((1, 7)).unwrap();
				let last = async |place: [u8; 4]| {
					while events.lock().unwrap().last() != Some(&(26, 0, place.to_vec())) {
						sleep(Duration::from_millis(2)).await;
					}
				};
				next.notified().await;
				typing.send(true).unwrap();
				last([0, 7, 1, 44]).await;
				typing.send(false).unwrap();
				next.notified().await;
				typing.send(true).unwrap();
				last([0, 8, 0, 1]).await;
				next.notified().await; // The viewer has ended that one itself.
				typing.send(false).unwrap();
				sleep(Duration::from_millis(50)).await;
				typing.send(true).unwrap();
				last([0, 9, 0, 2]).await;
				typing.send(false).unwrap();
				conn.closed().await;
			};
			let size = AtomicU32::new(2065 << 16 | 1335);
			select! {
				() = extras(&conn, (features::ASK, &size), queue, (shapes, typed), [2560, 1440], &sink) => unreachable!(),
				() = taps => conn.close(0u32.into(), b""),
			}
		};
		timeout(Duration::from_secs(5), async { tokio::join!(desktop, app) })
			.await
			.unwrap();
		let result = vec![apps::request::BRING, 1, 2, apps::DONE];
		let mut expected = vec![(19, 15, vec![]), (20, 1, list.clone()), (20, 4, result)];
		expected.extend(vec![(20, 1, list); 4]);
		expected.push((20, 0, vec![]));
		expected.push((21, 0, vec![7, 228, 2, 38, 2, 28, 3, 122]));
		assert_eq!(events.lock().unwrap()[..9], expected);
	}

	#[tokio::test]
	async fn a_host_that_can_says_which_computer_comes_next() {
		type Events = Mutex<Vec<String>>;
		unsafe extern "C" fn event(ctx: *mut c_void, kind: u32, _: u32, data: *const u8, len: usize) -> i32 {
			if kind == 24 {
				let names = String::from_utf8(unsafe { slice::from_raw_parts(data, len) }.to_vec()).unwrap();
				unsafe { &*ctx.cast::<Events>() }.lock().unwrap().push(names);
			}
			0
		}
		let ip = "127.0.0.1".parse().unwrap();
		let (host, viewer) = (generate_identity().unwrap(), generate_identity().unwrap());
		let listener = lumen_protocol::Listener::bind((ip, 0).into(), &host, ip, viewer.certificate.clone()).unwrap();
		let address = listener.local_addr().unwrap();
		let shown = watch::Sender::new("macbook\nden".to_owned());
		let events = Events::default();
		let heard = async |count: usize| {
			while events.lock().unwrap().len() < count {
				sleep(Duration::from_millis(2)).await;
			}
		};
		let desktop = async {
			let session = listener.request().await.unwrap().admit().await.unwrap();
			let (output, mut input) = session.accept_bi().await.unwrap();
			assert_eq!(input.read_u8().await.unwrap(), features::QUESTION);
			features::answer(output, input, &[features::WAY, 1, 1]).await.unwrap();
			let (output, mut input) = session.accept_bi().await.unwrap();
			assert_eq!(input.read_u8().await.unwrap(), way::STREAM);
			let changes = async {
				heard(1).await;
				shown.send_replace(String::new());
				heard(2).await;
				shown.send_replace("attic".into());
				heard(3).await;
				session.close(0u32.into(), b"");
			};
			let _ = tokio::join!(way::serve(output, shown.subscribe()), changes);
		};
		let sink = Sink {
			callback: event,
			context: ptr::from_ref(&events).cast_mut().cast(),
		};
		let app = async {
			let conn = lumen_protocol::connect(ip, &viewer, address, &host.certificate)
				.await
				.unwrap();
			let (_requests, queue) = mpsc::unbounded_channel();
			let (_shape, shapes) = watch::channel([0; 2]);
			let (_typing, typed) = watch::channel(false);
			let size = AtomicU32::new(0);
			select! {
				() = extras(&conn, (features::ASK, &size), queue, (shapes, typed), [2560, 1440], &sink) => unreachable!(),
				() = heard(4) => {}, // The connection is over: nothing of it stays.
			}
		};
		timeout(Duration::from_secs(5), async { tokio::join!(desktop, app) })
			.await
			.unwrap();
		assert_eq!(*events.lock().unwrap(), ["macbook\nden", "", "attic", ""]);
	}
}
