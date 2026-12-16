//! `lumen pair <PIN>`: the PIN a pairing client shows, given to the running host over a unix
//! socket that only this user can open. Nothing on the network can enter a PIN.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::ExitCode;

use async_shutdown::ShutdownManager;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

use crate::ShutdownReason;
use crate::clients::{ClientManager, is_valid_pin};

fn socket_path() -> Result<PathBuf, String> {
	dirs::runtime_dir()
		.map(|dir| dir.join("lumen.sock"))
		.ok_or_else(|| "XDG_RUNTIME_DIR is not set".to_string())
}

/// Take PINs from `lumen pair` until lumen shuts down.
pub fn serve(client_manager: ClientManager, shutdown: ShutdownManager<ShutdownReason>) -> Result<(), String> {
	let path = socket_path()?;
	// A socket left by an earlier run.
	let _ = std::fs::remove_file(&path);
	let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
	std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
		.map_err(|e| format!("{}: {e}", path.display()))?;
	tokio::spawn(async move {
		while let Ok(Ok((stream, _))) = shutdown.wrap_cancel(listener.accept()).await {
			let (reader, mut writer) = stream.into_split();
			let mut pin = String::new();
			let _ = BufReader::new(reader.take(16)).read_line(&mut pin).await;
			let reply = submit(&client_manager, pin.trim());
			let _ = writer.write_all(reply.as_bytes()).await;
		}
		let _ = std::fs::remove_file(&path);
	});
	Ok(())
}

/// Give `pin` to the device waiting to pair (there is one at most), and say where it is.
fn submit(client_manager: &ClientManager, pin: &str) -> String {
	if !is_valid_pin(pin) {
		return "The PIN must be the 4 digits that Moonlight shows.\n".to_string();
	}
	match client_manager.register_pin(pin) {
		Ok(ip) => format!("ok {ip}\n"),
		Err(e) => format!("{e}\n"),
	}
}

/// `lumen pair <PIN>`.
pub fn send(pin: &str) -> ExitCode {
	let result = socket_path().and_then(|path| {
		let mut stream = std::os::unix::net::UnixStream::connect(&path)
			.map_err(|e| format!("Is lumen running? {}: {e}", path.display()))?;
		stream
			.write_all(format!("{pin}\n").as_bytes())
			.map_err(|e| e.to_string())?;
		let mut reply = String::new();
		stream.read_to_string(&mut reply).map_err(|e| e.to_string())?;
		Ok(reply)
	});
	match result {
		Ok(reply) if reply.starts_with("ok ") => {
			println!("PIN sent to the client at {}. It finishes pairing.", reply[3..].trim());
			ExitCode::SUCCESS
		},
		Ok(reply) => {
			eprint!("{reply}");
			ExitCode::FAILURE
		},
		Err(e) => {
			eprintln!("{e}");
			ExitCode::FAILURE
		},
	}
}
