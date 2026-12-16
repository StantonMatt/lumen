use std::net::IpAddr;

use tokio::sync::watch;

pub mod manager;
pub mod stream;

/// Raw session encryption key data.
#[derive(Clone, Debug)]
pub struct SessionKeyData {
	/// AES GCM key used for encoding video / audio / control messages.
	pub remote_input_key: Vec<u8>,

	/// AES GCM initialization vector for video / audio / control messages.
	pub remote_input_key_id: i64,
}

pub(crate) type SessionKeysReceiver = watch::Receiver<SessionKeyData>;

/// What a client's `/launch` asked for.
#[derive(Clone, Debug)]
pub struct SessionContext {
	/// ID of the application as reported to the client.
	pub application_id: i32,

	/// Encryption keys for encoding traffic.
	pub keys: SessionKeyData,

	/// The address the paired client launched from (canonical: IPv4 rather than IPv4-mapped).
	/// RTSP, video, audio and control accept only this address.
	pub client_ip: IpAddr,
}
