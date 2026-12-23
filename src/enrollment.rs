//! Native client enrollment and revocation over a local Unix control socket.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Error, ErrorKind, IsTerminal, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use lumen_protocol::{Identity, Listener, pair, tailnet};
use quinn::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::{
	ShutdownReason,
	session::manager::{Activity, Desktop},
	state::write_private,
};

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
	pub ip: IpAddr,
	pub node: String,
	pub certificate: Vec<u8>,
}
#[derive(serde::Deserialize, serde::Serialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
	pub devices: Vec<Grant>,
}

impl Pin {
	fn validate(&self) -> io::Result<()> {
		for (i, g) in self.devices.iter().enumerate() {
			if !(1..=96).contains(&g.node.len())
				|| !g.node.bytes().all(|c| c.is_ascii_alphanumeric())
				|| g.certificate.is_empty()
				|| g.ip.is_loopback()
				|| lumen_protocol::check_path(g.ip, g.ip).is_err()
				|| self.devices[..i]
					.iter()
					.any(|p| p.node == g.node || p.ip == g.ip || p.certificate == g.certificate)
			{
				return Err(ErrorKind::InvalidData.into());
			}
		}
		Ok(())
	}

	pub fn apply(self, listener: &mut Listener, host: &Identity, allowed: Option<IpAddr>) -> io::Result<()> {
		let grants = self.devices.into_iter().filter(|g| allowed.is_none_or(|ip| ip == g.ip));
		listener.set_pins(host, grants.map(|g| (g.ip, g.certificate.into(), g.node)))
	}

	fn revoke(&mut self, id: &[u8]) -> io::Result<()> {
		if id == b"--all" || id.is_empty() && self.devices.len() == 1 {
			self.devices.clear();
		} else {
			let index = self.devices.iter().position(|g| g.node.as_bytes() == id);
			self.devices.remove(index.ok_or(ErrorKind::InvalidInput)?);
		}
		Ok(())
	}
}
pub(crate) type Update = (Pin, oneshot::Sender<io::Result<()>>);
type Registration = (Arc<Identity>, Listener, mpsc::Receiver<Update>);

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
			let pin: Pin = toml::from_str(&data)
				.or_else(|_| toml::from_str(&data).map(|grant| Pin { devices: vec![grant] }))
				.map_err(|_| ErrorKind::InvalidData)?;
			pin.validate()?;
			Ok(pin)
		},
		Err(e) if e.kind() == ErrorKind::NotFound => {
			let legacy = path.with_file_name("client.der");
			if let Some(ip) = allowed
				&& legacy.try_exists()?
			{
				return Ok(Pin {
					devices: vec![Grant {
						ip,
						node: String::new(),
						certificate: fs::read(legacy)?,
					}],
				});
			}
			Ok(Pin::default())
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
	let mut quic = Listener::bind(local, &host, local.ip(), None)?;
	pin.apply(&mut quic, &host, allowed)?;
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
	Ok((host, quic, updates))
}

async fn change(path: &Path, pins: &mpsc::Sender<Update>, pin: Pin, adding: bool) -> io::Result<()> {
	let slot = pins.reserve().await.map_err(|_| ErrorKind::BrokenPipe)?;
	let dir = fs::File::open(path.parent().unwrap())?;
	let legacy = path.with_file_name("client.der");
	pin.validate()?;
	write_private(path, toml::to_string(&pin).map_err(Error::other)?.as_bytes())?;
	let _ = fs::remove_file(legacy);
	let synced = dir.sync_all();
	if adding && synced.is_err() {
		return synced;
	}
	let pin = if synced.is_ok() { pin } else { Pin::default() };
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
	// After the user refused a device, it can't ask again for this long, and others can.
	const DENIED: Duration = Duration::from_secs(60);
	let mut denied = HashMap::<IpAddr, Instant>::new();
	loop {
		let refused = OnceLock::new();
		let (offer, mut waiting) = oneshot::channel();
		let binding = OnceLock::new();
		let requester = OnceLock::new();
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
				let paused = denied.get(&addr.ip()).is_some_and(|at| at.elapsed() < DENIED);
				if paused || allowed.is_some_and(|ip| ip != addr.ip()) {
					return Err(ErrorKind::PermissionDenied.into());
				}
				let peer = tailnet::identify(local, addr, "tcp").await?;
				let _ = requester.set(peer.id.clone());
				let Some(code) = pair::enrolling(&mut tcp).await? else {
					return Ok(());
				};
				if !path.try_exists()? && path.with_file_name("client.der").try_exists()? {
					return Err(Error::other("Revoke the legacy pin before adding a device"));
				}
				let mut pin = load(path, allowed)?;
				let replacing = pin.devices.iter().any(|g| g.node == peer.id);
				let mut reservation = None;
				pair::request(
					tcp,
					host,
					replacing,
					code,
					async |proof| {
						// A viewer must not allow these in its own stream. An unanswered request gives way
						// to a paired viewer, or any device on the account could keep them all out.
						let alone = !code || replacing;
						let mut viewers = desktop.changes();
						if alone {
							let _ = viewers.wait_for(|a| *a != Some(Activity::Streaming)).await;
						}
						let (tx, rx) = oneshot::channel::<UnixStream>();
						let digits = match proof {
							pair::Approval::Legacy(key) => {
								let _ = binding.set(key);
								let _ = offer.send(tx);
								None
							},
							pair::Approval::Compare(digits) => Some(digits),
						};
						let terminal = async {
							let mut cli = rx.await.map_err(Error::other)?;
							cli.write_u8(peer.name.len() as u8).await?;
							cli.write_all(peer.name.as_bytes()).await?;
							let yes = cli.read_u8().await? == b'Y';
							Ok::<_, Error>(yes.then_some(cli))
						};
						let input = tokio::select! {
							biased;
							_ = viewers.changed(), if alone => return Ok(None),
							answer = crate::notice::approve(&peer.name, replacing, digits) => {
								if answer == Some(false) {
									let _ = refused.set(addr.ip());
								}
								if answer != Some(true) {
									return Ok(None);
								}
								None
							}
							cli = terminal, if !code => match cli? {
								Some(cli) => Some(cli),
								None => {
									let _ = refused.set(addr.ip());
									return Ok(None);
								},
							},
							cli = approval, if !code => Some(cli.map_err(Error::other)?),
						}
						.map(|cli| {
							let (read, write) = cli.into_split();
							prompt = Some(write);
							read
						});
						reservation = desktop.reserve(Activity::Pairing).ok();
						if alone && reservation.is_none() {
							return Ok(None);
						}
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
						pin.devices.retain(|g| g.node != grant.node);
						pin.devices.push(grant);
						change(path, &pins, pin, !replacing)
							.await
							.inspect(|()| drop(write_private(&since(path, &peer.id), now().to_string().as_bytes())))
							.inspect_err(|e| tracing::error!("Could not commit pairing: {}", e.kind()))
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
					Ok(Ok(op @ (b'U' | b'R'))) => {
						let mut id = Vec::new();
						let result = async {
							if op == b'R' {
								tokio::time::timeout(Duration::from_secs(1), (&mut cli).take(97).read_to_end(&mut id))
									.await??;
								if id.is_empty() {
									return Err(ErrorKind::InvalidInput.into());
								}
							}
							let mut pin = load(path, allowed)?;
							pin.revoke(&id)?;
							change(path, &pins, pin, false).await
						}
						.await;
						if let Err(e) = &result {
							tracing::error!("Could not revoke the native client: {e}")
						}
						let _ = cli.write_u8(if result.is_ok() { b'Y' } else { b'N' }).await;
						if result.is_err_and(|e| e.kind() == ErrorKind::InvalidInput)
							&& requester.get().is_none_or(|node| node.as_bytes() != id)
						{
							continue;
						}
						break Err(ErrorKind::ConnectionAborted.into());
					},
					_ => {},
				}
			}
		};
		if let Some(mut cli) = prompt {
			let _ = cli.write_u8(if result.is_ok() { b'Y' } else { b'N' }).await;
		}
		if let Some(ip) = refused.into_inner() {
			denied.insert(ip, Instant::now());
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

fn invoke(target: Option<&str>) -> io::Result<()> {
	let unpair = target.is_some();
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
		match target {
			Some("") => cli.write_all(b"U")?,
			Some(id) => {
				cli.write_all(format!("R{id}").as_bytes())?;
				cli.shutdown(std::net::Shutdown::Write)?;
			},
			None => cli.write_all(b"P")?,
		}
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
			"Allow {} to view and control your desktop, hear audio and share clipboard text? Type yes to pair and replace only this device’s previous approval.",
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

fn now() -> u64 {
	use std::time::SystemTime;
	let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
	since.map_or(0, |t| t.as_secs())
}

/// Holds when a device was paired. Not in the list itself: an older host refuses a list with a field
/// it doesn't know, and would accept no device after a rollback.
fn since(list: &Path, node: &str) -> PathBuf {
	list.with_file_name(format!("{node}.since"))
}

fn age(seconds: u64) -> String {
	match seconds / 60 {
		m @ ..120 => format!("{m} min ago"),
		m @ ..2880 => format!("{} h ago", m / 60),
		m => format!("{} days ago", m / 1440),
	}
}

/// `lumen paired`. Tailscale knows the names, but only of devices that are online.
pub fn paired() -> ExitCode {
	let row = |name: &str, node: &str, ip: &str, paired: &str| println!("{name:<24} {node:<20} {ip:<16} {paired}");
	let list = || -> io::Result<()> {
		let state = crate::config::state_dir().map_err(|()| ErrorKind::NotFound)?;
		let path = state.join("native/paired.toml");
		let pin = load(&path, None)?;
		let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
		let online = runtime.block_on(tailnet::Network::read()).map(|n| n.peers);
		row("Name", "Node ID", "Address", "Paired");
		for g in &pin.devices {
			let peer = online.iter().flatten().find(|p| p.id == g.node);
			let missing = if online.is_ok() { "(offline)" } else { "(unknown)" };
			let name = peer.map_or(missing, |p| &p.name);
			let time = fs::read_to_string(since(&path, &g.node)).ok();
			let paired = time.and_then(|t| now().checked_sub(t.parse().ok()?));
			row(name, &g.node, &g.ip.to_string(), &paired.map_or("unknown".into(), age));
		}
		Ok(())
	};
	if let Err(e) = list() {
		eprintln!("{e}");
		return ExitCode::FAILURE;
	}
	ExitCode::SUCCESS
}

/// `lumen pair` or `lumen unpair`.
pub fn command(target: Option<&str>) -> ExitCode {
	match invoke(target) {
		Ok(()) => {
			println!(
				"{}",
				if target.is_some() {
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

	#[test]
	fn an_age_changes_from_minutes_to_hours_to_days() {
		for (seconds, text) in [
			(59, "0 min ago"),
			(7_199, "119 min ago"),
			(7_200, "2 h ago"),
			(172_799, "47 h ago"),
			(172_800, "2 days ago"),
		] {
			assert_eq!(age(seconds), text);
		}
	}

	#[test]
	fn an_unanswered_request_notices_every_viewer() {
		use futures_util::FutureExt;
		let desktop = Desktop::default();
		let mut viewers = desktop.changes();
		let stream = desktop.reserve(Activity::Streaming).unwrap();
		assert_eq!(desktop.reserve(Activity::Pairing).err(), Some(Activity::Streaming));
		let idle = |a: &Option<Activity>| *a != Some(Activity::Streaming);
		assert!(viewers.wait_for(idle).now_or_never().is_none());
		drop(stream);
		assert!(viewers.wait_for(idle).now_or_never().is_some());
		assert!(viewers.changed().now_or_never().is_none());
		// One that has left again counts too.
		drop(desktop.reserve(Activity::Streaming));
		assert!(viewers.changed().now_or_never().is_some());
		let _pairing = desktop.reserve(Activity::Pairing).unwrap();
		assert_eq!(desktop.reserve(Activity::Streaming).err(), Some(Activity::Pairing));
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
		assert!(load(&path, None).unwrap().devices.is_empty());
		let mut legacy = load(&path, Some(ip)).unwrap();
		assert_eq!(legacy.devices[0].certificate, b"old");
		assert!(legacy.validate().is_err());
		legacy.revoke(b"--all").unwrap();
		let (tx, mut updates) = mpsc::channel(1);
		let grant = |id: &str, n| Grant {
			ip: IpAddr::from([100, 64, 0, n]),
			node: id.into(),
			certificate: vec![n],
		};
		for (action, ids) in [("--all", ""), ("add", "AB"), ("A", "B"), ("", "")] {
			if action == "add" {
				// Prior single-table format. Adding B must leave A intact.
				write_private(&path, toml::to_string(&grant("A", 3)).unwrap().as_bytes()).unwrap();
			}
			let mut pin = load(&path, Some(ip)).unwrap();
			if action == "add" {
				pin.devices.push(grant("B", 4));
			} else {
				pin.revoke(action.as_bytes()).unwrap();
			}
			let mut operation = std::pin::pin!(change(&path, &tx, pin, action == "add"));
			let (grant, applied) = tokio::select! {
				change = &mut operation => panic!("finished before listener update: {change:?}"),
				update = updates.recv() => update.unwrap(),
			};
			write_private(&root.join("client.der"), b"stale").unwrap();
			for pin in [grant, load(&path, Some(ip)).unwrap()] {
				assert_eq!(pin.devices.iter().map(|g| g.node.as_str()).collect::<String>(), ids);
				for g in pin.devices {
					assert_eq!(g.certificate, [if g.node == "A" { 3 } else { 4 }]);
				}
			}
			applied.send(Ok(())).unwrap();
			operation.await.unwrap();
		}
		let mut pair = Pin {
			devices: vec![grant("A", 3), grant("B", 4)],
		};
		assert!(pair.revoke(b"").is_err() && pair.revoke(b"Z").is_err());
		pair.revoke(b"B").unwrap();
		assert_eq!(pair.devices[0].node, "A");
		for invalid in [
			grant("A", 4),
			grant("B", 3),
			Grant {
				certificate: vec![3],
				..grant("B", 4)
			},
			grant("", 4),
		] {
			let pin = Pin {
				devices: vec![grant("A", 3), invalid],
			};
			assert!(change(&path, &tx, pin, true).await.is_err());
			assert!(updates.try_recv().is_err() && load(&path, None).unwrap().devices.is_empty());
		}
		let missing = root.join("missing/paired.toml");
		assert!(change(&missing, &tx, pair, true).await.is_err());
		assert!(updates.try_recv().is_err());
		assert_eq!(identity(&root).unwrap().certificate, host.certificate);
		write_private(&path, b"certificate = [bad-field]").unwrap();
		let problem = load(&path, None).err().unwrap();
		assert!(!problem.to_string().contains("bad-field"));
		fs::remove_dir_all(root).unwrap();
	}
}
