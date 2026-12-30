//! Pairing over an independently verified Tailscale connection. The TLS handshake
//! proves possession of both exchanged keys before the host requests consent.

use std::io::{self, Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::{Identity, SERVER_NAME, SETUP_TIMEOUT, check_path, check_pin};

const ALPN: &[u8] = b"lumen-pair/3";
const ALPN_NEWS: &[u8] = b"lumen-pair/4";
const LOCAL_ONLY: &[u8] = b"lumen-pair/2";
const CODE: &[u8] = b"lumen-compare/1";
const CODE_NEWS: &[u8] = b"lumen-compare/2";
const COMPARE: &[u8] = b"EXPORTER-Lumen display comparison";
const EXPORTER: &[u8] = b"EXPORTER-Lumen SSH approval";
pub type Binding = [u8; 32];
/// How long pairing may take in all.
pub const WINDOW: Duration = Duration::from_secs(120);
const MAX_CERT: usize = 4096;
const PENDING: u8 = 1;
const DECLINED: u8 = 2;
const APPROVED: u8 = 3;
const ACK: u8 = 4;
const SAVED: u8 = 5;
const REPLACING: u8 = 6;
const STREAMING: u8 = 7;
// Only with one of the two protocols above whose name ends in NEWS. There, DECLINED always means that somebody said no.
/// It can't ask right now. The reason stays with the host.
const LATER: u8 = 8;
const ASKING: u8 = 9;
/// The question went away without an answer.
const GONE: u8 = 10;

/// Somebody has pressed "Deny". The host then ignores this device for a minute.
#[derive(Debug)]
pub struct Denied;

impl std::error::Error for Denied {}
impl std::fmt::Display for Denied {
	fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
		f.write_str("denied")
	}
}

pub fn generate_identity() -> io::Result<Identity> {
	let keys = rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()]).map_err(Error::other)?;
	Ok(Identity {
		certificate: keys.cert.into(),
		key: PrivatePkcs8KeyDer::from(keys.signing_key.serialize_der()).into(),
	})
}

async fn exchange(tcp: &mut TcpStream, identity: &Identity) -> io::Result<CertificateDer<'static>> {
	tcp.set_nodelay(true)?;
	let cert = &identity.certificate;
	if cert.len() > MAX_CERT {
		return Err(ErrorKind::InvalidInput.into());
	}
	tcp.write_u16(cert.len() as u16).await?;
	tcp.write_all(cert).await?;
	let len = tcp.read_u16().await? as usize;
	if !(1..=MAX_CERT).contains(&len) {
		return Err(ErrorKind::InvalidData.into());
	}
	let mut der = vec![0; len];
	tcp.read_exact(&mut der).await?;
	Ok(der.into())
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), message: &[u8]) -> io::Result<()> {
	stream.write_all(message).await?;
	stream.flush().await
}

// A monotonic timeout may stop during suspend.
fn live(until: SystemTime) -> io::Result<()> {
	if SystemTime::now() >= until {
		return Err(ErrorKind::TimedOut.into());
	}
	Ok(())
}

async fn within_window<T>(run: impl AsyncFnOnce(SystemTime) -> io::Result<T>) -> io::Result<T> {
	let until = SystemTime::now() + WINDOW;
	let expired = async {
		while live(until).is_ok() {
			tokio::time::sleep(Duration::from_secs(1)).await;
		}
	};
	tokio::select! {
		biased;
		_ = timeout(WINDOW, expired) => Err(ErrorKind::TimedOut.into()),
		result = run(until) => result,
	}
}

const CAPABILITY: &[u8; 7] = b"LUMEN?3";
const SUPPORTED: &[u8; 7] = b"LUMEN!3";
const ADD: &[u8; 7] = b"LUMEN+3";
const PROBE: &[u8; 7] = b"LUMEN?2";
const PRESENT: &[u8; 7] = b"LUMEN!2";
const ENROLL: &[u8; 7] = b"LUMEN+2";

pub async fn dial(local: IpAddr, host: SocketAddr) -> io::Result<TcpStream> {
	check_path(local, host.ip())?;
	let socket = super::tailnet::socket((local, 0).into(), socket2::Type::STREAM)?;
	let socket = TcpSocket::from_std_stream(socket.into());
	timeout(SETUP_TIMEOUT, socket.connect(host)).await?
}

pub async fn probe(local: IpAddr, host: SocketAddr) -> io::Result<()> {
	timeout(Duration::from_secs(2), async {
		let mut tcp = dial(local, host).await?;
		tcp.write_all(PROBE).await?;
		let mut reply = [0; 7];
		tcp.read_exact(&mut reply).await?;
		if &reply != PRESENT {
			return Err(ErrorKind::InvalidData.into());
		}
		Ok(())
	})
	.await?
}

fn digits(binding: Binding) -> [u8; 6] {
	let value = u32::from_be_bytes(binding[..4].try_into().unwrap()) % 1_000_000;
	format!("{value:06}").as_bytes().try_into().unwrap()
}

async fn capability(tcp: &mut TcpStream, op: &[u8]) -> io::Result<()> {
	tcp.write_all(op).await?;
	let mut reply = [0; 7];
	match tcp.read_exact(&mut reply).await {
		Ok(_) if &reply == SUPPORTED => Ok(()),
		Err(e) if e.kind() != ErrorKind::UnexpectedEof => Err(e),
		_ => Err(ErrorKind::Unsupported.into()),
	}
}

#[cfg(any(target_os = "android", test))]
pub async fn probe_code(local: IpAddr, host: SocketAddr) -> io::Result<()> {
	let mut tcp = dial(local, host).await?;
	timeout(SETUP_TIMEOUT, capability(&mut tcp, CAPABILITY)).await?
}

pub async fn enroll_code(
	tcp: TcpStream,
	pending: impl FnOnce([u8; 6]),
	later: impl Fn(bool),
	confirm: impl AsyncFnOnce(&Identity, &CertificateDer<'static>) -> io::Result<()>,
) -> io::Result<(Identity, CertificateDer<'static>)> {
	enroll_with(
		tcp,
		true,
		|binding, _| pending(digits(binding.unwrap())),
		later,
		confirm,
	)
	.await
}

/// What the host says instead of a yes.
fn no(byte: u8, news: bool) -> Error {
	match byte {
		DECLINED if news => Error::new(ErrorKind::PermissionDenied, Denied),
		DECLINED => ErrorKind::PermissionDenied.into(),
		STREAMING => ErrorKind::ResourceBusy.into(),
		GONE if news => ErrorKind::TimedOut.into(),
		_ => ErrorKind::InvalidData.into(),
	}
}

/// Only a user-selected destination reaches this point. Recheck attribution
/// before ACK. Once acknowledged, wait for the durable result even if the
/// two-minute approval window closes. `later` hears when the host can't ask right now, and when it asks after all.
pub async fn enroll(
	tcp: TcpStream,
	pending: impl FnOnce(Option<Binding>, bool),
	later: impl Fn(bool),
	confirm: impl AsyncFnOnce(&Identity, &CertificateDer<'static>) -> io::Result<()>,
) -> io::Result<(Identity, CertificateDer<'static>)> {
	enroll_with(tcp, false, pending, later, confirm).await
}

async fn enroll_with(
	mut tcp: TcpStream,
	code: bool,
	pending: impl FnOnce(Option<Binding>, bool),
	later: impl Fn(bool),
	confirm: impl AsyncFnOnce(&Identity, &CertificateDer<'static>) -> io::Result<()>,
) -> io::Result<(Identity, CertificateDer<'static>)> {
	let (mut tls, identity, pin, news) = within_window(async |until| {
		let identity = generate_identity()?;
		let (mut tls, pin, news) = timeout(SETUP_TIMEOUT, async {
			if code {
				capability(&mut tcp, ADD).await?;
			} else {
				tcp.write_all(ENROLL).await?;
			}
			let pin = exchange(&mut tcp, &identity).await?;
			let (protocol, newer) = if code { (CODE, CODE_NEWS) } else { (ALPN, ALPN_NEWS) };
			let mut config = identity.client_tls(&pin, newer)?;
			config.alpn_protocols.push(protocol.to_vec());
			if !code {
				config.alpn_protocols.push(LOCAL_ONLY.to_vec());
			}
			let connector = TlsConnector::from(Arc::new(config));
			let mut tls = connector.connect(SERVER_NAME.try_into().unwrap(), tcp).await?;
			check_pin(tls.get_ref().1.peer_certificates().and_then(|c| c.first()), &pin)?;
			let news = tls.get_ref().1.alpn_protocol() == Some(newer);
			let binding = match tls.get_ref().1.alpn_protocol() {
				Some(selected) if news || selected == protocol => Some(
					tls.get_ref()
						.1
						.export_keying_material([0; 32], if code { COMPARE } else { EXPORTER }, None)
						.map_err(Error::other)?,
				),
				Some(LOCAL_ONLY) if !code => None,
				_ => return Err(ErrorKind::InvalidData.into()),
			};
			match tls.read_u8().await? {
				PENDING => pending(binding, false),
				REPLACING if !code && binding.is_some() => pending(binding, true),
				_ => return Err(ErrorKind::InvalidData.into()),
			}
			Ok::<_, Error>((tls, pin, news))
		})
		.await??;
		let no = |byte| no(byte, news);
		let mut waits = false;
		let answer = loop {
			match tls.read_u8().await? {
				byte @ (LATER | ASKING) if news => {
					if waits != (byte == LATER) {
						waits = !waits;
						later(waits);
						// Whatever a host sends, nothing piles up on this side.
						tokio::time::sleep(Duration::from_millis(200)).await;
					}
				},
				byte => break byte,
			}
		};
		match answer {
			// The host can withdraw while the viewer is still comparing. A closed
			// connection must not leave a prompt that can stage credentials later.
			APPROVED if code || news => tokio::select! {
				biased;
				byte = tls.read_u8() => return Err(no(byte?)),
				result = confirm(&identity, &pin) => result?,
			},
			APPROVED => confirm(&identity, &pin).await?,
			byte => return Err(no(byte)),
		}
		live(until)?;
		Ok((tls, identity, pin, news))
	})
	.await?;
	timeout(SETUP_TIMEOUT * 2, async {
		send(&mut tls, &[ACK]).await?;
		match tls.read_u8().await? {
			SAVED => Ok((identity, pin)),
			byte => Err(no(byte, news)),
		}
	})
	.await
	.map_err(|_| ErrorKind::ConnectionAborted)?
}

pub fn bind(local: SocketAddr) -> io::Result<TcpListener> {
	check_path(local.ip(), local.ip())?;
	let tcp = super::tailnet::socket(local, socket2::Type::STREAM)?;
	tcp.listen(8)?;
	TcpListener::from_std(tcp.into())
}

/// Discovery has a distinct, non-interactive response. Never prompt on a probe.
pub async fn enrolling(tcp: &mut TcpStream) -> io::Result<Option<bool>> {
	let mut op = [0; 7];
	timeout(SETUP_TIMEOUT, tcp.read_exact(&mut op)).await??;
	match &op {
		PROBE => {
			tcp.write_all(PRESENT).await?;
			Ok(None)
		},
		CAPABILITY | ADD => {
			tcp.write_all(SUPPORTED).await?;
			Ok((&op == ADD).then_some(true))
		},
		ENROLL => Ok(Some(false)),
		_ => Err(ErrorKind::InvalidData.into()),
	}
}

pub enum Approval {
	Legacy(Binding),
	Compare([u8; 6]),
}

/// Called after peer attribution. A withdrawn CLI approval cancels the exchange. `approve` returns `None` only if somebody
/// said no, and an error if the question went away. What it returns ends when
/// the approval is withdrawn, with whether that was a no. It says through the sender whether it can ask right now.
pub async fn request<F: Future<Output = bool>>(
	mut tcp: TcpStream,
	identity: &Identity,
	replacing: bool,
	code: bool,
	approve: impl AsyncFnOnce(Approval, watch::Sender<bool>) -> io::Result<Option<F>>,
	verify: impl AsyncFnOnce() -> io::Result<()>,
	commit: impl AsyncFnOnce(Vec<u8>) -> io::Result<()>,
) -> io::Result<()> {
	let (mut tls, pin) = within_window(async |until| {
		let (mut tls, pin, news) = timeout(SETUP_TIMEOUT, async {
			let pin = exchange(&mut tcp, identity).await?;
			let mut config = identity.server_tls(&pin, if code { CODE_NEWS } else { ALPN_NEWS })?;
			config.alpn_protocols.push(if code { CODE } else { ALPN }.to_vec());
			if !code {
				config.alpn_protocols.push(LOCAL_ONLY.to_vec());
			}
			let acceptor = TlsAcceptor::from(Arc::new(config));
			let mut tls = acceptor.accept(tcp).await?;
			check_pin(tls.get_ref().1.peer_certificates().and_then(|c| c.first()), &pin)?;
			let selected = tls.get_ref().1.alpn_protocol();
			let news = matches!(selected, Some(CODE_NEWS | ALPN_NEWS));
			let state = match selected {
				Some(CODE_NEWS | CODE) if code => PENDING,
				Some(ALPN_NEWS | ALPN) if !code && replacing => REPLACING,
				Some(ALPN_NEWS | ALPN | LOCAL_ONLY) if !code => PENDING,
				_ => return Err(ErrorKind::InvalidData.into()),
			};
			send(&mut tls, &[state]).await?;
			Ok::<_, Error>((tls, pin, news))
		})
		.await??;
		let binding = tls
			.get_ref()
			.1
			.export_keying_material([0; 32], if code { COMPARE } else { EXPORTER }, None)
			.map_err(Error::other)?;
		let proof = if code {
			Approval::Compare(digits(binding))
		} else {
			Approval::Legacy(binding)
		};
		let (able, mut told) = watch::channel(true);
		let approving = approve(proof, able);
		tokio::pin!(approving);
		let accepted = loop {
			tokio::select! {
				biased;
				_ = tls.read_u8() => return Err(ErrorKind::ConnectionAborted.into()),
				Ok(()) = told.changed() => {
					let state = if *told.borrow_and_update() { ASKING } else { LATER };
					if news {
						send(&mut tls, &[state]).await?;
					}
				},
				answer = &mut approving => break answer,
			}
		};
		let Ok(Some(cancelled)) = accepted else {
			// Enrollment has no previous pin and must not disclose an active stream.
			let denied = !news || accepted.is_ok();
			send(&mut tls, &[if denied { DECLINED } else { GONE }]).await?;
			return Err(ErrorKind::PermissionDenied.into());
		};
		let confirm = async {
			live(until)?;
			send(&mut tls, &[APPROVED]).await?;
			// A human may still be comparing the code. Keep the original deadline
			// (including setup), and the short ACK timeout for unattended replies.
			let reply = if code {
				tls.read_u8().await?
			} else {
				timeout(SETUP_TIMEOUT, tls.read_u8()).await??
			};
			if reply != ACK {
				return Err(ErrorKind::InvalidData.into());
			}
			tokio::select! {
				biased;
				_ = tls.read_u8() => Err(ErrorKind::ConnectionAborted.into()),
				result = verify() => result,
			}
		};
		tokio::select! {
			biased;
			denied = cancelled => {
				if code || news {
					send(&mut tls, &[if news && !denied { GONE } else { DECLINED }]).await?;
					// Its last word may be on the way. Closing before that could lose this one.
					let _ = timeout(Duration::from_secs(1), tls.read_u8()).await;
				}
				return Err(ErrorKind::ConnectionAborted.into());
			},
			result = confirm => result?,
		}
		live(until)?;
		Ok((tls, pin))
	})
	.await?;
	commit(pin.to_vec()).await?;
	send(&mut tls, &[SAVED]).await
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::net::Ipv4Addr;

	#[tokio::test]
	async fn probe_and_old_clients_cannot_prompt() {
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let listener = bind((ip, 0).into()).unwrap();
		let addr = listener.local_addr().unwrap();
		let receive = async || {
			let (mut tcp, _) = listener.accept().await.unwrap();
			enrolling(&mut tcp).await
		};
		let (found, enroll) = tokio::join!(probe(ip, addr), receive());
		assert!(found.is_ok() && enroll.unwrap().is_none());
		let (found, enroll) = tokio::join!(probe_code(ip, addr), receive());
		assert!(found.is_ok() && enroll.unwrap().is_none());
		let mut old = dial(ip, addr).await.unwrap();
		old.write_all(&[0; 32]).await.unwrap();
		assert!(receive().await.is_err());
	}

	#[tokio::test]
	async fn comparison_requires_support_consent_and_commit() {
		assert_eq!(&digits([0; 32]), b"000000");
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let host = generate_identity().unwrap();
		let listener = bind((ip, 0).into()).unwrap();
		let addr = listener.local_addr().unwrap();
		let old = async {
			let (mut tcp, _) = listener.accept().await.unwrap();
			let mut op = [0; 7];
			tcp.read_exact(&mut op).await.unwrap();
			assert_eq!(&op, ADD);
			assert_ne!(&op, ENROLL);
		};
		let client = dial(ip, addr).await.unwrap();
		let attempt = enroll_code(client, |_| panic!(), |_| panic!(), async |_, _| panic!());
		let ((), result) = tokio::join!(old, attempt);
		assert!(result.is_err_and(|e| e.kind() == ErrorKind::Unsupported));
		for (allow, applied) in [(false, false), (true, false), (true, true)] {
			let (mut phone, mut desktop, mut staged, mut committed) = (None, None, false, false);
			let client = dial(ip, addr).await.unwrap();
			let server = async {
				let (mut tcp, _) = listener.accept().await.unwrap();
				assert_eq!(enrolling(&mut tcp).await.unwrap(), Some(true));
				request(
					tcp,
					&host,
					false,
					true,
					async |proof, _| {
						let Approval::Compare(code) = proof else {
							panic!("comparison downgraded")
						};
						desktop = Some(code);
						Ok(allow.then(std::future::pending))
					},
					async || Ok(()),
					async |_| {
						committed = true;
						if !applied {
							return Err(ErrorKind::BrokenPipe.into());
						}
						Ok(())
					},
				)
				.await
			};
			let viewer = enroll_code(
				client,
				|code| phone = Some(code),
				|_| {},
				async |_, pin| {
					assert_eq!(*pin, host.certificate);
					staged = true;
					Ok(())
				},
			);
			let (outcome, result) = tokio::join!(server, viewer);
			assert!(phone.unwrap().iter().all(u8::is_ascii_digit));
			assert_eq!(desktop, phone);
			assert_eq!((staged, committed), (allow, allow));
			assert_eq!((outcome.is_ok(), result.is_ok()), (applied, applied));
		}
	}

	#[tokio::test]
	async fn comparison_uses_the_remaining_window_for_ack() {
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let host = generate_identity().unwrap();
		let listener = bind((ip, 0).into()).unwrap();
		// Tokio's timer rounds up to the next millisecond, so exactly the window isn't always over yet.
		for delay in [SETUP_TIMEOUT * 2, WINDOW + Duration::from_millis(2)] {
			let client = dial(ip, listener.local_addr().unwrap()).await.unwrap();
			let (mut tcp, _) = listener.accept().await.unwrap();
			let mut saved = false;
			let server = async {
				assert_eq!(enrolling(&mut tcp).await.unwrap(), Some(true));
				request(
					tcp,
					&host,
					false,
					true,
					async |_, _| Ok(Some(std::future::pending())),
					async || Ok(()),
					async |_| {
						saved = true;
						Ok(())
					},
				)
				.await
			};
			let viewer = enroll_code(
				client,
				|_| {},
				|_| {},
				async |_, _| {
					tokio::time::pause();
					tokio::time::advance(delay).await;
					tokio::time::resume();
					Ok(())
				},
			);
			let (result, paired) = tokio::join!(server, viewer);
			assert_eq!(result.is_ok(), delay < WINDOW);
			assert_eq!(paired.is_ok(), delay < WINDOW);
			assert_eq!(saved, delay < WINDOW);
		}
	}

	#[tokio::test]
	async fn comparison_cannot_negotiate_legacy_approval() {
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let listener = bind((ip, 0).into()).unwrap();
		let (host, client) = (generate_identity().unwrap(), generate_identity().unwrap());
		let mut tcp = dial(ip, listener.local_addr().unwrap()).await.unwrap();
		let (server, _) = listener.accept().await.unwrap();
		let attempt = request(
			server,
			&host,
			false,
			true,
			async |_, _| -> io::Result<Option<std::future::Pending<bool>>> { panic!() },
			async || panic!(),
			async |_| panic!(),
		);
		let viewer = async {
			let pin = exchange(&mut tcp, &client).await.unwrap();
			let connector = TlsConnector::from(Arc::new(client.client_tls(&pin, ALPN).unwrap()));
			connector.connect(SERVER_NAME.try_into().unwrap(), tcp).await
		};
		let (result, connected) = tokio::join!(attempt, viewer);
		assert!(result.is_err() && connected.is_err());
	}

	/// "Not now" says no reason, and a question that went away isn't a no. An older version on either side hears what it knows.
	#[tokio::test]
	async fn the_host_says_that_it_cannot_ask_right_now() {
		let host = generate_identity().unwrap();
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let listener = bind((ip, 0).into()).unwrap();
		let dial = async || {
			let client = dial(ip, listener.local_addr().unwrap()).await.unwrap();
			(client, listener.accept().await.unwrap().0)
		};
		let answer = async |server, code, denied: bool| {
			let approve = async |_, able: watch::Sender<bool>| {
				for now in [false, true] {
					able.send_replace(now);
					tokio::time::sleep(Duration::from_millis(20)).await;
				}
				if denied {
					return Ok(None::<std::future::Pending<bool>>);
				}
				Err(ErrorKind::ResourceBusy.into())
			};
			request(server, &host, false, code, approve, async || Ok(()), async |_| panic!()).await
		};
		for (code, denied) in [(false, false), (false, true), (true, false), (true, true)] {
			let (client, mut server) = dial().await;
			let heard = std::cell::RefCell::new(Vec::new());
			let later = |later| heard.borrow_mut().push(later);
			let viewer = async {
				if code {
					enroll_code(client, |_| {}, later, async |_, _| panic!()).await
				} else {
					enroll(client, |_, _| {}, later, async |_, _| panic!()).await
				}
			};
			let asked = async {
				assert_eq!(enrolling(&mut server).await.unwrap(), Some(code));
				answer(server, code, denied).await
			};
			let (result, _) = tokio::join!(viewer, asked);
			let error = result.err().unwrap();
			assert_eq!(*heard.borrow(), [true, false]);
			let no = error.get_ref().is_some_and(|e| e.is::<Denied>());
			let kind = if denied {
				ErrorKind::PermissionDenied
			} else {
				ErrorKind::TimedOut
			};
			assert_eq!((error.kind(), no), (kind, denied));
			// An older viewer
			let (mut client, server) = dial().await;
			let old = async {
				let own = generate_identity().unwrap();
				let pin = exchange(&mut client, &own).await.unwrap();
				let config = own.client_tls(&pin, if code { CODE } else { ALPN }).unwrap();
				let connector = TlsConnector::from(Arc::new(config));
				let mut tls = connector
					.connect(SERVER_NAME.try_into().unwrap(), client)
					.await
					.unwrap();
				let mut said = Vec::new();
				let _ = tls.read_to_end(&mut said).await;
				said
			};
			assert_eq!(tokio::join!(old, answer(server, code, denied)).0, [PENDING, DECLINED]);
			// An older host
			let (client, mut server) = dial().await;
			let old = async {
				assert_eq!(enrolling(&mut server).await.unwrap(), Some(code));
				let pin = exchange(&mut server, &host).await.unwrap();
				let config = host.server_tls(&pin, if code { CODE } else { ALPN }).unwrap();
				let mut tls = TlsAcceptor::from(Arc::new(config)).accept(server).await.unwrap();
				send(&mut tls, &[PENDING, if denied { DECLINED } else { LATER }])
					.await
					.unwrap();
				let _ = tls.read_u8().await;
			};
			let viewer = async {
				if code {
					enroll_code(client, |_| {}, |_| panic!(), async |_, _| panic!()).await
				} else {
					enroll(client, |_, _| {}, |_| panic!(), async |_, _| panic!()).await
				}
			};
			let error = tokio::join!(viewer, old).0.err().unwrap();
			let kind = if denied {
				ErrorKind::PermissionDenied
			} else {
				ErrorKind::InvalidData
			};
			assert!(error.kind() == kind && error.get_ref().is_none());
		}
	}

	/// A host that repeats itself is heard once for each change, and not more often than five times a second.
	#[tokio::test]
	async fn a_chatty_host_does_not_pile_up() {
		let host = generate_identity().unwrap();
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let listener = bind((ip, 0).into()).unwrap();
		let client = dial(ip, listener.local_addr().unwrap()).await.unwrap();
		let mut server = listener.accept().await.unwrap().0;
		let chatty = async {
			enrolling(&mut server).await.unwrap();
			let pin = exchange(&mut server, &host).await.unwrap();
			let config = host.server_tls(&pin, CODE_NEWS).unwrap();
			let mut tls = TlsAcceptor::from(Arc::new(config)).accept(server).await.unwrap();
			let mut said = vec![PENDING, ASKING];
			said.extend([LATER; 500]);
			said.extend([ASKING, LATER, ASKING, DECLINED]);
			send(&mut tls, &said).await.unwrap();
			let _ = tls.read_u8().await;
		};
		let heard = std::cell::RefCell::new(Vec::new());
		let started = std::time::Instant::now();
		let later = |later| heard.borrow_mut().push(later);
		let viewer = enroll_code(client, |_| {}, later, async |_, _| panic!());
		assert!(tokio::join!(viewer, chatty).0.is_err());
		assert_eq!(*heard.borrow(), [true, false, true, false]);
		assert!(started.elapsed() >= Duration::from_millis(800));
	}

	/// Somebody changes their mind after "Allow", before the other side has answered and while it waits for the end.
	#[tokio::test]
	async fn a_late_no_arrives() {
		let host = generate_identity().unwrap();
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let listener = bind((ip, 0).into()).unwrap();
		for case in 0..8 {
			let (code, denied, answered) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
			let client = dial(ip, listener.local_addr().unwrap()).await.unwrap();
			let mut server = listener.accept().await.unwrap().0;
			let now = tokio::sync::Notify::new();
			let host = async {
				enrolling(&mut server).await.unwrap();
				let withdrawn = async {
					now.notified().await;
					denied
				};
				let verify = async || {
					now.notify_one();
					std::future::pending().await
				};
				request(
					server,
					&host,
					false,
					code,
					async |_, _| Ok(Some(withdrawn)),
					verify,
					async |_| panic!(),
				)
				.await
			};
			let confirm = async |_: &Identity, _: &CertificateDer<'static>| {
				if !answered {
					now.notify_one();
					std::future::pending::<()>().await;
				}
				Ok(())
			};
			let viewer = async {
				if code {
					enroll_code(client, |_| {}, |_| {}, confirm).await
				} else {
					enroll(client, |_, _| {}, |_| {}, confirm).await
				}
			};
			let (viewer, host) = tokio::join!(viewer, host);
			assert!(host.is_err());
			let error = viewer.err().unwrap();
			let kind = if denied {
				ErrorKind::PermissionDenied
			} else {
				ErrorKind::TimedOut
			};
			assert_eq!(
				(error.kind(), error.get_ref().is_some_and(|e| e.is::<Denied>())),
				(kind, denied),
				"{case}"
			);
		}
	}

	#[tokio::test]
	async fn commit_requires_approval_and_live_acknowledgement() {
		let host = generate_identity().unwrap();
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let mut previous = None;
		for (allow, confirmed) in [(false, false), (false, true), (true, false), (true, true)] {
			let mut client_id = None;
			let mut server_id = None;
			let listener = bind((ip, 0).into()).unwrap();
			let client = dial(ip, listener.local_addr().unwrap()).await.unwrap();
			let mut pin = None;
			let server = async {
				let (mut tcp, _) = listener.accept().await.unwrap();
				assert_eq!(enrolling(&mut tcp).await.unwrap(), Some(false));
				request(
					tcp,
					&host,
					allow,
					false,
					async |proof, _| {
						let Approval::Legacy(binding) = proof else { panic!() };
						server_id = Some(binding);
						if !allow && !confirmed {
							return Err(ErrorKind::ResourceBusy.into());
						}
						Ok(allow.then(std::future::pending))
					},
					async || Ok(()),
					async |cert| {
						pin = Some(cert);
						Ok(())
					},
				)
				.await
			};
			let attempt = enroll(
				client,
				|binding, replacing| {
					assert_eq!(replacing, allow);
					client_id = binding;
				},
				|_| {},
				async |identity, pin| {
					assert_eq!(*pin, host.certificate);
					assert!(!identity.certificate.is_empty());
					if confirmed {
						Ok(())
					} else {
						Err(ErrorKind::PermissionDenied.into())
					}
				},
			);
			let (done, result) = tokio::join!(server, attempt);
			assert!(client_id.is_some() && client_id == server_id && client_id != previous);
			previous = client_id;
			if allow && confirmed {
				done.unwrap();
				let (client, saved) = result.unwrap();
				assert_eq!(saved, host.certificate);
				assert_eq!(pin, Some(client.certificate.to_vec()));
			} else {
				// Never that the desktop is busy.
				let gone = !allow && !confirmed;
				let kind = if gone {
					ErrorKind::TimedOut
				} else {
					ErrorKind::PermissionDenied
				};
				assert!(result.is_err_and(|e| e.kind() == kind));
				assert!(done.is_err() && pin.is_none());
			}
		}
	}

	#[tokio::test]
	async fn disconnect_during_final_attribution_never_commits() {
		let host = generate_identity().unwrap();
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let listener = bind((ip, 0).into()).unwrap();
		let client = dial(ip, listener.local_addr().unwrap()).await.unwrap();
		let (tx, rx) = tokio::sync::oneshot::channel();
		let server = async {
			let (mut tcp, _) = listener.accept().await.unwrap();
			assert_eq!(enrolling(&mut tcp).await.unwrap(), Some(false));
			request(
				tcp,
				&host,
				false,
				false,
				async |_, _| Ok(Some(std::future::pending())),
				async || {
					tx.send(()).unwrap();
					std::future::pending().await
				},
				async |_| panic!("committed after disconnect"),
			)
			.await
		};
		let disconnect = async {
			tokio::select! {
				_ = enroll(client, |_, _| {}, |_| {}, async |_, _| Ok(())) => panic!("unexpected result"),
				_ = rx => {},
			}
		};
		let (result, ()) = tokio::join!(server, disconnect);
		assert_eq!(result.unwrap_err().kind(), ErrorKind::ConnectionAborted);
	}
}
