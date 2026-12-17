//! Native enrollment is independent of the Moonlight PIN socket.

use std::fs;
use std::io::{self, Error, ErrorKind, IsTerminal, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use async_shutdown::ShutdownManager;
use lumen_protocol::{Identity, pair};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::{ShutdownReason, state::write_private};

type Pin = Option<CertificateDer<'static>>;
pub(crate) type Update = (Pin, oneshot::Sender<io::Result<()>>);
type Registration = (Arc<Identity>, Pin, mpsc::Receiver<Update>);

fn socket_path() -> io::Result<PathBuf> {
	dirs::runtime_dir()
		.map(|dir| dir.join("lumen-native.sock"))
		.ok_or_else(|| Error::other("XDG_RUNTIME_DIR is not set"))
}

fn identity(dir: &Path) -> io::Result<Identity> {
	let key = dir.join("host.key");
	let cert = dir.join("host.der");
	if !cert.try_exists()? && !dir.join("client.der").try_exists()? {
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

pub fn serve(
	local: SocketAddr,
	peer: IpAddr,
	state_dir: &Path,
	shutdown: ShutdownManager<ShutdownReason>,
) -> io::Result<Registration> {
	start(pair::Listener::bind(local, peer)?, state_dir, socket_path()?, shutdown)
}

fn start(
	listener: pair::Listener,
	state_dir: &Path,
	socket: PathBuf,
	shutdown: ShutdownManager<ShutdownReason>,
) -> io::Result<Registration> {
	let delay = shutdown.delay_shutdown_token().map_err(|_| ErrorKind::Interrupted)?;
	if fs::symlink_metadata(&socket).is_ok_and(|m| m.file_type().is_socket())
		&& std::os::unix::net::UnixStream::connect(&socket).is_err_and(|e| e.kind() == ErrorKind::ConnectionRefused)
	{
		fs::remove_file(&socket)?;
	}
	let control = UnixListener::bind(&socket)?;
	fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
	let dir = state_dir.join("native");
	let host = Arc::new(identity(&dir)?);
	let path = dir.join("client.der");
	let pin = match fs::read(&path) {
		Ok(der) => Some(der.into()),
		Err(e) if e.kind() == ErrorKind::NotFound => None,
		Err(e) => return Err(e),
	};
	let (pins, updates) = mpsc::channel(1);
	let identity = host.clone();
	tokio::spawn(async move {
		let _delay = delay;
		let task = run(listener, &identity, control, &path, pins);
		tokio::select! {
			biased;
			_ = shutdown.wait_shutdown_triggered() => {},
			result = task => if let Err(e) = result {
				tracing::error!("Native pairing stopped: {e}");
			},
		}
		let _ = fs::remove_file(socket);
	});
	Ok((host, pin, updates))
}

// The desktop and Mac must not see success until the listener has drained
// the old session and applied the durable pin, including on revocation.
async fn change(path: &Path, pins: &mpsc::Sender<Update>, pin: Pin) -> io::Result<()> {
	let slot = pins.reserve().await.map_err(|_| ErrorKind::BrokenPipe)?;
	let dir = fs::File::open(path.parent().unwrap())?;
	if let Some(cert) = &pin {
		write_private(path, cert)?;
	} else if let Err(e) = fs::remove_file(path)
		&& e.kind() != ErrorKind::NotFound
	{
		return Err(e);
	}
	let synced = dir.sync_all();
	let (applied, done) = oneshot::channel();
	slot.send((pin, applied));
	done.await.map_err(Error::other)??;
	synced
}

async fn run(
	listener: pair::Listener,
	host: &Identity,
	control: UnixListener,
	path: &Path,
	pins: mpsc::Sender<Update>,
) -> io::Result<()> {
	loop {
		// The local prompt and its reply belong to this TLS connection only.
		let (offer, mut waiting) = oneshot::channel();
		let mut prompt = None;
		let result = {
			let attempt = listener.request(
				host,
				async |code| {
					let (tx, rx) = oneshot::channel::<UnixStream>();
					let _ = offer.send(tx);
					let (mut input, output) = rx.await.map_err(Error::other)?.into_split();
					prompt.insert(output).write_all(code.as_bytes()).await?;
					if input.read_u8().await? != b'Y' {
						return Ok(None);
					}
					Ok(Some(async move {
						let _ = input.read_u8().await;
					}))
				},
				|pin| change(path, &pins, Some(pin)),
			);
			tokio::pin!(attempt);
			loop {
				let (mut cli, _) = tokio::select! {
					result = &mut attempt => break result,
					stream = control.accept() => stream?,
				};
				match tokio::time::timeout(Duration::from_secs(1), cli.read_u8()).await {
					Ok(Ok(b'P')) => match waiting.try_recv() {
						Ok(tx) => {
							let _ = tx.send(cli);
						},
						Err(_) => {
							let _ = cli.write_u8(b'-').await;
						},
					},
					Ok(Ok(b'U')) => {
						let result = change(path, &pins, None).await;
						if let Err(e) = &result {
							tracing::error!("Could not revoke the native client: {e}");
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
		if unpair || reply[0] != b'-' || std::time::Instant::now() >= deadline {
			break cli;
		}
		if !waiting {
			eprintln!("Waiting for a Mac to start pairing…");
			waiting = true;
		}
		std::thread::sleep(Duration::from_millis(500));
	};
	if !unpair && reply[0].is_ascii_digit() {
		let mut code = [reply[0]; 6];
		cli.read_exact(&mut code[1..])?;
		if !code.iter().all(u8::is_ascii_digit) {
			return Err(ErrorKind::InvalidData.into());
		}
		eprintln!(
			"Compare {} with the Mac. If the codes match, type yes to pair and replace any previous Mac.",
			String::from_utf8_lossy(&code)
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
		b'-' => Err(Error::other("No Mac is waiting for approval")),
		_ => Err(Error::other("Pairing change did not complete")),
	}
}

/// `lumen pair` or `lumen unpair`. Moonlight still uses `lumen pair <PIN>`.
pub fn command(unpair: bool) -> ExitCode {
	match invoke(unpair) {
		Ok(()) => {
			println!(
				"{}",
				if unpair {
					"Native pairing removed."
				} else {
					"Mac paired."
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
	use std::net::Ipv4Addr;

	async fn issue(socket: &Path, request: u8) -> UnixStream {
		let mut cli = UnixStream::connect(socket).await.unwrap();
		cli.write_u8(request).await.unwrap();
		cli
	}

	#[tokio::test]
	async fn only_two_matches_replace_the_pin_and_unpair_cancels_pending_requests() {
		let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let listener = pair::Listener::bind((ip, 0).into(), ip).unwrap();
		let addr = listener.local_addr().unwrap();
		let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
		fs::create_dir(&root).unwrap();
		let path = root.join("native/client.der");
		let socket = root.join("pair.sock");
		let shutdown = ShutdownManager::new();
		let (host, initial, mut updates) = start(listener, &root, socket.clone(), shutdown.clone()).unwrap();
		assert_eq!(identity(&root.join("native")).unwrap().certificate, host.certificate);
		assert!(initial.is_none());
		let mut current = initial;
		assert_eq!(issue(&socket, b'P').await.read_u8().await.unwrap(), b'-');

		for (desktop, mac) in [(true, true), (true, false), (false, true)] {
			let mut prompt = None;
			let attempt = pair::enroll(ip, addr, async |code| {
				let cli = prompt.insert(issue(&socket, b'P').await);
				let mut digits = [0; 6];
				cli.read_exact(&mut digits).await.unwrap();
				assert!(digits.iter().all(u8::is_ascii_digit) && digits == code.as_bytes());
				cli.write_u8(if desktop { b'Y' } else { b'N' }).await.unwrap();
				mac
			});
			let result = {
				tokio::pin!(attempt);
				if desktop && mac {
					let (pin, applied) = tokio::select! {
						update = updates.recv() => update.unwrap(),
						_ = &mut attempt => panic!("enrollment finished before pin change"),
					};
					assert!(
						tokio::time::timeout(Duration::from_millis(10), &mut attempt)
							.await
							.is_err()
					);
					current = pin;
					applied.send(Ok(())).unwrap();
				}
				attempt.await
			};
			let status = prompt.unwrap().read_u8().await.unwrap();
			if desktop && mac {
				let (client, server) = result.unwrap();
				assert_eq!(status, b'Y');
				assert_eq!(server, host.certificate);
				assert_eq!(current.as_ref(), Some(&client.certificate));
			} else {
				assert_eq!(status, b'N');
				assert!(result.is_err() && updates.is_empty());
			}
			assert_eq!(fs::read(&path).unwrap(), current.as_ref().unwrap().as_ref());
		}
		let dropped = pair::enroll(ip, addr, async |_| {
			let mut cli = issue(&socket, b'P').await;
			cli.read_exact(&mut [0; 6]).await.unwrap();
			cli.write_u8(b'Y').await.unwrap();
			drop(cli);
			true
		})
		.await;
		assert!(dropped.is_err() && updates.is_empty());
		let mut stale = None;
		let result = pair::enroll(ip, addr, async |_| {
			let mut code = [0; 6];
			stale
				.insert(issue(&socket, b'P').await)
				.read_exact(&mut code)
				.await
				.unwrap();
			let mut revoke = issue(&socket, b'U').await;
			let (pin, applied) = updates.recv().await.unwrap();
			assert!(pin.is_none() && !path.exists());
			applied.send(Ok(())).unwrap();
			assert_eq!(revoke.read_u8().await.unwrap(), b'Y');
			true
		})
		.await;
		assert!(result.is_err());
		assert_eq!(stale.unwrap().read_u8().await.unwrap(), b'N');
		assert!(!path.exists());
		shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
		shutdown.wait_shutdown_complete().await;
		assert!(!socket.exists() && updates.recv().await.is_none());
		fs::remove_dir_all(root).unwrap();
	}
}
