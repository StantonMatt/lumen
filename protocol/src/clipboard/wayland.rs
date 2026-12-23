//! One Wayland connection per authenticated session. Never inspect an existing selection.

use std::io::{self, ErrorKind};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt, unix::AsyncFd};
use tokio::net::unix::pipe;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
	ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1 as Device},
	ext_data_control_manager_v1::ExtDataControlManagerV1 as Manager,
	ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1 as Offer},
	ext_data_control_source_v1::{self as source, ExtDataControlSourceV1 as Source},
};

use super::{LIMIT, read, write};
const TIMEOUT: Duration = Duration::from_secs(2);
const PLAIN: &str = "text/plain";
const UTF8: &str = "text/plain;charset=utf-8";
const OUR_COPY: &str = "application/x-lumen-clipboard";

/// Inspect the whole offer before requesting bytes. Unknown companions include file lists,
/// password-manager hints, Klipper restores and our own source marker.
#[derive(Default)]
enum Format {
	#[default]
	Missing,
	Text(String),
	Blocked,
}

impl Format {
	fn add(&mut self, mime: String) {
		// Konsole offers HTML alongside plain text by default. Never request it.
		if matches!(self, Self::Blocked) || matches!(mime.as_str(), "TEXT" | "STRING" | "COMPOUND_TEXT" | "text/html") {
			return;
		}
		if mime.eq_ignore_ascii_case(UTF8) || mime.eq_ignore_ascii_case("text/plain; charset=utf-8") {
			*self = Self::Text(mime);
		} else if mime.eq_ignore_ascii_case(PLAIN) || mime == "UTF8_STRING" {
			if matches!(self, Self::Missing) {
				*self = Self::Text(mime);
			}
		} else {
			*self = Self::Blocked;
		}
	}
}

#[derive(Default)]
struct Clipboard {
	manager: Option<Manager>,
	seat: Option<WlSeat>,
	device: Option<Device>,
	ready: bool,
	finished: bool,
	paste_synced: bool,
	format: Format,
	read: JoinSet<Option<String>>,
	writes: JoinSet<()>,
}

impl Clipboard {
	fn receive(&mut self, offer: &Offer) -> io::Result<()> {
		let Format::Text(mime) = std::mem::take(&mut self.format) else {
			return Ok(());
		};
		let (rx, tx) = io::pipe()?;
		let mut rx = pipe::Receiver::from_owned_fd(rx.into())?.take(LIMIT as u64 + 1);
		offer.receive(mime, tx.as_fd());
		self.read.spawn(async move {
			let mut text = String::new();
			timeout(TIMEOUT, rx.read_to_string(&mut text)).await.ok()?.ok()?;
			Some(text)
		});
		Ok(())
	}
}

delegate_noop!(Clipboard: Manager);
delegate_noop!(Clipboard: ignore WlSeat);

impl Dispatch<wl_registry::WlRegistry, ()> for Clipboard {
	fn event(
		state: &mut Self,
		registry: &wl_registry::WlRegistry,
		event: wl_registry::Event,
		_: &(),
		_: &Connection,
		qh: &QueueHandle<Self>,
	) {
		if let wl_registry::Event::Global { name, interface, .. } = event {
			match interface.as_str() {
				"wl_seat" if state.seat.is_none() => state.seat = Some(registry.bind(name, 1, qh, ())),
				"ext_data_control_manager_v1" => state.manager = Some(registry.bind(name, 1, qh, ())),
				_ => {},
			}
		}
	}
}

type Applied = watch::Sender<u16>;
pub type Streams = (quinn::SendStream, quinn::RecvStream);

impl Dispatch<wl_callback::WlCallback, Option<Applied>> for Clipboard {
	fn event(
		state: &mut Self,
		_: &wl_callback::WlCallback,
		_: wl_callback::Event,
		applied: &Option<Applied>,
		conn: &Connection,
		qh: &QueueHandle<Self>,
	) {
		if let Some(applied) = applied {
			// KWin has processed set_selection on this connection before the input
			// connection may issue the corresponding paste.
			applied.send_modify(|n| *n = n.wrapping_add(1));
		} else if state.device.is_some() {
			state.ready = true;
		} else if let (Some(manager), Some(seat)) = (&state.manager, &state.seat) {
			state.device = Some(manager.get_data_device(seat, qh, ()));
			// A second sync brackets the initial selection even on compositors that omit an empty one.
			conn.display().sync(qh, None);
		} else {
			state.finished = true;
		}
	}
}

// Wait for the compositor to announce the selection that preceded Ctrl+V.
impl Dispatch<wl_callback::WlCallback, ()> for Clipboard {
	fn event(
		state: &mut Self,
		_: &wl_callback::WlCallback,
		_: wl_callback::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		state.paste_synced = true;
	}
}

impl Dispatch<Offer, ()> for Clipboard {
	fn event(state: &mut Self, _: &Offer, event: offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
		if let offer::Event::Offer { mime_type } = event {
			state.format.add(mime_type);
		}
	}
}

impl Dispatch<Device, ()> for Clipboard {
	event_created_child!(Clipboard, Device, [device::EVT_DATA_OFFER_OPCODE => (Offer, ())]);

	fn event(state: &mut Self, _: &Device, event: device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
		match event {
			// The protocol sends data_offer, its formats, then selection or primary_selection together.
			device::Event::DataOffer { .. } => state.format = Format::Missing,
			device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
			device::Event::Selection { id } => {
				// Supersede a slow transfer even when the new selection is empty or confidential.
				state.read = JoinSet::new();
				if let Some(offer) = id {
					if state.ready && state.receive(&offer).is_err() {
						state.finished = true;
					}
					offer.destroy();
				}
			},
			device::Event::Finished => state.finished = true,
			_ => {},
		}
	}
}

impl Dispatch<Source, Arc<String>> for Clipboard {
	fn event(
		state: &mut Self,
		source: &Source,
		event: source::Event,
		text: &Arc<String>,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			source::Event::Cancelled => source.destroy(),
			source::Event::Send { mime_type, fd }
				if matches!(mime_type.as_str(), PLAIN | UTF8) && state.writes.len() < 8 =>
			{
				if let Ok(mut tx) = pipe::Sender::from_owned_fd(fd) {
					let text = text.clone();
					state.writes.spawn(async move {
						let _ = timeout(TIMEOUT, tx.write_all(text.as_bytes())).await;
					});
				}
			},
			_ => {},
		}
	}
}

/// The viewer's stream arrives through `opened`, after its first byte.
pub async fn host(conn: &quinn::Connection, opened: oneshot::Receiver<Streams>, applied: Applied) -> io::Result<()> {
	let Ok((output, input)) = opened.await else {
		return Ok(());
	};
	exchange(conn, output, input, applied, None).await
}

pub struct Pastes<'a> {
	pub requests: mpsc::Receiver<oneshot::Sender<bool>>,
	pub copies: &'a AtomicU16,
}

pub async fn viewer(conn: &quinn::Connection, pastes: Pastes<'_>) -> io::Result<()> {
	let (mut output, input) = conn.open_bi().await?;
	output.write_all(b"C").await?;
	exchange(conn, output, input, watch::channel(0).0, Some(pastes)).await
}

async fn exchange(
	conn: &quinn::Connection,
	mut output: quinn::SendStream,
	mut input: quinn::RecvStream,
	applied: Applied,
	pastes: Option<Pastes<'_>>,
) -> io::Result<()> {
	let (from_peer, incoming) = mpsc::channel(1);
	let (outgoing, mut to_peer) = mpsc::channel::<String>(1);
	let stopped = output.stopped();
	let send = async {
		while let Some(text) = to_peer.recv().await {
			write(&mut output, text.as_bytes()).await?;
		}
		Ok(())
	};
	let receive = async {
		loop {
			let text = read(&mut input).await?;
			if conn.close_reason().is_some() || from_peer.send(text).await.is_err() {
				return Ok(());
			}
		}
	};
	tokio::select! {
		_ = stopped, if pastes.is_some() => Ok(()),
		res = send => res,
		res = receive => res,
		res = run(incoming, outgoing, applied, pastes) => res.map_err(io::Error::other),
	}
}

/// Use fresh bounded channels. Drop this future and both channels on disconnect.
async fn run(
	mut from_client: mpsc::Receiver<String>,
	to_client: mpsc::Sender<String>,
	applied: Applied,
	mut pastes: Option<Pastes<'_>>,
) -> Result<(), String> {
	let conn = Connection::connect_to_env().map_err(|_| "cannot connect to Wayland")?;
	let fd = AsyncFd::new(conn.as_fd()).map_err(|_| "cannot watch Wayland")?;
	let mut queue = conn.new_event_queue::<Clipboard>();
	let qh = queue.handle();
	conn.display().get_registry(&qh, ());
	conn.display().sync(&qh, None);
	let mut state = Clipboard::default();
	let deadline = Instant::now() + TIMEOUT;
	let mut paste: Option<oneshot::Sender<bool>> = None;
	let mut valid = true;
	loop {
		queue
			.dispatch_pending(&mut state)
			.map_err(|_| "Wayland dispatch failed")?;
		if state.finished {
			return Err("Wayland clipboard unavailable".into());
		}
		if state.paste_synced
			&& state.read.is_empty()
			&& let Some(reply) = paste.take()
		{
			let _ = reply.send(valid);
		}
		queue.flush().map_err(|_| "Wayland flush failed")?;
		let Some(guard) = queue.prepare_read() else { continue };
		tokio::select! {
			biased;
			_ = sleep_until(deadline), if !state.ready => return Err("Wayland clipboard timed out".into()),
			result = fd.readable() => {
				let mut ready = result.map_err(|_| "Wayland poll failed")?;
				match guard.read() {
					Ok(_) => {},
					Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => ready.clear_ready(),
					Err(_) => return Err("Wayland read failed".into()),
				}
			},
			Some(reply) = async { pastes.as_mut().unwrap().requests.recv().await },
				if pastes.is_some() && state.ready && paste.is_none() => {
				paste = Some(reply);
				state.paste_synced = false;
				conn.display().sync(&qh, ());
			},
			next = from_client.recv(), if state.ready => {
				let Some(text) = next else { return Ok(()) };
				// A viewer copy in progress takes precedence over a delayed host write.
				if pastes.is_some() && !state.read.is_empty() { continue }
				valid = true;
				state.read = JoinSet::new();
				let source = state.manager.as_ref().unwrap().create_data_source(&qh, Arc::new(text));
				for mime in [UTF8, PLAIN, OUR_COPY] {
					source.offer(mime.into());
				}
				state.device.as_ref().unwrap().set_selection(Some(&source));
				conn.display().sync(&qh, Some(applied.clone()));
			},
			Some(result) = state.read.join_next() => {
				valid = result.ok().flatten().is_some_and(|text| {
					!text.is_empty() && text.len() <= LIMIT && !text.contains('\0') && to_client.try_send(text).is_ok()
				});
				if valid && let Some(viewer) = &pastes {
					viewer.copies.fetch_add(1, Ordering::Relaxed);
				}
			},
			Some(_) = state.writes.join_next() => {},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn format(types: &[&str]) -> Option<String> {
		let mut format = Format::Missing;
		for mime in types {
			format.add((*mime).into());
		}
		match format {
			Format::Text(mime) => Some(mime),
			_ => None,
		}
	}

	#[test]
	fn requests_only_plain_text_and_honors_markers_in_any_order() {
		assert_eq!(format(&[PLAIN, "text/html", UTF8]).as_deref(), Some(UTF8));
		assert_eq!(
			format(&["UTF8_STRING", "STRING", "TEXT"]).as_deref(),
			Some("UTF8_STRING")
		);
		assert!(format(&["text/html"]).is_none());
		for blocked in [
			"x-kde-passwordManagerHint",
			"text/uri-list",
			"application/x-kde-onlyReplaceEmpty",
			"application/x-secret",
			OUR_COPY,
		] {
			assert!(format(&[blocked, UTF8]).is_none());
			assert!(format(&[PLAIN, blocked, UTF8]).is_none());
		}
	}
}
