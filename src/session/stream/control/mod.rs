use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio_enet::{Event, Host, HostConfig, Packet, PacketMode, PeerState};

use crate::crypto::{decrypt, encrypt};
use crate::input::Injector;
use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::VideoStreamHandle;

const ENCRYPTION_TAG_LENGTH: usize = 16;
// Sequence number + tag + control message id.
const MINIMUM_ENCRYPTED_LENGTH: usize = 4 + ENCRYPTION_TAG_LENGTH + 4;

#[repr(u16)]
enum ControlMessageType {
	Encrypted = 0x0001,
	TerminationExtended = 0x0109,
	RumbleData = 0x010b,
	HdrMode = 0x010e,
	Ping = 0x0200,
	LossStats = 0x0201,
	FrameStats = 0x0204,
	InputData = 0x0206,
	RequestIdrFrame = 0x0302,
	InvalidateReferenceFrames = 0x0301,
	StartB = 0x0307,
	RumbleTriggers = 0x5500,
	SetMotionEvent = 0x5501,
	SetRgbLed = 0x5502,
	SetTriggerEffect = 0x5503,
}

impl TryFrom<u16> for ControlMessageType {
	type Error = ();

	fn try_from(v: u16) -> Result<Self, Self::Error> {
		match v {
			x if x == Self::Encrypted as u16 => Ok(Self::Encrypted),
			x if x == Self::TerminationExtended as u16 => Ok(Self::TerminationExtended),
			x if x == Self::RumbleData as u16 => Ok(Self::RumbleData),
			x if x == Self::HdrMode as u16 => Ok(Self::HdrMode),
			x if x == Self::Ping as u16 => Ok(Self::Ping),
			x if x == Self::LossStats as u16 => Ok(Self::LossStats),
			x if x == Self::FrameStats as u16 => Ok(Self::FrameStats),
			x if x == Self::InputData as u16 => Ok(Self::InputData),
			x if x == Self::RequestIdrFrame as u16 => Ok(Self::RequestIdrFrame),
			x if x == Self::InvalidateReferenceFrames as u16 => Ok(Self::InvalidateReferenceFrames),
			x if x == Self::StartB as u16 => Ok(Self::StartB),
			x if x == Self::RumbleTriggers as u16 => Ok(Self::RumbleTriggers),
			x if x == Self::SetMotionEvent as u16 => Ok(Self::SetMotionEvent),
			x if x == Self::SetRgbLed as u16 => Ok(Self::SetRgbLed),
			x if x == Self::SetTriggerEffect as u16 => Ok(Self::SetTriggerEffect),
			_ => Err(()),
		}
	}
}

#[derive(Debug)]
enum ControlMessage<'a> {
	Encrypted(EncryptedControlMessage),
	TerminationExtended,
	RumbleData,
	HdrMode,
	Ping,
	LossStats,
	FrameStats,
	/// One input event (`NV_INPUT_HEADER` magic and payload).
	InputData(&'a [u8]),
	RequestIdrFrame,
	InvalidateReferenceFrames {
		first: u32,
		last: u32,
	},
	StartB,
	RumbleTriggers,
	SetMotionEvent,
	SetRgbLed,
	SetTriggerEffect,
}

impl<'a> ControlMessage<'a> {
	fn from_bytes(buffer: &'a [u8]) -> Result<Self, ()> {
		if buffer.len() < 4 {
			tracing::warn!(
				"Expected control message to have at least 4 bytes, got {}",
				buffer.len()
			);
			return Err(());
		}

		let length = u16::from_le_bytes(buffer[2..4].try_into().unwrap());
		if length as usize != buffer.len() - 4 {
			tracing::warn!(
				"Received incorrect packet length: expecting {length} bytes, but buffer says it should be {} bytes.",
				buffer.len() - 4
			);
			return Err(());
		}

		match u16::from_le_bytes(buffer[..2].try_into().unwrap()).try_into()? {
			ControlMessageType::Encrypted => {
				if buffer.len() < MINIMUM_ENCRYPTED_LENGTH {
					tracing::warn!(
						"Expected encrypted control message of at least {MINIMUM_ENCRYPTED_LENGTH} bytes, got buffer of {} bytes.",
						buffer.len()
					);
					return Err(());
				}

				let length = u16::from_le_bytes(buffer[2..4].try_into().unwrap());
				if (length as usize) < MINIMUM_ENCRYPTED_LENGTH {
					tracing::warn!(
						"Expected encrypted control message of at least {MINIMUM_ENCRYPTED_LENGTH} bytes, got reported length of {length} bytes."
					);
					return Err(());
				}

				let sequence_number = u32::from_le_bytes(buffer[4..8].try_into().unwrap());
				Ok(Self::Encrypted(EncryptedControlMessage {
					length,
					sequence_number,
					tag: buffer[8..8 + ENCRYPTION_TAG_LENGTH]
						.try_into()
						.map_err(|e| tracing::warn!("Failed to get tag from encrypted control message: {e}"))?,
					payload: buffer[8 + ENCRYPTION_TAG_LENGTH..].to_vec(),
				}))
			},
			ControlMessageType::Ping => Ok(Self::Ping),
			ControlMessageType::TerminationExtended => Ok(Self::TerminationExtended),
			ControlMessageType::RumbleData => Ok(Self::RumbleData),
			ControlMessageType::LossStats => Ok(Self::LossStats),
			ControlMessageType::FrameStats => Ok(Self::FrameStats),
			ControlMessageType::InputData => {
				// Length of the input event, excluding the length itself.
				let length = u32::from_be_bytes(buffer.get(4..8).ok_or(())?.try_into().unwrap());
				if length as usize != buffer.len() - 8 {
					tracing::warn!(
						"Failed to interpret input event message: expected {length} bytes, but buffer has {} bytes left.",
						buffer.len() - 8
					);
					return Err(());
				}

				Ok(Self::InputData(&buffer[8..]))
			},
			ControlMessageType::InvalidateReferenceFrames => {
				// Body (after the 4-byte type/length header), little-endian:
				//   firstFrameIndex(4), reserved1(4), lastFrameIndex(4), reserved2[3](12)
				// The client asks the host to stop referencing frames in the
				// range [first, last]. If the body is malformed, invalidate from
				// frame 0 so the encoder safely falls back to a full IDR.
				let (first, last) = if buffer.len() >= 16 {
					(
						u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
						u32::from_le_bytes(buffer[12..16].try_into().unwrap()),
					)
				} else {
					(0, u32::MAX)
				};
				Ok(Self::InvalidateReferenceFrames { first, last })
			},
			ControlMessageType::RequestIdrFrame => Ok(Self::RequestIdrFrame),
			ControlMessageType::StartB => Ok(Self::StartB),
			ControlMessageType::HdrMode => Ok(Self::HdrMode),
			ControlMessageType::RumbleTriggers => Ok(Self::RumbleTriggers),
			ControlMessageType::SetMotionEvent => Ok(Self::SetMotionEvent),
			ControlMessageType::SetRgbLed => Ok(Self::SetRgbLed),
			ControlMessageType::SetTriggerEffect => Ok(Self::SetTriggerEffect),
		}
	}
}

#[derive(Debug)]
struct EncryptedControlMessage {
	length: u16,
	sequence_number: u32,
	tag: [u8; 16],
	payload: Vec<u8>,
}

impl EncryptedControlMessage {
	fn as_bytes(&self) -> Vec<u8> {
		let mut buffer = Vec::with_capacity(self.length as usize);

		buffer.extend((ControlMessageType::Encrypted as u16).to_le_bytes());
		buffer.extend(self.length.to_le_bytes());
		buffer.extend(self.sequence_number.to_le_bytes());
		buffer.extend(self.tag);
		buffer.extend(&self.payload);

		buffer
	}
}

/// An encrypted control packet from the host (`sender` `b'H'`) or the client (`b'C'`).
fn encode_control(key: &[u8], sequence_number: u32, payload: &[u8], sender: u8) -> Result<Vec<u8>, ()> {
	let mut initialization_vector = [0u8; 12];
	initialization_vector[0..4].copy_from_slice(&sequence_number.to_le_bytes());
	initialization_vector[10] = sender;
	initialization_vector[11] = b'C';

	if key.len() != 16 {
		tracing::warn!("Key length has {} bytes, but expected {} bytes.", key.len(), 16);
		return Err(());
	}

	let mut tag = [0u8; 16];
	let payload = encrypt(payload, key, &initialization_vector, &mut tag)
		.map_err(|e| tracing::warn!("Failed to encrypt control data: {e}"))?;

	if payload.is_empty() {
		tracing::warn!("Failed to encrypt control data.");
		return Err(());
	}

	let message = EncryptedControlMessage {
		length: std::mem::size_of::<u32>() as u16 // Sequence number.
			 + ENCRYPTION_TAG_LENGTH as u16   // Tag.
			 + payload.len() as u16, // Payload.
		sequence_number,
		tag,
		payload,
	};

	Ok(message.as_bytes())
}

/// The message inside a client's encrypted control packet, decrypted with `key`. lumen offers
/// clients only the encrypted control stream, so anything else is dropped: a plaintext message,
/// one that doesn't decrypt, or an encrypted message inside another.
fn decrypt_packet(data: &[u8], key: &[u8]) -> Option<Vec<u8>> {
	let Ok(ControlMessage::Encrypted(message)) = ControlMessage::from_bytes(data) else {
		tracing::debug!("Dropping a control packet that is not an encrypted message.");
		return None;
	};
	let mut initialization_vector = [0u8; 12];
	initialization_vector[0..4].copy_from_slice(&message.sequence_number.to_le_bytes());
	initialization_vector[10] = b'C';
	initialization_vector[11] = b'C';
	let decrypted = decrypt(&message.payload, key, &initialization_vector, &message.tag)
		.map_err(|e| tracing::warn!("Failed to decrypt control message: {e:?}"))
		.ok()?;
	if decrypted.get(..2) == Some(&(ControlMessageType::Encrypted as u16).to_le_bytes()) {
		tracing::warn!("Dropping an encrypted control message nested in another.");
		return None;
	}
	Some(decrypted)
}

/// Bind the control stream's ENet host.
pub(crate) fn bind(address: &str, port: u16) -> Result<Host, ()> {
	let socket_address = SocketAddr::new(
		address
			.parse()
			.map_err(|e| tracing::warn!("Failed to parse address ({}): {e}", address))?,
		port,
	);
	let host_config = HostConfig {
		address: Some(socket_address),
		peer_count: 128,
		channel_limit: 0x30,
		..Default::default()
	};
	let host = Host::new(host_config).map_err(|e| tracing::error!("Failed to create enet host: {e}"))?;
	tracing::debug!("Listening for control messages on {:?}", socket_address);
	Ok(host)
}

/// Build the payload for a termination extended control message.
///
/// The encrypted protocol uses V2 framing: `type(u16 LE) + length(u16 LE) + data`.
/// The client strips the length field after decryption (V2 → V1 conversion) and
/// then reads a 4-byte big-endian error code. Known NVST_DISCONN values are mapped
/// to client-side error constants (e.g. `0x80030023` → graceful termination).
fn build_termination_payload(error_code: u32) -> Vec<u8> {
	let payload_len = 4u16; // 4 bytes for error code.
	let mut buf = Vec::with_capacity(4 + payload_len as usize);
	buf.extend((ControlMessageType::TerminationExtended as u16).to_le_bytes());
	buf.extend(payload_len.to_le_bytes());
	buf.extend(error_code.to_be_bytes());
	buf
}

/// Send an encrypted control packet to the connected peer if it exists and is connected.
fn send_to_peer(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	key: &[u8],
	sequence_number: u32,
	payload: &[u8],
	label: &str,
) {
	if let Ok(packet) = encode_control(key, sequence_number, payload, b'H')
		&& let Some(peer) = host.peer_mut(peer_id)
		&& peer.state() == PeerState::Connected
	{
		let _ = peer
			.send(0, Packet::new(packet.as_slice(), PacketMode::ReliableSequenced))
			.map_err(|e| tracing::warn!("Failed to send {label} to peer: {e}"));
	}
}

/// Estimate the latest RTT from tokio-enet's 1/8 moving average. Multiple ACKs can
/// arrive in one poll, so only the smoothed value is used for the baseline.
fn reconstruct_enet_rtt(prev: u32, curr: u32) -> u32 {
	if curr >= prev {
		prev.saturating_add((curr - prev).saturating_mul(8)).clamp(1, 2_000)
	} else {
		prev.saturating_sub((prev - curr).saturating_mul(8)).max(1)
	}
}

/// How long the session waits for a client that stopped talking.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Serve the client's control stream until it disconnects or goes quiet, or the session stops.
/// The session stops with it. Input goes to KWin on `input_output`'s behalf, if given.
pub(crate) async fn run_control_loop(
	mut host: Host,
	client_ip: IpAddr,
	keys_rx: SessionKeysReceiver,
	video_handle: VideoStreamHandle,
	input_output: Option<String>,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
) {
	// Trigger session shutdown when the control stream stops.
	let _session_stop_token = stop_session_manager.trigger_shutdown_token(SessionShutdownReason::ControlStreamStopped);
	let _delay_stop = stop_session_manager.delay_shutdown_token();

	// Dropped at the end of the session, which releases the keys and buttons the client holds.
	let mut injector = match input_output {
		Some(output) => match tokio::task::spawn_blocking(move || Injector::new(&output)).await {
			Ok(Ok(injector)) => Some(injector),
			Ok(Err(e)) => {
				tracing::error!("No input for this session: {e}");
				None
			},
			Err(e) => {
				tracing::error!("No input for this session: {e}");
				None
			},
		},
		None => None,
	};

	let mut last_heard = Instant::now();
	// Sequence number of messages to the client.
	let sequence_number = 0u32;
	// The session's client: the first peer to connect from the address that launched it. Other
	// peers are disconnected and their packets ignored.
	let mut connected_peer: Option<tokio_enet::PeerId> = None;
	let mut last_rtt: Option<(u32, bool, Instant)> = None;

	while !stop_session_manager.is_shutdown_triggered() {
		if last_heard.elapsed() > CLIENT_TIMEOUT {
			tracing::info!("Stopping because the client was silent for {CLIENT_TIMEOUT:?}.");
			break;
		}

		match host
			.service(Duration::from_millis(25))
			.await
			.map_err(|e| tracing::error!("Failure in enet host: {e}"))
		{
			Ok(Some(Event::Connect { peer_id, .. })) => {
				let address = host.peer(peer_id).map(|peer| peer.address());
				if connected_peer.is_none() && address.is_some_and(|a| a.ip().to_canonical() == client_ip) {
					connected_peer = Some(peer_id);
					last_heard = Instant::now();
					if let Some(peer) = host.peer_mut(peer_id) {
						peer.set_ping_interval(50);
						last_rtt = Some((peer.round_trip_time(), false, Instant::now()));
					}
				} else {
					tracing::warn!("Refused a control connection from {address:?}.");
					host.disconnect_now(peer_id, 0);
				}
			},
			Ok(Some(Event::Disconnect { peer_id, .. })) if connected_peer == Some(peer_id) => {
				tracing::info!("The client disconnected.");
				connected_peer = None;
				break;
			},
			Ok(Some(Event::Receive {
				peer_id, ref packet, ..
			})) if connected_peer == Some(peer_id) => {
				last_heard = Instant::now();
				let Some(decrypted) = decrypt_packet(packet.data(), &keys_rx.borrow().remote_input_key) else {
					continue;
				};
				let Ok(control_message) = ControlMessage::from_bytes(&decrypted) else {
					continue;
				};
				tracing::trace!("Decrypted control message: {control_message:?}");

				match control_message {
					ControlMessage::Encrypted(_) => tracing::warn!("Dropping a nested encrypted control message."),
					ControlMessage::RequestIdrFrame => {
						video_handle.request_idr_frame();
					},
					ControlMessage::InvalidateReferenceFrames { first, last } => {
						video_handle.invalidate_reference_frames(first, last);
					},
					ControlMessage::InputData(event) => {
						if let Some(injector) = injector.as_mut() {
							injector.handle(event);
						}
					},
					skipped_message => {
						tracing::trace!("Skipped control message: {skipped_message:?}");
					},
				};
			},
			// Events of peers that aren't the client.
			Ok(Some(_)) => (),
			Ok(None) => (),
			Err(_) => break,
		}

		if let Some(peer) = connected_peer.and_then(|id| host.peer(id))
			&& let Some((prev, converging, reported_at)) = &mut last_rtt
		{
			let rtt = peer.round_trip_time();
			if rtt != *prev {
				video_handle.report_rtt(Some(reconstruct_enet_rtt(*prev, rtt)), rtt);
				(*prev, *converging, *reported_at) = (rtt, true, Instant::now());
			} else if *converging && reported_at.elapsed() >= Duration::from_millis(200) {
				*reported_at = Instant::now();
				video_handle.report_rtt(None, rtt);
			}
		}
	}

	tracing::debug!("Control stream stopped.");

	// Notify the client of graceful termination before closing the connection.
	// NVST_DISCONN_SERVER_TERMINATED_CLOSED (0x80030023) is recognized by the
	// client as a graceful shutdown so it does not display an error.
	let termination_payload = build_termination_payload(0x80030023);
	if let Some(peer_id) = connected_peer {
		let key = keys_rx.borrow().remote_input_key.clone();
		send_to_peer(
			&mut host,
			peer_id,
			&key,
			sequence_number,
			&termination_payload,
			"termination",
		);
	}
	let _ = host.flush().await;

	// Explicitly drop the ENet host before the delay shutdown token
	// to ensure the socket is released before wait_shutdown_complete
	// returns. Without this, the next session's control stream may
	// fail to bind to the same port.
	drop(host);
}

#[cfg(test)]
mod tests {
	use super::*;

	const KEY: [u8; 16] = [7; 16];

	#[test]
	fn only_encrypted_client_messages_are_handled() {
		// A key press (0x0206): type, length, then the event's own length and bytes.
		let input = [0x06, 0x02, 0x06, 0x00, 0, 0, 0, 2, 0xaa, 0xbb];
		let from_client = encode_control(&KEY, 1, &input, b'C').unwrap();
		assert_eq!(decrypt_packet(&from_client, &KEY).as_deref(), Some(&input[..]));
		// Plaintext, the wrong key, the host's direction and malformed bytes are dropped.
		assert_eq!(decrypt_packet(&input, &KEY), None);
		assert_eq!(decrypt_packet(&from_client, &[8; 16]), None);
		assert_eq!(
			decrypt_packet(&encode_control(&KEY, 1, &input, b'H').unwrap(), &KEY),
			None
		);
		assert_eq!(decrypt_packet(&[1, 0], &KEY), None);
		// So is an encrypted message inside another.
		let nested = encode_control(&KEY, 2, &from_client, b'C').unwrap();
		assert_eq!(decrypt_packet(&nested, &KEY), None);
	}

	#[test]
	fn reconstructs_enet_rtt_from_ema_steps() {
		assert_eq!(reconstruct_enet_rtt(500, 442), 36);
		assert_eq!(reconstruct_enet_rtt(43, 52), 115);
		assert_eq!(reconstruct_enet_rtt(43, 43), 43);
	}
}
