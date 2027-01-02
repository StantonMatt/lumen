//! Headless transport for a previously paired desktop and client.
//! A completed TLS handshake alone never grants session access.
//! Use `send_datagram_wait` with a deadline. A burst of plain sends can evict queued media.

use std::collections::HashMap;
use std::io::{self, Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime};

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::rustls::{
	self, RootCertStore,
	pki_types::{CertificateDer, PrivateKeyDer},
};
use quinn::{ClientConfig, Connection, ConnectionError, Endpoint, ServerConfig, TransportConfig};
use tokio::sync::Mutex;
use tokio::time::timeout;

pub mod apps;
pub mod audio;
pub mod clipboard;
mod congestion;
pub use congestion::{Carried, HOME, ROW, carried, filled, jammed, proven, resumed, silent};
pub mod features;
pub mod pair;
pub mod part;
pub mod tailnet;
pub mod text;
pub mod way;

pub const SERVER_NAME: &str = "lumen.invalid";
const ALPN: &[u8] = b"lumen/1";
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY: u32 = 1;
const IDLE: u32 = 5;
/// Reason for a disconnect at the host, with close code 2. Older viewers retry unknown codes.
pub const HOST_DISCONNECTED: &[u8] = b"disconnected by host";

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

/// One bound address. Each enrolled peer has a separate TLS verifier.
pub struct Listener {
	endpoint: Endpoint,
	peers: HashMap<IpAddr, (CertificateDer<'static>, Arc<ServerConfig>, String)>,
	arriving: Mutex<Vec<Arrival>>,
}

type Arrival = (
	IpAddr,
	Instant,
	Pin<Box<dyn Future<Output = io::Result<Request>> + Send>>,
);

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
			peers: HashMap::new(),
			arriving: Mutex::default(),
		};
		listener.set_pins(identity, pin.into().map(|p| (peer, p, String::new())))?;
		Ok(listener)
	}

	/// Discard pending admissions and the current session's offers on every change.
	pub fn set_pins(
		&mut self,
		identity: &Identity,
		pins: impl IntoIterator<Item = (IpAddr, CertificateDer<'static>, String)>,
	) -> io::Result<()> {
		self.endpoint.set_server_config(None);
		// Pending Incoming objects retain the configuration from when they arrived.
		let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
		while let std::task::Poll::Ready(Some(stale)) = std::pin::pin!(self.endpoint.accept()).poll(&mut cx) {
			stale.ignore();
		}
		self.arriving.get_mut().clear();
		self.peers.clear();
		for (peer, leaf, node) in pins {
			check_path(self.local_addr()?.ip(), peer)?;
			let tls = identity.server_tls(&leaf, ALPN)?;
			let mut config =
				ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).map_err(Error::other)?));
			let mut limits = transport();
			limits.congestion_controller_factory(Arc::new(congestion::Media));
			config.transport_config(Arc::new(limits)).migration(false);
			if self.peers.insert(peer, (leaf, Arc::new(config), node)).is_some() {
				return Err(ErrorKind::InvalidData.into());
			}
		}
		self.endpoint
			.set_server_config(self.peers.values().next().map(|(_, config, _)| (**config).clone()));
		Ok(())
	}

	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		self.endpoint.local_addr()
	}

	/// Authenticate one attempt. The caller still owns the desktop and decides admission.
	/// Each device has one attempt under way, so a silent device holds up only itself.
	pub async fn request(&self) -> io::Result<Request> {
		let mut arriving = self.arriving.lock().await;
		loop {
			let done = std::future::poll_fn(|cx| {
				for (i, (.., attempt)) in arriving.iter_mut().enumerate() {
					if let Poll::Ready(result) = attempt.as_mut().poll(cx) {
						return Poll::Ready((i, result));
					}
				}
				Poll::Pending
			});
			let incoming = tokio::select! {
				biased;
				(i, result) = done => {
					drop(arriving.remove(i));
					return result;
				},
				incoming = self.endpoint.accept() => incoming.ok_or(ErrorKind::NotConnected)?,
			};
			let ip = incoming.remote_address().ip();
			let Some(peer) = self.peers.get(&ip) else {
				incoming.ignore();
				return Err(ErrorKind::PermissionDenied.into());
			};
			if let Some(i) = arriving.iter().position(|a| a.0 == ip) {
				// A flood must not cost a handshake each. A real viewer sends its first packet again.
				if arriving[i].1.elapsed() < Duration::from_millis(500) {
					incoming.ignore();
					continue;
				}
				drop(arriving.remove(i));
			}
			arriving.push((ip, Instant::now(), Box::pin(handshake(incoming, peer.clone()))));
		}
	}

	/// Give the last word to the viewers a moment to leave.
	pub async fn finish(self) {
		let _ = timeout(Duration::from_millis(300), self.endpoint.wait_idle()).await;
	}

	/// Stop new handshakes and close existing connections for this peer.
	pub fn revoke(self) {
		self.endpoint.close(3u32.into(), b"revoked");
	}
}

async fn handshake(
	incoming: quinn::Incoming,
	(pin, config, node): (CertificateDer<'static>, Arc<ServerConfig>, String),
) -> io::Result<Request> {
	timeout(SETUP_TIMEOUT, async {
		let connection = incoming.accept_with(config)?.await?;
		check_leaf(&connection, &pin)?;
		let message = receive(&connection, 33).await?;
		if !(matches!(message.as_slice(), b"open" | b"status" | b"offer") || message.len() == 33 && message[0] == b'T')
		{
			return Err(ErrorKind::InvalidData.into());
		}
		Ok(Request {
			connection,
			pin,
			node,
			message,
		})
	})
	.await?
}

pub type Offers = HashMap<IpAddr, (SystemTime, [u8; 32])>;

fn ticket(connection: &Connection) -> io::Result<[u8; 32]> {
	let mut key = [0; 32];
	connection
		.export_keying_material(&mut key, b"EXPORTER-Lumen handoff", b"")
		.map_err(|_| ErrorKind::InvalidData)?;
	Ok(key)
}

pub struct Request {
	connection: Connection,
	pin: CertificateDer<'static>,
	pub node: String,
	message: Vec<u8>,
}

impl Request {
	pub fn address(&self) -> SocketAddr {
		self.connection.remote_address()
	}

	pub fn peer_certificate(&self) -> &CertificateDer<'static> {
		&self.pin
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

	/// Tell a viewer that came back by itself that somebody at the desktop had disconnected it.
	pub fn dismiss(self) {
		self.connection.close(2u32.into(), HOST_DISCONNECTED);
	}

	/// A status request asks only whether the desktop is busy. Answer it and never admit it.
	pub fn is_status(&self) -> bool {
		matches!(self.message.as_slice(), b"status" | b"offer")
	}

	/// Call only after live attribution. Offers are local to one stream and grant snapshot.
	pub fn resolve(self, active: Option<IpAddr>, busy: Option<bool>, offers: &mut Offers) -> Option<Self> {
		let ip = self.address().ip();
		let other = active.is_some_and(|peer| peer != ip);
		if self.message == b"offer"
			&& other && let Ok(key) = ticket(&self.connection)
		{
			offers.insert(ip, (SystemTime::now(), key));
			self.connection.close(BUSY.into(), b"confirm");
		} else if self.is_status() {
			self.answer(busy);
		} else if self.message == b"open" && !other
			|| other
				&& offers.get(&ip).is_some_and(|(time, key)| {
					self.message[1..] == *key && time.elapsed().is_ok_and(|age| age < Duration::from_secs(30))
				}) {
			offers.remove(&ip);
			return self.connection.close_reason().is_none().then_some(self);
		} else {
			self.busy(busy == Some(true));
		}
		None
	}

	pub fn answer(self, busy: Option<bool>) {
		match busy {
			Some(pairing) => self.busy(pairing),
			None => self
				.connection
				.close(IDLE.into(), if laptop() { b"laptop" } else { b"idle" }),
		}
	}
}

/// Any Mac, or a computer with a battery.
fn laptop() -> bool {
	cfg!(target_os = "macos")
		|| std::fs::read_dir("/sys/class/power_supply").is_ok_and(|mut all| {
			all.any(|one| one.is_ok_and(|one| one.file_name().as_encoded_bytes().starts_with(b"BAT")))
		})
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
	limits
		.congestion_controller_factory(Arc::new(congestion::Viewer))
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
	open(local, identity, host, pin, None).await
}

/// Supply a reference only after the user confirms replacing the current stream.
pub async fn open(
	local: IpAddr,
	identity: &Identity,
	host: SocketAddr,
	pin: &CertificateDer<'_>,
	offer: Option<&[u8; 32]>,
) -> io::Result<Connection> {
	timeout(SETUP_TIMEOUT, async {
		let takeover = offer.map(|key| [b"T", key.as_slice()].concat());
		let connection = dial(local, identity, host, pin, takeover.as_deref().unwrap_or(b"open")).await?;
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
	availability(local, identity, host, pin, false).await.map(|_| ())
}

pub async fn availability(
	local: IpAddr,
	identity: &Identity,
	host: SocketAddr,
	pin: &CertificateDer<'_>,
	offer: bool,
) -> io::Result<Option<[u8; 32]>> {
	look(local, identity, host, pin, offer).await.map(|(ticket, _)| ticket)
}

/// As availability, and whether a free computer calls itself a laptop.
pub async fn look(
	local: IpAddr,
	identity: &Identity,
	host: SocketAddr,
	pin: &CertificateDer<'_>,
	offer: bool,
) -> io::Result<(Option<[u8; 32]>, bool)> {
	timeout(SETUP_TIMEOUT, async {
		let connection = dial(local, identity, host, pin, if offer { b"offer" } else { b"status" }).await?;
		match connection.closed().await {
			ConnectionError::ApplicationClosed(close) if close.error_code == IDLE.into() => {
				Ok((None, close.reason == b"laptop"[..]))
			},
			ConnectionError::ApplicationClosed(close) if close.error_code == 0u32.into() => {
				Err(ErrorKind::Unsupported.into())
			},
			ConnectionError::ApplicationClosed(close)
				if offer && close.error_code == BUSY.into() && close.reason == b"confirm"[..] =>
			{
				ticket(&connection).map(|key| (Some(key), false))
			},
			error => Err(refused(error)),
		}
	})
	.await?
}

pub mod media;

#[cfg(all(test, target_os = "linux"))]
mod handoff {
	use super::*;
	use pair::generate_identity;

	#[tokio::test]
	async fn only_the_active_grants_and_one_confirmation_can_win() {
		let host = generate_identity().unwrap();
		let (a, b) = (generate_identity().unwrap(), generate_identity().unwrap());
		let (first, second) = (IpAddr::from([127, 0, 0, 1]), IpAddr::from([127, 0, 0, 2]));
		let mut listener = Listener::bind((first, 0).into(), &host, first, None).unwrap();
		let addr = listener.local_addr().unwrap();
		let pin = &host.certificate;
		let grant = |ip, client: &Identity, name: &str| (ip, client.certificate.clone(), name.to_string());
		let both = || [grant(first, &a, "A"), grant(second, &b, "B")];
		listener.set_pins(&host, both()).unwrap();
		let (rejected, answer) = tokio::join!(listener.request(), availability(second, &a, addr, pin, true));
		assert!(rejected.is_err() && answer.is_err());
		let mut offers = Offers::new();
		let (current, original) = tokio::join!(
			async {
				let request = listener.request().await.unwrap();
				assert_eq!(request.node, "A");
				request.resolve(None, None, &mut offers).unwrap().admit().await.unwrap()
			},
			connect(first, &a, addr, pin)
		);
		let original = original.unwrap();
		let respond = async |offers: &mut Offers| {
			let request = listener.request().await.unwrap();
			assert_eq!(request.node, "B");
			assert!(request.resolve(Some(first), Some(false), offers).is_none());
		};
		let ((), ordinary) = tokio::join!(respond(&mut offers), connect(second, &b, addr, pin));
		assert_eq!(ordinary.unwrap_err().kind(), ErrorKind::ResourceBusy);
		let check = || availability(second, &b, addr, pin, true);
		let ((), expired) = tokio::join!(respond(&mut offers), check());
		let expired = expired.unwrap().unwrap();
		offers.get_mut(&second).unwrap().0 -= Duration::from_secs(31);
		let confirm = async |key: &[u8; 32]| open(second, &b, addr, pin, Some(key)).await;
		let ((), denied) = tokio::join!(respond(&mut offers), confirm(&expired));
		assert_eq!(denied.unwrap_err().kind(), ErrorKind::ResourceBusy);
		let ((), superseded) = tokio::join!(respond(&mut offers), check());
		let superseded = superseded.unwrap().unwrap();
		let ((), fresh) = tokio::join!(respond(&mut offers), check());
		let fresh = fresh.unwrap().unwrap();
		let ((), denied) = tokio::join!(respond(&mut offers), confirm(&superseded));
		assert_eq!(denied.unwrap_err().kind(), ErrorKind::ResourceBusy);
		assert!(current.close_reason().is_none() && original.close_reason().is_none());

		let message = [b"T", fresh.as_slice()].concat();
		let (request, cancelling) = tokio::join!(listener.request(), dial(second, &b, addr, pin, &message));
		let request = request.unwrap();
		cancelling.unwrap().close(0u32.into(), b"cancel");
		timeout(SETUP_TIMEOUT, request.connection.closed()).await.unwrap();
		assert!(request.resolve(Some(first), Some(false), &mut offers).is_none());
		assert!(current.close_reason().is_none() && offers.is_empty());
		let ((), fresh) = tokio::join!(respond(&mut offers), check());
		let fresh = fresh.unwrap().unwrap();

		let switch = async {
			let request = listener.request().await.unwrap();
			let winner = request.resolve(Some(first), Some(false), &mut offers).unwrap();
			assert!(offers.is_empty());
			current.close(4u32.into(), b"ended");
			original.closed().await;
			let active = winner.admit().await.unwrap();
			let replay = listener.request().await.unwrap();
			assert!(replay.resolve(Some(second), Some(false), &mut offers).is_none());
			active
		};
		let (active, left, right) = tokio::join!(switch, confirm(&fresh), confirm(&fresh));
		let (ok, replay) = if left.is_ok() { (left, right) } else { (right, left) };
		let viewer = ok.unwrap();
		assert_eq!(replay.unwrap_err().kind(), ErrorKind::ResourceBusy);

		// Revoking A preserves B's stream and pin.
		listener.set_pins(&host, [grant(second, &b, "B")]).unwrap();
		send(&active, b"ok").await.unwrap();
		assert_eq!(receive(&viewer, 2).await.unwrap(), b"ok");
		let ((), denied) = tokio::join!(
			async {
				let request = listener.request().await.unwrap();
				assert!(request.resolve(None, None, &mut Offers::new()).is_none());
			},
			confirm(&fresh)
		);
		assert_eq!(denied.unwrap_err().kind(), ErrorKind::ResourceBusy);
	}

	#[tokio::test]
	async fn a_silent_device_holds_up_only_itself() {
		let id = || generate_identity().unwrap();
		let (host, a, b) = (id(), id(), id());
		let (first, second) = (IpAddr::from([127, 0, 0, 1]), IpAddr::from([127, 0, 0, 2]));
		let mut listener = Listener::bind((first, 0).into(), &host, first, None).unwrap();
		let addr = listener.local_addr().unwrap();
		let grant = |ip, client: &Identity, name: &str| (ip, client.certificate.clone(), name.to_string());
		listener
			.set_pins(&host, [grant(first, &a, "A"), grant(second, &b, "B")])
			.unwrap();
		// Only the first packet of an attempt by B arrives.
		let silent = async || {
			let relay = tokio::net::UdpSocket::bind((second, 0)).await.unwrap();
			let mut packet = [0; 2048];
			let size = tokio::select! {
				size = relay.recv(&mut packet) => size.unwrap(),
				_ = dial(second, &b, relay.local_addr().unwrap(), &host.certificate, b"open") => unreachable!(),
			};
			relay.send_to(&packet[..size], addr).await.unwrap();
		};
		silent().await;
		assert!(timeout(Duration::from_millis(600), listener.request()).await.is_err());
		assert_eq!(listener.arriving.get_mut().len(), 1);
		for (ip, client, name) in [(first, &a, "A"), (second, &b, "B")] {
			let (request, _) = timeout(Duration::from_secs(1), async {
				tokio::join!(listener.request(), dial(ip, client, addr, &host.certificate, b"open"))
			})
			.await
			.unwrap();
			assert_eq!(request.unwrap().node, name);
		}
		// A changed grant forgets attempts made under the old one.
		silent().await;
		assert!(timeout(Duration::from_millis(600), listener.request()).await.is_err());
		assert_eq!(listener.arriving.get_mut().len(), 1);
		listener.set_pins(&host, [grant(first, &a, "A")]).unwrap();
		assert!(listener.arriving.get_mut().is_empty());
	}

	#[tokio::test]
	async fn pairing_and_idle_never_issue_handoff_references() {
		let (host, client) = (generate_identity().unwrap(), generate_identity().unwrap());
		let ip = IpAddr::from([127, 0, 0, 1]);
		let listener = Listener::bind((ip, 0).into(), &host, ip, client.certificate.clone()).unwrap();
		let addr = listener.local_addr().unwrap();
		for busy in [None, Some(true), Some(false)] {
			let mut offers = Offers::new();
			let ((), result) = tokio::join!(
				async {
					let request = listener.request().await.unwrap();
					assert!(request.resolve(None, busy, &mut offers).is_none());
				},
				availability(ip, &client, addr, &host.certificate, true)
			);
			assert!(offers.is_empty());
			match busy {
				None => assert!(result.unwrap().is_none()),
				Some(true) => assert_eq!(result.unwrap_err().kind(), ErrorKind::WouldBlock),
				Some(false) => assert_eq!(result.unwrap_err().kind(), ErrorKind::ResourceBusy),
			}
		}
	}
}
