use std::path::{Path, PathBuf};

use serde::Deserialize;

/// lumen's settings, read from `~/.config/lumen/config.toml`. Every field is optional.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
	/// Tailscale address to listen on, or `0.0.0.0` to pick the desktop's Tailscale address.
	pub address: String,
	/// Optional additional restriction to one exact Tailscale client address.
	pub native_peer: Option<std::net::IpAddr>,
	/// Total native stream rate ceiling in bits per second (default 100 Mbps). Above 20 Mbps, only on a link
	/// that has shown that it carries more.
	pub native_bitrate: usize,
	/// Connector name of the monitor to stream, as `kscreen-doctor -o` lists it.
	pub output: String,
	/// Inject the client's keyboard and mouse input into KWin.
	pub input: bool,
	/// Stream the default sink's sound.
	pub audio: bool,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			address: "0.0.0.0".to_string(),
			native_peer: None,
			native_bitrate: 100_000_000,
			output: String::new(),
			input: true,
			audio: true,
		}
	}
}

impl Config {
	/// The configuration at `path`, or the defaults if it doesn't exist.
	pub fn load(path: &Path) -> Result<Self, String> {
		match std::fs::read_to_string(path) {
			Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
			Err(e) => Err(format!("{}: {e}", path.display())),
		}
	}
}

/// Where lumen keeps its identity and paired client.
pub fn state_dir() -> Result<PathBuf, ()> {
	dirs::state_dir()
		.map(|dir| dir.join("lumen"))
		.ok_or_else(|| tracing::error!("Failed to find the state directory."))
}
