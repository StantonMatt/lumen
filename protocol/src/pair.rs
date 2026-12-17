//! One-shot enrollment over TCP. Public DER is untrusted until mutual TLS and
//! comparison on both screens. No media, input or session admission lives here.

use std::io::{self, Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aws_lc_rs::{digest, rand};
use quinn::rustls::{
	ConnectionCommon, SideData,
	pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::{Identity, SERVER_NAME, SETUP_TIMEOUT, check_path, check_pin};

const ALPN: &[u8] = b"lumen-pair/1";
const WINDOW: Duration = Duration::from_secs(120);
const MAX_CERT: usize = 4096;
const PENDING: u8 = 1;
const DECLINED: u8 = 2;
const APPROVED: u8 = 3;
const ACK: u8 = 4;
const SAVED: u8 = 5;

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

// TLS 1.3's exporter transcript ends at server Finished. Include the client's
// certificate too. Commit the client nonce before TLS and reveal it inside TLS
// so a relay cannot search offline for a handshake with a chosen short code.
fn comparison(
	tls: &ConnectionCommon<impl SideData>,
	host: &CertificateDer<'_>,
	client: &CertificateDer<'_>,
	host_nonce: &[u8; 32],
	client_nonce: &[u8; 32],
) -> io::Result<String> {
	if tls.alpn_protocol() != Some(ALPN) {
		return Err(ErrorKind::InvalidData.into());
	}
	let context = [host_nonce.as_slice(), client_nonce, host.as_ref(), client.as_ref()].concat();
	let bytes = tls
		.export_keying_material([0; 8], b"EXPORTER-Lumen-comparison-v1", Some(&context))
		.map_err(Error::other)?;
	Ok(format!("{:06}", u64::from_be_bytes(bytes) % 1_000_000))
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

/// Display all six digits and return true only on explicit local confirmation.
/// Drop this future to cancel. Only replace the saved desktop on success.
pub async fn enroll<F: Future<Output = bool>>(
	local: IpAddr,
	host: SocketAddr,
	show_code: impl FnOnce(String) -> F,
) -> io::Result<(Identity, CertificateDer<'static>)> {
	check_path(local, host.ip())?;
	within_window(async |until| {
		let identity = generate_identity()?;
		let (mut tls, pin, code) = timeout(SETUP_TIMEOUT, async {
			let socket = if local.is_ipv4() {
				TcpSocket::new_v4()?
			} else {
				TcpSocket::new_v6()?
			};
			socket.bind((local, 0).into())?;
			let mut tcp = socket.connect(host).await?;
			let mut nonce = [0; 32];
			rand::fill(&mut nonce).map_err(Error::other)?;
			tcp.write_all(digest::digest(&digest::SHA256, &nonce).as_ref()).await?;
			let pin = exchange(&mut tcp, &identity).await?;
			let connector = TlsConnector::from(Arc::new(identity.client_tls(&pin, ALPN)?));
			let mut tls = connector.connect(SERVER_NAME.try_into().unwrap(), tcp).await?;
			check_pin(tls.get_ref().1.peer_certificates().and_then(|c| c.first()), &pin)?;
			let mut host_nonce = [0; 32];
			tls.read_exact(&mut host_nonce).await?;
			let code = comparison(tls.get_ref().1, &pin, &identity.certificate, &host_nonce, &nonce)?;
			send(&mut tls, &nonce).await?;
			if tls.read_u8().await? != PENDING {
				return Err(ErrorKind::InvalidData.into());
			}
			Ok::<_, Error>((tls, pin, code))
		})
		.await??;
		live(until)?;
		let confirm = show_code(code);
		tokio::pin!(confirm);
		let (mut client, mut desktop) = (false, false);
		while !client || !desktop {
			tokio::select! {
				response = tls.read_u8() => match response? {
					APPROVED if !desktop => desktop = true,
					DECLINED => return Err(ErrorKind::PermissionDenied.into()),
					_ => return Err(ErrorKind::InvalidData.into()),
				},
				matched = &mut confirm, if !client => {
					if !matched {
						send(&mut tls, &[DECLINED]).await?;
						return Err(ErrorKind::PermissionDenied.into());
					}
					client = true;
				},
			}
		}
		live(until)?;
		send(&mut tls, &[ACK]).await?;
		if tls.read_u8().await? != SAVED {
			return Err(ErrorKind::InvalidData.into());
		}
		live(until)?;
		Ok((identity, pin))
	})
	.await
}

pub struct Listener {
	tcp: TcpListener,
	peer: IpAddr,
}

impl Listener {
	pub fn bind(local: SocketAddr, peer: IpAddr) -> io::Result<Self> {
		check_path(local.ip(), peer)?;
		let tcp = std::net::TcpListener::bind(local)?;
		tcp.set_nonblocking(true)?;
		Ok(Self {
			tcp: TcpListener::from_std(tcp)?,
			peer,
		})
	}

	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		self.tcp.local_addr()
	}

	/// Accept one attempt. Approval must come from a separate, local channel.
	/// Return None for a refusal or a future that completes if local approval is
	/// withdrawn before the client's acknowledgement.
	pub async fn request<F: Future<Output = ()>, C: Future<Output = io::Result<()>>>(
		&self,
		identity: &Identity,
		approve: impl AsyncFnOnce(String) -> io::Result<Option<F>>,
		commit: impl FnOnce(CertificateDer<'static>) -> C,
	) -> io::Result<()> {
		let (mut tcp, addr) = self.tcp.accept().await?;
		if addr.ip() != self.peer {
			return Err(ErrorKind::PermissionDenied.into());
		}
		within_window(async |until| {
			let (mut tls, pin, code) = timeout(SETUP_TIMEOUT, async {
				let mut commitment = [0; 32];
				tcp.read_exact(&mut commitment).await?;
				let pin = exchange(&mut tcp, identity).await?;
				let acceptor = TlsAcceptor::from(Arc::new(identity.server_tls(&pin, ALPN)?));
				let mut tls = acceptor.accept(tcp).await?;
				check_pin(tls.get_ref().1.peer_certificates().and_then(|c| c.first()), &pin)?;
				let mut host_nonce = [0; 32];
				rand::fill(&mut host_nonce).map_err(Error::other)?;
				send(&mut tls, &host_nonce).await?;
				let mut nonce = [0; 32];
				tls.read_exact(&mut nonce).await?;
				if digest::digest(&digest::SHA256, &nonce).as_ref() != commitment {
					return Err(ErrorKind::InvalidData.into());
				}
				let code = comparison(tls.get_ref().1, &identity.certificate, &pin, &host_nonce, &nonce)?;
				send(&mut tls, &[PENDING]).await?;
				Ok::<_, Error>((tls, pin, code))
			})
			.await??;
			live(until)?;
			let accepted = tokio::select! {
				biased;
				_ = tls.read_u8() => return Err(ErrorKind::ConnectionAborted.into()),
				answer = approve(code) => answer.unwrap_or(None),
			};
			let Some(cancelled) = accepted else {
				send(&mut tls, &[DECLINED]).await?;
				return Err(ErrorKind::PermissionDenied.into());
			};
			live(until)?;
			send(&mut tls, &[APPROVED]).await?;
			tokio::select! {
				biased;
				_ = cancelled => {
					send(&mut tls, &[DECLINED]).await?;
					return Err(ErrorKind::PermissionDenied.into());
				},
				ack = tls.read_u8() => if ack? != ACK {
					return Err(ErrorKind::InvalidData.into());
				},
			}
			live(until)?;
			commit(pin).await?;
			send(&mut tls, &[SAVED]).await
		})
		.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::net::{Ipv4Addr, Ipv6Addr};

	#[tokio::test]
	async fn cancel_or_expire_after_desktop_approval_never_commits() {
		let host = generate_identity().unwrap();
		for expire in [false, true] {
			let ip = IpAddr::V6(Ipv6Addr::LOCALHOST);
			let listener = Listener::bind((ip, 0).into(), ip).unwrap();
			let addr = listener.local_addr().unwrap();
			let (shown, cancel) = tokio::sync::oneshot::channel();
			let request = listener.request(
				&host,
				async |_| Ok(Some(std::future::pending())),
				|_| async { panic!("unexpected pin") },
			);
			let client = async {
				let attempt = enroll(ip, addr, |_| async {
					shown.send(()).unwrap();
					std::future::pending().await
				});
				tokio::pin!(attempt);
				tokio::select! {
					_ = cancel => {},
					_ = &mut attempt => panic!("comparison must wait for client approval"),
				}
				if expire {
					tokio::time::pause();
					tokio::time::advance(WINDOW).await;
					assert!(matches!(attempt.await, Err(e) if e.kind() == ErrorKind::TimedOut));
				}
			};
			let (result, ()) = tokio::join!(request, client);
			assert!(result.is_err());
		}
	}

	#[tokio::test]
	async fn unknown_sources_and_oversized_der_never_reach_comparison() {
		let host = generate_identity().unwrap();
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		assert!(Listener::bind((Ipv4Addr::UNSPECIFIED, 0).into(), ip).is_err());
		for peer in [ip, "127.0.0.2".parse().unwrap()] {
			let listener = Listener::bind((ip, 0).into(), peer).unwrap();
			let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
			tcp.write_all(&[0; 32]).await.unwrap();
			tcp.write_u16(u16::MAX).await.unwrap();
			let result = listener
				.request::<std::future::Pending<()>, _>(
					&host,
					async |_| panic!("unexpected prompt"),
					|_| async { panic!("unexpected pin") },
				)
				.await;
			let expected = if peer == ip {
				ErrorKind::InvalidData
			} else {
				ErrorKind::PermissionDenied
			};
			assert_eq!(result.unwrap_err().kind(), expected);
		}
	}
}
