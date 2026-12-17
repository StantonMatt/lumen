use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use async_shutdown::ShutdownManager;
use rtsp_types::Method;
use rtsp_types::headers;
use rtsp_types::headers::Transport;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

use std::sync::Arc;

use crate::ShutdownReason;
use crate::config::Config;
use crate::session::manager::SessionManager;
use crate::session::stream::audio::{self, AudioStreamContext};
use crate::session::stream::video::{
	VideoFormat, VideoStreamContext, clamp_packet_size, valid_packet_size, video_bitrate_within,
};

/// Upper bound for one RTSP request (headers and SDP payload), including partial reads.
const MAX_RTSP_REQUEST_BYTES: usize = 64 * 1024;
/// Absolute deadline for receiving one RTSP request, including all partial reads.
const RTSP_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Replace every occurrence of `from` in `haystack` with `to`.
fn replace_bytes(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
	let mut result = Vec::with_capacity(haystack.len());
	let mut rest = haystack;
	while let Some(position) = rest.windows(from.len()).position(|window| window == from) {
		result.extend_from_slice(&rest[..position]);
		result.extend_from_slice(to);
		rest = &rest[position + from.len()..];
	}
	result.extend_from_slice(rest);
	result
}

async fn read_rtsp_chunk<R: tokio::io::AsyncRead + Unpin>(
	reader: &mut R,
	buffer: &mut [u8],
	deadline: tokio::time::Instant,
) -> std::io::Result<usize> {
	tokio::time::timeout_at(deadline, reader.read(buffer))
		.await
		.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "RTSP request deadline exceeded"))?
}

#[repr(u8)]
enum EncryptionFlags {
	ControlV2 = 0x01,
	Video = 0x02,
	Audio = 0x04,
}

fn video_bitrate_bps(kbps: usize) -> Option<usize> {
	kbps.checked_mul(1_000)
		.filter(|bps| *bps > 0 && u32::try_from(*bps).is_ok())
}

#[derive(Clone)]
pub struct RtspServer {
	config: Arc<Config>,
	session_manager: SessionManager,
}

impl RtspServer {
	pub fn new(
		config: Arc<Config>,
		session_manager: SessionManager,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Self {
		let server = Self {
			config,
			session_manager,
		};

		tokio::spawn({
			let server = server.clone();
			async move {
				let _ = shutdown
					.wrap_cancel(shutdown.wrap_trigger_shutdown(ShutdownReason::RtspShutdown, {
						let server = server.clone();
						async move {
							let ip = server.config.address.parse::<IpAddr>().map_err(|e| {
								tracing::error!("Failed to parse address '{}': {}", server.config.address, e)
							})?;
							let socket_addr = SocketAddr::new(ip, server.config.rtsp_port());
							let listener = TcpListener::bind(socket_addr)
								.await
								.map_err(|e| tracing::error!("Failed to bind to address {}: {}", socket_addr, e))?;

							tracing::debug!("RTSP server listening on {}", socket_addr);

							loop {
								let Some((connection, address)) = crate::webserver::accept(&listener).await else {
									continue;
								};
								tracing::trace!("Accepted connection from {}", address);

								tokio::spawn({
									let server = server.clone();
									async move {
										let _ = server.handle_connection(connection, address).await;
									}
								});
							}

							// Is there another way to define the return type of this function?
							#[allow(unreachable_code)]
							Ok::<(), ()>(())
						}
					}))
					.await;

				tracing::debug!("RTSP server shutting down.");
			}
		});

		server
	}

	fn encryption_flags_supported(&self) -> u8 {
		let mut flags = EncryptionFlags::ControlV2 as u8 | EncryptionFlags::Audio as u8;
		if self.config.encrypt_video {
			flags |= EncryptionFlags::Video as u8;
		}
		flags
	}

	/// The SDP that Moonlight requires. No audio surround parameters: stereo needs none, and lumen
	/// streams only stereo. No pen, touch or gamepad features.
	pub fn description(&self) -> String {
		let mut result = String::new();
		result.push_str("a=x-ss-general.featureFlags:0\n");
		result.push_str(&format!(
			"a=x-ss-general.encryptionSupported:{}\n",
			self.encryption_flags_supported()
		));
		result.push_str("sprop-parameter-sets=AAAAAU\n");
		result.push_str("a=x-nv-video[0].refPicInvalidation:1\n");
		result.push_str("a=fmtp:96 packetization-mode=1\n");
		result
	}

	fn handle_options_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
	) -> rtsp_types::Response<Vec<u8>> {
		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.header(headers::PUBLIC, "OPTIONS DESCRIBE SETUP PLAY")
			.build(Vec::new())
	}

	fn handle_setup_request(&self, request: &rtsp_types::Request<Vec<u8>>, cseq: i32) -> rtsp_types::Response<Vec<u8>> {
		let transports = match request.typed_header::<rtsp_types::headers::Transports>() {
			Ok(transports) => transports,
			Err(e) => {
				tracing::warn!("Failed to parse transport information from SETUP request: {e}");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let transports = match transports {
			Some(transports) => transports,
			None => {
				tracing::warn!("No transport information in SETUP request.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		if let Some(transport) = (*transports).first() {
			match transport {
				Transport::Other(_transport) => {
					let request_uri = match request.request_uri() {
						Some(query) => query,
						None => {
							tracing::warn!("No request URI in SETUP request.");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};
					let query = match request_uri.query_pairs().next() {
						Some(query) => query,
						None => {
							tracing::warn!("No query in request URI in SETUP request.");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};
					if query.0 != "streamid" {
						tracing::warn!("Expected only one query parameter with 'streamid', but didn't find it.");
						return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
					}

					// Example query: streamid=control/13/0
					let (stream_id, port) = match query.1.split('/').next() {
						Some("video") => ("video", self.config.video_port()),
						Some("audio") => ("audio", self.config.audio_port()),
						Some("control") => ("control", self.config.control_port()),
						Some(stream) => {
							tracing::warn!("Unknown stream '{stream}'");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
						None => {
							tracing::warn!("Unexpected query format for query '{}'", query.1);
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};

					tracing::debug!("Responding with server_port={port} for stream '{stream_id}'.");

					return rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
						.header(headers::CSEQ, cseq.to_string())
						.header(headers::SESSION, "lumen;timeout = 90".to_string())
						.header(headers::TRANSPORT, format!("server_port={port}"))
						.build(Vec::new());
				},
				t => {
					tracing::warn!("Received request for unsupported transport: {:?}", t);
					return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
				},
			}
		}

		tracing::warn!("No transports found in SETUP request.");
		rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest)
	}

	async fn handle_describe_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
	) -> rtsp_types::Response<Vec<u8>> {
		let description = self.description();
		tracing::debug!("SDP session data: \n{}", description.trim());
		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(description.into_bytes())
	}

	async fn handle_announce_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
	) -> rtsp_types::Response<Vec<u8>> {
		let sdp_session = match sdp_types::Session::parse(request.body()) {
			Ok(sdp_session) => sdp_session,
			Err(e) => {
				tracing::warn!("Failed to parse ANNOUNCE request as SDP session: {e}");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		tracing::trace!("Received SDP session from ANNOUNCE request: {sdp_session:#?}");

		let width = match get_sdp_attribute(&sdp_session, "x-nv-video[0].clientViewportWd") {
			Ok(width) => width,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].clientViewportWd in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let height = match get_sdp_attribute(&sdp_session, "x-nv-video[0].clientViewportHt") {
			Ok(height) => height,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].clientViewportHt in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let fps = match get_sdp_attribute(&sdp_session, "x-nv-video[0].maxFPS") {
			Ok(fps) => fps,
			Err(()) => {
				tracing::warn!("Failed to parse xx-nv-video[0].maxFPS in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		if !(1..=1000).contains(&fps) {
			tracing::warn!("Rejected client video frame rate {fps}");
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		}
		let requested_packet_size: usize = match get_sdp_attribute(&sdp_session, "x-nv-video[0].packetSize") {
			Ok(packet_size) => packet_size,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].packetSize in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let packet_size = clamp_packet_size(self.config.max_packet_size, requested_packet_size);
		if !valid_packet_size(packet_size) {
			tracing::warn!("Rejected invalid client video packet size: {packet_size}");
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		}
		if packet_size != requested_packet_size {
			tracing::info!("Clamping client video packet size from {requested_packet_size} to {packet_size} bytes.");
		}
		let bitrate_kbps: usize = match get_sdp_attribute(&sdp_session, "x-ml-video.configuredBitrateKbps") {
			Ok(bitrate) => bitrate,
			Err(()) => {
				tracing::warn!("Failed to parse x-ml-video.configuredBitrateKbps in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let Some(bitrate) = video_bitrate_bps(bitrate_kbps) else {
			tracing::warn!("Client video bitrate {bitrate_kbps} kbps overflows bits per second");
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		};
		let minimum_fec_packets = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].fec.minRequiredFecPackets") {
			Ok(minimum_fec_packets) => minimum_fec_packets,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].fec.minRequiredFecPackets in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let video_qos_type: String = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].qosTrafficType") {
			Ok(video_qos_type) => video_qos_type,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].qosTrafficType in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let video_format: u32 = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].bitStreamFormat") {
			Ok(video_format) => video_format,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].bitStreamFormat in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let video_format = match VideoFormat::try_from(video_format) {
			Ok(video_format) => video_format,
			Err(()) => {
				tracing::warn!("Invalid video format: {}", video_format);
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		let max_reference_frames = reference_frames(
			get_optional_sdp_attribute(&sdp_session, "x-nv-video[0].maxNumReferenceFrames").unwrap_or(1),
			fps,
		);
		tracing::info!("Requesting {max_reference_frames} reference frames (the encoder may hold fewer).");

		// Bit 0 selects full-range luma, the remaining bits an SDR colorspace.
		// Sunshine: `colorspace_from_client_config()`
		const CSC_COLORSPACE_REC601: u32 = 0;
		const CSC_COLORSPACE_REC709: u32 = 1;
		let encoder_csc_mode: Option<u32> = get_optional_sdp_attribute(&sdp_session, "x-nv-video[0].encoderCscMode");
		let full_range = encoder_csc_mode.unwrap_or_default() & 0x1 != 0;

		// Only Rec.709 is encoded. Rec.601 doubles as the protocol default for
		// clients that never chose a colorspace, so it stays quiet; higher
		// values are explicit requests worth a warning.
		match encoder_csc_mode.map(|mode| mode >> 1) {
			Some(CSC_COLORSPACE_REC601) => {
				tracing::debug!("Client sent SDR colorspace Rec.601 (the protocol default), encoding Rec.709.");
			},
			Some(colorspace) if colorspace != CSC_COLORSPACE_REC709 => {
				tracing::warn!(
					"Client requested SDR colorspace {colorspace} via encoderCscMode, encoding Rec.709 instead."
				);
			},
			_ => {},
		}
		tracing::debug!(
			"Client requested {} range video.",
			if full_range { "full" } else { "limited" }
		);

		// Parse the client's encryption flags from the ANNOUNCE SDP.
		let client_encryption_flags: u8 =
			get_optional_sdp_attribute(&sdp_session, "x-ss-general.encryptionEnabled").unwrap_or(0);

		let channels: u8 = get_optional_sdp_attribute(&sdp_session, "x-nv-audio.surround.numChannels").unwrap_or(2);
		if channels != 2 {
			tracing::warn!("The client asked for {channels} audio channels; lumen streams stereo.");
		}
		let audio_context = AudioStreamContext {
			packet_duration_ms: get_optional_sdp_attribute(&sdp_session, "x-nv-aqos.packetDuration").unwrap_or(5),
			qos: get_optional_sdp_attribute(&sdp_session, "x-nv-aqos.qosTrafficType").unwrap_or(0) != 0,
			encrypt: client_encryption_flags & EncryptionFlags::Audio as u8 != 0,
		};
		tracing::info!(
			"Audio: {} ms packets, {}encrypted.",
			audio_context.packet_duration_ms,
			if audio_context.encrypt { "" } else { "not " }
		);

		// Moonlight sends the bitrate the user picked so the host can fit the
		// stream's FEC, audio and other traffic inside it.
		let fec_percentage = self.config.fec_percentage;
		let audio_bitrate = if self.config.audio { audio::BITRATE } else { 0 };
		let video_bitrate = video_bitrate_within(bitrate, fec_percentage, audio_bitrate);
		tracing::info!(
			"Encoding {width}x{height}@{fps} {video_format:?} at {} kb/s to keep the stream, with FEC and packet overhead, within the client's {bitrate_kbps} kb/s.",
			video_bitrate / 1_000
		);
		let video_stream_context = VideoStreamContext {
			width,
			height,
			fps,
			packet_size,
			configured_bitrate: bitrate,
			bitrate: video_bitrate,
			minimum_fec_packets,
			fec_percentage,
			qos: video_qos_type != "0",
			video_format,
			max_reference_frames,
			full_range,
			encrypt_video: self.config.encrypt_video && (client_encryption_flags & EncryptionFlags::Video as u8 != 0),
		};

		if self
			.session_manager
			.set_stream_context(video_stream_context, audio_context)
			.is_err()
		{
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::InternalServerError);
		}

		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(Vec::new())
	}

	async fn handle_play_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
	) -> rtsp_types::Response<Vec<u8>> {
		if self.session_manager.start().is_err() {
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::InternalServerError);
		}

		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(Vec::new())
	}

	async fn handle_connection(&self, mut connection: TcpStream, address: SocketAddr) -> Result<(), ()> {
		// Only the client that launched the session (over authenticated HTTPS) may negotiate it.
		match self.session_manager.context() {
			Some(context) if context.client_ip == address.ip().to_canonical() => {},
			Some(_) => {
				tracing::warn!("Rejected RTSP connection from {address}: another client launched the session");
				return Ok(());
			},
			None => {
				tracing::warn!("Rejected RTSP connection from {address}: no active session");
				return Ok(());
			},
		}

		let mut message_buffer = Vec::new();
		let deadline = tokio::time::Instant::now() + RTSP_REQUEST_TIMEOUT;

		let message = loop {
			let mut buffer = [0u8; 2048];
			let bytes_read = read_rtsp_chunk(&mut connection, &mut buffer, deadline)
				.await
				.map_err(|e| tracing::warn!("Failed to read from connection '{}': {}", address, e))?;
			if bytes_read == 0 {
				tracing::warn!("Received empty RTSP request.");
				return Ok(());
			}
			if message_buffer.len() + bytes_read > MAX_RTSP_REQUEST_BYTES {
				tracing::warn!("Rejected RTSP request exceeding {MAX_RTSP_REQUEST_BYTES} bytes from {address}");
				return Err(());
			}
			message_buffer.extend_from_slice(&buffer[..bytes_read]);

			// Hacky workaround to fix rtsp_types parsing SETUP/PLAY requests from Moonlight.
			let message_buffer = replace_bytes(&message_buffer, b"streamid", b"rtsp://localhost?streamid");
			let message_buffer = replace_bytes(&message_buffer, b"PLAY /", b"PLAY rtsp://localhost/");

			tracing::trace!("Request: {}", String::from_utf8_lossy(&message_buffer));
			let result = rtsp_types::Message::parse(&message_buffer);

			break match result {
				Ok((message, _consumed)) => message,
				Err(rtsp_types::ParseError::Incomplete(_)) => {
					tracing::debug!("Incomplete RTSP message received, waiting for more data.");
					continue;
				},
				Err(e) => {
					tracing::warn!("Failed to parse request as RTSP message: {}", e);
					return Err(());
				},
			};
		};

		// tracing::trace!("Consumed {} bytes into RTSP request: {:#?}", consumed, message);

		let response = match message {
			rtsp_types::Message::Request(ref request) => {
				tracing::debug!("Received RTSP {:?} request", request.method());

				let cseq: i32 = request
					.header(&headers::CSEQ)
					.ok_or_else(|| tracing::warn!("RTSP request has no CSeq header"))?
					.as_str()
					.parse()
					.map_err(|e| tracing::warn!("Failed to parse CSeq header: {}", e))?;

				match request.method() {
					Method::Announce => self.handle_announce_request(request, cseq).await,
					Method::Describe => self.handle_describe_request(request, cseq).await,
					Method::Options => self.handle_options_request(request, cseq),
					Method::Setup => self.handle_setup_request(request, cseq),
					Method::Play => self.handle_play_request(request, cseq).await,
					method => {
						tracing::warn!("Received request with unsupported method {:?}", method);
						rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest)
					},
				}
			},
			_ => {
				tracing::warn!("Unknown RTSP message type received");
				rtsp_response(0, rtsp_types::Version::V2_0, rtsp_types::StatusCode::BadRequest)
			},
		};

		tracing::debug!("Sending RTSP response");
		tracing::trace!("{:#?}", response);

		let mut buffer = Vec::new();
		response
			.write(&mut buffer)
			.map_err(|e| tracing::warn!("Failed to serialize RTSP response: {}", e))?;

		connection
			.write_all(&buffer)
			.await
			.map_err(|e| tracing::warn!("Failed to send RTSP response: {}", e))?;

		// For some reason, Moonlight expects a connection per request, so we close the connection here.
		connection
			.shutdown()
			.await
			.map_err(|e| tracing::warn!("Failed to shutdown the connection: {e}"))?;

		Ok(())
	}
}

fn rtsp_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.header(headers::CSEQ, cseq.to_string())
		.build(Vec::new())
}

fn get_optional_sdp_attribute<F: FromStr>(sdp_session: &sdp_types::Session, attribute: &str) -> Option<F> {
	sdp_session
		.get_first_attribute_value(attribute)
		.ok()
		.flatten()
		.map(|s| s.trim())
		.and_then(|s| s.parse().ok())
}

fn get_sdp_attribute<F: FromStr>(sdp_session: &sdp_types::Session, attribute: &str) -> Result<F, ()> {
	sdp_session
		.get_first_attribute_value(attribute)
		.map_err(|e| tracing::warn!("Failed to attribute {attribute} from request: {e}"))?
		.ok_or_else(|| tracing::warn!("No {attribute} attribute in request"))?
		.trim()
		.parse()
		.map_err(|_| tracing::warn!("Attribute {attribute} can't be parsed."))
}

/// How long ago a lost frame can be and still be recovered by invalidation when the host
/// chooses the count. It has to cover the round trip, the client's loss detection and the
/// frames already in flight.
const INVALIDATION_WINDOW_MS: u32 = 150;
/// Fewest references held for invalidation, for low frame rates.
const MIN_INVALIDATION_REFERENCES: u32 = 4;
/// Most references the codecs can hold (H.264 `max_num_ref_frames`).
pub(crate) const MAX_REFERENCES: u32 = 16;

/// The reference frames to hold for a client's `maxNumReferenceFrames`.
///
/// moonlight-common-c sends 0, "host's choice", when its decoder supports reference frame
/// invalidation, and 1 otherwise. The encoder predicts from one; the rest let invalidation
/// reach back to a frame before the loss.
pub(crate) fn reference_frames(requested: u32, fps: u32) -> u32 {
	match requested {
		0 => (fps * INVALIDATION_WINDOW_MS)
			.div_ceil(1000)
			.clamp(MIN_INVALIDATION_REFERENCES, MAX_REFERENCES),
		n => n,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn replace_bytes_matches_str_replace() {
		let text = "PLAY / RTSP/1.0\r\nstreamid=0 streamid=1\r\n";
		let replaced = replace_bytes(text.as_bytes(), b"streamid", b"rtsp://localhost?streamid");
		assert_eq!(
			replaced,
			text.replace("streamid", "rtsp://localhost?streamid").as_bytes()
		);
		assert_eq!(replace_bytes(b"no match", b"PLAY /", b"x"), b"no match");
		assert_eq!(
			replace_bytes(&[0xff, b'P', b'L', b'A', b'Y', b' ', b'/'], b"PLAY /", b"Y"),
			[0xff, b'Y']
		);
	}

	#[tokio::test]
	async fn partial_reads_do_not_reset_request_deadline() {
		let (mut reader, mut writer) = tokio::io::duplex(16);
		writer.write_all(b"RT").await.unwrap();
		let mut buffer = [0u8; 16];
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);

		assert_eq!(read_rtsp_chunk(&mut reader, &mut buffer, deadline).await.unwrap(), 2);
		let error = read_rtsp_chunk(&mut reader, &mut buffer, deadline).await.unwrap_err();
		assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
	}

	#[test]
	fn client_bitrate_conversion_rejects_overflow() {
		assert_eq!(video_bitrate_bps(0), None);
		assert_eq!(video_bitrate_bps(150_000), Some(150_000_000));
		// The encoder accepts u32 bits/sec, so the RTSP value must fit this too.
		let largest_kbps = (u32::MAX as usize) / 1_000;
		assert_eq!(video_bitrate_bps(largest_kbps), Some(largest_kbps * 1_000));
		assert_eq!(video_bitrate_bps(largest_kbps + 1), None);
		assert_eq!(video_bitrate_bps(usize::MAX), None);
	}

	#[test]
	fn host_choice_holds_the_invalidation_window() {
		assert_eq!(reference_frames(0, 60), 9);
		assert_eq!(reference_frames(0, 120), 16);
		assert_eq!(reference_frames(0, 10), 4);
		assert_eq!(reference_frames(3, 60), 3);
	}
}
