//! Native client enrollment and revocation over a local Unix control socket.

use std::fs;
use std::io::{self, Error, ErrorKind, IsTerminal, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use lumen_protocol::{Identity, Listener, pair, tailnet};
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::{
	ShutdownReason,
	session::manager::{Activity, Desktop, Reservation},
	state::write_private,
};

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct Grant {
	pub ip: IpAddr,
	pub node: String,
	pub certificate: Vec<u8>,
}
type Pin = Option<Grant>;
pub(crate) type Update = (Pin, oneshot::Sender<io::Result<()>>);
type Registration = (Arc<Identity>, Listener, Option<String>, mpsc::Receiver<Update>);

fn socket_path() -> io::Result<PathBuf> {
	dirs::runtime_dir()
		.map(|dir| dir.join("lumen-native.sock"))
		.ok_or_else(|| Error::other("XDG_RUNTIME_DIR is not set"))
}

fn identity(dir: &Path) -> io::Result<Identity> {
	let key = dir.join("host.key");
	let cert = dir.join("host.der");
	if !cert.try_exists()? && !dir.join("client.der").try_exists()? && !dir.join("paired.toml").try_exists()? {
		let host = pair::generate_identity()?;
		write_private(&key, host.key.secret_der())?;
		write_private(&cert, &host.certificate)?;
		return Ok(host);
	}
	Ok(Identity {
		certificate: fs::read(cert)?.into(),
		key: PrivatePkcs8KeyDer::from(fs::read(key)?).into(),
	})
}

fn load(path: &Path, allowed: Option<IpAddr>) -> io::Result<Pin> {
	match fs::read_to_string(path) {
		Ok(data) => {
			let grant: Grant = toml::from_str(&data).map_err(Error::other)?;
			Ok(Some(grant).filter(|g| allowed.is_none_or(|ip| ip == g.ip)))
		},
		Err(e) if e.kind() == ErrorKind::NotFound => {
			let legacy = path.with_file_name("client.der");
			if let Some(ip) = allowed
				&& legacy.try_exists()?
			{
				return Ok(Some(Grant {
					ip,
					node: String::new(),
					certificate: fs::read(legacy)?,
				}));
			}
			Ok(None)
		},
		Err(e) => Err(e),
	}
}

pub fn serve(
	local: SocketAddr,
	allowed: Option<IpAddr>,
	state_dir: &Path,
	desktop: Desktop,
	shutdown: ShutdownManager<ShutdownReason>,
) -> io::Result<Registration> {
	let listener = pair::bind(local)?;
	let socket = socket_path()?;
	let dir = state_dir.join("native");
	let path = dir.join("paired.toml");
	let host = Arc::new(identity(&dir)?);
	let pin = load(&path, allowed)?;
	let peer = pin.as_ref().map_or(local.ip(), |g| g.ip);
	let mut node = None;
	let quic = Listener::bind(
		local,
		&host,
		peer,
		pin.map(|grant| {
			if !grant.node.is_empty() {
				node = Some(grant.node);
			}
			CertificateDer::from(grant.certificate)
		}),
	)?;
	let delay = shutdown.delay_shutdown_token().map_err(|_| ErrorKind::Interrupted)?;
	if fs::symlink_metadata(&socket).is_ok_and(|m| m.file_type().is_socket())
		&& std::os::unix::net::UnixStream::connect(&socket).is_err_and(|e| e.kind() == ErrorKind::ConnectionRefused)
	{
		fs::remove_file(&socket)?;
	}
	let control = UnixListener::bind(&socket)?;
	fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
	let (pins, updates) = mpsc::channel(1);
	let identity = host.clone();
	tokio::spawn(async move {
		let _delay = delay;
		let task = run(&listener, allowed, &identity, control, &path, pins, &desktop);
		// SO_BINDTODEVICE retains the old ifindex when tailscaled recreates its TUN.
		let detached = async {
			loop {
				tokio::time::sleep(Duration::from_secs(5)).await;
				if !matches!(socket2::SockRef::from(&listener).device(), Ok(Some(name)) if name == b"tailscale0") {
					break;
				}
			}
		};
		tokio::select! {
			biased;
			_ = shutdown.wait_shutdown_triggered() => {},
			_ = detached => {},
			result = task => if let Err(e) = result {
				tracing::error!("Native pairing stopped: {e}");
			},
		}
		let _ = fs::remove_file(socket);
	});
	Ok((host, quic, node, updates))
}

// The desktop and viewer must not see success until the listener has drained
// the old session and applied the durable pin, including on revocation.
async fn change(path: &Path, pins: &mpsc::Sender<Update>, pin: Pin) -> io::Result<()> {
	let slot = pins.reserve().await.map_err(|_| ErrorKind::BrokenPipe)?;
	let dir = fs::File::open(path.parent().unwrap())?;
	let legacy = path.with_file_name("client.der");
	if let Some(grant) = &pin {
		write_private(path, toml::to_string(grant).map_err(Error::other)?.as_bytes())?;
		if legacy.exists() {
			let _ = fs::remove_file(legacy);
		}
	} else {
		for file in [legacy.as_path(), path] {
			if let Err(e) = fs::remove_file(file)
				&& e.kind() != ErrorKind::NotFound
			{
				return Err(e);
			}
		}
	}
	let synced = dir.sync_all();
	let (applied, done) = oneshot::channel();
	slot.send((pin, applied));
	done.await.map_err(Error::other)??;
	synced
}

async fn accept(listener: &TcpListener) -> Option<(TcpStream, SocketAddr)> {
	match listener.accept().await {
		Ok(accepted) => Some(accepted),
		Err(e) => {
			tracing::warn!("Failed to accept a connection: {e}");
			tokio::time::sleep(Duration::from_millis(100)).await;
			None
		},
	}
}

async fn reserve_pairing(desktop: &Desktop) -> Reservation {
	// A busy desktop must look like an unanswered prompt until cancellation or expiry.
	match desktop.reserve(Activity::Pairing) {
		Ok(slot) => slot,
		Err(_) => std::future::pending().await,
	}
}

async fn run(
	listener: &TcpListener,
	allowed: Option<IpAddr>,
	host: &Identity,
	control: UnixListener,
	path: &Path,
	pins: mpsc::Sender<Update>,
	desktop: &Desktop,
) -> io::Result<()> {
	let local = listener.local_addr()?.ip();
	loop {
		let (offer, mut waiting) = oneshot::channel();
		let binding = OnceLock::new();
		let (remote, approval) = oneshot::channel::<UnixStream>();
		let mut remote = Some(remote);
		let mut prompt = None;
		let (started, mut active) = oneshot::channel();
		let result = {
			let attempt = async {
				let Some((mut tcp, addr)) = accept(listener).await else {
					return Ok(());
				};
				let _ = started.send(());
				if allowed.is_some_and(|ip| ip != addr.ip()) {
					return Err(ErrorKind::PermissionDenied.into());
				}
				let peer = tailnet::identify(local, addr, "tcp").await?;
				if !pair::enrolling(&mut tcp).await? {
					return Ok(());
				}
				let replacing = path.try_exists()? || path.with_file_name("client.der").try_exists()?;
				let mut reservation = None;
				pair::request(
					tcp,
					host,
					replacing,
					async |proof| {
						reservation = Some(reserve_pairing(desktop).await);
						let _ = binding.set(proof);
						let (tx, rx) = oneshot::channel::<UnixStream>();
						let _ = offer.send(tx);
						let terminal = async {
							let mut cli = rx.await.map_err(Error::other)?;
							cli.write_u8(peer.name.len() as u8).await?;
							cli.write_all(peer.name.as_bytes()).await?;
							let yes = cli.read_u8().await? == b'Y';
							Ok::<_, Error>(yes.then_some(cli))
						};
						let input = tokio::select! {
							biased;
							allow = crate::notice::approve(&peer.name, replacing) => {
								if !allow { return Ok(None); }
								None
							}
							cli = terminal => match cli? {
								Some(cli) => Some(cli),
								None => return Ok(None),
							},
							cli = approval => Some(cli.map_err(Error::other)?),
						}
						.map(|cli| {
							let (read, write) = cli.into_split();
							prompt = Some(write);
							read
						});
						Ok(Some(async move {
							if let Some(mut cli) = input {
								let _ = cli.read_u8().await;
							} else {
								std::future::pending().await
							}
						}))
					},
					async || {
						if peer != tailnet::identify(local, addr, "tcp").await? {
							return Err(ErrorKind::PermissionDenied.into());
						}
						Ok(())
					},
					async |cert| {
						let grant = Grant {
							ip: addr.ip(),
							node: peer.id.clone(),
							certificate: cert,
						};
						change(path, &pins, Some(grant)).await
					},
				)
				.await
			};
			tokio::pin!(attempt);
			let mut pending = false;
			loop {
				let (mut cli, _) = tokio::select! {
					biased;
					result = &mut attempt => break result,
					_ = &mut active, if !pending => { pending = true; continue; }
					stream = control.accept() => stream?,
					// Never queue a second approval behind an outstanding request.
					_ = accept(listener), if pending => continue,
				};
				match tokio::time::timeout(Duration::from_secs(1), cli.read_u8()).await {
					Ok(Ok(b'P')) => match waiting.try_recv() {
						Ok(tx) => {
							let _ = tx.send(cli);
						},
						Err(_) => {
							let _ = cli.write_u8(0).await;
						},
					},
					Ok(Ok(b'A')) => forward_approval(cli, binding.get(), &mut remote).await,
					Ok(Ok(b'U')) => {
						let result = change(path, &pins, None).await;
						if let Err(e) = &result {
							tracing::error!("Could not revoke the native client: {e}")
						}
						let _ = cli.write_u8(if result.is_ok() { b'Y' } else { b'N' }).await;
						break Err(ErrorKind::ConnectionAborted.into());
					},
					_ => {},
				}
			}
		};
		if let Some(mut cli) = prompt {
			let _ = cli.write_u8(if result.is_ok() { b'Y' } else { b'N' }).await;
		}
	}
}

// Check before consuming the one-shot sender. A delayed SSH command from a
// previous attempt must leave the current request available for approval.
async fn forward_approval(
	mut cli: UnixStream,
	pending: Option<&pair::Binding>,
	remote: &mut Option<oneshot::Sender<UnixStream>>,
) {
	let mut proof = [0; 32];
	let read = tokio::time::timeout(Duration::from_secs(1), cli.read_exact(&mut proof)).await;
	if matches!(read, Ok(Ok(_)))
		&& pending == Some(&proof)
		&& let Some(tx) = remote.take()
	{
		let _ = tx.send(cli);
	} else {
		let _ = cli.write_u8(0).await;
	}
}

/// The fixed SSH command carries only a single TLS exporter on stdin. Never
/// wait for the next request or fall back to the interactive approval path.
pub fn approve() -> ExitCode {
	let attempt = || -> io::Result<()> {
		let mut proof = [0; 33];
		proof[0] = b'A';
		let mut input = io::stdin().lock();
		input.read_exact(&mut proof[1..])?;
		if input.read(&mut [0])? != 0 {
			return Err(ErrorKind::InvalidData.into());
		}
		let mut cli = std::os::unix::net::UnixStream::connect(socket_path()?)?;
		cli.write_all(&proof)?;
		let mut result = [0];
		cli.read_exact(&mut result)?;
		if result != [b'Y'] {
			return Err(ErrorKind::PermissionDenied.into());
		}
		Ok(())
	};
	if attempt().is_ok() {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	}
}

fn invoke(unpair: bool) -> io::Result<()> {
	let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
	if !unpair && !interactive {
		return Err(Error::other("Run lumen pair in an interactive terminal"));
	}
	let path = socket_path()?;
	let mut reply = [0];
	let deadline = std::time::Instant::now() + Duration::from_secs(120);
	let mut waiting = false;
	let mut cli = loop {
		let mut cli = std::os::unix::net::UnixStream::connect(&path)?;
		cli.write_all(if unpair { b"U" } else { b"P" })?;
		cli.read_exact(&mut reply)?;
		if unpair || reply[0] != 0 || std::time::Instant::now() >= deadline {
			break cli;
		}
		if !waiting {
			eprintln!("Waiting for a device to start pairing…");
			waiting = true;
		}
		std::thread::sleep(Duration::from_millis(500));
	};
	if !unpair && (1..=63).contains(&reply[0]) {
		let mut name = vec![0; reply[0] as usize];
		cli.read_exact(&mut name)?;
		if !name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
			return Err(ErrorKind::InvalidData.into());
		}
		eprintln!(
			"Allow {} to view and control your desktop, hear audio and share clipboard text? Type yes to pair and replace any previous device.",
			String::from_utf8_lossy(&name)
		);
		// The command exits on cancellation or expiry even while waiting for input.
		let mut answer = cli.try_clone()?;
		std::thread::spawn(move || {
			let mut line = String::new();
			let yes = io::stdin().read_line(&mut line).is_ok() && line.trim() == "yes";
			let _ = answer.write_all(if yes { b"Y" } else { b"N" });
		});
		cli.read_exact(&mut reply)?;
	}
	match reply[0] {
		b'Y' => Ok(()),
		0 => Err(Error::other("No device is waiting for approval")),
		_ => Err(Error::other("Pairing change did not complete")),
	}
}

/// `lumen pair` or `lumen unpair`.
pub fn command(unpair: bool) -> ExitCode {
	match invoke(unpair) {
		Ok(()) => {
			println!(
				"{}",
				if unpair {
					"Native pairing removed."
				} else {
					"Device paired."
				}
			);
			ExitCode::SUCCESS
		},
		Err(e) => {
			eprintln!("{e}");
			ExitCode::FAILURE
		},
	}
}
#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn busy_pairing_stays_unanswered_even_after_disconnect() {
		let desktop = Desktop::default();
		let stream = desktop.reserve(Activity::Streaming).unwrap();
		let mut attempt = std::pin::pin!(reserve_pairing(&desktop));
		assert!(futures_util::poll!(&mut attempt).is_pending());
		drop(stream);
		assert!(futures_util::poll!(&mut attempt).is_pending());
		let _fresh = reserve_pairing(&desktop).await;
		assert_eq!(desktop.activity(), Some(Activity::Pairing));
	}

	#[tokio::test]
	async fn only_the_current_ssh_approval_can_win_once() {
		let (send, receive) = oneshot::channel();
		let mut slot = Some(send);
		let binding = [7; 32];
		for (pending, proof, accepted) in [
			(None, binding, false),
			(Some(&binding), [8; 32], false),
			(Some(&binding), binding, true),
			(Some(&binding), binding, false),
		] {
			let (mut cli, server) = UnixStream::pair().unwrap();
			cli.write_all(&proof).await.unwrap();
			forward_approval(server, pending, &mut slot).await;
			if !accepted {
				assert_eq!(cli.read_u8().await.unwrap(), 0);
			}
		}
		assert!(receive.await.is_ok());
	}

	#[tokio::test]
	async fn legacy_pins_need_their_configured_peer_and_never_revive_after_unpair() {
		let root = std::env::temp_dir().join(format!("lumen-enrollment-test-{}", std::process::id()));
		fs::create_dir(&root).unwrap();
		let path = root.join("paired.toml");
		let host = identity(&root).unwrap();
		let ip = "100.64.0.3".parse().unwrap();
		write_private(&root.join("client.der"), b"old").unwrap();
		assert!(load(&path, None).unwrap().is_none());
		assert_eq!(load(&path, Some(ip)).unwrap().unwrap().certificate, b"old");
		let (tx, mut updates) = mpsc::channel(1);
		for pin in [
			Some(Grant {
				ip,
				node: "node".into(),
				certificate: b"new".to_vec(),
			}),
			None,
		] {
			let revoke = pin.is_none();
			let mut operation = std::pin::pin!(change(&path, &tx, pin));
			let (grant, applied) = tokio::select! {
				change = &mut operation => panic!("finished before listener update: {change:?}"),
				update = updates.recv() => update.unwrap(),
			};
			assert_eq!(grant.is_none(), revoke);
			let saved = load(&path, Some(ip)).unwrap();
			assert_eq!(saved.is_none(), revoke);
			if let Some(saved) = saved {
				assert_eq!(saved.certificate, b"new");
				assert!(load(&path, Some("100.64.0.4".parse().unwrap())).unwrap().is_none());
			}
			applied.send(Ok(())).unwrap();
			operation.await.unwrap();
		}
		assert_eq!(identity(&root).unwrap().certificate, host.certificate);
		fs::remove_dir_all(root).unwrap();
	}
}
