//! One worker and one set of queues per Lumen.h session. The caller owns reconnects.
use std::{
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

use bytes::{BufMut, Bytes, BytesMut};
use lumen_protocol::{
	Identity,
	media::{self, Event, QUALITY, Receiver},
	pair,
	tailnet::{self, PORT},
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
	time::{sleep, timeout},
};
use zeroize::{Zeroize, Zeroizing};

#[cfg(target_os = "android")]
use lumen_protocol::connect;
#[cfg(not(target_os = "android"))]
use lumen_protocol::tailnet::{Device, Network};
#[cfg(not(target_os = "android"))]
use lumen_protocol::{availability, open, status};
#[cfg(any(target_os = "android", test))]
mod android;
mod audio;
#[cfg(target_os = "macos")]
#[path = "../../src/grants.rs"]
mod grants;
#[cfg(target_os = "macos")]
mod host;
#[cfg(target_os = "macos")]
#[path = "../../src/native.rs"]
mod native;
#[cfg(target_os = "macos")]
#[path = "../../src/session/mod.rs"]
mod session;
use audio::{Arrival, Playout};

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
const HOST_DISCONNECTED: u32 = 17;
const PAIRING: u32 = 11;
#[cfg(not(target_os = "android"))]
const OFFLINE: u32 = 12;
#[cfg(not(target_os = "android"))]
const OFFER_EXPIRED: u32 = 14;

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

	fn parse(mut data: &[u8]) -> Option<Self> {
		let mut field = || {
			let (size, rest) = data.split_at_checked(4)?;
			let len = u32::from_be_bytes(size.try_into().ok()?) as usize;
			let (value, tail) = rest.split_at_checked(len)?;
			data = tail;
			(!value.is_empty()).then_some(value)
		};
		let (cert, key, pin) = (field()?, field()?, field()?);
		data.is_empty().then(|| {
			Self(
				Identity {
					certificate: cert.to_vec().into(),
					key: PrivatePkcs8KeyDer::from(key.to_vec()).into(),
				},
				pin.to_vec().into(),
			)
		})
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
}

pub struct Session {
	#[cfg(not(target_os = "android"))]
	confirm: Mutex<Option<tokio::sync::oneshot::Sender<[u8; 32]>>>,
	commands: Arc<OnceLock<Controls>>,
	cancel: watch::Sender<bool>,
	worker: thread::JoinHandle<()>,
	audio: Arc<Output>,
}

/// The worker queues received audio. Only the output device's render thread plays it.
struct Output {
	timing: AtomicU64,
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
					let answer = timeout(Duration::from_secs(3), status(device.local, &peer.0, host, &peer.1));
					let result = answer.await.map_err(|_| LOST)?.map_err(|e| match e.kind() {
						// Status 1 means unknown on Home. An older host still supports Connect.
						ErrorKind::Unsupported => 1,
						_ => connect_error(e),
					});
					if !address.contains('/')
						&& (device.matches(&address, true) || matches!(result, Ok(()) | Err(BUSY | PAIRING)))
					{
						resolved = Some(device.token());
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
				let reason = match stream(conn, &outbox, &sink, &output, packets).await {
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
		| (4, -32768..=32767, -32768..=32767, _)
		| (5, 0, 0, 0)
		| (6, 30 | 44..=47, 0, 0)
		| (6, 44 | 47, 1, 0) => {
			let seq = tx.seq.fetch_add(1, Ordering::Relaxed);
			// A faster motion datagram must wait for preceding clicks and scrolls on the stream.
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
		(8, _, 0 | 1, 0) => tx.decoded.try_send((a as u32, b == 0)).is_ok(),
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
		playout.render(packets.try_iter(), left, right, elapsed.as_secs_f64());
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
/// Read only while the session is alive. Zero means no recent audible output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_audio_delay(session: *mut Session) -> f64 {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return 0.0;
	};
	let output = &session.audio;
	let sample = output.timing.load(Ordering::Relaxed);
	let age = (output.epoch.elapsed().as_millis() as u32).wrapping_sub((sample >> 32) as u32);
	if age < 50 { sample as u32 as f64 / 1e6 } else { 0.0 }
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
	let mut found = Vec::new();
	let mut peers = net.peers.into_iter().filter(Device::can_host);
	let mut probes = tokio::task::JoinSet::new();
	loop {
		for device in peers.by_ref().take(8 - probes.len()) {
			probes.spawn(async move {
				pair::probe(device.local, (device.ip, PORT).into())
					.await
					.ok()
					.map(|_| device)
			});
		}
		let Some(result) = probes.join_next().await else { break };
		if let Ok(Some(device)) = result {
			found.push(device);
		}
	}
	found.sort_by_key(|d| (d.name.clone(), d.ip.is_ipv6()));
	found.dedup_by(|a, b| a.id == b.id);
	let tokens = found.iter().map(Device::token).collect::<Vec<_>>().join("\n");
	sink.emit(10, 0, tokens.as_bytes());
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
	pair_device(tcp, device.os == "macOS", sink, verify).await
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
	let result = if compare {
		pair::enroll_code(
			tcp,
			|digits| {
				pending = true;
				sink.emit(1, 0, &digits);
			},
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
			stage,
		)
		.await
	};
	let (identity, pin) = result.map_err(|e| match e.kind() {
		ErrorKind::NetworkUnreachable => NO_TAILNET,
		_ if failure.is_some() => failure.unwrap(),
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

async fn stream(
	conn: &Connection,
	commands: &OnceLock<Controls>,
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
	});
	sink.emit(3, u32::from(width) << 16 | u32::from(height), &[flags & 3]);
	let stopped = input.stopped();
	#[cfg(all(target_os = "linux", feature = "wayland"))]
	let (paste, requests) = mpsc::channel(1);
	#[cfg(all(target_os = "linux", feature = "wayland"))]
	let copies = &commands.get().unwrap().copies;
	let keys = async {
		let mut held = std::collections::HashSet::new();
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
			let packet = loop {
				select! {
					packet = &mut next => break packet,
					_ = sleep(Duration::from_millis(90)), if !held.is_empty() => {
						let pulse = conn.send_datagram_wait(Bytes::from_static(media::HELD));
						let _ = timeout(Duration::from_millis(10), pulse).await;
					}
				}
			};
			let Some(packet) = packet else { break };
			timeout(Duration::from_secs(1), input.write_all(&packet)).await??;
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
	let pointer = async {
		while moves.changed().await.is_ok() {
			let packet = moves.borrow_and_update().clone();
			if let Ok(Err(_)) = timeout(Duration::from_millis(10), conn.send_datagram_wait(packet)).await {
				break;
			}
		}
	};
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
		loop {
			sleep(Duration::from_secs(1)).await;
			let _ = timeout(
				Duration::from_millis(1),
				conn.send_datagram_wait(Bytes::from_static(&[QUALITY])),
			)
			.await;
		}
	};
	select! {
		biased;
		_ = conn.closed() => Ok(()),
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
		result = play(receiver, feedback, flags, sink, output, packets) => result,
		() = wake => unreachable!(),
		() = quality => unreachable!(),
	}
}

async fn play(
	mut receiver: Receiver,
	mut feedback: mpsc::Receiver<(u32, bool)>,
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
	loop {
		let frame = select! {
			biased;
			Some((id, success)) = feedback.recv() => {
				receiver.decoded(id, success);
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
			Event::Quality { rtt_ms, loss_per_mille } => {
				sink.emit(13, u32::from(rtt_ms) << 16 | u32::from(loss_per_mille), &[]);
			},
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
			(vec![], Err(DECLINED)),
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
					async |proof| {
						let pair::Approval::Compare(code) = proof else { panic!() };
						digits = code;
						Ok(Some(async {
							if deny {
								waiting.notified().await;
							} else {
								std::future::pending().await
							}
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
			cancel,
			worker: thread::spawn(|| ()),
			audio: Arc::new(Output::new(sync_channel(1).1)),
		};
		(Box::into_raw(Box::new(session)), stopped)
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
		});
		let send = |kind, a, b, c| unsafe { lumen_send(session, kind, a, b, c, ptr::null(), 0) };
		let copy = |data: &[u8]| unsafe { lumen_send(session, 7, 0, 0, 0, data.as_ptr(), data.len()) };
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
}
