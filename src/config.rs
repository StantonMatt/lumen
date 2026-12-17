use std::path::{Path, PathBuf};

use serde::Deserialize;

/// lumen's settings, read from `~/.config/lumen/config.toml`. Every field is optional.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
	/// Name that clients show for this host.
	pub name: String,
	/// Address to listen on. `::` listens on IPv4 and IPv6.
	pub address: String,
	/// Optional additional restriction to one exact Tailscale client address.
	pub native_peer: Option<std::net::IpAddr>,
	/// Total native stream rate ceiling in bits per second (default 20 Mbps).
	pub native_bitrate: usize,
	/// HTTP port. The others follow from it as Moonlight expects: HTTPS -5, video +9,
	/// control +10, audio +11, RTSP +21.
	pub port: u16,
	/// RTSP port, if not `port + 21`. Clients learn it from `/launch`, so any free port works.
	pub rtsp_port: Option<u16>,
	/// Connector name of the monitor to stream, as `kscreen-doctor -o` lists it.
	pub output: String,
	/// Parity packets per frame, as a percentage of its data packets.
	pub fec_percentage: u8,
	/// Offer AES-GCM video encryption to clients that ask for it. Off sends the desktop in the
	/// clear to anyone on the network path.
	pub encrypt_video: bool,
	/// Upper bound for the client's video packet size in bytes; 0 keeps the client's.
	pub max_packet_size: usize,
	/// Inject the client's keyboard and mouse input into KWin.
	pub input: bool,
	/// Stream the default sink's sound.
	pub audio: bool,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			name: "lumen".to_string(),
			address: "0.0.0.0".to_string(),
			native_peer: None,
			native_bitrate: 20_000_000,
			port: 49989,
			rtsp_port: None,
			output: String::new(),
			fec_percentage: 20,
			encrypt_video: true,
			max_packet_size: 0,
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

	pub fn https_port(&self) -> u16 {
		self.port - 5
	}
	pub fn video_port(&self) -> u16 {
		self.port + 9
	}
	pub fn control_port(&self) -> u16 {
		self.port + 10
	}
	pub fn audio_port(&self) -> u16 {
		self.port + 11
	}
	pub fn rtsp_port(&self) -> u16 {
		self.rtsp_port.unwrap_or(self.port + 21)
	}
}

/// Where lumen keeps its certificate and paired clients.
pub fn state_dir() -> Result<PathBuf, ()> {
	dirs::state_dir()
		.map(|dir| dir.join("lumen"))
		.ok_or_else(|| tracing::error!("Failed to find the state directory."))
}
