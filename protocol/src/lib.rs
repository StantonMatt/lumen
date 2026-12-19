//! Headless transport for a previously paired desktop and client.
//! A completed TLS handshake alone never grants session access.
//! Use `send_datagram_wait` with a deadline. A burst of plain sends can evict queued media.

use std::io::{self, Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::rustls::{
	self, RootCertStore,
	pki_types::{CertificateDer, PrivateKeyDer},
};
use quinn::{ClientConfig, Connection, ConnectionError, Endpoint, ServerConfig, TransportConfig};
use tokio::time::timeout;

pub mod audio;
pub mod clipboard;
mod congestion;
pub mod pair;
pub mod tailnet;

pub const SERVER_NAME: &str = "lumen.invalid";
const ALPN: &[u8] = b"lumen/1";
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY: u32 = 1;
const IDLE: u32 = 5;

pub struct Identity {
	pub certificate: CertificateDer<'static>,
	pub key: PrivateKeyDer<'static>,
}

// The application supplies the exact local and paired addresses. Limit both to the
// Tailscale ranges, or to loopback at both ends for headless tests.
pub fn check_path(local: IpAddr, peer: IpAddr) -> io::Result<()> {
	let tailnet = |addr: IpAddr| match addr {
		IpAddr::V4(ip) => matches!(ip.octets(), [100, 64..=127, ..]),
		IpAddr::V6(ip) => matches!(ip.segments(), [0xfd7a, 0x115c, 0xa1e0, fourth, ..] if fourth != 0xb1a),
	};
	if local.is_ipv4() == peer.is_ipv4()
		&& ((local.is_loopback() && peer.is_loopback()) || (tailnet(local) && tailnet(peer)))
	{
		Ok(())
	} else {
		Err(ErrorKind::PermissionDenied.into())
	}
}

fn roots(pin: &CertificateDer<'_>) -> io::Result<RootCertStore> {
	let mut roots = RootCertStore::empty();
	roots.add(pin.as_ref().into()).map_err(Error::other)?;
	Ok(roots)
}

// A trust anchor also accepts other certificates signed by its key.
fn check_leaf(connection: &Connection, pin: &CertificateDer<'_>) -> io::Result<()> {
	let chain = connection
		.peer_identity()
		.and_then(|id| id.downcast::<Vec<CertificateDer<'static>>>().ok());
	check_pin(chain.as_deref().and_then(|certs| certs.first()), pin)
}

fn check_pin(leaf: Option<&CertificateDer<'_>>, pin: &CertificateDer<'_>) -> io::Result<()> {
	if leaf != Some(pin) {
		return Err(Error::new(ErrorKind::PermissionDenied, "peer certificate changed"));
	}
	Ok(())
}

impl Identity {
	fn server_tls(&self, pin: &CertificateDer<'_>, alpn: &[u8]) -> io::Result<rustls::ServerConfig> {
		let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots(pin)?))
			.build()
			.map_err(Error::other)?;
		let mut tls = rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
			.with_client_cert_verifier(verifier)
			.with_single_cert(vec![self.certificate.clone()], self.key.clone_key())
			.map_err(Error::other)?;
		tls.alpn_protocols = vec![alpn.to_vec()];
		tls.send_tls13_tickets = 0;
		Ok(tls)
	}

	fn client_tls(&self, pin: &CertificateDer<'_>, alpn: &[u8]) -> io::Result<rustls::ClientConfig> {
		let mut tls = rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
			.with_root_certificates(roots(pin)?)
			.with_client_auth_cert(vec![self.certificate.clone()], self.key.clone_key())
			.map_err(Error::other)?;
		tls.alpn_protocols = vec![alpn.to_vec()];
		tls.resumption = rustls::client::Resumption::disabled();
		Ok(tls)
	}
}

fn transport() -> TransportConfig {
	let mut config = TransportConfig::default();
	config
		.max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()))
		.initial_mtu(1200)
		.mtu_discovery_config(None)
		.datagram_send_buffer_size(16 * 1024);
	config
}

fn endpoint(local: SocketAddr) -> io::Result<Endpoint> {
	let socket = tailnet::socket(local, socket2::Type::DGRAM)?;
	Endpoint::new(Default::default(), None, socket.into(), Arc::new(quinn::TokioRuntime))
}

/// One bound address. Only the currently enrolled peer can open a session.
pub struct Listener {
	endpoint: Endpoint,
	peer: IpAddr,
	pin: Option<CertificateDer<'static>>,
}

impl Listener {
	pub fn bind(
		local: SocketAddr,
		identity: &Identity,
		peer: IpAddr,
		pin: impl Into<Option<CertificateDer<'static>>>,
	) -> io::Result<Self> {
		check_path(local.ip(), peer)?;
		let mut listener = Self {
			endpoint: endpoint(local)?,
			peer,
			pin: None,
		};
		listener.set_pin(identity, peer, pin.into())?;
		Ok(listener)
	}

	/// The caller closes any admitted session before changing the pin. An in-flight
	/// request borrows this listener and must have been discarded first.
	pub fn set_pin(
		&mut self,
		identity: &Identity,
		peer: IpAddr,
		pin: Option<CertificateDer<'static>>,
	) -> io::Result<()> {
		check_path(self.local_addr()?.ip(), peer)?;
		self.peer = peer;
		self.endpoint.set_server_config(None);
		// Pending Incoming objects retain the configuration from when they arrived.
		let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
		while let std::task::Poll::Ready(Some(stale)) = std::pin::pin!(self.endpoint.accept()).poll(&mut cx) {
			stale.ignore();
		}
		self.pin = None;
		if let Some(leaf) = pin {
			let tls = identity.server_tls(&leaf, ALPN)?;
			let mut config =
				ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).map_err(Error::other)?));
			let mut limits = transport();
			limits.congestion_controller_factory(Arc::new(congestion::Media));
			config.transport_config(Arc::new(limits)).migration(false);
			self.endpoint.set_server_config(Some(config));
			self.pin = Some(leaf);
		}
		Ok(())
	}

	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		self.endpoint.local_addr()
	}

	/// Authenticate one attempt. The caller still owns the desktop and decides admission.
	pub async fn request(&self) -> io::Result<Request<'_>> {
		let incoming = self.endpoint.accept().await.ok_or(ErrorKind::NotConnected)?;
		if incoming.remote_address().ip() != self.peer {
			incoming.ignore();
			return Err(ErrorKind::PermissionDenied.into());
		}
		timeout(SETUP_TIMEOUT, async {
			let pin = self.pin.as_ref().ok_or(ErrorKind::PermissionDenied)?;
			let connection = incoming.await?;
			check_leaf(&connection, pin)?;
			let status = match receive(&connection, 6).await?.as_slice() {
				b"open" => false,
				b"status" => true,
				_ => return Err(ErrorKind::InvalidData.into()),
			};
			Ok(Request {
				connection,
				pin,
				status,
			})
		})
		.await?
	}

	/// Stop new handshakes and close existing connections for this peer.
	pub fn revoke(self) {
		self.endpoint.close(3u32.into(), b"revoked");
	}
}

pub struct Request<'a> {
	connection: Connection,
	pin: &'a CertificateDer<'static>,
	status: bool,
}

impl Request<'_> {
	pub fn address(&self) -> SocketAddr {
		self.connection.remote_address()
	}

	pub fn peer_certificate(&self) -> &CertificateDer<'static> {
		self.pin
	}

	/// Call only after acquiring the desktop and releasing any previous held input.
	/// The client waits five seconds total for setup. Monitor `closed()` even after admission.
	pub async fn admit(self) -> io::Result<Connection> {
		timeout(SETUP_TIMEOUT, send(&self.connection, b"ready")).await??;
		Ok(self.connection)
	}

	pub fn busy(self, pairing: bool) {
		self.connection
			.close(BUSY.into(), if pairing { b"pairing" } else { b"busy" });
	}

	/// A status request asks only whether the desktop is busy. Answer it and never admit it.
	pub fn is_status(&self) -> bool {
		self.status
	}

	pub fn answer(self, busy: Option<bool>) {
		match busy {
			Some(pairing) => self.busy(pairing),
			None => self.connection.close(IDLE.into(), b"idle"),
		}
	}
}

async fn send(connection: &Connection, message: &[u8]) -> io::Result<()> {
	let mut stream = connection.open_uni().await?;
	stream.write_all(message).await?;
	stream.finish().map_err(Error::other)
}

fn refused(error: ConnectionError) -> Error {
	match error {
		ConnectionError::ApplicationClosed(close) if close.error_code == BUSY.into() => {
			if close.reason == b"pairing"[..] {
				ErrorKind::WouldBlock
			} else {
				ErrorKind::ResourceBusy
			}
			.into()
		},
		error => error.into(),
	}
}

async fn receive(connection: &Connection, limit: usize) -> io::Result<Vec<u8>> {
	let mut stream = connection.accept_uni().await.map_err(refused)?;
	stream.read_to_end(limit).await.map_err(Error::other)
}

async fn dial(
	local: IpAddr,
	identity: &Identity,
	host: SocketAddr,
	pin: &CertificateDer<'_>,
	message: &[u8],
) -> io::Result<Connection> {
	check_path(local, host.ip())?;
	let tls = identity.client_tls(pin, ALPN)?;
	let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).map_err(Error::other)?));
	// An idle desktop may produce no media for longer than QUIC's idle timeout.
	let mut limits = transport();
	let mut bbr = quinn::congestion::BbrConfig::default();
	bbr.initial_window(64 * 1024);
	limits
		.congestion_controller_factory(Arc::new(bbr))
		.keep_alive_interval(Some(Duration::from_secs(1)));
	config.transport_config(Arc::new(limits));
	// Local socket policy errors are not evidence of a changed certificate.
	let endpoint = endpoint((local, 0).into()).map_err(|e| match e.kind() {
		ErrorKind::PermissionDenied => Error::new(ErrorKind::AddrNotAvailable, e),
		_ => e,
	})?;
	let connection = endpoint
		.connect_with(config, host, SERVER_NAME)
		.map_err(Error::other)?
		.await?;
	check_leaf(&connection, pin)?;
	send(&connection, message).await?;
	Ok(connection)
}

/// Return a usable client connection only after the desktop explicitly admits it.
pub async fn connect(
	local: IpAddr,
	identity: &Identity,
	host: SocketAddr,
	pin: &CertificateDer<'_>,
) -> io::Result<Connection> {
	timeout(SETUP_TIMEOUT, async {
		let connection = dial(local, identity, host, pin, b"open").await?;
		if receive(&connection, 5).await? != b"ready" {
			return Err(ErrorKind::InvalidData.into());
		}
		Ok(connection)
	})
	.await?
}

/// Ask a paired desktop whether it is free without starting, replacing or disturbing a session.
/// An older desktop or an unverified node can close without giving an answer.
pub async fn status(local: IpAddr, identity: &Identity, host: SocketAddr, pin: &CertificateDer<'_>) -> io::Result<()> {
	timeout(SETUP_TIMEOUT, async {
		let connection = dial(local, identity, host, pin, b"status").await?;
		match connection.closed().await {
			ConnectionError::ApplicationClosed(close) if close.error_code == IDLE.into() => Ok(()),
			ConnectionError::ApplicationClosed(close) if close.error_code == 0u32.into() => {
				Err(ErrorKind::Unsupported.into())
			},
			error => Err(refused(error)),
		}
	})
	.await?
}

pub mod media;
