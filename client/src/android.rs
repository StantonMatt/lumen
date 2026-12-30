//! The app resolves on one VPN Network and supplies its socket binder. Never discover or dial by name.
use super::*;
use aws_lc_rs::digest::{SHA256, digest};
use std::net::IpAddr;

pub(super) type Bind = unsafe extern "C" fn(*mut c_void, i32, i32) -> i32;

#[repr(C)]
pub struct Request {
	version: u32,
	operation: u32,
	family: u32,
	credentials_len: u32,
	offer_len: u32,
	local: [u8; 16],
	remote: [u8; 16],
	locator: *const c_char,
	credentials: *const u8,
	offer: *const u8,
	bind_socket: Option<Bind>,
	network: *mut c_void,
	event: Option<Callback>,
	context: *mut c_void,
}

pub(super) struct Operation {
	path: (IpAddr, SocketAddr),
	action: Action,
	vpn: (Bind, *mut c_void),
}

// SAFETY: As for Sink, the caller grants the worker exclusive callback use until stop joins it.
unsafe impl Send for Operation {}

enum Action {
	Pair,
	Check(Peer),
	Open(Peer),
	TakeOver(Peer, [u8; 32]),
	Find,
}

unsafe fn copy(r: &Request) -> Option<(Sink, Operation)> {
	if r.version != 1 || r.locator.is_null() || r.network.is_null() {
		return None;
	}
	let name = unsafe { CStr::from_ptr(r.locator) }.to_str().ok()?;
	let name = name.strip_suffix('.').unwrap_or(name);
	if name.len() > 253
		|| name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
		|| name.split('.').any(|s| {
			!(1..=63).contains(&s.len())
				|| s.starts_with('-')
				|| s.ends_with('-')
				|| !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
		}) {
		return None;
	}
	let ip = |bytes: [u8; 16]| match r.family {
		4 if bytes[4..] == [0; 12] => Some(IpAddr::from(<[u8; 4]>::try_from(&bytes[..4]).ok()?)),
		6 => Some(IpAddr::from(bytes)),
		_ => None,
	};
	let (local, remote) = (ip(r.local)?, ip(r.remote)?);
	if local == remote || local.is_loopback() || lumen_protocol::check_path(local, remote).is_err() {
		return None;
	}
	let peer = || {
		let n = r.credentials_len as usize;
		if r.credentials.is_null() || n > 3 * (4 + 65536) {
			return None;
		}
		Peer::parse(unsafe { slice::from_raw_parts(r.credentials, n) })
	};
	let action = match (r.operation, r.credentials_len, r.offer_len) {
		(1, 0, 0) => Action::Pair,
		(2, _, 0) => Action::Check(peer()?),
		(3, _, 0) => Action::Open(peer()?),
		(4, _, 32) => Action::TakeOver(peer()?, *unsafe { r.offer.cast::<[u8; 32]>().as_ref()? }),
		(5, 0, 0) => Action::Find,
		_ => return None,
	};
	let (callback, context) = (r.event?, r.context);
	let vpn = (r.bind_socket?, r.network);
	let path = (local, SocketAddr::new(remote, PORT));
	Some((Sink { callback, context }, Operation { path, action, vpn }))
}

/// # Safety
/// Supply a readable request and slices as in LumenAndroid.h. Keep both callback
/// contexts alive and available to the worker until lumen_stop returns.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_android_start_v1(request: *const Request) -> *mut Session {
	let Some(r) = (unsafe { request.as_ref() }) else {
		return ptr::null_mut();
	};
	let Some((sink, op)) = (unsafe { copy(r) }) else {
		return ptr::null_mut();
	};
	launch(sink, r.credentials_len as usize, op)
}

fn pending(sink: &Sink, code: [u8; 6], shown: &mut bool) {
	*shown = true;
	sink.emit(1, 0, &code);
}

fn stage(sink: &Sink, id: &Identity, pin: &CertificateDer<'_>, failure: &mut u32) -> io::Result<()> {
	sink.emit(14, 0, digest(&SHA256, pin).as_ref());
	let result = sink.emit(11, 0, &Peer::encode(id, pin));
	*failure = match result {
		0 => 13,
		9 => 9,
		_ => 8,
	};
	(result == 0).then_some(()).ok_or(ErrorKind::ConnectionAborted.into())
}

fn finish(sink: &Sink, result: io::Result<Peer>, shown: bool, failure: u32) -> Result<(), u32> {
	let p = result.map_err(|e| match e.kind() {
		_ if failure != 0 => failure,
		ErrorKind::PermissionDenied if e.get_ref().is_some_and(|e| e.is::<pair::Denied>()) => DENIED,
		ErrorKind::PermissionDenied if shown => DECLINED,
		ErrorKind::TimedOut if shown => EXPIRED,
		ErrorKind::Unsupported => 10,
		_ => connect_error(e),
	})?;
	sink.emit(2, 0, &Peer::encode(&p.0, &p.1));
	Ok(())
}

fn status(sink: &Sink, result: io::Result<(Option<[u8; 32]>, bool)>) {
	match result {
		Ok((Some(ticket), _)) => sink.emit(12, BUSY, &ticket),
		Ok((None, laptop)) => sink.emit(12, 0, if laptop { &[1] } else { &[] }),
		Err(e) if e.kind() == ErrorKind::Unsupported => sink.emit(12, 10, &[]),
		Err(e) => sink.emit(12, connect_error(e), &[]),
	};
}

#[cfg(target_os = "android")]
impl Operation {
	pub(super) async fn begin(self, sink: &Sink) -> Result<Option<Connection>, u32> {
		use lumen_protocol::{look, open};
		let (local, host) = self.path;
		let (bind, network) = self.vpn;
		let bind = move |fd, proto| unsafe { bind(network, fd, proto) == 0 };
		tailnet::with_vpn(bind, async {
			match self.action {
				Action::Find => status(sink, pair::probe_code(local, host).await.map(|_| (None, false))),
				Action::Check(p) => status(sink, look(local, &p.0, host, &p.1, true).await),
				Action::Open(p) => return connect(local, &p.0, host, &p.1).await.map(Some).map_err(connect_error),
				Action::TakeOver(p, t) => {
					let result = open(local, &p.0, host, &p.1, Some(&t)).await;
					return result.map(Some).map_err(connect_error);
				},
				Action::Pair => {
					let tcp = pair::dial(local, host).await.map_err(connect_error)?;
					let (mut shown, mut failure) = (false, 0);
					let result = pair::enroll_code(
						tcp,
						|code| pending(sink, code, &mut shown),
						|later| {
							sink.emit(25, later.into(), &[]);
						},
						async |id, pin| {
							super::wait_for_comparison(sink).await?;
							stage(sink, id, pin, &mut failure)
						},
					)
					.await;
					finish(sink, result.map(|(id, pin)| Peer(id, pin)), shown, failure)?;
				},
			}
			Ok(None)
		})
		.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::net::Ipv6Addr;

	#[derive(Default)]
	struct Events {
		reply: i32,
		log: Vec<(u32, u32, Vec<u8>)>,
	}

	unsafe extern "C" fn event(ctx: *mut c_void, kind: u32, seq: u32, buf: *const u8, len: usize) -> i32 {
		let events = unsafe { &mut *ctx.cast::<Events>() };
		let bytes = unsafe { slice::from_raw_parts(buf, len) };
		events.log.push((kind, seq, bytes.to_vec()));
		events.reply
	}

	#[test]
	fn request_checks_route_and_copies_only_authorized_inputs() {
		unsafe extern "C" fn bind(_: *mut c_void, _: i32, _: i32) -> i32 {
			-1
		}
		let mut r = Request {
			version: 1,
			operation: 5,
			family: 4,
			locator: c"desk.tailnet.ts.net.".as_ptr(),
			event: Some(event),
			bind_socket: Some(bind),
			network: ptr::dangling_mut(),
			// Zeroed slice lengths, optional pointers and address padding.
			..unsafe { std::mem::zeroed() }
		};
		r.local[..4].copy_from_slice(&[100, 64, 0, 1]);
		r.remote[..4].copy_from_slice(&[100, 127, 0, 2]);
		let parse = |r: &Request| unsafe { copy(r).map(|(_, op)| op) };
		assert!(matches!(parse(&r).unwrap().action, Action::Find));
		for name in [c"", c"100.64.0.2", c"desk:443", c"bad..name", c"-name", c"https://desk"] {
			let locator = name.as_ptr();
			assert!(parse(&Request { locator, ..r }).is_none());
		}
		let invalid: [fn(&mut Request); 8] = [
			|r| r.version = 2,
			|r| r.family = 9,
			|r| r.remote = r.local,
			|r| r.remote[1] = 128,
			|r| r.remote[4] = 1,
			|r| r.bind_socket = None,
			|r| r.network = ptr::null_mut(),
			|r| r.operation = 3,
		];
		for change in invalid {
			let mut bad = Request { ..r };
			change(&mut bad);
			assert!(parse(&bad).is_none());
		}
		let v6 = |s: &str| s.parse::<Ipv6Addr>().unwrap().octets();
		r.family = 6;
		r.local = v6("fd7a:115c:a1e0::1");
		r.remote = v6("fd7a:115c:a1e0:b1a::1");
		assert!(parse(&r).is_none());
		r.remote = v6("fd7a:115c:a1e0::2");
		let id = pair::generate_identity().unwrap();
		let mut credentials = Peer::encode(&id, &id.certificate);
		let mut ticket = [51; 32];
		r.credentials_len = credentials.len() as u32;
		r.credentials = credentials.as_ptr();
		r.offer = ticket.as_ptr();
		for n in 1..=5 {
			r.operation = n;
			match (n, parse(&r).map(|op| op.action)) {
				(2, Some(Action::Check(p))) | (3, Some(Action::Open(p))) => {
					assert!(Peer::encode(&p.0, &p.1) == credentials)
				},
				(1 | 4 | 5, None) => (),
				_ => panic!("unexpected operation {n}"),
			}
		}
		r.offer_len = 32;
		r.operation = 3;
		assert!(parse(&r).is_none());
		r.operation = 4;
		let op = parse(&r).unwrap();
		credentials.zeroize();
		ticket.fill(0);
		assert_eq!(op.path.1.port(), PORT);
		assert_eq!(unsafe { op.vpn.0(op.vpn.1, 0, 6) }, -1);
		let Action::TakeOver(p, t) = op.action else { panic!() };
		assert_eq!(t, [51; 32]);
		assert!(!p.1.is_empty());
	}

	#[test]
	fn approval_never_activates_before_saved() {
		let mut e = Events::default();
		let context = ptr::from_mut(&mut e).cast();
		let sink = Sink {
			callback: event,
			context,
		};
		for (reply, saved, expected) in [
			(9, false, Err(9)),
			(-1, false, Err(8)),
			(0, false, Err(13)),
			(0, true, Ok(())),
		] {
			let id = pair::generate_identity().unwrap();
			let pin = pair::generate_identity().unwrap().certificate;
			e.log.clear();
			e.reply = reply;
			let (mut shown, mut failure) = (false, 0);
			pending(&sink, *b"001234", &mut shown);
			assert_eq!(stage(&sink, &id, &pin, &mut failure).is_ok(), reply == 0);
			assert_eq!(e.log[0], (1, 0, b"001234".to_vec()));
			assert_eq!(e.log[1], (14, 0, digest(&SHA256, &pin).as_ref().to_vec()));
			assert!(e.log[2].0 == 11 && e.log[2].2 == *Peer::encode(&id, &pin));
			let r = saved.then_some(Peer(id, pin)).ok_or(ErrorKind::UnexpectedEof.into());
			assert_eq!(finish(&sink, r, shown, failure), expected);
			assert_eq!(e.log.len(), 3 + usize::from(saved));
			if saved {
				assert!(e.log[3].0 == 2 && e.log[3].2 == e.log[2].2);
			}
		}
		let denied = std::io::Error::new(ErrorKind::PermissionDenied, pair::Denied);
		assert_eq!(finish(&sink, Err(denied), true, 0), Err(DENIED));
		status(&sink, Ok((None, true)));
		assert_eq!(e.log.pop(), Some((12, 0, vec![1])));
		status(&sink, Ok((Some([0; 32]), false)));
		assert_eq!(e.log.pop(), Some((12, BUSY, vec![0; 32])));
		for (kind, enrollment, check) in [
			(ErrorKind::TimedOut, EXPIRED, LOST),
			(ErrorKind::PermissionDenied, DECLINED, IDENTITY),
			(ErrorKind::Unsupported, 10, 10),
			(ErrorKind::WouldBlock, PAIRING, PAIRING),
		] {
			assert_eq!(finish(&sink, Err(kind.into()), true, 0), Err(enrollment));
			assert_eq!(finish(&sink, Err(kind.into()), false, 0), Err(check));
			status(&sink, Err(kind.into()));
			assert_eq!(e.log.pop(), Some((12, check, vec![])));
		}
	}
}
