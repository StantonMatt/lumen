use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use lumen_protocol::{Identity, Listener};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
	pub ip: IpAddr,
	pub node: String,
	#[cfg(not(target_os = "linux"))]
	pub name: String,
	pub certificate: Vec<u8>,
}
#[derive(Clone, serde::Deserialize, serde::Serialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
	pub devices: Vec<Grant>,
}

impl Pin {
	pub fn validate(&self) -> io::Result<()> {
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

	pub fn revoke(&mut self, id: &[u8]) -> io::Result<()> {
		if id == b"--all" || id.is_empty() && self.devices.len() == 1 {
			self.devices.clear();
		} else {
			let index = self.devices.iter().position(|g| g.node.as_bytes() == id);
			self.devices.remove(index.ok_or(ErrorKind::InvalidInput)?);
		}
		Ok(())
	}
}

/// A Deny pauses new prompts from that device for one minute.
#[derive(Default)]
pub(crate) struct Denials(HashMap<IpAddr, Instant>);

impl Denials {
	pub fn record(&mut self, ip: IpAddr) {
		let now = Instant::now();
		self.0.retain(|_, until| *until > now);
		self.0.insert(ip, now + Duration::from_secs(60));
	}

	pub fn paused(&self, ip: IpAddr) -> bool {
		self.0.get(&ip).is_some_and(|until| *until > Instant::now())
	}
}

pub(crate) type Update = (Pin, oneshot::Sender<io::Result<()>>);

pub(crate) async fn accept(listener: &TcpListener) -> Option<(TcpStream, SocketAddr)> {
	match listener.accept().await {
		Ok(accepted) => Some(accepted).filter(|(tcp, _)| lumen_protocol::tailnet::admits(tcp)),
		Err(e) => {
			tracing::warn!("Failed to accept a connection: {e}");
			tokio::time::sleep(Duration::from_millis(100)).await;
			None
		},
	}
}
