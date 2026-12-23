//! Initial trust comes from the local Tailscale daemon, never the remote application.
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use serde_json::Value;
use socket2::{Domain, Socket, Type};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{process::Command, time::timeout};

use super::check_path;

const DENY: ErrorKind = ErrorKind::PermissionDenied;
pub const PORT: u16 = 50011;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
	pub name: String,
	pub os: String,
	pub id: String,
	pub ip: IpAddr,
	pub local: IpAddr,
	owner: u64,
	self_id: String,
	dns: String,
}

impl Device {
	pub fn can_host(&self) -> bool {
		matches!(self.os.as_str(), "linux" | "macOS")
	}

	pub fn token(&self) -> String {
		format!("{}/{}/{}", self.name, self.id, self.ip)
	}

	pub fn matches(&self, key: &str, saved: bool) -> bool {
		if !saved {
			return key == self.token();
		}
		// A rename need not break a pinned connection. Keep both the saved node and IP.
		if let Some((_, target)) = key.split_once('/') {
			return target
				.split_once('/')
				.is_some_and(|(id, ip)| id == self.id && ip.parse() == Ok(self.ip));
		}
		key.parse() == Ok(self.ip)
			|| [&self.name, &self.dns]
				.iter()
				.any(|s| s.eq_ignore_ascii_case(key.trim_end_matches('.')))
	}
}

pub struct Network {
	pub local: Vec<IpAddr>,
	pub peers: Vec<Device>,
}

async fn query(args: &[&str]) -> io::Result<Value> {
	#[cfg(target_os = "macos")]
	let cli = [
		"/Applications/Tailscale.app/Contents/MacOS/Tailscale",
		"/opt/homebrew/bin/tailscale",
		"/usr/local/bin/tailscale",
	]
	.into_iter()
	.find(|p| std::path::Path::new(p).is_file())
	.ok_or(ErrorKind::NotFound)?;
	#[cfg(not(target_os = "macos"))]
	let cli = "/usr/bin/tailscale";
	let out = timeout(
		Duration::from_secs(3),
		Command::new(cli)
			.env("TAILSCALE_BE_CLI", "1")
			.args(args)
			.kill_on_drop(true)
			.output(),
	)
	.await??;
	if !out.status.success() {
		return Err(DENY.into());
	}
	Ok(serde_json::from_slice(&out.stdout)?)
}

fn personal(p: &Value) -> bool {
	let expiry = &p["KeyExpiry"];
	(p["Tags"].is_null() || p["Tags"].as_array().is_some_and(Vec::is_empty))
		&& ["Expired", "ShareeNode", "Shared"]
			.iter()
			.all(|k| p[k].is_null() || p[k] == false)
		&& (p["Sharer"].is_null() || p["Sharer"] == 0)
		&& (expiry.is_null()
			|| expiry == "0001-01-01T00:00:00Z"
			|| expiry
				.as_str()
				.and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
				.is_some_and(|t| t > OffsetDateTime::now_utc()))
}

fn addresses(node: &Value) -> impl Iterator<Item = IpAddr> + '_ {
	node["TailscaleIPs"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|v| v.as_str()?.parse::<IpAddr>().ok())
		.filter(|ip| !ip.is_loopback() && check_path(*ip, *ip).is_ok())
}

fn node_id(node: &Value) -> Option<&str> {
	node["ID"]
		.as_str()
		.filter(|id| (1..=96).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric()))
}

fn tunnel(name: &str) -> bool {
	if cfg!(target_os = "macos") {
		name.starts_with("utun")
	} else {
		name == "tailscale0"
	}
}

impl Network {
	pub async fn read() -> io::Result<Self> {
		let status = query(&["status", "--json"]).await?;
		let interfaces = if_addrs::get_if_addrs()?;
		Self::parse(&status, interfaces.iter().map(|i| (i.name.as_str(), i.ip()))).ok_or(DENY.into())
	}

	fn parse<'a>(data: &Value, interfaces: impl IntoIterator<Item = (&'a str, IpAddr)> + Clone) -> Option<Self> {
		let me = &data["Self"];
		let owner = me["UserID"].as_u64().filter(|id| *id != 0)?;
		let self_id = node_id(me)?;
		// Control-plane reachability can change while the direct tunnel still works.
		let local: Vec<_> = addresses(me)
			.filter(|ip| {
				interfaces
					.clone()
					.into_iter()
					.any(|(name, addr)| tunnel(name) && addr == *ip)
			})
			.collect();
		if data["BackendState"] != "Running" || !personal(me) || local.is_empty() {
			return None;
		}
		let mut peers = vec![];
		for p in data["Peer"].as_object()?.values() {
			let Some(id) = node_id(p) else { continue };
			if id == self_id || p["UserID"] != owner || p["Online"] != true || p["InNetworkMap"] != true || !personal(p)
			{
				continue;
			}
			let Some(dns) = p["DNSName"].as_str().map(|s| s.trim_end_matches('.')) else {
				continue;
			};
			let name = dns.split('.').next()?;
			if !(1..=63).contains(&name.len())
				|| !name
					.bytes()
					.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
			{
				continue;
			}
			for ip in addresses(p) {
				let Some(&source) = local.iter().find(|a| a.is_ipv4() == ip.is_ipv4()) else {
					continue;
				};
				if !local.contains(&ip) {
					peers.push(Device {
						os: p["OS"].as_str().unwrap_or_default().into(),
						name: name.into(),
						id: id.into(),
						ip,
						local: source,
						owner,
						self_id: self_id.into(),
						dns: dns.into(),
					});
				}
			}
		}
		Some(Self { local, peers })
	}
}

fn attributed(peer: &Device, who: &Value) -> bool {
	let node = &who["Node"];
	let cidr = format!("{}/{}", peer.ip, if peer.ip.is_ipv4() { 32 } else { 128 });
	personal(node)
		&& node["StableID"] == peer.id
		&& node["User"] == peer.owner
		&& who["UserProfile"]["ID"] == peer.owner
		&& node["Name"]
			.as_str()
			.is_some_and(|name| name.trim_end_matches('.') == peer.dns)
		&& node["Addresses"]
			.as_array()
			.is_some_and(|list| list.iter().any(|addr| addr == &cidr))
}

/// Use the socket's actual tuple. WhoIs may otherwise identify a subnet router.
pub async fn identify(local: IpAddr, remote: SocketAddr, protocol: &str) -> io::Result<Device> {
	check_path(local, remote.ip())?;
	let tuple = remote.to_string();
	let args = ["whois", "--json", "--proto", protocol, &tuple];
	let (view, who) = tokio::try_join!(Network::read(), query(&args))?;
	let mut matches = view
		.peers
		.into_iter()
		.filter(|p| p.local == local && p.ip == remote.ip());
	let peer = matches.next().ok_or(DENY)?;
	if matches.next().is_some() || !attributed(&peer, &who) {
		return Err(DENY.into());
	}
	Ok(peer)
}

#[cfg(any(target_os = "android", test))]
tokio::task_local! { static VPN: Box<dyn Fn(i32, i32) -> bool>; }

/// Scope the selected Android Network to this operation. A missing scope fails closed.
#[cfg(any(target_os = "android", test))]
pub async fn with_vpn<T>(bind: impl Fn(i32, i32) -> bool + 'static, f: impl Future<Output = T>) -> T {
	VPN.scope(Box::new(bind), f).await
}

#[cfg(any(target_os = "android", test))]
fn bind_vpn(socket: &Socket, kind: Type) -> io::Result<()> {
	use std::os::fd::AsRawFd;
	let protocol = if kind == Type::STREAM { 6 } else { 17 };
	if VPN.try_with(|bind| bind(socket.as_raw_fd(), protocol)) != Ok(true) {
		return Err(ErrorKind::NetworkUnreachable.into());
	}
	Ok(())
}

#[cfg(not(target_os = "android"))]
pub fn interface(ip: IpAddr) -> io::Result<std::num::NonZeroU32> {
	let mut matches = if_addrs::get_if_addrs()?.into_iter().filter(|i| i.ip() == ip);
	matches
		.next()
		.filter(|i| tunnel(&i.name) && matches.next().is_none())
		.and_then(|i| i.index)
		.and_then(std::num::NonZeroU32::new)
		.ok_or_else(|| ErrorKind::AddrNotAvailable.into())
}

/// Bind the exact local address. On macOS, IP_BOUND_IF scopes IPv4 egress.
/// Do not rely on it to filter incoming packets.
pub(crate) fn socket(local: SocketAddr, kind: Type) -> io::Result<Socket> {
	let socket = Socket::new(Domain::for_address(local), kind, None)?;
	#[cfg(any(target_os = "android", test))]
	if cfg!(target_os = "android") || VPN.try_with(|_| ()).is_ok() {
		bind_vpn(&socket, kind)?;
	}
	#[cfg(not(target_os = "android"))]
	if !local.ip().is_loopback() {
		#[cfg(target_os = "linux")]
		socket.bind_device(Some(b"tailscale0"))?;
		#[cfg(target_os = "macos")]
		{
			let idx = interface(local.ip())?;
			if local.is_ipv4() {
				socket.bind_device_by_index_v4(Some(idx))?
			} else {
				socket.bind_device_by_index_v6(Some(idx))?
			}
		}
	}
	if kind == Type::STREAM && local.port() != 0 {
		socket.set_reuse_address(true)?;
	}
	socket.set_nonblocking(true)?;
	socket.bind(&local.into())?;
	Ok(socket)
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[tokio::test(flavor = "current_thread")]
	async fn android_requires_the_selected_network_before_tcp_or_udp() {
		use std::os::fd::AsRawFd;
		for (ty, protocol) in [(Type::STREAM, 6), (Type::DGRAM, 17)] {
			let socket = Socket::new(Domain::IPV4, ty, None).unwrap();
			let fd = socket.as_raw_fd();
			let denied = || assert_eq!(bind_vpn(&socket, ty).unwrap_err().kind(), ErrorKind::NetworkUnreachable);
			denied();
			let selected = move |actual, transport| (actual, transport) == (fd, protocol);
			with_vpn(selected, async {
				bind_vpn(&socket, ty).unwrap();
				with_vpn(|_, _| false, async {
					denied();
					let local = ([127, 0, 0, 1], 0).into();
					let error = super::socket(local, ty).unwrap_err();
					assert_eq!(error.kind(), ErrorKind::NetworkUnreachable);
				})
				.await;
				tokio::task::yield_now().await;
				bind_vpn(&socket, ty).unwrap();
			})
			.await;
			denied();
			assert!(socket.peer_addr().is_err());
			assert_eq!(socket.local_addr().unwrap().as_socket().unwrap().port(), 0);
		}
	}

	#[test]
	fn only_a_personal_peer_with_matching_live_attribution_is_eligible() {
		let status = json!({"BackendState":"Running","Self":{"ID":"me","UserID":42,"Online":true,"TailscaleIPs":["100.64.0.1"]},
			"Peer":{"key":{"ID":"other","UserID":42,"DNSName":"studio.example.","InNetworkMap":true,
			"OS":"linux","Online":true,"TailscaleIPs":["100.64.0.2"]}}});
		let name = if cfg!(target_os = "macos") {
			"utun5"
		} else {
			"tailscale0"
		};
		let ip = "100.64.0.1".parse().unwrap();
		let parse = |data: &Value| Network::parse(data, [(name, ip)]);
		let view = parse(&status).unwrap();
		let mut offline = status.clone();
		offline["Self"]["Online"] = json!(false);
		assert_eq!(parse(&offline).unwrap().peers, view.peers);
		assert!(Network::parse(&offline, []).is_none());
		assert!(Network::parse(&offline, [("eth0", ip), (name, "100.64.0.2".parse().unwrap())]).is_none());
		for field in ["TailscaleIPs", "ID", "UserID"] {
			let mut incomplete = offline.clone();
			incomplete["Self"][field] = Value::Null;
			assert!(parse(&incomplete).is_none());
		}
		offline["BackendState"] = json!("Stopped");
		assert!(parse(&offline).is_none());
		let peer = &view.peers[0];
		assert!(peer.can_host() && peer.os == "linux");
		for os in ["macOS", "android", "iOS", "windows", "other", ""] {
			let mut data = status.clone();
			data["Peer"]["key"]["OS"] = if os.is_empty() { Value::Null } else { json!(os) };
			let other = &parse(&data).unwrap().peers[0];
			assert_eq!(other.os, os);
			assert_eq!(other.can_host(), os == "macOS");
			assert_ne!(other, peer);
		}
		assert!(peer.matches("studio/other/100.64.0.2", false));
		assert!(peer.matches("old/other/100.64.0.2", true));
		assert!(!peer.matches("old/other/100.64.0.2", false));
		assert!(!peer.matches("studio/different/100.64.0.2", true));
		assert!(!peer.matches("studio/other/100.64.0.3", true));
		assert!(peer.matches("studio.example", true));
		assert!(!peer.matches("studio", false));
		for (key, value) in [
			("UserID", json!(41)),
			("UserID", Value::Null),
			("ID", json!("me")),
			("Tags", json!(["tag:server"])),
			("Online", json!(false)),
			("Shared", json!(true)),
			("DNSName", json!("<name>.example")),
			("TailscaleIPs", json!(["100.64.0.1", "127.0.0.1", "192.0.2.1"])),
			("KeyExpiry", json!("2020-01-01T00:00:00Z")),
		] {
			let mut bad = status.clone();
			bad["Peer"]["key"][key] = value;
			assert!(parse(&bad).unwrap().peers.is_empty(), "{key}");
		}
		let mut tagged = status;
		tagged["Self"]["Tags"] = json!(["tag:server"]);
		assert!(parse(&tagged).is_none());
		let who = json!({"Node":{"StableID":"other","Name":"studio.example.","User":42,"Addresses":["100.64.0.2/32"]},"UserProfile":{"ID":42}});
		assert!(attributed(peer, &who));
		for (key, value) in [
			("User", json!(13)),
			("StableID", json!("reassigned")),
			("Tags", json!(["tag:other"])),
			("ShareeNode", json!(true)),
			("Expired", json!(true)),
			("Addresses", json!(["100.64.0.0/10"])),
		] {
			let mut bad = who.clone();
			bad["Node"][key] = value;
			assert!(!attributed(peer, &bad), "{key}");
		}
	}
}
