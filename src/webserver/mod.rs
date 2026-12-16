use std::{
	collections::HashMap,
	convert::Infallible,
	net::{IpAddr, SocketAddr, ToSocketAddrs},
	path::PathBuf,
	sync::{Arc, Mutex},
	time::Duration,
};

use async_shutdown::ShutdownManager;
use http_body_util::Full;
use hyper::{
	Method, Request, Response, StatusCode,
	body::Bytes,
	header::{self, HeaderValue},
	service::service_fn,
};
use hyper_util::rt::tokio::TokioIo;
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;

use crate::{
	ShutdownReason,
	clients::ClientManager,
	config::Config,
	session::{SessionContext, SessionKeyData, manager::SessionManager},
	tls::TlsAcceptor,
};

use self::pairing::handle_pair_request;

mod pairing;

/// The one application lumen offers: the desktop.
const DESKTOP_ID: i32 = 1;

/// The codecs lumen offers (`SCM_H264 | SCM_HEVC`), 8-bit 4:2:0 only.
const SERVER_CODEC_MODE_SUPPORT: u32 = 0x0001 | 0x0100;

// The negative fourth value is to indicate that we are following the protocol introduced with Sunshine.
const SERVERINFO_APP_VERSION: &str = "7.1.431.-1";
const SERVERINFO_GFE_VERSION: &str = "3.23.0.74";

#[derive(Clone)]
pub struct Webserver {
	config: Arc<Config>,
	unique_id: String,
	client_manager: ClientManager,
	session_manager: SessionManager,
	server_certs: String,
	shutdown: ShutdownManager<ShutdownReason>,
	/// The streamed output's width, height and refresh rate, read at startup and at each
	/// `/launch`, so that unauthenticated `/serverinfo` requests never reach KWin.
	output_mode: Arc<Mutex<Option<(u32, u32, u32)>>>,
}

impl Webserver {
	#[allow(clippy::result_unit_err)]
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		config: Arc<Config>,
		unique_id: String,
		// Passing certificate content as string.
		server_certs: String,
		(certificate, private_key): (PathBuf, PathBuf),
		client_manager: ClientManager,
		session_manager: SessionManager,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, ()> {
		let server = Self {
			config,
			unique_id,
			client_manager,
			session_manager,
			server_certs,
			shutdown: shutdown.clone(),
			output_mode: Default::default(),
		};
		server.set_output_mode(crate::capture::output_mode(&server.config.output));
		let address = server.config.address.clone();
		let limit = ConnectionLimit::default();

		// Run HTTP webserver.
		let http_address = (address.as_str(), server.config.port)
			.to_socket_addrs()
			.map_err(|e| {
				tracing::error!(
					"Failed to resolve address '{}' port {}: {e}",
					address,
					server.config.port
				)
			})?
			.next()
			.ok_or_else(|| tracing::error!("Failed to resolve address '{}' port {}", address, server.config.port))?;

		tokio::spawn({
			let server = server.clone();
			let shutdown = shutdown.clone();
			let limit = limit.clone();

			async move {
				let server = server.clone();
				let _ = shutdown
					.wrap_cancel(
						shutdown.wrap_trigger_shutdown(ShutdownReason::HttpShutdown, async move {
							let listener = bind_listener(http_address)
								.map_err(|e| tracing::error!("Failed to bind to address {http_address}: {e}"))?;

							tracing::debug!("HTTP server listening for connections on {http_address}");
							loop {
								let Some((connection, peer)) = accept(&listener).await else {
									continue;
								};
								let Some(slot) = limit.take(peer.ip()) else {
									continue;
								};
								tracing::trace!("Accepted connection from {peer}.");

								let address = connection.local_addr().ok().map(unmap_v4_mapped);

								let io = TokioIo::new(connection);

								tokio::spawn({
									let server = server.clone();
									let shutdown = server.shutdown.clone();
									async move {
										let _slot = slot;
										let _ = shutdown
											.wrap_cancel(async move {
												let _ = http1()
													.serve_connection(
														io,
														service_fn(|request| {
															server.serve(request, address, peer.ip(), false, None)
														}),
													)
													.await;
											})
											.await;
									}
								});
							}

							// Is there another way to define the return type of this function?
							#[allow(unreachable_code)]
							Ok::<(), ()>(())
						}),
					)
					.await;

				tracing::debug!("HTTP server shutting down.");
			}
		});

		// Run HTTPS webserver.
		let https_address = (address.as_str(), server.config.https_port())
			.to_socket_addrs()
			.map_err(|e| {
				tracing::error!(
					"Failed to resolve address '{}' port {}: {e}",
					address,
					server.config.https_port()
				)
			})?
			.next()
			.ok_or_else(|| {
				tracing::error!(
					"Failed to resolve address '{}' port {}",
					address,
					server.config.https_port()
				)
			})?;

		tokio::spawn({
			let server = server.clone();
			async move {
				let _ = shutdown
					.wrap_cancel(
						shutdown.wrap_trigger_shutdown(ShutdownReason::HttpsShutdown, async move {
							let listener = bind_listener(https_address)
								.map_err(|e| tracing::error!("Failed to bind to address '{:?}': {e}", https_address))?;
							let acceptor = Arc::new(TlsAcceptor::from_config(certificate, private_key)?);

							tracing::debug!("HTTPS server listening for connections on {https_address}");
							loop {
								let Some((connection, peer)) = accept(&listener).await else {
									continue;
								};
								let Some(slot) = limit.take(peer.ip()) else {
									continue;
								};
								tracing::trace!("Accepted TLS connection from {peer}.");

								// Handshake in the connection's own task, so one stalled client can't block the listener.
								tokio::spawn({
									let server = server.clone();
									let shutdown = server.shutdown.clone();
									let acceptor = acceptor.clone();
									async move {
										let _slot = slot;
										let address = connection.local_addr().ok().map(unmap_v4_mapped);

										let connection = match tokio::time::timeout(
											std::time::Duration::from_secs(10),
											acceptor.accept(connection),
										)
										.await
										{
											Ok(Ok(connection)) => connection,
											Ok(Err(())) => return,
											Err(_) => {
												tracing::debug!("TLS handshake timed out.");
												return;
											},
										};

										// Extract peer certificate fingerprint from TLS connection for mTLS verification.
										let peer_cert_fingerprint = connection
											.get_ref()
											.1
											.peer_certificates()
											.and_then(|certs| certs.first())
											.map(|cert| hex::encode(Sha256::digest(cert.as_ref())));

										let io = TokioIo::new(connection);

										let _ = shutdown
											.wrap_cancel(async move {
												let _ = http1()
													.serve_connection(
														io,
														service_fn(|request| {
															server.serve(
																request,
																address,
																peer.ip(),
																true,
																peer_cert_fingerprint.clone(),
															)
														}),
													)
													.await;
											})
											.await;
									}
								});
							}

							// Is there another way to define the return type of this function?
							#[allow(unreachable_code)]
							Ok::<(), ()>(())
						}),
					)
					.await;

				tracing::debug!("HTTPS server shutting down.");
			}
		});

		Ok(server)
	}

	async fn serve(
		&self,
		request: Request<hyper::body::Incoming>,
		local_address: Option<SocketAddr>,
		peer: IpAddr,
		https: bool,
		peer_cert_fingerprint: Option<String>,
	) -> Result<Response<Full<Bytes>>, Infallible> {
		let peer = peer.to_canonical();
		let params = request
			.uri()
			.query()
			.map(|v| url::form_urlencoded::parse(v.as_bytes()).into_owned().collect())
			.unwrap_or_default();

		tracing::debug!("Received {} request for {}.", request.method(), request.uri().path());

		let paired_only = matches!(
			request.uri().path(),
			"/applist" | "/appasset" | "/launch" | "/resume" | "/cancel"
		);
		if paired_only {
			if !https {
				return Ok(not_found());
			}
			if let Some(response) = self.verify_paired_client(&peer_cert_fingerprint) {
				return Ok(response);
			}
		}
		let response = match (request.method(), request.uri().path()) {
			(&Method::GET, "/serverinfo") => self.server_info(local_address, https, &peer_cert_fingerprint),
			(&Method::GET, "/pair") => {
				handle_pair_request(params, peer, &self.server_certs, &self.client_manager, &self.shutdown).await
			},
			(&Method::GET, "/unpair") => self.unpair(params).await,
			(&Method::GET, "/applist") => self.app_list(),
			(&Method::GET, "/launch") => self.launch(params, local_address, peer).await,
			(&Method::GET, "/resume") => xml_error(503, "lumen cannot resume a session. Quit it and start again."),
			(&Method::GET, "/cancel") => self.cancel().await,
			(method, uri) => {
				tracing::debug!("Unhandled {method} request with URI '{uri}'");
				not_found()
			},
		};

		Ok(response)
	}

	fn app_list(&self) -> Response<Full<Bytes>> {
		let response = format!(
			"<root status_code=\"200\"><App><IsHdrSupported>0</IsHdrSupported><AppTitle>Desktop</AppTitle><ID>{DESKTOP_ID}</ID></App></root>"
		);
		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	fn server_info(
		&self,
		local_address: Option<SocketAddr>,
		https: bool,
		peer_cert_fingerprint: &Option<String>,
	) -> Response<Full<Bytes>> {
		let session_context = self.session_manager.context();

		// Only HTTPS carries the client certificate, which is what pairing
		// registers. The `uniqueid` parameter is not unique: Moonlight clients
		// share a default one, so keying on it reports a new device as paired.
		let paired = match peer_cert_fingerprint {
			Some(fingerprint) if https && self.client_manager.is_cert_paired(fingerprint).unwrap_or(false) => "1",
			_ => "0",
		};

		let local_ip = local_address.map(|addr| addr.ip().to_string()).unwrap_or_default();

		// TODO: Check the use of some of these values, we leave most of them blank and Moonlight doesn't care.
		let mut response = "<root status_code=\"200\">".to_string();
		response += &format!("<hostname>{}</hostname>", escape_xml(&self.config.name));
		response += &format!("<appversion>{}</appversion>", SERVERINFO_APP_VERSION);
		response += &format!("<GfeVersion>{}</GfeVersion>", SERVERINFO_GFE_VERSION);
		response += &format!("<uniqueid>{}</uniqueid>", self.unique_id);
		response += &format!("<HttpsPort>{}</HttpsPort>", self.config.https_port());
		response += &format!("<ExternalPort>{}</ExternalPort>", self.config.port);
		response += "<mac>00:00:00:00:00:00</mac>";
		response += "<MaxLumaPixelsHEVC>1869449984</MaxLumaPixelsHEVC>"; // TODO: Check if HEVC is supported, set this to 0 if it is not.
		response += &format!("<LocalIP>{}</LocalIP>", escape_xml(local_ip));
		response += &format!("<ServerCodecModeSupport>{SERVER_CODEC_MODE_SUPPORT}</ServerCodecModeSupport>");
		// The streamed output's mode, the only one lumen streams.
		if let Some((width, height, refresh)) = *self.output_mode.lock().unwrap_or_else(|e| e.into_inner()) {
			response += &format!(
				"<SupportedDisplayMode><DisplayMode><Width>{width}</Width><Height>{height}</Height><RefreshRate>{refresh}</RefreshRate></DisplayMode></SupportedDisplayMode>"
			);
		}
		response += &format!("<PairStatus>{paired}</PairStatus>");
		response += &format!(
			"<currentgame>{}</currentgame>",
			session_context.as_ref().map(|s| s.application_id).unwrap_or(0)
		);
		response += &format!(
			"<state>{}</state>",
			session_context
				.map(|_| "SUNSHINE_SERVER_BUSY")
				.unwrap_or("SUNSHINE_SERVER_FREE")
		);
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	async fn unpair(&self, _params: HashMap<String, String>) -> Response<Full<Bytes>> {
		let xml = r#"<root status_code="200"/>"#;
		let mut response = Response::new(Full::new(Bytes::from(xml)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	async fn launch(
		&self,
		mut params: HashMap<String, String>,
		local_address: Option<SocketAddr>,
		client_ip: IpAddr,
	) -> Response<Full<Bytes>> {
		let application_id = match params.remove("appid") {
			Some(application_id) => application_id,
			None => {
				let message = format!("Expected 'appid' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let application_id: i32 = match application_id.parse() {
			Ok(application_id) => application_id,
			Err(e) => {
				let message = format!("Failed to parse application ID: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let mode = match params.remove("mode") {
			Some(mode) => mode,
			None => {
				let message = format!("Expected 'mode' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let mode_parts: Vec<&str> = mode.split('x').collect();
		if mode_parts.len() != 3 {
			let message = format!("Expected mode in format WxHxR, but got '{mode}'.");
			tracing::warn!("{message}");
			return xml_error(400, &message);
		}
		let width: u32 = match mode_parts[0].parse() {
			Ok(width) => width,
			Err(e) => {
				let message = format!("Failed to parse width: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let height: u32 = match mode_parts[1].parse() {
			Ok(height) => height,
			Err(e) => {
				let message = format!("Failed to parse height: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let refresh_rate: u32 = match mode_parts[2].parse() {
			Ok(refresh_rate) => refresh_rate,
			Err(e) => {
				let message = format!("Failed to parse refresh rate: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let remote_input_key = match params.remove("rikey") {
			Some(remote_input_key) => remote_input_key,
			None => {
				let message = format!("Expected 'rikey' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let remote_input_key = match hex::decode(remote_input_key) {
			Ok(remote_input_key) if remote_input_key.len() == 16 => remote_input_key,
			Ok(remote_input_key) => {
				let message = format!("Expected a 16-byte 'rikey', got {} bytes.", remote_input_key.len());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
			Err(e) => {
				let message = format!("Failed to decode remote input key: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let remote_input_key_id: String = match params.remove("rikeyid") {
			Some(remote_input_key_id) => remote_input_key_id,
			None => {
				let message = format!("Expected 'rikey_id' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let remote_input_key_id: i64 = match remote_input_key_id.parse() {
			Ok(remote_input_key_id) => remote_input_key_id,
			Err(e) => {
				let message =
					format!("Couldn't parse 'rikey_id' in launch request, got '{remote_input_key_id}' with error: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		if application_id != DESKTOP_ID {
			return xml_error(400, &format!("There is no application with ID {application_id}."));
		}
		// lumen cannot scale yet: the client must ask for the output's size.
		let output = self.config.output.clone();
		let mode = tokio::task::spawn_blocking(move || crate::capture::output_mode(&output)).await;
		if let Ok(mode) = &mode {
			self.set_output_mode(mode.clone());
		}
		match mode {
			Ok(Ok((w, h, _))) if (w, h) == (width, height) => {},
			Ok(Ok((w, h, _))) => {
				let message = format!(
					"Set the client's resolution to {w}x{h}, the size of {}.",
					self.config.output
				);
				tracing::warn!("{message} It asked for {width}x{height}.");
				return xml_error(400, &message);
			},
			Ok(Err(e)) => return xml_error(503, &e),
			Err(e) => return xml_error(503, &e.to_string()),
		}
		tracing::info!("Client at {client_ip} launched the desktop at {width}x{height}@{refresh_rate}.");

		if let Err(message) = self
			.session_manager
			.launch(SessionContext {
				application_id,
				keys: SessionKeyData {
					remote_input_key,
					remote_input_key_id,
				},
				client_ip,
			})
			.await
		{
			tracing::warn!("{message}");
			return xml_error(503, &message);
		}

		let mut response = "<root status_code=\"200\">".to_string();
		response += "<gamesession>1</gamesession>";
		if let Some(addr) = local_address {
			response += &format!(
				"<sessionUrl0>rtsp://{}:{}</sessionUrl0>",
				rtsp_host(addr.ip()),
				self.config.rtsp_port()
			);
		}
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));

		response
	}

	async fn cancel(&self) -> Response<Full<Bytes>> {
		self.session_manager.stop().await;

		let mut response = "<root status_code=\"200\">".to_string();
		response += "<cancel>1</cancel>";
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	fn set_output_mode(&self, mode: Result<(u32, u32, u32), String>) {
		if let Err(e) = &mode {
			tracing::warn!("Failed to read the mode of {}: {e}", self.config.output);
		}
		*self.output_mode.lock().unwrap_or_else(|e| e.into_inner()) = mode.ok();
	}

	/// Verify that the connecting client has presented a TLS certificate
	/// that belongs to a paired client. Returns `None` if authorized,
	/// or `Some(response)` with a 401 response if not.
	fn verify_paired_client(&self, peer_cert_fingerprint: &Option<String>) -> Option<Response<Full<Bytes>>> {
		match peer_cert_fingerprint {
			Some(fingerprint) => match self.client_manager.is_cert_paired(fingerprint) {
				Ok(true) => None,
				Ok(false) => {
					tracing::warn!("Client certificate not recognized (fingerprint: {fingerprint})");
					Some(unauthorized("Client certificate is not from a paired client."))
				},
				Err(()) => Some(bad_request("Failed to verify client certificate.".to_string())),
			},
			None => {
				tracing::warn!("No client certificate provided for protected endpoint.");
				Some(unauthorized("No client certificate provided."))
			},
		}
	}
}

/// Open HTTP and HTTPS connections, per peer, so one device holding sockets open can't use up
/// lumen's file descriptors.
#[derive(Clone, Default)]
struct ConnectionLimit(Arc<Mutex<HashMap<IpAddr, usize>>>);

/// One open connection; dropping it frees its place.
struct ConnectionSlot {
	limit: ConnectionLimit,
	ip: IpAddr,
}

const MAX_CONNECTIONS_PER_PEER: usize = 8;
const MAX_CONNECTIONS: usize = 128;

impl ConnectionLimit {
	fn take(&self, ip: IpAddr) -> Option<ConnectionSlot> {
		let mut open = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
		if open.values().sum::<usize>() >= MAX_CONNECTIONS || open.get(&ip) >= Some(&MAX_CONNECTIONS_PER_PEER) {
			tracing::debug!("Too many open connections; closing a new one from {ip}.");
			return None;
		}
		*open.entry(ip).or_default() += 1;
		Some(ConnectionSlot {
			limit: self.clone(),
			ip,
		})
	}
}

impl Drop for ConnectionSlot {
	fn drop(&mut self) {
		let mut open = self.limit.0.lock().unwrap_or_else(|poison| poison.into_inner());
		if let Some(count) = open.get_mut(&self.ip) {
			*count -= 1;
			if *count == 0 {
				open.remove(&self.ip);
			}
		}
	}
}

/// HTTP/1 settings for both servers: a client must send its request headers within 10 s.
fn http1() -> hyper::server::conn::http1::Builder {
	let mut builder = hyper::server::conn::http1::Builder::new();
	builder
		.timer(hyper_util::rt::TokioTimer::new())
		.header_read_timeout(Duration::from_secs(10));
	builder
}

/// The next connection, or `None` after logging a failed accept (out of file descriptors, a
/// connection reset before it was accepted): one bad accept doesn't end the host.
pub(crate) async fn accept(listener: &TcpListener) -> Option<(tokio::net::TcpStream, SocketAddr)> {
	match listener.accept().await {
		Ok(accepted) => Some(accepted),
		Err(e) => {
			tracing::warn!("Failed to accept a connection: {e}");
			tokio::time::sleep(Duration::from_millis(100)).await;
			None
		},
	}
}

/// Bind a TCP listener for the webserver. When the address is IPv6 we disable
/// `IPV6_V6ONLY` so the single socket also accepts IPv4-mapped connections. This
/// lets clients reach us over whichever family mDNS advertised (avahi publishes
/// both an A and AAAA record), avoiding the "online/offline" flip-flop that
/// happens when one family has no listener.
fn bind_listener(address: SocketAddr) -> std::io::Result<TcpListener> {
	let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
	if address.is_ipv6() {
		socket.set_only_v6(false)?;
	}
	socket.set_reuse_address(true)?;
	socket.bind(&address.into())?;
	socket.listen(1024)?;
	socket.set_nonblocking(true)?;
	TcpListener::from_std(socket.into())
}

/// Collapse an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) back to plain IPv4.
/// Connections arriving over IPv4 on a dual-stack socket report such an address;
/// normalizing keeps MAC lookups and session URLs using the real IPv4 address.
fn unmap_v4_mapped(addr: SocketAddr) -> SocketAddr {
	match addr.ip() {
		IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
			Some(v4) => SocketAddr::new(IpAddr::V4(v4), addr.port()),
			None => addr,
		},
		IpAddr::V4(_) => addr,
	}
}

/// Format an IP address for use as the host part of an RTSP URL. IPv6 addresses
/// must be wrapped in brackets (`rtsp://[::1]:48010`) to be a valid URL.
fn rtsp_host(ip: IpAddr) -> String {
	match ip {
		IpAddr::V4(v4) => v4.to_string(),
		IpAddr::V6(v6) => format!("[{v6}]"),
	}
}

fn bad_request(message: String) -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::BAD_REQUEST)
		.body(Full::new(Bytes::from(message)))
		.unwrap()
}

fn xml_error(status_code: u16, message: &str) -> Response<Full<Bytes>> {
	// Always return HTTP 200 so that Moonlight (Qt) reads the response body.
	// Qt treats HTTP 4xx/5xx as network errors and never reads the body,
	// so the XML error would be invisible to the client.
	// The actual status code is embedded in the XML body for Moonlight to parse.
	let body = format!(
		"<root status_code=\"{status_code}\" status_message=\"{}\"></root>",
		escape_xml(message)
	);
	match Response::builder()
		.status(StatusCode::OK)
		.body(Full::new(Bytes::from(body)))
	{
		Ok(mut response) => {
			response
				.headers_mut()
				.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
			response
		},
		Err(e) => {
			tracing::error!("Failed to build error response: {e}");
			bad_request("Failed to build error response.".to_string())
		},
	}
}

fn unauthorized(message: &str) -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::UNAUTHORIZED)
		.body(Full::new(Bytes::from(message.to_string())))
		.unwrap()
}

fn not_found() -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::NOT_FOUND)
		.body(Full::new(Bytes::from("NOT FOUND")))
		.unwrap()
}

fn escape_xml(input: impl AsRef<str>) -> String {
	input
		.as_ref()
		.replace("&", "&amp;")
		.replace("<", "&lt;")
		.replace(">", "&gt;")
		.replace("\"", "&quot;")
		.replace("'", "&apos;")
}
