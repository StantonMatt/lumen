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
		matches!(self.os.as_str(), "linux" | "macOS" | "android")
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
	#[cfg(target_os = "linux")]
	let direct = service::ask(service::SOCKET, 0, args);
	#[cfg(not(target_os = "linux"))]
	let direct = std::future::ready(Err(ErrorKind::Unsupported.into()));
	either(direct, command(args)).await
}

/// One limit for both, so that a silent service makes a refusal no slower than the command alone.
async fn either(
	direct: impl Future<Output = io::Result<Value>>,
	command: impl Future<Output = io::Result<Value>>,
) -> io::Result<Value> {
	timeout(Duration::from_secs(3), async {
		match direct.await {
			Ok(answer) => Ok(answer),
			Err(_) => command.await,
		}
	})
	.await?
}

/// `tailscale` asks tailscaled over this socket and prints the answer. Starting it takes 8 ms, or 100
/// to 300 on a busy machine. Everything unusual here is an error, and then the command is asked.
#[cfg(target_os = "linux")]
mod service {
	use std::path::Path;

	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::UnixStream,
	};

	use super::*;

	pub const SOCKET: &str = "/run/tailscale/tailscaled.sock";
	/// 31 devices take 38 kB.
	pub const LIMIT: usize = 4 << 20;

	/// `owner` must be the user behind the socket: root, as for the command's file.
	pub async fn ask(socket: impl AsRef<Path>, owner: u32, args: &[&str]) -> io::Result<Value> {
		let path = match args {
			["status", "--json"] => "status".into(),
			["whois", "--json", "--proto", protocol, tuple] => format!("whois?proto={protocol}&addr={tuple}"),
			_ => return Err(ErrorKind::Unsupported.into()),
		};
		timeout(Duration::from_secs(1), async {
			let mut stream = UnixStream::connect(socket).await?;
			if stream.peer_cred()?.uid() != owner {
				return Err(DENY.into());
			}
			let request = format!("GET /localapi/v0/{path} HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n");
			stream.write_all(request.as_bytes()).await?;
			let mut reply = Vec::new();
			stream.take(LIMIT as u64 + 1).read_to_end(&mut reply).await?;
			parse(&reply, path == "status").ok_or(ErrorKind::InvalidData.into())
		})
		.await?
	}

	fn parse(reply: &[u8], status: bool) -> Option<Value> {
		let end = reply.windows(4).position(|w| w == b"\r\n\r\n")?;
		let (head, body) = (
			str::from_utf8(&reply[..end]).ok()?.to_ascii_lowercase(),
			&reply[end + 4..],
		);
		let mut head = head.split("\r\n");
		// Only plain names, or a space or a stray line break could hide a header.
		let plain = |line: &str| {
			line.split_once(':').is_some_and(|(name, value)| {
				name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
					&& !value.contains(['\r', '\n'])
					&& !name.ends_with("-encoding")
					&& (name != "content-length" || value.trim().parse() == Ok(body.len()))
			})
		};
		if reply.len() > LIMIT || head.next()? != "http/1.0 200 ok" || !head.all(plain) {
			return None;
		}
		serde_json::from_slice(body)
			.ok()
			.filter(|answer| complete(answer, status))
	}

	/// The fields we judge by that are always there. Others, such as tags, are left out when empty.
	fn complete(answer: &Value, status: bool) -> bool {
		let has = |node: &Value, fields: &[&str]| fields.iter().all(|f| !node[*f].is_null());
		if !status {
			return has(&answer["Node"], &["StableID", "Name", "User", "Addresses"])
				&& has(&answer["UserProfile"], &["ID"]);
		}
		let device = [
			"ID",
			"UserID",
			"DNSName",
			"OS",
			"TailscaleIPs",
			"Online",
			"InNetworkMap",
		];
		has(answer, &["BackendState"])
			&& has(&answer["Self"], &device)
			&& answer["Peer"]
				.as_object()
				.is_some_and(|peers| peers.values().all(|p| has(p, &device)))
	}
}

async fn command(args: &[&str]) -> io::Result<Value> {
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
	let out = Command::new(cli)
		.env("TAILSCALE_BE_CLI", "1")
		.args(args)
		.kill_on_drop(true)
		.output()
		.await?;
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

#[cfg(any(not(target_os = "android"), test))]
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

/// An app can't ask Tailscale on a phone. The address stands for the device, and only comparing the code proves whose it is.
#[cfg(target_os = "android")]
pub async fn identify(local: IpAddr, remote: SocketAddr, _: &str) -> io::Result<Device> {
	check_path(local, remote.ip())?;
	// Another app on this phone.
	if remote.ip() == local {
		return Err(DENY.into());
	}
	let name = remote.ip().to_string();
	Ok(Device {
		id: name.replace('.', "x"),
		name,
		os: String::new(),
		ip: remote.ip(),
		local,
		owner: 0,
		self_id: String::new(),
		dns: String::new(),
	})
}

/// Use the socket's actual tuple. WhoIs may otherwise identify a subnet router.
#[cfg(not(target_os = "android"))]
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

/// Whether what we send to `peer` goes straight to an address as homes and offices have them, also in another of their
/// networks behind a router. A VPN can have one too, so only a short round trip shows that it's near. No by default.
pub async fn near(peer: IpAddr) -> bool {
	let (Ok(status), Ok(own)) = (query(&["status", "--json"]).await, if_addrs::get_if_addrs()) else {
		return false;
	};
	let own: Vec<_> = own.iter().map(|i| i.ip()).collect();
	at_home(&status, peer, &own)
}

fn at_home(status: &Value, peer: IpAddr, own: &[IpAddr]) -> bool {
	let node = status["Peer"]
		.as_object()
		.and_then(|peers| peers.values().find(|p| addresses(p).any(|ip| ip == peer)));
	// Empty while a relay carries the packets.
	let way = node.and_then(|p| p["CurAddr"].as_str()?.parse::<SocketAddr>().ok());
	way.is_some_and(|way| match way.ip().to_canonical() {
		IpAddr::V4(ip) => ip.is_private(),
		// Each device can have a public one as well, all from the block that the provider gives to the house.
		IpAddr::V6(ip) => {
			let block = |own: &IpAddr| matches!(own, IpAddr::V6(own) if own.segments()[..3] == ip.segments()[..3]);
			ip.is_unique_local() || ip.is_unicast_link_local() || own.iter().any(block)
		},
	})
}

#[cfg(any(target_os = "android", test))]
tokio::task_local! {
	static VPN: Box<dyn Fn(i32, i32) -> bool>;
}

#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
tokio::task_local! {
	static TUNNEL: Tunnel;
}

/// The interface of the tunnel that Android's last callback named, for everything that listens on the phone.
/// Android itself blocks foreign packets for the tunnel's address only most of the time.
#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
#[derive(Clone, Default)]
pub struct Tunnel(std::sync::Arc<std::sync::Mutex<(u32, Option<Socket>)>>);

#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
impl Tunnel {
	/// Tailscale can swap its tunnel under a running session. The open socket follows. Zero shuts everything out.
	pub fn set(&self, index: u32) -> io::Result<()> {
		let mut state = self.0.lock().unwrap();
		state.0 = index;
		state.1.as_ref().map_or(Ok(()), |udp| only(udp, index))
	}

	pub async fn scope<T>(self, f: impl Future<Output = T>) -> T {
		TUNNEL.scope(self, f).await
	}

	// Before bind, so that no packet slips in unchecked.
	fn guard(&self, socket: &Socket, local: SocketAddr, kind: Type) -> io::Result<()> {
		let mut state = self.0.lock().unwrap();
		if state.0 == 0 || !local.is_ipv4() || local.ip().is_unspecified() {
			return Err(ErrorKind::NetworkUnreachable.into());
		}
		if kind == Type::STREAM {
			return arrival::report(socket);
		}
		only(socket, state.0)?;
		state.1 = Some(socket.try_clone()?);
		Ok(())
	}
}

/// The kernel drops every datagram from another interface before the socket, and so QUIC, sees it.
/// A packet without an interface ends the filter with zero, which drops it as well.
#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
fn only(udp: &Socket, index: u32) -> io::Result<()> {
	let op = |code, skip, k| socket2::SockFilter::new(code, 0, skip, k);
	udp.attach_filter(&[
		op(0x20, 0, 0xffff_f008), // load the number of the interface: SKF_AD_OFF + SKF_AD_IFINDEX
		op(0x15, 1, index),       // another one: skip the next line
		op(0x06, 0, u32::MAX),    // keep the packet
		op(0x06, 0, 0),           // drop it
	])
}

/// Newer Android kernels refuse that filter on TCP. They do tell which interface completed the handshake.
#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
mod arrival {
	use std::{io, mem::size_of, os::fd::AsRawFd, ptr};

	const IP_PKTOPTIONS: libc::c_int = 9;

	pub fn report(listener: &impl AsRawFd) -> io::Result<()> {
		let on: libc::c_int = 1;
		let size = size_of::<libc::c_int>() as libc::socklen_t;
		// SAFETY: a readable int of the given size. Accepted connections inherit the option.
		match unsafe {
			libc::setsockopt(
				listener.as_raw_fd(),
				libc::IPPROTO_IP,
				libc::IP_PKTINFO,
				ptr::from_ref(&on).cast(),
				size,
			)
		} {
			0 => Ok(()),
			_ => Err(io::Error::last_os_error()),
		}
	}

	pub fn interface(tcp: &impl AsRawFd) -> Option<u32> {
		let mut buffer = [0u64; 32];
		let mut size = size_of_val(&buffer) as libc::socklen_t;
		// SAFETY: an aligned, writable buffer of the given size, then only the control messages the kernel wrote into it.
		unsafe {
			if libc::getsockopt(
				tcp.as_raw_fd(),
				libc::IPPROTO_IP,
				IP_PKTOPTIONS,
				buffer.as_mut_ptr().cast(),
				&mut size,
			) != 0
			{
				return None;
			}
			let mut message: libc::msghdr = std::mem::zeroed();
			message.msg_control = buffer.as_mut_ptr().cast();
			message.msg_controllen = size as _;
			let mut next = libc::CMSG_FIRSTHDR(&message);
			while let Some(header) = next.as_ref() {
				if (header.cmsg_level, header.cmsg_type) == (libc::IPPROTO_IP, libc::IP_PKTINFO) {
					let info: libc::in_pktinfo = ptr::read_unaligned(libc::CMSG_DATA(header).cast());
					return u32::try_from(info.ipi_ifindex).ok();
				}
				next = libc::CMSG_NXTHDR(&message, header);
			}
			None
		}
	}
}

/// Whether an accepted connection came in on the listener's tunnel. Ask before reading its first byte.
pub fn admits(_tcp: &tokio::net::TcpStream) -> bool {
	#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
	if let Ok(admitted) = TUNNEL.try_with(|t| {
		let wanted = t.0.lock().unwrap().0;
		wanted != 0 && arrival::interface(_tcp) == Some(wanted)
	}) {
		return admitted;
	}
	!cfg!(target_os = "android")
}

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
		// Only listeners choose their port, and nothing listens without its tunnel.
		#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
		if local.port() != 0 {
			TUNNEL
				.try_with(|t| t.guard(&socket, local, kind))
				.unwrap_or(Err(ErrorKind::NetworkUnreachable.into()))?;
		}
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

	#[cfg(target_os = "linux")]
	#[tokio::test(flavor = "current_thread")]
	async fn only_a_plain_complete_answer_from_the_right_user_replaces_the_command() {
		use std::os::unix::fs::MetadataExt;
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		let dir = std::env::temp_dir().join(format!("lumen-service-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let (path, me) = (dir.join("socket"), std::fs::metadata(&dir).unwrap().uid());
		let (status, whois) = (
			["status", "--json"],
			["whois", "--json", "--proto", "udp", "100.64.0.2:5"],
		);
		assert!(service::ask(&path, me, &status).await.is_err(), "no socket");
		let listener = tokio::net::UnixListener::bind(&path).unwrap();
		let node = json!({"ID":"n","UserID":1,"DNSName":"n.","OS":"linux","TailscaleIPs":[],"Online":true,"InNetworkMap":true});
		let good = json!({"BackendState":"Running","Self":node,"Peer":{"k":node}});
		let mut partial = good.clone();
		partial["Peer"]["k"].as_object_mut().unwrap().remove("Online");
		let who = json!({"Node":{"StableID":"n","Name":"n.","User":1,"Addresses":[]},"UserProfile":{"ID":1}});
		let mut nameless = who.clone();
		nameless["Node"].as_object_mut().unwrap().remove("Name");
		let [good, partial, who, nameless] = [good, partial, who, nameless].map(|v| v.to_string());
		let (length, ok) = (
			format!("200 OK\r\nContent-Length: {}", good.len()),
			"200 OK\r\nX-Frame-Options: DENY",
		);
		for (case, args, head, body, used) in [
			("plain", &status[..], ok, good.clone(), true),
			("plain whois", &whois[..], ok, who.clone(), true),
			("its length", &status, &length, good.clone(), true),
			("another length", &status, &length, format!("{good} "), false),
			("another status", &status, "404 Not Found", good.clone(), false),
			(
				"chunks",
				&status,
				"200 OK\r\nTransfer-Encoding: chunked",
				good.clone(),
				false,
			),
			(
				"compressed",
				&status,
				"200 OK\r\nContent-Encoding: gzip",
				good.clone(),
				false,
			),
			(
				"a space in a name",
				&status,
				"200 OK\r\nContent-Encoding : gzip",
				good.clone(),
				false,
			),
			(
				"a stray line break",
				&status,
				"200 OK\r\nX: 1\nContent-Encoding: gzip",
				good.clone(),
				false,
			),
			("no JSON", &status, ok, good[..good.len() - 1].into(), false),
			("two answers", &status, ok, format!("{good}{good}"), false),
			("a field missing", &status, ok, partial, false),
			("a whois field missing", &whois, ok, nameless, false),
			(
				"too large",
				&status,
				ok,
				format!("{good}{}", " ".repeat(service::LIMIT)),
				false,
			),
			("no end of headers", &status, "200 OK", String::new(), false),
		] {
			let reply = match body.as_str() {
				"" => format!("HTTP/1.0 {head}\r\n{good}"),
				_ => format!("HTTP/1.0 {head}\r\n\r\n{body}"),
			};
			let (answer, request) = tokio::join!(service::ask(&path, me, args), async {
				let mut stream = listener.accept().await.unwrap().0;
				let mut request = [0; 256];
				let n = stream.read(&mut request).await.unwrap();
				let _ = stream.write_all(reply.as_bytes()).await;
				String::from_utf8_lossy(&request[..n]).into_owned()
			});
			let asked = if args.len() == 2 {
				"status"
			} else {
				"whois?proto=udp&addr=100.64.0.2:5"
			};
			assert!(
				request.starts_with(&format!("GET /localapi/v0/{asked} HTTP/1.0\r\nHost: ")),
				"{request}"
			);
			assert_eq!(
				answer.ok(),
				used.then(|| serde_json::from_str(&body).unwrap()),
				"{case}"
			);
		}
		assert!(
			service::ask(&path, me + 1, &status).await.is_err(),
			"another user's socket"
		);
		tokio::time::pause();
		let silent = service::ask(&path, me, &status).await.unwrap_err();
		assert_eq!(silent.kind(), ErrorKind::TimedOut);
		std::fs::remove_dir_all(dir).unwrap();
	}

	#[tokio::test(flavor = "current_thread", start_paused = true)]
	async fn the_command_answers_when_the_service_does_not_within_one_limit() {
		let answer = |n: u64, seconds| async move {
			tokio::time::sleep(Duration::from_secs(seconds)).await;
			if n == 0 { Err(DENY.into()) } else { Ok(json!(n)) }
		};
		assert_eq!(either(answer(1, 0), answer(2, 0)).await.unwrap(), 1);
		assert_eq!(either(answer(0, 1), answer(2, 1)).await.unwrap(), 2);
		assert!(either(answer(0, 1), answer(0, 0)).await.is_err());
		let start = tokio::time::Instant::now();
		assert_eq!(
			either(answer(0, 1), answer(2, 9)).await.unwrap_err().kind(),
			ErrorKind::TimedOut
		);
		assert_eq!(start.elapsed(), Duration::from_secs(3));
	}

	#[cfg(target_os = "linux")]
	#[tokio::test(flavor = "current_thread")]
	async fn on_a_phone_a_listener_hears_only_its_tunnel() {
		use tokio::{net::TcpListener, time::timeout};
		let ip = IpAddr::from([127, 0, 0, 1]);
		let lo = if_addrs::get_if_addrs()
			.unwrap()
			.into_iter()
			.find(|i| i.ip() == ip)
			.unwrap()
			.index
			.unwrap();
		let free = |kind| {
			let socket = Socket::new(Domain::IPV4, kind, None).unwrap();
			socket.bind(&SocketAddr::from((ip, 0)).into()).unwrap();
			socket.local_addr().unwrap().as_socket().unwrap()
		};
		let (tcp, udp) = (free(Type::STREAM), free(Type::DGRAM));
		let start = || super::socket(tcp, Type::STREAM).and_then(|t| Ok((t, super::socket(udp, Type::DGRAM)?)));
		let closed = |r: io::Result<_>| assert_eq!(r.map(|_| ()).unwrap_err().kind(), ErrorKind::NetworkUnreachable);
		with_vpn(|_, _| true, async {
			closed(start());
			closed(Tunnel::default().scope(async { start() }).await);
			let tunnel = Tunnel::default();
			let other = lo + 9999;
			tunnel.set(other).unwrap();
			let here = tunnel.clone();
			tunnel
				.scope(async move {
					let v6 = ([0, 0, 0, 0, 0, 0, 0, 1], 9).into();
					assert_eq!(
						super::socket(v6, Type::DGRAM).unwrap_err().kind(),
						ErrorKind::NetworkUnreachable
					);
					let (listener, datagrams) = start().unwrap();
					listener.listen(8).unwrap();
					let listener = TcpListener::from_std(listener.into()).unwrap();
					let datagrams = tokio::net::UdpSocket::from_std(datagrams.into()).unwrap();
					let sender = tokio::net::UdpSocket::bind((ip, 0)).await.unwrap();
					// Shut from the first packet on. Then the same open sockets, while the tunnel changes.
					for (index, open) in [(other, false), (lo, true), (0, false), (lo, true), (other, false)] {
						if index != here.0.lock().unwrap().0 {
							here.set(index).unwrap();
						}
						sender.send_to(b"x", udp).await.unwrap();
						let heard = timeout(Duration::from_millis(200), datagrams.recv(&mut [0; 4])).await;
						assert_eq!(heard.is_ok(), open, "UDP, tunnel {index}");
						let (_client, accepted) = tokio::join!(tokio::net::TcpStream::connect(tcp), listener.accept());
						assert_eq!(super::admits(&accepted.unwrap().0), open, "TCP, tunnel {index}");
					}
				})
				.await;
		})
		.await;
	}

	#[test]
	fn a_viewer_can_be_near_in_any_network_at_home_but_not_through_a_relay_or_the_internet() {
		let ip = |s: &str| s.parse::<IpAddr>().unwrap();
		let own = [
			"192.168.20.154",
			"2001:db8:77:20::9",
			"fe80::9",
			"203.0.113.5",
			"100.64.0.1",
		]
		.map(ip);
		for (way, near) in [
			(json!("192.168.20.31:41641"), true),
			(json!("192.168.10.10:41641"), true), // Behind the router, in the house's other network.
			(json!("10.8.0.3:41641"), true),
			(json!("172.16.0.3:41641"), true), // Perhaps a VPN. The round trip tells.
			(json!("[fd00::2]:41641"), true),
			(json!("[2001:db8:77:10::2]:41641"), true),
			(json!("[::ffff:192.168.10.10]:41641"), true),
			(json!("[2001:db8:78:20::2]:41641"), false),
			(json!("[::ffff:203.0.113.9]:41641"), false),
			(json!("203.0.113.9:41641"), false),
			(json!("100.72.1.9:41641"), false),         // The provider's own network.
			(json!("192.168.10.10:3478:vni:5"), false), // A peer's relay.
			(json!(""), false),                         // Tailscale's relay.
			(Value::Null, false),
		] {
			let peer = |ip: &str, way: &Value| json!({"TailscaleIPs": [ip], "Relay": "abc", "CurAddr": way});
			let status =
				json!({"Peer": {"a": peer("100.64.0.3", &json!("192.168.20.40:1")), "b": peer("100.64.0.2", &way)}});
			assert_eq!(at_home(&status, ip("100.64.0.2"), &own), near, "{way}");
			assert!(!at_home(&status, ip("100.64.0.4"), &own));
		}
		assert!(!at_home(&json!({}), ip("100.64.0.2"), &own));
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
			assert_eq!(other.can_host(), matches!(os, "macOS" | "android"));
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
