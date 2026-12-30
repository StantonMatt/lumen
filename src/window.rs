//! The row "This desktop" in Lumen's own window: who is connected, whether this desktop is shared, and which devices may
//! control it. The window asks over the host's local socket, which only programs of the same user can open.
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lumen_protocol::tailnet;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::enrollment::{control, load, save};
use crate::grants::{Grant, Pin};
use crate::session::manager::Desktop;
use crate::state::write_private;

/// First bytes on the local socket. A host that doesn't know them hangs up.
/// The state, now and after every change: 0 not shared, 1 shared, 2 somebody is connected. Then the length of their name, and the name.
pub const ROW: u8 = b'H';
/// End the session of the device with this name (a length and the name), and of no other one.
pub const END: u8 = b'D';
/// The devices that may control this desktop, one per line: node, tab, name.
pub const LIST: u8 = b'L';
/// Remove one of them (a length and the node).
pub const REMOVE: u8 = b'X';
/// Share this desktop (1) or don't (0), also after a restart.
pub const SHARE: u8 = b'O';

/// While this file is there, nobody can connect and nothing listens.
fn off(list: &Path) -> PathBuf {
	list.with_file_name("off")
}

/// An error is no answer: nothing may listen then.
pub fn is_off(list: &Path) -> io::Result<bool> {
	match fs::symlink_metadata(off(list)) {
		Ok(_) => Ok(true),
		Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
		Err(e) => Err(e),
	}
}

/// A length and that many bytes.
pub async fn read(window: &mut UnixStream) -> io::Result<Vec<u8>> {
	timeout(Duration::from_secs(1), async {
		let mut text = vec![0; window.read_u8().await?.into()];
		window.read_exact(&mut text).await?;
		Ok(text)
	})
	.await?
}

pub async fn reply(window: &mut UnixStream, done: bool) {
	let _ = window.write_u8(if done { b'Y' } else { b'N' }).await;
}

pub async fn row(mut window: UnixStream, desktop: Desktop) {
	let (mut viewer, mut shared) = (desktop.viewer(), desktop.shared.subscribe());
	loop {
		let name = label(&viewer.borrow_and_update());
		let state = if !*shared.borrow_and_update() {
			0
		} else {
			1 + u8::from(!name.is_empty())
		};
		let message = [&[state, name.len() as u8], name.as_bytes()].concat();
		if window.write_all(&message).await.is_err() {
			return;
		}
		tokio::select! {
			_ = window.read_u8() => return,
			_ = viewer.changed() => {},
			_ = shared.changed() => {},
		}
	}
}

/// No address where Tailscale gives no name.
pub fn label(name: &str) -> String {
	match name.parse::<IpAddr>() {
		Ok(_) => "Another device".into(),
		Err(_) => name.into(),
	}
}

pub async fn end(mut window: UnixStream, desktop: &Desktop) {
	let name = read(&mut window).await;
	let connected = label(&desktop.viewer().borrow());
	let same = !connected.is_empty() && name.is_ok_and(|name| name == connected.as_bytes());
	if same {
		desktop.ending.notify_waiters();
	}
	reply(&mut window, same).await;
}

/// Whether it's done. The caller stops or starts listening.
pub async fn share(window: &mut UnixStream, list: &Path, desktop: &Desktop) -> bool {
	let result = match timeout(Duration::from_secs(1), window.read_u8()).await {
		Ok(Ok(0)) => write_private(&off(list), b"")
			.and_then(|()| fs::File::open(list.parent().unwrap())?.sync_all())
			.map(|()| false),
		// If the power fails right now, it's off again afterwards. That is the safe side.
		Ok(Ok(1)) => match fs::remove_file(off(list)) {
			Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
			_ => Ok(true),
		},
		_ => Err(ErrorKind::InvalidData.into()),
	};
	if let Ok(shared) = result {
		desktop.shared.send_replace(shared);
	}
	reply(window, result.is_ok()).await;
	result.is_ok()
}

/// Remembers a device's name for this list. Tailscale tells only those of devices that are online.
pub fn remember(list: &Path, node: &str, name: &str) {
	let file = list.with_file_name(format!("{node}.name"));
	if !node.is_empty() && name.parse::<IpAddr>().is_err() && fs::read_to_string(&file).ok().as_deref() != Some(name) {
		let _ = write_private(&file, name.as_bytes());
	}
}

pub async fn list(mut window: UnixStream, list: PathBuf) {
	let Ok(pin) = load(&list, None) else { return };
	let online = tailnet::Network::read().await.map(|n| n.peers).unwrap_or_default();
	let online = online.into_iter().map(|p| (p.id, p.name)).collect();
	// The empty line at the end says that this is all.
	let _ = window.write_all((lines(&pin, &online, &list) + "\n").as_bytes()).await;
}

fn lines(pin: &Pin, online: &HashMap<String, String>, list: &Path) -> String {
	let name = |g: &Grant| {
		let remembered = || fs::read_to_string(list.with_file_name(format!("{}.name", g.node))).ok();
		online
			.get(&g.node)
			.cloned()
			.or_else(remembered)
			.unwrap_or_else(|| g.ip.to_string())
	};
	let names: Vec<_> = pin.devices.iter().map(name).collect();
	let line = |(g, name): (&Grant, &String)| match names.iter().filter(|n| *n == name).count() {
		1 => format!("{}\t{name}\n", g.node),
		_ => format!("{}\t{name} ({})\n", g.node, g.ip),
	};
	pin.devices.iter().zip(&names).map(line).collect()
}

/// Nobody can connect. Only Lumen's own window and `lumen unpair` are answered, until this desktop is shared again.
pub async fn closed(list: &Path, desktop: &Desktop) -> io::Result<()> {
	let (socket, path) = control()?;
	let mut windows = JoinSet::new();
	while !*desktop.shared.borrow() {
		let (window, _) = socket.accept().await?;
		while windows.try_join_next().is_some() {}
		answer(window, list, desktop, &mut windows).await;
	}
	let _ = fs::remove_file(path);
	Ok(())
}

async fn answer(mut window: UnixStream, list: &Path, desktop: &Desktop, windows: &mut JoinSet<()>) {
	match timeout(Duration::from_secs(1), window.read_u8()).await {
		Ok(Ok(ROW)) => drop(windows.spawn(row(window, desktop.clone()))),
		Ok(Ok(LIST)) => drop(windows.spawn(self::list(window, list.to_owned()))),
		Ok(Ok(SHARE)) => drop(share(&mut window, list, desktop).await),
		Ok(Ok(op @ (b'U' | b'R' | REMOVE))) => {
			let result = whom(op, &mut window).await.and_then(|id| {
				let mut pin = load(list, None)?;
				pin.revoke(&id)?;
				save(list, &pin)?
			});
			reply(&mut window, result.is_ok()).await;
		},
		_ => {},
	}
}

/// Which device is to be removed: the only one (`U`, empty), or the one with this node.
pub async fn whom(op: u8, window: &mut UnixStream) -> io::Result<Vec<u8>> {
	let id = match op {
		b'U' => return Ok(Vec::new()),
		REMOVE => read(window).await?,
		_ => {
			let mut id = Vec::new();
			timeout(Duration::from_secs(1), window.take(97).read_to_end(&mut id)).await??;
			id
		},
	};
	if id.is_empty() {
		Err(ErrorKind::InvalidInput.into())
	} else {
		Ok(id)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	async fn asked<T>(ask: &[u8], answer: impl AsyncFnOnce(UnixStream) -> T) -> (Vec<u8>, T) {
		let (mut window, host) = UnixStream::pair().unwrap();
		window.write_all(ask).await.unwrap();
		let result = answer(host).await;
		let mut reply = Vec::new();
		window.read_to_end(&mut reply).await.unwrap();
		(reply, result)
	}

	#[tokio::test]
	async fn the_row_follows_and_disconnect_ends_only_the_one_it_named() {
		let desktop = Desktop::default();
		let (mut window, host) = UnixStream::pair().unwrap();
		tokio::spawn(row(host, desktop.clone()));
		let mut hears = async |message: &[u8]| {
			let mut heard = vec![0; message.len()];
			window.read_exact(&mut heard).await.unwrap();
			assert_eq!(heard, message);
		};
		hears(b"\x01\x00").await;
		let shown = desktop.show("galaxy");
		hears(b"\x02\x06galaxy").await;
		let ending = desktop.ending.clone();
		let ended = ending.notified();
		tokio::pin!(ended);
		assert!(!ended.as_mut().enable());
		for (name, reply) in [(&b"\x07macbook"[..], b"N"), (b"\x00", b"N"), (b"\x06galaxy", b"Y")] {
			assert_eq!(asked(name, async |host| end(host, &desktop).await).await.0, reply);
			assert_eq!(timeout(Duration::ZERO, &mut ended).await.is_ok(), reply == b"Y");
		}
		drop(shown);
		hears(b"\x01\x00").await;
		desktop.shared.send_replace(false);
		hears(b"\x00\x00").await;
		assert_eq!(
			asked(b"\x06galaxy", async |host| end(host, &desktop).await).await.0,
			b"N"
		);
	}

	#[tokio::test]
	async fn not_shared_stays_so() {
		let dir = std::env::temp_dir().join(format!("lumen-window-{}", std::process::id()));
		let (list, desktop) = (dir.join("paired.toml"), Desktop::default());
		for (ask, reply, shared) in [
			(&[0][..], b"Y", false),
			(&[0], b"Y", false),
			(&[7], b"N", false),
			(&[1], b"Y", true),
			(&[1], b"Y", true),
		] {
			let answer = asked(ask, async |mut host| share(&mut host, &list, &desktop).await).await;
			assert_eq!(answer, (reply.to_vec(), reply == b"Y"));
			assert_eq!((*desktop.shared.borrow(), !is_off(&list).unwrap()), (shared, shared));
		}
		// Names of devices that are offline, and two with the same one.
		let device = |n: u8| Grant {
			ip: [100, 64, 0, n].into(),
			node: format!("n{n}"),
			certificate: vec![n],
		};
		remember(&list, "n2", "macbook");
		remember(&list, "n3", "100.64.0.3");
		let online = HashMap::from([("n1".into(), "macbook".into()), ("n4".into(), "galaxy".into())]);
		let pin = Pin {
			devices: [1, 2, 3, 4].map(device).into(),
		};
		assert_eq!(
			lines(&pin, &online, &list),
			"n1\tmacbook (100.64.0.1)\nn2\tmacbook (100.64.0.2)\nn3\t100.64.0.3\nn4\tgalaxy\n"
		);
		// Also while it isn't shared.
		desktop.shared.send_replace(false);
		save(&list, &pin).unwrap().unwrap();
		for (ask, reply, left) in [
			(&b"X\x02n1"[..], b"Y", 3),
			(b"X\x02n1", b"N", 3),
			(b"Rn3", b"Y", 2),
			(b"R", b"N", 2),
			(b"U", b"N", 2),
			(b"Rn2", b"Y", 1),
			(b"U", b"Y", 0),
		] {
			let (mut window, host) = UnixStream::pair().unwrap();
			window.write_all(ask).await.unwrap();
			window.shutdown().await.unwrap();
			answer(host, &list, &desktop, &mut JoinSet::new()).await;
			assert_eq!(window.read_u8().await.unwrap(), reply[0], "{ask:?}");
			assert_eq!(load(&list, None).unwrap().devices.len(), left, "{ask:?}");
		}
		fs::remove_dir_all(&dir).unwrap();
		assert!(!is_off(&list).unwrap()); // A new installation
		fs::write(&dir, "").unwrap();
		assert!(is_off(&list).is_err()); // Nobody can say
		fs::remove_file(dir).unwrap();
	}
}
