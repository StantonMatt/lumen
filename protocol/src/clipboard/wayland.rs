//! One Wayland connection per authenticated session, and one for `lend`. Only that one reads what was there before, to
//! give it back.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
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
/// Programs that pass each copy on to other devices leave one with this mark alone.
const CONCEALED: &str = "application/x-nspasteboard-concealed-type";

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
	/// The user's copy, and whether a text stands in its place.
	copy: Formats,
	lent: bool,
	/// Programs that were sent a text, the latest last. As long as they are listed they never get the user's copy.
	sent: Vec<Sent>,
	/// How often the last program read one text.
	usual: usize,
	/// Another program may have got the last Ctrl+V, so nobody gets the copy.
	astray: bool,
	open: Option<Open>,
	/// Reads whose program is still being looked up, and the last one that waited for nothing.
	asked: JoinSet<Asked>,
	other: u32,
	format: Format,
	read: JoinSet<Option<String>>,
	writes: JoinSet<()>,
}

/// A program that was sent a text.
struct Sent {
	pid: u32,
	text: Arc<[u8]>,
	/// When Ctrl+V was pressed for it, and when it last read.
	pressed: Instant,
	last: Instant,
	/// How often it has read this text, and how often it read the one before.
	reads: usize,
	usual: usize,
	/// Whether it has passed on what it last read, and whether another text went ahead although it may still need this one.
	rested: bool,
	skipped: bool,
}

impl Sent {
	fn owes_a_read(&self) -> bool {
		self.reads < self.usual || self.skipped
	}
}

/// The program into which the user pastes the copy themself, since when and for how long, and how many reads end its
/// waiting.
#[derive(Clone, Copy)]
struct Open {
	pid: u32,
	since: Instant,
	time: Duration,
	left: usize,
}

/// A read: the format, where the answer goes, what was offered, and who reads.
type Asked = (String, OwnedFd, Formats, Option<Reader>);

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

	/// Everybody gets what is meant for them: a program that was sent a text gets only that, any other the user's copy.
	fn answer(&mut self, (mime, pipe, offered, reader): Asked) {
		let find = |copy: &Formats| {
			copy.iter()
				.find(|(name, _)| *name == mime)
				.map(|(_, bytes)| bytes.clone())
		};
		let text = offered.iter().any(|(name, _)| name == SECRET);
		let open = self.open.filter(|open| open.since.elapsed() < open.time);
		// KWin reads for programs under Xwayland, and the kernel doesn't show that. Only a paste of the user's own tells
		// that this isn't a program that waits.
		let invited = open.is_some_and(|open| self.sent.iter().all(|sent| sent.pid != open.pid));
		let waiting = match &reader {
			_ if self.astray => self.sent.last_mut(),
			Some(Reader { of: Some(pid), .. }) => self.sent.iter_mut().find(|sent| sent.pid == *pid),
			_ => None,
		};
		let of = reader.as_ref().and_then(|reader| reader.of);
		let bytes = match (waiting, open) {
			(Some(sent), Some(mut open)) if open.pid == sent.pid && !text => {
				open.left = open.left.saturating_sub(1);
				self.sent.retain(|sent| sent.pid != open.pid || open.left > 0);
				self.open = Some(open);
				find(&offered)
			},
			(Some(sent), _) => {
				let wanted = text || sent.owes_a_read() || sent.last.elapsed() < SLOW;
				let wanted = wanted && ![FRAME, ADDRESS].contains(&mime.as_str());
				if wanted {
					(sent.reads, sent.last) = (sent.reads + 1, Instant::now());
					sent.usual = sent.usual.max(sent.reads);
					(sent.rested, sent.skipped) = (false, false);
					self.usual = sent.usual;
				}
				wanted.then(|| sent.text.clone())
			},
			(None, _) if reader.is_none() && !invited => None,
			// The user has just copied something else. This program was still waiting when it asked.
			(None, open) if !text && of.is_some() && of != open.map(|open| open.pid) => None,
			(None, _) => {
				self.other = reader.map_or(self.other, |reader| reader.pid);
				// A program that waited until just now still gets what it asked for.
				if text && of.is_none() {
					plain(&self.copy)
				} else {
					find(&offered)
				}
			},
		};
		if let Some(bytes) = bytes {
			self.write(pipe, bytes);
		}
	}

	fn write(&mut self, pipe: OwnedFd, bytes: Arc<[u8]>) {
		if let Ok(mut tx) = pipe::Sender::from_owned_fd(pipe) {
			self.writes.spawn(async move {
				let _ = timeout(TIMEOUT, tx.write_all(&bytes)).await;
			});
		}
	}

	/// When the user's copy comes back with every format, or a program has waited long enough.
	fn due(&self) -> Option<Instant> {
		let last = self.sent.last()?;
		Some(if self.lent {
			(last.last + SLOW).min(last.pressed + HANGS)
		} else {
			self.sent[0].pressed + FORGET
		})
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
				if state.ours.take_if(|id| *id == source.id()).is_some() {
					(state.lent, state.astray) = (false, false); // The user has copied something else.
					state.sent.clear();
				}
				source.destroy();
			},
			source::Event::Send { mime_type, fd } if state.writes.len() + state.asked.len() < 16 => {
				let mark = [SECRET, CONCEALED].contains(&mime_type.as_str());
				if !mark && (state.lent || !state.sent.is_empty()) {
					let (copy, other) = (copy.clone(), state.other);
					let sent: Vec<u32> = state.sent.iter().map(|sent| sent.pid).collect();
					state.asked.spawn_blocking(move || {
						let reader = reader(&fd, &sent, other);
						(mime_type, fd, copy, reader)
					});
				} else if let Some((_, bytes)) = copy.iter().find(|(mime, _)| *mime == mime_type) {
					state.write(fd, bytes.clone());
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

/// A text to paste, or None if the user pastes their copy, the process whose window gets it, and where the steps go.
pub type Order = (Option<String>, u32, mpsc::Sender<Step>);

/// What the session must do for its order.
pub enum Step {
	/// The clipboard holds the text. Press Ctrl+V, and say whether the same window was active right afterwards. None if
	/// you didn't press it.
	Paste(oneshot::Sender<Option<bool>>),
	/// Whether the program took the text, or whether the user's copy is back.
	Done(bool),
}

/// How long a program may take to read the text, and to read it again. Chrome reads up to three times for one paste
/// and uses the last, on a busy machine 0.3 s later.
const TAKEN: Duration = Duration::from_secs(1);
/// Another text may follow this long after the last read if there were as many as for the text before.
const QUIET: Duration = Duration::from_millis(150);
/// The user's copy comes back with every format this long after the last read. If the program is still busy, that takes
/// longer, but never too long.
const SLOW: Duration = Duration::from_secs(10);
const HANGS: Duration = Duration::from_secs(60);
/// Nothing shows when a program that hangs has given up a paste. So for this long it can't get the user's copy, unless
/// the user pastes there themself or copies something else.
const FORGET: Duration = Duration::from_secs(600);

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
			usual: 2,
			..Default::default()
		},
		conn: conn.clone(),
	};
	conn.display().get_registry(&lender.queue.handle(), ());
	conn.display().sync(&lender.queue.handle(), None);
	if !lender.until(Instant::now() + TIMEOUT, |c| c.ready).await? {
		return Err("Wayland clipboard timed out".into());
	}
	loop {
		let due = lender.state.due();
		tokio::select! {
			order = orders.recv() => {
				let Some((text, pid, steps)) = order else { return Ok(()) };
				let done = match text {
					Some(text) => lender.paste(text, pid, &steps).await?,
					None => lender.open(pid).await?,
				};
				let _ = steps.send(Step::Done(done)).await;
			},
			changed = async {
				lender.look().await?;
				lender.until(due.unwrap_or_else(|| Instant::now() + FORGET), |c| c.due() != due).await
			} => {
				if !changed? {
					if let Some(sent) = lender.state.sent.last_mut() {
						let pid = sent.pid;
						if !aside(move || rested(pid, true)).await? {
							if lender.state.lent && sent.pressed.elapsed() < HANGS {
								sent.last += TAKEN; // It may still need the text. Others get the copy's all along.
								continue;
							}
						} else if sent.reads > 0 {
							// It's done, although it may have read less often than expected.
							(sent.usual, sent.skipped) = (sent.reads, false);
							lender.state.usual = sent.usual;
						}
					}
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
}

impl Lender<'_> {
	/// False if the text can't be lent or the program doesn't want it. One that is busy will still take it.
	async fn paste(&mut self, text: String, pid: u32, steps: &mpsc::Sender<Step>) -> Result<bool, String> {
		// Its reads must be told from others'. Under Xwayland they can't be.
		let seen = move || {
			let pages = pages(pid).unwrap_or_default();
			fs::read_dir(format!("/proc/{pid}/fd")).is_ok() && !pages.is_empty() && pages.iter().all(|page| page.1)
		};
		let known = self.state.sent.iter().any(|sent| sent.pid == pid);
		if !(known || aside(seen).await?) || !self.settle(false).await? || !self.sync().await? {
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
			self.state.copy = kept;
		}
		let state = &mut self.state;
		let astray = std::mem::replace(&mut state.astray, true) && !state.sent.is_empty();
		let before = state.sent.iter().position(|sent| sent.pid == pid);
		let before = before.map(|at| state.sent.remove(at));
		let usual = before.as_ref().map_or(state.usual, |sent| sent.usual);
		let (now, offer) = (Instant::now(), hidden(text_only(text)));
		state.sent.push(Sent {
			pid,
			text: offer[0].1.clone(),
			pressed: now,
			last: now,
			reads: 0,
			usual,
			rested: false,
			skipped: false,
		});
		(state.lent, state.open) = (true, None);
		state.own(offer, &self.queue.handle());
		let (pressed, answer) = oneshot::channel();
		let asked = self.sync().await? && steps.send(Step::Paste(pressed)).await.is_ok();
		let Some(landed) = (if asked { answer.await.ok().flatten() } else { None }) else {
			// Nobody pastes it: KWin stands still, the session is over, or another window is active.
			self.state.astray = astray;
			// Its entry goes only once the copy is back, because nothing else would bring that back.
			if self.give_back().await? && self.state.sent.pop_if(|sent| sent.pid == pid).is_some() {
				self.state.sent.extend(before);
				self.state.sent.sort_by_key(|sent| sent.pressed);
			}
			return Ok(false);
		};
		self.state.astray = astray || !landed;
		if let Some(sent) = self.state.sent.last_mut() {
			(sent.pressed, sent.last, sent.reads) = (Instant::now(), Instant::now(), 0);
		}
		let taken = |c: &Clipboard| c.sent.last().is_none_or(|sent| sent.reads > 0) && c.writes.is_empty();
		Ok(self.until(Instant::now() + TAKEN, taken).await? || !aside(move || rested(pid, true)).await?)
	}

	/// The user pastes their copy into this program. False if KWin doesn't answer, or if the program still needs a text:
	/// then that would become the copy too.
	async fn open(&mut self, pid: u32) -> Result<bool, String> {
		if !self.settle(true).await? {
			return Ok(false);
		}
		let sent: Vec<u32> = self.state.sent.iter().map(|sent| sent.pid).collect();
		let owner = owner(pid, &sent);
		let waiting = self.state.sent.iter().find(|sent| owner == Some(sent.pid));
		let owes = |sent: &Sent| sent.owes_a_read() && sent.pressed.elapsed() < HANGS;
		let waiting = waiting.map(|sent| (sent.pid, owes(sent), sent.usual));
		let pid = waiting.map_or(pid, |(pid, ..)| pid);
		let (time, left) = match waiting {
			Some((_, _, usual)) if aside(move || rested(pid, true)).await? => (SLOW, usual),
			Some((_, true, _)) => return Ok(false),
			Some(_) => (TAKEN, usize::MAX), // It may never stop working. Another of its windows may yet read for a text.
			None => (SLOW, 0),
		};
		let state = &mut self.state;
		// Chrome reads an offer only once. After that it must be a new one, but not while the paste before is still going on.
		let going_on = state
			.open
			.is_some_and(|open| open.pid == pid && open.since.elapsed() < open.time);
		let anew = state.lent || state.astray || waiting.is_some() && !going_on;
		state.astray = false;
		state.open = Some(Open {
			pid,
			since: Instant::now(),
			time,
			left,
		});
		let back = !anew || self.give_back().await?;
		// KWin may not have answered the last time either.
		Ok(back && (self.state.unanswered == 0 || self.sync().await?))
	}

	/// See right away whether the program has passed on the last text, so that the next one needn't wait for that.
	async fn look(&mut self) -> Result<(), String> {
		let state = &self.state;
		let sent = state
			.sent
			.last()
			.filter(|sent| state.lent && !sent.rested && sent.reads >= sent.usual);
		let Some((pid, reads, ready)) = sent.map(|sent| (sent.pid, sent.reads, sent.last + QUIET)) else {
			return Ok(());
		};
		let same = |sent: &Sent| sent.reads == reads;
		if !self.until(ready, |c| !c.sent.last().is_some_and(same)).await?
			&& aside(move || rested(pid, false)).await?
			&& let Some(sent) = self.state.sent.last_mut().filter(|sent| same(sent))
		{
			sent.rested = true;
		}
		Ok(())
	}

	/// Wait until the program is done with the last text. If the clipboard changes before that, Chrome drops the paste.
	/// Input waits meanwhile, so never for long. False if the program may still need it. For another text it's enough that
	/// the program has read as often as usual, because a page may never stop working.
	async fn settle(&mut self, with_pages: bool) -> Result<bool, String> {
		let limit = Instant::now() + 2 * TAKEN;
		// Neither may a text cut off the user's own paste just before it.
		if let Some(Open { pid, since, .. }) = self
			.state
			.open
			.filter(|open| !with_pages && open.since.elapsed() < SLOW)
		{
			let mut ready = since + QUIET;
			while !self.until(ready.min(limit), |_| false).await?
				&& Instant::now() < limit
				&& !(aside(move || rested(pid, true)).await? && self.sync().await? && self.state.asked.is_empty())
			{
				ready = Instant::now() + Duration::from_millis(5);
			}
		}
		while self.state.lent
			&& let Some(sent) = self.state.sent.last()
		{
			let (pid, reads, last, now) = (sent.pid, sent.reads, sent.last, Instant::now());
			let enough = reads >= sent.usual;
			let ready = last + if enough { QUIET } else { TAKEN };
			let known = enough && !with_pages && sent.rested;
			let mut done = now >= ready && (known || aside(move || rested(pid, with_pages || !enough)).await?);
			// It may have read meanwhile.
			done = done && self.sync().await? && self.state.asked.is_empty();
			let Some(sent) = self.state.sent.last_mut().filter(|sent| sent.reads == reads) else {
				continue;
			};
			let hangs = sent.pressed.elapsed() > SLOW;
			if done || hangs || now >= limit {
				if reads > 0 && (done || !with_pages) {
					(sent.usual, self.state.usual) = (reads, reads); // Another field may read less often.
					sent.skipped = !done && (sent.skipped || !enough);
				}
				return Ok(done || with_pages && !sent.owes_a_read() || hangs);
			}
			let next = ready.max(now + Duration::from_millis(5)).min(limit);
			let more = |c: &Clipboard| c.sent.last().is_none_or(|sent| sent.reads != reads);
			self.until(next, more).await?;
		}
		Ok(true)
	}

	/// Put the user's copy back, unless they have copied something else. False if KWin stands still.
	async fn give_back(&mut self) -> Result<bool, String> {
		if self.state.sent.is_empty() {
			return Ok(true);
		}
		if !self.sync().await? {
			return Ok(false); // The user may have copied something. Try again later.
		}
		if self.state.ours.is_none() {
			return Ok(true);
		}
		let mut copy = self.state.copy.clone();
		if copy.is_empty() {
			self.state.sent.clear();
		} else {
			copy.push((CONCEALED.into(), Arc::new([]))); // It isn't new.
		}
		self.state.sent.retain(|sent| sent.pressed.elapsed() < FORGET);
		self.state.lent = false;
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
				Some(Ok(asked)) = self.state.asked.join_next() => self.state.answer(asked),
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

/// Looking at programs takes some milliseconds.
async fn aside<T: Send + 'static>(look: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
	let look = tokio::task::spawn_blocking(look).await;
	look.map_err(|_| "cannot look at programs".into())
}

/// The process that reads from a pipe, and which of the waiting programs it belongs to.
struct Reader {
	pid: u32,
	of: Option<u32>,
}

/// Who holds the reading end of a pipe. None if the kernel doesn't show it.
fn reader(pipe: &OwnedFd, waiting: &[u32], other: u32) -> Option<Reader> {
	let pipe = fs::read_link(format!("/proc/self/fd/{}", pipe.as_raw_fd())).ok()?;
	let reads = |pid: &u32| {
		let files = fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten();
		files
			.filter(|file| fs::read_link(file.path()).is_ok_and(|to| to == pipe))
			.any(|file| {
				let info = format!("/proc/{pid}/fdinfo/{}", file.file_name().display());
				let info = fs::read_to_string(info).unwrap_or_default();
				info.lines()
					.any(|line| line.starts_with("flags:") && line.ends_with('0')) // O_RDONLY
			})
	};
	// Looking at all takes 50 ms. Twice, because a program may be handing the pipe to a child.
	let likely = waiting.iter().copied().chain([other]).find(reads);
	let pid = likely.or_else(|| (0..2).find_map(|_| numbers("/proc").into_iter().find(reads)))?;
	let of = owner(pid, waiting);
	reads(&pid).then_some(Reader { pid, of }) // Nobody can tell about one that has ended meanwhile.
}

/// Which of the waiting programs a process is or descends from. The nearest counts, because one program can start another.
/// Otherwise the one that shares a control group with it or with whoever started it. The desktop gives each program one.
fn owner(pid: u32, waiting: &[u32]) -> Option<u32> {
	let group = |pid: u32| fs::read_to_string(format!("/proc/{pid}/cgroup")).ok();
	let parent = |pid: &u32| {
		let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
		let parent = stat.rsplit_once(") ")?.1.split(' ').nth(1)?.parse().ok()?;
		(parent > 1).then_some(parent)
	};
	let line: Vec<u32> = std::iter::successors(Some(pid), parent).collect();
	line.iter().copied().find(|pid| waiting.contains(pid)).or_else(|| {
		let groups: Vec<_> = line.iter().filter_map(|&pid| group(pid)).collect();
		let shares = |&program: &u32| group(program).is_some_and(|own| groups.contains(&own));
		waiting.iter().copied().find(shares)
	})
}

/// All pages of a program, and whether each one says that it runs on Wayland. None if a thread has ended meanwhile: then
/// a page may be missing.
fn pages(pid: u32) -> Option<Vec<(u32, bool)>> {
	let mut found = vec![];
	for thread in numbers(&format!("/proc/{pid}/task")) {
		let children = fs::read_to_string(format!("/proc/{pid}/task/{thread}/children")).ok()?;
		for child in children.split_whitespace().filter_map(|child| child.parse().ok()) {
			let command = fs::read(format!("/proc/{child}/cmdline")).unwrap_or_default();
			let command = String::from_utf8_lossy(&command);
			if command.contains("--type=zygote") {
				found.extend(pages(child)?);
			} else if command.contains("--type=renderer") {
				found.push((child, command.contains("--ozone-platform=wayland")));
			}
		}
	}
	Some(found)
}

/// Whether a program has probably got round to everything, with or without its pages: each thread was asleep at some
/// point, five times over. That's no proof. If it's wrong, a character can get lost.
fn rested(pid: u32, with_pages: bool) -> bool {
	let mut programs = vec![pid];
	if with_pages {
		let Some(pages) = pages(pid) else { return false };
		programs.extend(pages.iter().map(|page| page.0));
	}
	let threads = |pid: &u32| {
		let tasks = format!("/proc/{pid}/task");
		numbers(&tasks)
			.into_iter()
			.map(move |thread| format!("{tasks}/{thread}/stat"))
	};
	let sleeps = |stat: &String| {
		let stat = fs::read_to_string(stat).unwrap_or_default();
		stat.rsplit_once(") ")
			.is_none_or(|(_, state)| state.starts_with(['S', 'X', 'Z']))
	};
	let mut tries = 0..100;
	(0..5).all(|_| {
		let mut busy: Vec<_> = programs.iter().flat_map(threads).collect();
		tries.any(|_| {
			busy.retain(|thread| !sleeps(thread));
			if !busy.is_empty() {
				std::thread::sleep(Duration::from_millis(1));
			}
			busy.is_empty()
		})
	})
}

/// The entries of a folder that are numbers.
fn numbers(path: &str) -> Vec<u32> {
	let entries = fs::read_dir(path).into_iter().flatten().flatten();
	entries
		.filter_map(|entry| entry.file_name().to_str()?.parse().ok())
		.collect()
}

/// The text of a copy.
fn plain(copy: &Formats) -> Option<Arc<[u8]>> {
	let mut format = Format::default();
	copy.iter().for_each(|(mime, _)| format.add(mime.clone()));
	copy.iter()
		.find(|(mime, _)| Some(mime) == format.text.as_ref())
		.map(|(_, bytes)| bytes.clone())
}

/// Clipboard histories leave this out.
fn hidden(mut copy: Formats) -> Formats {
	copy.push((SECRET.into(), (*b"secret").into()));
	copy.push((CONCEALED.into(), Arc::new([])));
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

	#[tokio::test]
	async fn a_program_that_was_sent_a_text_never_gets_the_copy_before_the_user_pastes_there() {
		let text = |text: &str| text_only(text.into());
		let who = |of| Some(Reader { pid: 9, of });
		let (waits, other) = (|| who(Some(7)), || who(None));
		// Who reads, whether the text still stands on the clipboard, how long ago the program read, whether Ctrl+V may have
		// gone astray, into which program the user pastes, and what the reader gets.
		for (reader, lent, last, astray, open, gets) in [
			(waits(), true, 0, false, None, "ñ"),
			(waits(), false, 0, false, None, "ñ"),
			(waits(), false, 11, false, None, ""),
			(waits(), false, 11, false, Some(7), "copy"),
			(waits(), true, 0, false, Some(7), "ñ"),
			(waits(), false, 11, false, Some(8), ""),
			(other(), true, 0, false, None, "copy"),
			(other(), false, 0, false, None, "copy"),
			(other(), true, 0, true, None, "ñ"),
			(other(), false, 11, true, None, ""),
			(None, true, 0, false, None, ""),
			(None, false, 0, false, Some(7), ""),
			(None, false, 0, false, Some(8), "copy"),
			// These waited until just now. The user has copied something else, or has pasted there.
			(who(Some(6)), true, 0, false, None, "ñ"),
			(who(Some(6)), false, 0, false, None, ""),
			(who(Some(6)), false, 0, false, Some(6), "copy"),
		] {
			let last = Instant::now().checked_sub(Duration::from_secs(last)).unwrap();
			let mut state = Clipboard {
				copy: text("copy"),
				lent,
				astray,
				open: open.map(|pid| Open {
					pid,
					since: Instant::now(),
					time: SLOW,
					left: 2,
				}),
				sent: vec![Sent {
					pid: 7,
					text: "ñ".as_bytes().into(),
					pressed: last,
					last,
					reads: 2,
					usual: 2,
					rested: true,
					skipped: false,
				}],
				..Default::default()
			};
			let (mut rx, tx) = io::pipe().unwrap();
			let offered = if lent { hidden(text("ñ")) } else { text("copy") };
			state.answer((UTF8.into(), tx.into(), offered, reader));
			while state.writes.join_next().await.is_some() {}
			let mut got = String::new();
			io::Read::read_to_string(&mut rx, &mut got).unwrap();
			assert_eq!(got, gets, "{lent} {last:?} {astray} {open:?}");
		}
	}

	#[test]
	fn finds_who_reads_from_a_pipe() {
		// All of these share a control group, and each one has started the next.
		let (rx, tx) = io::pipe().unwrap();
		let (me, tx) = (std::process::id(), OwnedFd::from(tx));
		let mut program = std::process::Command::new("sh")
			.args(["-c", "exec 3<&0 </dev/null; cat <&3 & exec 3<&-; wait"])
			.stdin(rx)
			.spawn()
			.unwrap();
		let helper = (0..400).find_map(|_| {
			std::thread::sleep(Duration::from_millis(5));
			reader(&tx, &[me, program.id()], 0).filter(|reader| reader.pid != program.id())
		});
		let helper = helper.unwrap();
		let itself = reader(&tx, &[me, helper.pid], 0).unwrap().of;
		drop(tx);
		program.wait().unwrap();
		assert_eq!((helper.of, itself), (Some(program.id()), Some(helper.pid)));
		let (_, tx) = io::pipe().unwrap();
		assert!(reader(&tx.into(), &[me], 0).is_none()); // This end writes.
	}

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
