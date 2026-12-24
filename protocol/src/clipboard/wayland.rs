//! One Wayland connection per authenticated session, and one for `lend`. Only that one reads what was there before, to
//! give it back.

use std::io::{self, ErrorKind};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, unix::AsyncFd};
use tokio::net::unix::pipe;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
	ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1 as Device},
	ext_data_control_manager_v1::ExtDataControlManagerV1 as Manager,
	ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1 as Offer},
	ext_data_control_source_v1::{self as source, ExtDataControlSourceV1 as Source},
};

use super::{LIMIT, read, write};
const TIMEOUT: Duration = Duration::from_secs(2);
/// A larger copy is not worth holding: leave it alone.
const COPY_LIMIT: u64 = 1024 * 1024;
const PLAIN: &str = "text/plain";
const UTF8: &str = "text/plain;charset=utf-8";
const OUR_COPY: &str = "application/x-lumen-clipboard";
/// Chrome and everything built on it mark each copy with its frame, and with the address of the page if there is one.
const FRAME: &str = "chromium/x-internal-source-rfh-token";
const ADDRESS: &str = "chromium/x-source-url";
/// Clipboard histories skip an entry that says "secret" here.
const SECRET: &str = "x-kde-passwordManagerHint";

/// Everything a copy holds, by format.
type Formats = Vec<(String, Arc<[u8]>)>;

/// Inspect the whole offer before requesting bytes. Unknown companions include file lists,
/// password-manager hints, Klipper restores and our own source marker.
#[derive(Default)]
struct Format {
	names: Vec<String>,
	text: Option<String>,
	blocked: bool,
	frame: bool,
	address: bool,
}

impl Format {
	fn add(&mut self, mime: String) {
		if !self.names.contains(&mime) {
			self.names.push(mime.clone()); // Chrome lists one twice.
		}
		match mime.as_str() {
			// Konsole offers HTML alongside plain text by default. Never request it.
			"TEXT" | "STRING" | "COMPOUND_TEXT" | "text/html" => {},
			FRAME => self.frame = true,
			ADDRESS => self.address = true,
			_ if mime.eq_ignore_ascii_case(UTF8) || mime.eq_ignore_ascii_case("text/plain; charset=utf-8") => {
				self.text = Some(mime);
			},
			_ if mime.eq_ignore_ascii_case(PLAIN) || mime == "UTF8_STRING" => _ = self.text.get_or_insert(mime),
			_ => self.blocked = true,
		}
	}

	/// The text to request, and whether it comes from Chrome. Only `lend` reads such a copy, after its address.
	fn text(&self) -> Option<(String, bool)> {
		let blocked = self.blocked || self.frame && !self.address;
		self.text.clone().filter(|_| !blocked).map(|text| (text, self.address))
	}
}

/// An extension can't mark a password it copies. Only this address tells its copy from one made on a page.
async fn from_a_page(address: impl AsyncRead + Unpin) -> bool {
	const EXTENSION: &[u8] = b"chrome-extension:";
	let mut start = Vec::new();
	let mut address = address.take(EXTENSION.len() as u64);
	matches!(timeout(TIMEOUT, address.read_to_end(&mut start)).await, Ok(Ok(1..)))
		&& !start.eq_ignore_ascii_case(EXTENSION)
}

struct Copy(Offer, Connection);

impl Copy {
	fn request(&self, mime: &str) -> io::Result<pipe::Receiver> {
		let (rx, tx) = io::pipe()?;
		self.0.receive(mime.into(), tx.as_fd());
		self.1.flush().map_err(io::Error::other)?;
		pipe::Receiver::from_owned_fd(rx.into())
	}
}

impl Drop for Copy {
	fn drop(&mut self) {
		self.0.destroy();
	}
}

#[derive(Default)]
struct Clipboard {
	manager: Option<Manager>,
	seat: Option<WlSeat>,
	device: Option<Device>,
	ready: bool,
	finished: bool,
	/// Syncs KWin hasn't answered. After a timeout, a late answer must not count for the next one.
	unanswered: usize,
	/// Only for `lend`: keep the offer unread, and know which source is ours.
	lending: bool,
	offer: Option<(Copy, Format)>,
	ours: Option<ObjectId>,
	/// When programs read what we offer.
	reads: Vec<Instant>,
	format: Format,
	read: JoinSet<Option<String>>,
	writes: JoinSet<()>,
}

impl Clipboard {
	/// Offer a copy, or empty the clipboard. Our mark keeps it from being sent to a viewer.
	fn own(&mut self, copy: Formats, qh: &QueueHandle<Self>) {
		let source = (!copy.is_empty()).then(|| {
			let manager = self.manager.as_ref().unwrap();
			let source = manager.create_data_source(qh, copy.clone());
			for (mime, _) in copy {
				source.offer(mime);
			}
			source.offer(OUR_COPY.into());
			source
		});
		self.ours = source.as_ref().map(|source| source.id());
		self.device.as_ref().unwrap().set_selection(source.as_ref());
	}

	/// Read a copy for the viewer. Those from Chrome stay on the desktop: nothing marks a password copied from a page.
	fn receive(&mut self, copy: Copy) {
		let Some((mime, false)) = std::mem::take(&mut self.format).text() else {
			return;
		};
		self.read.spawn(async move {
			let mut text = String::new();
			let mut rx = copy.request(&mime).ok()?.take(LIMIT as u64 + 1);
			timeout(TIMEOUT, rx.read_to_string(&mut text)).await.ok()?.ok()?;
			Some(text)
		});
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
		state.unanswered -= 1;
	}
}

impl Dispatch<Offer, ()> for Clipboard {
	fn event(state: &mut Self, _: &Offer, event: offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
		// What Lumen copied for a viewer or gave back can be lent again. Only sync must not send it on.
		if let offer::Event::Offer { mime_type } = event
			&& !(state.lending && mime_type == OUR_COPY)
		{
			state.format.add(mime_type);
		}
	}
}

impl Dispatch<Device, ()> for Clipboard {
	event_created_child!(Clipboard, Device, [device::EVT_DATA_OFFER_OPCODE => (Offer, ())]);

	fn event(state: &mut Self, _: &Device, event: device::Event, _: &(), conn: &Connection, _: &QueueHandle<Self>) {
		match event {
			// The protocol sends data_offer, its formats, then selection or primary_selection together.
			device::Event::DataOffer { .. } => state.format = Format::default(),
			device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
			device::Event::Selection { id } => {
				let copy = id.map(|offer| Copy(offer, conn.clone()));
				if state.lending {
					state.offer = copy.map(|copy| (copy, std::mem::take(&mut state.format)));
					return;
				}
				// Supersede a slow transfer even when the new selection is empty or confidential.
				state.read = JoinSet::new();
				if let Some(copy) = copy
					&& state.ready
				{
					state.receive(copy);
				}
			},
			device::Event::Finished => state.finished = true,
			_ => {},
		}
	}
}

impl Dispatch<Source, Formats> for Clipboard {
	fn event(
		state: &mut Self,
		source: &Source,
		event: source::Event,
		copy: &Formats,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			source::Event::Cancelled => {
				state.ours.take_if(|id| *id == source.id());
				source.destroy();
			},
			source::Event::Send { mime_type, fd } if state.writes.len() < 16 => {
				if mime_type != SECRET {
					state.reads.push(Instant::now());
				}
				if let Some((_, bytes)) = copy.iter().find(|(mime, _)| *mime == mime_type)
					&& let Ok(mut tx) = pipe::Sender::from_owned_fd(fd)
				{
					let bytes = bytes.clone();
					state.writes.spawn(async move {
						let _ = timeout(TIMEOUT, tx.write_all(&bytes)).await;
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
		if state.unanswered == 0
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
				state.unanswered += 1;
				conn.display().sync(&qh, ());
			},
			next = from_client.recv(), if state.ready => {
				let Some(text) = next else { return Ok(()) };
				// A viewer copy in progress takes precedence over a delayed host write.
				if pastes.is_some() && !state.read.is_empty() { continue }
				valid = true;
				state.read = JoinSet::new();
				state.own(text_only(text), &qh);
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

/// A text to paste, or None for the user's copy back, and where the steps for it go.
pub type Order = (Option<String>, mpsc::Sender<Step>);

/// What the session must do for its order.
pub enum Step {
	/// The clipboard holds the text. Press Ctrl+V, and say whether you did.
	Paste(oneshot::Sender<bool>),
	/// Whether the program took the text, or whether the user's copy is back.
	Done(bool),
}

/// How long a program may take to read the text, and to read it again. Chrome reads up to three times for one paste
/// and uses the last, on a busy machine 0.3 s later.
const TAKEN: Duration = Duration::from_secs(1);
/// Another text may follow this long after the last read if there were as many as for the paste before.
const QUIET: Duration = Duration::from_millis(150);
/// The user's copy must never land in a text in place of a character. So it comes back only this long after the last
/// read, or when the viewer may need it. A program that hasn't read by then hangs, and for a while gets nothing.
const SLOW: Duration = Duration::from_secs(10);
const HANGS: Duration = Duration::from_secs(60);

/// Paste texts through the clipboard for programs that ignore typed characters. Afterwards the user's copy goes back
/// with every format it had. If it can't, or if it may be a password, the clipboard stays untouched. Serves one session
/// after the other, because the copy can still be out when the next one starts.
pub async fn lend(mut orders: mpsc::Receiver<Order>) -> Result<(), String> {
	let conn = Connection::connect_to_env().map_err(|_| "cannot connect to Wayland")?;
	let mut lender = Lender {
		fd: AsyncFd::new(conn.as_fd()).map_err(|_| "cannot watch Wayland")?,
		queue: conn.new_event_queue(),
		state: Clipboard {
			lending: true,
			..Default::default()
		},
		copy: Formats::new(),
		lent: None,
		silent: false,
		usual: 2,
		conn: conn.clone(),
	};
	conn.display().get_registry(&lender.queue.handle(), ());
	conn.display().sync(&lender.queue.handle(), None);
	if !lender.until(Instant::now() + TIMEOUT, |c| c.ready).await? {
		return Err("Wayland clipboard timed out".into());
	}
	loop {
		let last = lender.state.reads.last().copied();
		let end = match lender.lent {
			Some(since) if !lender.silent => (last.unwrap_or(since) + SLOW).min(since + HANGS),
			Some(since) => last.map_or(since + HANGS, |last| last + TAKEN),
			None => Instant::now() + SLOW,
		};
		let (watch, reads) = (lender.lent.is_some(), lender.state.reads.len());
		tokio::select! {
			order = orders.recv() => match order {
				None => return Ok(()),
				Some((None, steps)) => {
					lender.settle(usize::MAX).await?;
					// KWin may not have answered the last time either.
					let back = (lender.silent || lender.give_back().await?)
						&& (lender.state.unanswered == 0 || lender.sync().await?);
					let _ = steps.send(Step::Done(back)).await;
				},
				Some((Some(text), steps)) => {
					let taken = lender.paste(text, &steps).await?;
					let _ = steps.send(Step::Done(taken)).await;
				},
			},
			changed = lender.until(end, |c| watch && c.ours.is_none() || c.reads.len() != reads) => {
				if !changed? || lender.state.ours.is_none() {
					lender.give_back().await?;
				}
			},
		}
	}
}

struct Lender<'a> {
	conn: Connection,
	fd: AsyncFd<std::os::fd::BorrowedFd<'a>>,
	queue: EventQueue<Clipboard>,
	state: Clipboard,
	/// The user's copy, since when something else stands in its place, and whether that is empty.
	copy: Formats,
	lent: Option<Instant>,
	silent: bool,
	/// Reads for the last paste.
	usual: usize,
}

impl Lender<'_> {
	/// False if the text can't be lent or no program took it.
	async fn paste(&mut self, text: String, steps: &mpsc::Sender<Step>) -> Result<bool, String> {
		self.settle(self.usual).await?;
		if !self.sync().await? {
			return Ok(false);
		}
		if self.state.ours.is_none() {
			let Ok(Some(kept)) = timeout(TAKEN, self.keep()).await else {
				return Ok(false);
			};
			let read = self.state.offer.take();
			if !self.sync().await? || self.state.offer.is_some() {
				self.state.offer = self.state.offer.take().or(read);
				return Ok(false); // The user copied something else meanwhile, or may have.
			}
			self.copy = kept;
		}
		self.state.own(hidden(text_only(text)), &self.queue.handle());
		let placed = self.sync().await?;
		let hangs = self.silent || self.lent.is_some() && self.state.reads.is_empty();
		self.state.reads.clear();
		(self.lent, self.silent) = (Some(Instant::now()), false);
		let (pressed, answer) = oneshot::channel();
		if !placed || steps.send(Step::Paste(pressed)).await.is_err() || answer.await != Ok(true) {
			// Nobody pastes it: KWin stands still, the session is over, or another window is active. But a program that
			// hangs can still read.
			if !hangs {
				self.state.reads.push(Instant::now());
			}
			self.give_back().await?;
			return Ok(false);
		}
		self.until(Instant::now() + TAKEN, |c| !c.reads.is_empty() && c.writes.is_empty())
			.await
	}

	/// Wait until the program is done with the text. Input waits meanwhile, so never for long.
	async fn settle(&mut self, usual: usize) -> Result<(), String> {
		let limit = Instant::now() + 2 * TAKEN;
		while let Some(since) = self.lent
			&& !self.silent
			&& self.state.ours.is_some()
			&& Instant::now() < limit
		{
			let reads = self.state.reads.len();
			let end = *self.state.reads.last().unwrap_or(&since) + if reads < usual { TAKEN } else { QUIET };
			let more = |c: &Clipboard| c.ours.is_none() || c.reads.len() != reads;
			if !self.until(end.min(limit), more).await? {
				self.usual = reads.max(1);
				break;
			}
		}
		Ok(())
	}

	/// Put the user's copy back, unless they have copied something else. If no program has read the text, one may hang
	/// and still will: then only the names of the formats go back for now, without content. False if KWin stands still.
	async fn give_back(&mut self) -> Result<bool, String> {
		if self.lent.is_none() {
			return Ok(true);
		}
		if !self.sync().await? {
			return Ok(false); // The user may have copied something. Try again later.
		}
		self.lent = None;
		self.silent = !self.silent && self.state.reads.is_empty() && self.state.ours.is_some();
		if self.state.ours.is_none() {
			return Ok(true);
		}
		let mut copy = self.copy.clone();
		if self.silent {
			self.lent = Some(Instant::now());
			copy.iter_mut().for_each(|(_, bytes)| *bytes = Arc::new([]));
			copy = hidden(copy);
		}
		self.state.reads.clear();
		self.state.own(copy, &self.queue.handle());
		self.sync().await
	}

	/// Serve Wayland until `done` or the time is up.
	async fn until(&mut self, end: Instant, done: impl Fn(&Clipboard) -> bool) -> Result<bool, String> {
		loop {
			let failed = |_| "Wayland clipboard failed".to_string();
			self.queue.dispatch_pending(&mut self.state).map_err(failed)?;
			if self.state.finished {
				return Err("Wayland clipboard unavailable".into());
			}
			if done(&self.state) {
				return Ok(true);
			}
			self.queue.flush().map_err(|_| "Wayland flush failed")?;
			let Some(guard) = self.queue.prepare_read() else {
				continue;
			};
			tokio::select! {
				result = self.fd.readable() => {
					let mut ready = result.map_err(|_| "Wayland poll failed")?;
					match guard.read() {
						Ok(_) => {},
						Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => ready.clear_ready(),
						Err(_) => return Err("Wayland read failed".into()),
					}
				},
				Some(_) = self.state.writes.join_next() => {},
				_ = sleep_until(end) => return Ok(false),
			}
		}
	}

	/// False if KWin doesn't answer in time. Then nobody knows what is on the clipboard.
	async fn sync(&mut self) -> Result<bool, String> {
		self.state.unanswered += 1;
		self.conn.display().sync(&self.queue.handle(), ());
		self.until(Instant::now() + TIMEOUT, |c| c.unanswered == 0).await
	}

	/// All of the user's copy, or None if it must stay as it is. Nothing at all is a copy too.
	async fn keep(&self) -> Option<Formats> {
		let Some((copy, format)) = &self.state.offer else {
			return Some(Formats::new());
		};
		let (_, address) = format.text()?;
		if address && !from_a_page(copy.request(ADDRESS).ok()?).await {
			return None;
		}
		let (mut left, mut kept) = (COPY_LIMIT, Formats::new());
		for mime in &format.names {
			let mut bytes = Vec::new();
			let mut rx = copy.request(mime).ok()?.take(left + 1);
			left = left.checked_sub(rx.read_to_end(&mut bytes).await.ok()? as u64)?;
			kept.push((mime.clone(), bytes.into()));
		}
		Some(kept)
	}
}

/// Clipboard histories leave this out.
fn hidden(mut copy: Formats) -> Formats {
	copy.push((SECRET.into(), (*b"secret").into()));
	copy
}

fn text_only(text: String) -> Formats {
	let text: Arc<[u8]> = text.into_bytes().into();
	[UTF8, PLAIN].map(|mime| (mime.into(), text.clone())).into()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The text to request, and whether it comes from Chrome.
	fn format(types: &[&str]) -> Option<(String, bool)> {
		let mut format = Format::default();
		for mime in types {
			format.add((*mime).into());
		}
		format.text()
	}

	const CHROME: [&str; 7] = [PLAIN, UTF8, "UTF8_STRING", FRAME, "TEXT", "STRING", ADDRESS];

	#[test]
	fn tells_a_chrome_copy_apart_and_refuses_it_without_its_address_or_with_a_password_mark() {
		assert_eq!(format(&CHROME), Some((UTF8.into(), true)));
		assert!(format(&CHROME[..6]).is_none());
		for at in 0..=CHROME.len() {
			let mut marked = CHROME.to_vec();
			marked.insert(at, "x-kde-passwordManagerHint");
			assert!(format(&marked).is_none());
		}
	}

	#[tokio::test(start_paused = true)]
	async fn an_address_must_arrive_in_time_and_not_belong_to_an_extension() {
		for (address, ends, page) in [
			("https://example.com/", true, true),
			("https://example.com/", false, true), // Its start is enough.
			("file:", true, true),
			("chrome-extension://abc/popup.html", true, false),
			("chrome-extension://abc/popup.html", false, false),
			("", true, false),
			("", false, false),
			("https:", false, false),
		] {
			let (mut tx, rx) = tokio::io::duplex(64);
			tx.write_all(address.as_bytes()).await.unwrap();
			let _open = (!ends).then_some(tx);
			assert_eq!(from_a_page(rx).await, page, "{address:?} {ends}");
		}
	}

	#[test]
	fn requests_only_plain_text_and_honors_markers_in_any_order() {
		assert_eq!(format(&[PLAIN, "text/html", UTF8]), Some((UTF8.into(), false)));
		assert_eq!(
			format(&["UTF8_STRING", "STRING", "TEXT"]),
			Some(("UTF8_STRING".into(), false))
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
