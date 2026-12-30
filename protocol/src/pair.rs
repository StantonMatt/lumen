//! Pairing over an independently verified Tailscale connection. The TLS handshake
//! proves possession of both exchanged keys before the host requests consent.

use std::io::{self, Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::{Identity, SERVER_NAME, SETUP_TIMEOUT, check_path, check_pin};

const ALPN: &[u8] = b"lumen-pair/3";
const LOCAL_ONLY: &[u8] = b"lumen-pair/2";
const CODE: &[u8] = b"lumen-compare/1";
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
	confirm: impl AsyncFnOnce(&Identity, &CertificateDer<'static>) -> io::Result<()>,
) -> io::Result<(Identity, CertificateDer<'static>)> {
	enroll_with(tcp, true, |binding, _| pending(digits(binding.unwrap())), confirm).await
}

/// Only a user-selected destination reaches this point. Recheck attribution
/// before ACK. Once acknowledged, wait for the durable result even if the
/// two-minute approval window closes.
pub async fn enroll(
	tcp: TcpStream,
	pending: impl FnOnce(Option<Binding>, bool),
	confirm: impl AsyncFnOnce(&Identity, &CertificateDer<'static>) -> io::Result<()>,
) -> io::Result<(Identity, CertificateDer<'static>)> {
	enroll_with(tcp, false, pending, confirm).await
}

async fn enroll_with(
	mut tcp: TcpStream,
	code: bool,
	pending: impl FnOnce(Option<Binding>, bool),
	confirm: impl AsyncFnOnce(&Identity, &CertificateDer<'static>) -> io::Result<()>,
) -> io::Result<(Identity, CertificateDer<'static>)> {
	let (mut tls, identity, pin) = within_window(async |until| {
		let identity = generate_identity()?;
		let (mut tls, pin) = timeout(SETUP_TIMEOUT, async {
			if code {
				capability(&mut tcp, ADD).await?;
			} else {
				tcp.write_all(ENROLL).await?;
			}
			let pin = exchange(&mut tcp, &identity).await?;
			let protocol = if code { CODE } else { ALPN };
			let mut config = identity.client_tls(&pin, protocol)?;
			if !code {
				config.alpn_protocols.push(LOCAL_ONLY.to_vec());
			}
			let connector = TlsConnector::from(Arc::new(config));
			let mut tls = connector.connect(SERVER_NAME.try_into().unwrap(), tcp).await?;
			check_pin(tls.get_ref().1.peer_certificates().and_then(|c| c.first()), &pin)?;
			let binding = match tls.get_ref().1.alpn_protocol() {
				Some(selected) if selected == protocol => Some(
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
			Ok::<_, Error>((tls, pin))
		})
		.await??;
		match tls.read_u8().await? {
			// The host can withdraw while the viewer is still comparing. A closed
			// connection must not leave a prompt that can stage credentials later.
			APPROVED if code => tokio::select! {
				biased;
				byte = tls.read_u8() => return Err(match byte? {
					DECLINED => ErrorKind::PermissionDenied,
					_ => ErrorKind::InvalidData,
				}.into()),
				result = confirm(&identity, &pin) => result?,
			},
			APPROVED => confirm(&identity, &pin).await?,
			DECLINED => return Err(ErrorKind::PermissionDenied.into()),
			STREAMING => return Err(ErrorKind::ResourceBusy.into()),
			_ => return Err(ErrorKind::InvalidData.into()),
		}
		live(until)?;
		Ok((tls, identity, pin))
	})
	.await?;
	timeout(SETUP_TIMEOUT * 2, async {
		send(&mut tls, &[ACK]).await?;
		if tls.read_u8().await? != SAVED {
			return Err(ErrorKind::InvalidData.into());
		}
		Ok((identity, pin))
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

/// Called after peer attribution. A withdrawn CLI approval cancels the exchange.
pub async fn request<F: Future<Output = ()>>(
	mut tcp: TcpStream,
	identity: &Identity,
	replacing: bool,
	code: bool,
	approve: impl AsyncFnOnce(Approval) -> io::Result<Option<F>>,
	verify: impl AsyncFnOnce() -> io::Result<()>,
	commit: impl AsyncFnOnce(Vec<u8>) -> io::Result<()>,
) -> io::Result<()> {
	let (mut tls, pin) = within_window(async |until| {
		let (mut tls, pin) = timeout(SETUP_TIMEOUT, async {
			let pin = exchange(&mut tcp, identity).await?;
			let mut config = identity.server_tls(&pin, if code { CODE } else { ALPN })?;
			if !code {
				config.alpn_protocols.push(LOCAL_ONLY.to_vec());
			}
			let acceptor = TlsAcceptor::from(Arc::new(config));
			let mut tls = acceptor.accept(tcp).await?;
			check_pin(tls.get_ref().1.peer_certificates().and_then(|c| c.first()), &pin)?;
			let state = match tls.get_ref().1.alpn_protocol() {
				Some(CODE) if code => PENDING,
				Some(ALPN) if !code && replacing => REPLACING,
				Some(ALPN | LOCAL_ONLY) if !code => PENDING,
				_ => return Err(ErrorKind::InvalidData.into()),
			};
			send(&mut tls, &[state]).await?;
			Ok::<_, Error>((tls, pin))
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
		let accepted = tokio::select! {
			biased;
			_ = tls.read_u8() => return Err(ErrorKind::ConnectionAborted.into()),
			answer = approve(proof) => answer,
		};
		let Ok(Some(cancelled)) = accepted else {
			// Enrollment has no previous pin and must not disclose an active stream.
			send(&mut tls, &[DECLINED]).await?;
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
			_ = cancelled => {
				if code {
					send(&mut tls, &[DECLINED]).await?;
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
		let attempt = enroll_code(client, |_| panic!(), async |_, _| panic!());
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
					async |proof| {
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
					async |_| Ok(Some(std::future::pending())),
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
			async |_| -> io::Result<Option<std::future::Pending<()>>> { panic!() },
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
					async |proof| {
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
				assert!(result.is_err_and(|e| e.kind() == ErrorKind::PermissionDenied));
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
				async |_| Ok(Some(std::future::pending())),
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
				_ = enroll(client, |_, _| {}, async |_, _| Ok(())) => panic!("unexpected result"),
				_ = rx => {},
			}
		};
		let (result, ()) = tokio::join!(server, disconnect);
		assert_eq!(result.unwrap_err().kind(), ErrorKind::ConnectionAborted);
	}
}
