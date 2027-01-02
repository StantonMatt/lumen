//! Control plane of an app as host. The app owns the stored keys, the prompts and the lifetime of this worker.
use std::io::{self, Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicU64, Ordering},
};

use std::time::Instant;

use async_shutdown::ShutdownManager;
use lumen_protocol::Listener;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};

use super::{
	Callback, Identity, PrivatePkcs8KeyDer, Sink, Zeroize, Zeroizing, c_void, mpsc, pair, ptr, slice, tailnet, thread,
};
use crate::grants::{Denials, Grant, Pin, Update, accept};
use crate::session::manager::{Activity, Desktop};

mod stream;
pub(crate) use stream::{Injector, Media, Streams};

#[cfg(target_os = "macos")]
pub(crate) mod apps;
#[cfg(target_os = "macos")]
pub(crate) mod follow {
	/// How long moved windows wait for a lost viewer to come back.
	pub(crate) const GRACE: std::time::Duration = std::time::Duration::from_secs(20);
	pub(crate) use super::apps::Follow;
}

/// A phone shows only itself.
#[cfg(target_os = "android")]
pub(crate) mod follow {
	pub(crate) const GRACE: std::time::Duration = std::time::Duration::ZERO;
	pub(crate) enum Follow {}

	impl Follow {
		pub fn record(&self, _: u8, _: u16, _: u16, _: u16) {}
		pub async fn uncover(&self) -> Option<bool> {
			Some(false)
		}
	}
}

pub(crate) type ShutdownReason = ();
pub(crate) struct Config {
	shape: Arc<AtomicU64>,
	pub audio: bool,
	pub native_peer: Option<IpAddr>,
	sink: std::rc::Rc<Sink>,
	open: stream::Open,
	#[cfg(target_os = "macos")]
	ask: apps::Ask,
	#[cfg(target_os = "macos")]
	covered: Arc<std::sync::atomic::AtomicBool>,
	#[cfg(target_os = "android")]
	local: IpAddr,
}

impl Config {
	/// Width, height and whether input is accepted. All three can change between two sessions on a phone.
	pub fn shape(&self) -> (u16, u16, bool) {
		let n = self.shape.load(Ordering::Relaxed);
		((n >> 32) as u16, (n >> 16) as u16, n & 1 != 0)
	}

	#[cfg(target_os = "macos")]
	pub fn windows(&self) -> follow::Follow {
		follow::Follow::new(self.sink.clone(), self.ask, self.covered.clone())
	}
}

fn shape(width: u16, height: u16, input: bool) -> u64 {
	u64::from(width) << 32 | u64::from(height) << 16 | u64::from(input)
}

#[derive(Default)]
struct Answer(Mutex<Option<(u32, watch::Sender<Option<bool>>)>>);

impl Answer {
	fn prompt(&self, number: u32) -> watch::Receiver<Option<bool>> {
		let (tx, rx) = watch::channel(None);
		*self.0.lock().unwrap() = Some((number, tx));
		rx
	}

	fn decide(&self, number: u32, allow: bool) {
		if let Some((id, tx)) = &*self.0.lock().unwrap()
			&& *id == number
			&& (!allow || tx.borrow().is_none())
		{
			tx.send_replace(Some(allow));
		}
	}

	// Serialize a last-moment Deny against the decision to commit. The inner None is no answer.
	fn finish(&self, number: u32) -> Option<Option<bool>> {
		let (_, tx) = self.0.lock().unwrap().take_if(|p| p.0 == number)?;
		Some(*tx.borrow())
	}
}

pub struct Host {
	worker: thread::JoinHandle<()>,
	stop: ShutdownManager<()>,
	remove: mpsc::UnboundedSender<String>,
	answer: Arc<Answer>,
	shape: Arc<AtomicU64>,
	shared: watch::Sender<bool>,
	#[cfg(target_os = "macos")]
	covered: Arc<std::sync::atomic::AtomicBool>,
	#[cfg(target_os = "macos")]
	way: watch::Sender<String>,
	#[cfg(target_os = "android")]
	tunnel: tailnet::Tunnel,
}

fn identity(bytes: &[u8], sink: &Sink) -> io::Result<Identity> {
	if bytes.is_empty() {
		let mut identity = pair::generate_identity()?;
		let mut data = Zeroizing::new(Vec::new());
		data.extend_from_slice(&(identity.certificate.len() as u32).to_be_bytes());
		data.extend_from_slice(&identity.certificate);
		data.extend_from_slice(identity.key.secret_der());
		if sink.emit(1, 0, &data) != 0 {
			identity.key.zeroize();
			return Err(ErrorKind::PermissionDenied.into());
		}
		return Ok(identity);
	}
	let (size, bytes) = bytes.split_first_chunk::<4>().ok_or(ErrorKind::InvalidData)?;
	let (cert, key) = bytes
		.split_at_checked(u32::from_be_bytes(*size) as usize)
		.ok_or(ErrorKind::InvalidData)?;
	if cert.is_empty() || key.is_empty() {
		return Err(ErrorKind::InvalidData.into());
	}
	Ok(Identity {
		certificate: cert.to_vec().into(),
		key: PrivatePkcs8KeyDer::from(key.to_vec()).into(),
	})
}

struct Enrollment<'a> {
	host: &'a Identity,
	sink: &'a Sink,
	desktop: &'a Desktop,
	answer: &'a Answer,
	pins: Pin,
	updates: mpsc::Sender<Update>,
	denied: Denials,
}

impl Enrollment<'_> {
	// A Deny can arrive up to the instant we commit, even after an Allow.
	fn finish(&mut self, number: u32, ip: IpAddr) -> bool {
		let Some(choice) = self.answer.finish(number) else {
			return false;
		};
		self.sink.emit(4, number, &[]);
		if choice == Some(false) {
			self.denied.record(ip);
		}
		choice == Some(true)
	}

	async fn apply(&mut self, next: Pin) -> io::Result<()> {
		next.validate()?;
		let slot = self.updates.reserve().await.map_err(|_| ErrorKind::BrokenPipe)?;
		if self.sink.emit(2, 0, &serde_json::to_vec(&next)?) != 0 {
			return Err(ErrorKind::PermissionDenied.into());
		}
		self.pins = next;
		let (reply, applied) = oneshot::channel();
		slot.send((self.pins.clone(), reply));
		applied.await.map_err(Error::other)?
	}

	async fn request(&mut self, mut tcp: TcpStream, addr: SocketAddr, number: u32) -> io::Result<()> {
		let local = tcp.local_addr()?.ip();
		let device = tailnet::identify(local, addr, "tcp").await?;
		if pair::enrolling(&mut tcp).await? != Some(true) {
			return Ok(());
		}
		let replacing = self.pins.devices.iter().any(|g| g.node == device.id);
		// A viewer of a phone could tap Allow for another device.
		let alone = replacing || cfg!(target_os = "android");
		let (sink, answer, desktop) = (self.sink, self.answer, self.desktop);
		let mut reservation = None;
		let until = Instant::now() + pair::WINDOW;
		pair::request(
			tcp,
			self.host,
			replacing,
			true,
			async |proof, able| {
				let pair::Approval::Compare(code) = proof else {
					return Ok(None);
				};
				// A viewer must not allow a replacement in its own stream. An unanswered request gives way
				// to a paired viewer, or any device on the account could keep them all out.
				let mut viewers = desktop.changes();
				if alone && *viewers.borrow() == Some(Activity::Streaming) {
					able.send_replace(false);
					let _ = viewers.wait_for(|a| *a != Some(Activity::Streaming)).await;
					able.send_replace(true);
				}
				let mut rx = answer.prompt(number);
				let icon = match device.os.as_str() {
					"linux" | "windows" => 1,
					"macOS" => 2,
					"android" | "iOS" => 3,
					_ => 0,
				};
				// The Mac and the phone show how many seconds are left.
				let left = (until - Instant::now()).as_secs_f64().ceil() as u8;
				let prompt = [&code[..], &[icon, left], device.name.as_bytes()].concat();
				let gone = || Err(ErrorKind::TimedOut.into()); // Nobody has said no.
				if sink.emit(3, number, &prompt) != 0 {
					return gone();
				}
				let answer = tokio::select! {
					biased;
					_ = viewers.changed(), if alone => None,
					answered = rx.changed() => answered.ok().and_then(|()| *rx.borrow_and_update()),
				};
				match answer {
					Some(true) => {},
					Some(false) => return Ok(None),
					None => return gone(),
				}
				reservation = desktop.reserve(Activity::Pairing).ok();
				if alone && reservation.is_none() {
					return gone();
				}
				Ok(Some(async move {
					rx.changed().await.is_ok() && *rx.borrow() == Some(false)
				}))
			},
			async || {
				if device != tailnet::identify(local, addr, "tcp").await? {
					return Err(ErrorKind::PermissionDenied.into());
				}
				Ok(())
			},
			async |certificate| {
				if !self.finish(number, addr.ip()) {
					return Err(ErrorKind::PermissionDenied.into());
				}
				let mut next = self.pins.clone();
				next.devices.retain(|g| g.node != device.id);
				next.devices.push(Grant {
					ip: device.ip,
					node: device.id.clone(),
					name: device.name.clone(),
					certificate,
				});
				self.apply(next).await
			},
		)
		.await
	}

	async fn listen(&mut self, tcp: TcpListener, mut remove: mpsc::UnboundedReceiver<String>) -> io::Result<()> {
		let mut number = 0u32;
		loop {
			let id = tokio::select! {
				biased;
				id = remove.recv() => id,
				incoming = accept(&tcp) => {
					let Some((stream, addr)) = incoming else { continue };
					if self.denied.paused(addr.ip()) {
						continue;
					}
					number = number.checked_add(1).ok_or(ErrorKind::InvalidData)?;
					let id = {
						let request = self.request(stream, addr, number);
						tokio::pin!(request);
						loop {
							tokio::select! {
								biased;
								id = remove.recv() => break id,
								_ = &mut request => break None,
								_ = accept(&tcp) => continue,
							}
						}
					};
					self.finish(number, addr.ip());
					if id.is_none() {continue;}
					id
				}
			};
			let Some(id) = id else { return Ok(()) };
			let mut pins = self.pins.clone();
			pins.revoke(id.as_bytes())?;
			self.apply(pins).await?;
		}
	}
}

async fn serve(
	config: &Config,
	host: &Identity,
	pins: Pin,
	stop: &ShutdownManager<()>,
	answer: &Answer,
	remove: mpsc::UnboundedReceiver<String>,
	desktop: Desktop,
) -> io::Result<()> {
	#[cfg(target_os = "macos")]
	let (ip, detached) = {
		let net = tokio::select! {
			_ = stop.wait_shutdown_triggered() => return Ok(()),
			net = tailnet::Network::read() => net?,
		};
		let ip = net
			.local
			.into_iter()
			.find(IpAddr::is_ipv4)
			.ok_or(ErrorKind::AddrNotAvailable)?;
		let index = tailnet::interface(ip)?;
		(ip, async move {
			while tailnet::interface(ip).ok() == Some(index) {
				tokio::time::sleep(std::time::Duration::from_secs(1)).await;
			}
		})
	};
	// Android tells the app when the tunnel changes or goes, and the app stops the host.
	#[cfg(target_os = "android")]
	let (ip, detached) = (config.local, std::future::pending::<()>());
	let local = (ip, tailnet::PORT).into();
	let tcp = pair::bind(local)?;
	let mut quic = Listener::bind(local, host, ip, None)?;
	pins.clone().apply(&mut quic, host, None)?;
	let (updates, mut rx) = mpsc::channel(1);
	let mut enrollment = Enrollment {
		host,
		sink: &config.sink,
		desktop: &desktop,
		answer,
		pins,
		updates,
		denied: Denials::default(),
	};
	config.sink.emit(5, 0, &[]);
	let mut lending = crate::native::Lending::default();
	let result = {
		let sessions = async {
			while let Some((next, reply)) =
				crate::native::sessions(&mut quic, host, config, &desktop, stop, &mut rx, &mut lending).await
			{
				let _ = reply.send(next.apply(&mut quic, host, None));
			}
		};
		tokio::pin!(sessions);
		let result = tokio::select! {
			_ = &mut sessions => None,
			_ = detached => Some(Err(ErrorKind::AddrNotAvailable.into())),
			result = enrollment.listen(tcp, remove) => Some(result),
		};
		if result.is_some() {
			let _ = stop.trigger_shutdown(());
			sessions.await;
		}
		result.unwrap_or(Ok(()))
	};
	quic.finish().await; // Up to 0.3 s. The app may be about to quit, and then nobody else tells the viewer.
	result
}

/// What only the app knows on a phone.
#[cfg(target_os = "android")]
struct Phone {
	local: std::net::Ipv4Addr,
	tunnel: tailnet::Tunnel,
	bind: super::android::Bind,
	network: *mut c_void,
}

// SAFETY: As for Sink, the app grants the worker use of the binder until stop joins it.
#[cfg(target_os = "android")]
unsafe impl Send for Phone {}

/// # Safety
/// Both buffers are readable until return. The app keeps the callback context live until stop joins.
unsafe fn start(
	(width, height, input, audio): (u16, u16, bool, bool),
	(key, n): (*const u8, usize),
	(table, len): (*const u8, usize),
	sink: Sink,
	open: stream::Open,
	#[cfg(target_os = "macos")] ask: apps::Ask,
	#[cfg(target_os = "android")] phone: Phone,
) -> *mut Host {
	if width == 0 || height == 0 || (n > 0 && key.is_null()) || (len > 0 && (table.is_null() || n == 0)) {
		return ptr::null_mut();
	}
	let pins: Pin = if len == 0 {
		Pin::default()
	} else {
		let Ok(p) = serde_json::from_slice(unsafe { slice::from_raw_parts(table, len) }) else {
			return ptr::null_mut();
		};
		p
	};
	if pins.validate().is_err() {
		return ptr::null_mut();
	}
	let bytes = Zeroizing::new(if n > 0 {
		unsafe { slice::from_raw_parts(key, n) }.to_vec()
	} else {
		Vec::new()
	});
	let (remove, rx) = mpsc::unbounded_channel();
	let answer = Arc::new(Answer::default());
	let shape = Arc::new(AtomicU64::new(shape(width, height, input)));
	let stop = ShutdownManager::new();
	#[cfg(target_os = "macos")]
	let covered = Arc::<std::sync::atomic::AtomicBool>::default();
	#[cfg(target_os = "macos")]
	let covers = covered.clone();
	let (cancel, prompt, current) = (stop.clone(), answer.clone(), shape.clone());
	#[cfg(target_os = "android")]
	let tunnel = phone.tunnel.clone();
	let desktop = Desktop::default();
	let shared = desktop.shared.clone();
	#[cfg(target_os = "macos")]
	let way = desktop.way.clone();
	let worker = thread::Builder::new().spawn(move || {
		#[cfg(target_os = "android")]
		let phone = phone;
		let config = Config {
			shape: current,
			audio,
			native_peer: None,
			sink: std::rc::Rc::new(sink),
			open,
			#[cfg(target_os = "macos")]
			ask,
			#[cfg(target_os = "macos")]
			covered: covers,
			#[cfg(target_os = "android")]
			local: phone.local.into(),
		};
		let run = || -> io::Result<()> {
			let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
			let mut host = identity(&bytes, &config.sink)?;
			drop(bytes);
			let serve = serve(&config, &host, pins, &cancel, &prompt, rx, desktop);
			#[cfg(target_os = "android")]
			let serve = tailnet::with_vpn(
				move |fd, protocol| unsafe { (phone.bind)(phone.network, fd, protocol) == 0 },
				phone.tunnel.scope(serve),
			);
			let result = runtime.block_on(serve);
			host.key.zeroize();
			result
		};
		if run().is_err() {
			config.sink.emit(6, 0, &[]);
		}
	});
	let Ok(worker) = worker else { return ptr::null_mut() };
	Box::into_raw(Box::new(Host {
		worker,
		stop,
		remove,
		answer,
		shape,
		shared,
		#[cfg(target_os = "macos")]
		covered,
		#[cfg(target_os = "macos")]
		way,
		#[cfg(target_os = "android")]
		tunnel,
	}))
}

/// # Safety
/// As for `start`.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_start(
	width: u16,
	height: u16,
	key: *const u8,
	n: usize,
	table: *const u8,
	len: usize,
	callback: Callback,
	open: stream::Open,
	ask: apps::Ask,
	context: *mut c_void,
) -> *mut Host {
	let sink = Sink { callback, context };
	unsafe { start((width, height, true, true), (key, n), (table, len), sink, open, ask) }
}

/// The fields of LumenAndroidHost.
#[cfg(target_os = "android")]
#[repr(C)]
pub struct Request {
	local: [u8; 4],
	tunnel: u32,
	width: u16,
	height: u16,
	input: bool,
	key: *const u8,
	key_len: usize,
	grants: *const u8,
	grants_len: usize,
	bind_socket: super::android::Bind,
	network: *mut c_void,
	event: Callback,
	connected: stream::Open,
	context: *mut c_void,
}

/// Listens on exactly this address of this tunnel. Without a tunnel it fails with event 6.
/// # Safety
/// As for `start`. The binder is called on the worker's thread.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_android_host_start(r: &Request) -> *mut Host {
	let phone = Phone {
		local: r.local.into(),
		tunnel: tailnet::Tunnel::default(),
		bind: r.bind_socket,
		network: r.network,
	};
	if phone.tunnel.set(r.tunnel).is_err() {
		return ptr::null_mut();
	}
	let sink = Sink {
		callback: r.event,
		context: r.context,
	};
	let shape = (r.width, r.height, r.input, false);
	unsafe {
		start(
			shape,
			(r.key, r.key_len),
			(r.grants, r.grants_len),
			sink,
			r.connected,
			phone,
		)
	}
}

/// Android swapped the tunnel under the same address. The session goes on. False: stop the host.
/// # Safety
/// The host must be live.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_android_host_tunnel(host: &Host, index: u32) -> bool {
	host.tunnel.set(index).is_ok()
}

/// While a phone sees one window: whether another has the keyboard. Before the next key or click, the app is asked to change that.
/// # Safety
/// The host must be live.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_covered(host: &Host, covered: bool) {
	host.covered.store(covered, Ordering::Relaxed);
}

/// What the next viewer is told: the picture's size and whether input is accepted.
/// # Safety
/// The host must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_shape(host: &Host, width: u16, height: u16, input: bool) {
	host.shape.store(shape(width, height, input), Ordering::Relaxed);
}

/// Which computer this Mac's own viewer shows in front, and what that one says itself (event 24, empty if nothing). No name: none.
/// # Safety
/// Both are readable for their lengths. The host must be live.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_way(host: &Host, next: *const u8, n: usize, further: *const u8, len: usize) {
	let text = |bytes, count| match count {
		0 => "",
		_ => std::str::from_utf8(unsafe { slice::from_raw_parts(bytes, count) }).unwrap_or_default(),
	};
	host.way
		.send_replace(lumen_protocol::way::on(text(next, n), text(further, len)));
}

/// # Safety
/// Call only on a live host from the app thread. A late answer must not approve another request.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_answer(host: &Host, number: u32, allow: bool) {
	host.answer.decide(number, allow);
}

/// Withdraw a prompt the app cannot keep open, without recording a user denial.
/// # Safety
/// Call only on a live host from the app thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_dismiss(host: &Host, number: u32) {
	let _ = host.answer.finish(number);
}

/// # Safety
/// The node is a readable NUL-terminated string. The host must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_remove(host: &Host, id: *const std::ffi::c_char) -> bool {
	let Ok(id) = unsafe { std::ffi::CStr::from_ptr(id) }.to_str() else {
		return false;
	};
	!id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric()) && host.remove.send(id.to_owned()).is_ok()
}

/// # Safety
/// Consume the handle exactly once, outside a callback. `ended`: somebody has ended it, so the viewer doesn't try again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_stop(handle: *mut Host, ended: bool) {
	let host = unsafe { Box::from_raw(handle) };
	host.shared.send_replace(!ended);
	let _ = host.stop.trigger_shutdown(());
	let _ = host.worker.join();
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn deny_revokes_only_the_pending_request() {
		unsafe extern "C" fn callback(_: *mut c_void, _: u32, _: u32, _: *const u8, _: usize) -> i32 {
			0
		}
		let answer = Answer::default();
		let mut requests = Enrollment {
			host: &pair::generate_identity().unwrap(),
			sink: &Sink {
				callback,
				context: ptr::null_mut(),
			},
			desktop: &Desktop::default(),
			answer: &answer,
			pins: Pin::default(),
			updates: mpsc::channel(1).0,
			denied: Denials::default(),
		};
		let first_ip = IpAddr::from([192, 0, 2, 1]);
		let other = IpAddr::from([192, 0, 2, 2]);
		let mut first = answer.prompt(1);
		answer.decide(1, true);
		assert_eq!(*first.borrow_and_update(), Some(true));
		answer.decide(2, false);
		assert!(!first.has_changed().unwrap());
		answer.decide(1, false);
		answer.decide(1, true);
		assert!(first.has_changed().unwrap());
		assert!(!requests.finish(1, first_ip));
		assert!(requests.denied.paused(first_ip));
		assert!(!requests.denied.paused(other));

		let second = answer.prompt(2);
		answer.decide(1, true);
		assert!(!requests.finish(1, first_ip));
		assert!(!second.has_changed().unwrap());
		answer.decide(2, true);
		assert!(requests.finish(2, other));
		assert!(!requests.finish(2, other));
		let _third = answer.prompt(3);
		assert!(!requests.finish(3, other));
		for id in [4, 5] {
			let prompt = answer.prompt(id);
			if id == 5 {
				answer.decide(id, true);
			}
			let _ = answer.finish(id); // The app dismissed the sheet.
			assert!(prompt.has_changed().is_err());
			assert!(!requests.finish(id, other));
		}
		assert!(!requests.denied.paused(other));
	}
}
