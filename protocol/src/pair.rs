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
const EXPORTER: &[u8] = b"EXPORTER-Lumen SSH approval";
pub type Binding = [u8; 32];
const WINDOW: Duration = Duration::from_secs(120);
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

/// Only a user-selected destination reaches this point. Recheck attribution
/// before ACK. Once acknowledged, wait for the durable result even if the
/// two-minute approval window closes.
pub async fn enroll(
	mut tcp: TcpStream,
	pending: impl FnOnce(Option<Binding>, bool),
	confirm: impl AsyncFnOnce(&Identity, &CertificateDer<'static>) -> io::Result<()>,
) -> io::Result<(Identity, CertificateDer<'static>)> {
	let (mut tls, identity, pin) = within_window(async |until| {
		let identity = generate_identity()?;
		let (mut tls, pin) = timeout(SETUP_TIMEOUT, async {
			tcp.write_all(ENROLL).await?;
			let pin = exchange(&mut tcp, &identity).await?;
			let mut config = identity.client_tls(&pin, ALPN)?;
			config.alpn_protocols.push(LOCAL_ONLY.to_vec());
			let connector = TlsConnector::from(Arc::new(config));
			let mut tls = connector.connect(SERVER_NAME.try_into().unwrap(), tcp).await?;
			check_pin(tls.get_ref().1.peer_certificates().and_then(|c| c.first()), &pin)?;
			let binding = match tls.get_ref().1.alpn_protocol() {
				Some(ALPN) => Some(
					tls.get_ref()
						.1
						.export_keying_material([0; 32], EXPORTER, None)
						.map_err(Error::other)?,
				),
				Some(LOCAL_ONLY) => None,
				_ => return Err(ErrorKind::InvalidData.into()),
			};
			match tls.read_u8().await? {
				PENDING => pending(binding, false),
				REPLACING if binding.is_some() => pending(binding, true),
				_ => return Err(ErrorKind::InvalidData.into()),
			}
			Ok::<_, Error>((tls, pin))
		})
		.await??;
		match tls.read_u8().await? {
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
pub async fn enrolling(tcp: &mut TcpStream) -> io::Result<bool> {
	let mut op = [0; 7];
	timeout(SETUP_TIMEOUT, tcp.read_exact(&mut op)).await??;
	match &op {
		PROBE => {
			tcp.write_all(PRESENT).await?;
			Ok(false)
		},
		ENROLL => Ok(true),
		_ => Err(ErrorKind::InvalidData.into()),
	}
}

/// Called after peer attribution. A withdrawn CLI approval cancels the exchange.
pub async fn request<F: Future<Output = ()>>(
	mut tcp: TcpStream,
	identity: &Identity,
	replacing: bool,
	approve: impl AsyncFnOnce(Binding) -> io::Result<Option<F>>,
	verify: impl AsyncFnOnce() -> io::Result<()>,
	commit: impl AsyncFnOnce(Vec<u8>) -> io::Result<()>,
) -> io::Result<()> {
	let (mut tls, pin) = within_window(async |until| {
		let (mut tls, pin) = timeout(SETUP_TIMEOUT, async {
			let pin = exchange(&mut tcp, identity).await?;
			let mut config = identity.server_tls(&pin, ALPN)?;
			config.alpn_protocols.push(LOCAL_ONLY.to_vec());
			let acceptor = TlsAcceptor::from(Arc::new(config));
			let mut tls = acceptor.accept(tcp).await?;
			check_pin(tls.get_ref().1.peer_certificates().and_then(|c| c.first()), &pin)?;
			let state = match tls.get_ref().1.alpn_protocol() {
				Some(ALPN) if replacing => REPLACING,
				Some(ALPN | LOCAL_ONLY) => PENDING,
				_ => return Err(ErrorKind::InvalidData.into()),
			};
			send(&mut tls, &[state]).await?;
			Ok::<_, Error>((tls, pin))
		})
		.await??;
		let binding = tls
			.get_ref()
			.1
			.export_keying_material([0; 32], EXPORTER, None)
			.map_err(Error::other)?;
		let accepted = tokio::select! {
			biased;
			_ = tls.read_u8() => return Err(ErrorKind::ConnectionAborted.into()),
			answer = approve(binding) => answer,
		};
		let Ok(Some(cancelled)) = accepted else {
			// Enrollment has no previous pin and must not disclose an active stream.
			send(&mut tls, &[DECLINED]).await?;
			return Err(ErrorKind::PermissionDenied.into());
		};
		let confirm = async {
			live(until)?;
			send(&mut tls, &[APPROVED]).await?;
			if timeout(SETUP_TIMEOUT, tls.read_u8()).await?? != ACK {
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
			_ = cancelled => return Err(ErrorKind::ConnectionAborted.into()),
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
		assert!(found.is_ok() && !enroll.unwrap());
		let mut old = dial(ip, addr).await.unwrap();
		old.write_all(&[0; 32]).await.unwrap();
		assert!(receive().await.is_err());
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
				assert!(enrolling(&mut tcp).await.unwrap());
				request(
					tcp,
					&host,
					allow,
					async |binding| {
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
			assert!(enrolling(&mut tcp).await.unwrap());
			request(
				tcp,
				&host,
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
