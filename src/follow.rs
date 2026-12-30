//! Windows on other monitors come to the streamed one and return afterwards: those the viewer activates by itself, and
//! those it picks in "Open apps". A script inside KWin does both.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{FutureExt, StreamExt, future::BoxFuture};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{timeout, timeout_at};
use zbus::{Connection, Proxy, connection::Builder, fdo::DBusProxy};

/// For windows the viewer activates: only log what would move, until real sessions show that windows of other programs
/// never do. "Open apps" doesn't depend on it.
const LOG_ONLY: bool = true;
/// The answer of a desktop that is certainly locked.
const LOCKED: &str = "locked";
/// Instead of the number of a window: a phone sees the whole monitor, or the active window isn't one it sees.
const WHOLE: i32 = 0;
const ELSEWHERE: i32 = -1;
/// How often other tasks run before a key. Two were enough in 1500 characters at once, one wasn't.
const TURNS: usize = 3;
/// How long moved windows wait for a lost viewer to come back.
pub(crate) const GRACE: Duration = Duration::from_secs(20);

/// The viewer's latest click or key.
#[derive(Clone, Copy, Default)]
pub(crate) struct Input {
	/// When it went down, and when it last went down or up.
	pressed: Option<Instant>,
	at: Option<Instant>,
	clicked: bool,
	/// Alt+Tab or Meta+Tab is down. KWin switches when the modifier goes up.
	choosing: bool,
	/// Such a choice was made, or Meta+number was pressed.
	shortcut: bool,
	/// This click or key has already brought a window.
	used: bool,
	alt: bool,
	meta: bool,
}

/// What KWin says about a window that became active on another monitor. Times are milliseconds ago.
#[derive(Clone, Copy)]
pub(crate) struct Activated {
	/// KWin chose it, because the last window closed or was minimized, or the desktop changed.
	pub chosen: bool,
	pub pointer_here: bool,
	/// KWin had proof of a user action.
	pub proven: bool,
	pub over_shell: bool,
	pub launcher_closed: u64,
	/// Something else happened on the streamed monitor: a window became active, was minimized or closed.
	pub used_here: u64,
	pub opened: u64,
}

impl Input {
	pub fn record(&mut self, kind: u8, a: u16, b: u16, c: u16, now: Instant) {
		let down = match kind {
			2 => c & 0x100 != 0,
			3 if c == 0 => b == 1,
			5 => {
				(self.alt, self.meta, self.choosing) = (false, false, false);
				return;
			},
			_ => return,
		};
		self.at = Some(now);
		let key = if kind == 3 { a } else { 0 };
		match key {
			56 => self.alt = down,
			125 | 126 => self.meta = down,
			_ => {},
		}
		if down {
			(self.pressed, self.used, self.clicked) = (Some(now), false, kind == 2);
			self.choosing = (self.alt || self.meta) && matches!(key, 15 | 41);
			self.shortcut = self.meta && matches!(key, 2..=11);
		} else if matches!(key, 56 | 125 | 126) {
			self.shortcut |= std::mem::take(&mut self.choosing);
		}
	}

	/// Whether the viewer asked for this window, and why.
	pub fn decide(&mut self, w: Activated, now: Instant) -> (bool, &'static str) {
		let ago = |at: Option<Instant>| at.map_or(u64::MAX, |at| now.saturating_duration_since(at).as_millis() as u64);
		let (last, pressed) = (ago(self.at), ago(self.pressed));
		let answer = if last > 2000 {
			(false, "no recent input")
		} else if self.used {
			(false, "input already brought a window")
		} else if w.chosen {
			(false, "chosen by KWin")
		} else if w.opened < pressed.saturating_add(50) {
			(false, "new window")
		} else if !w.pointer_here {
			(false, "pointer on another monitor")
		} else if w.proven {
			(true, "user action seen by KWin")
		} else if w.used_here < pressed {
			(false, "input was for something here")
		} else if w.launcher_closed < pressed || last < 500 && (self.shortcut || self.clicked && w.over_shell) {
			(true, "taskbar, launcher or shortcut")
		} else {
			(false, "not proven")
		};
		self.used |= answer.0;
		answer
	}
}

const KWIN: &str = "org.kde.KWin";

/// The part of the streamed monitor a phone sees: x, y, width and height on it.
pub(crate) type Part = [i32; 4];

/// An order for the script, and who waits for its answer.
type Order = (String, oneshot::Sender<String>);

struct Script {
	input: Arc<Mutex<Input>>,
	/// Orders to come, and who waits for the one the script has.
	orders: tokio::sync::Mutex<(mpsc::Receiver<Order>, Option<oneshot::Sender<String>>)>,
	/// How often the script has asked. Only its last question is still open in KWin.
	asked: watch::Sender<u32>,
	part: watch::Sender<Option<Part>>,
	front: watch::Sender<i32>,
}

#[zbus::interface(name = "org.lumen.Follow")]
impl Script {
	/// `window` is a running number, the same for a window as long as the script runs.
	#[allow(clippy::too_many_arguments)]
	fn activated(
		&self,
		window: i32,
		chosen: bool,
		pointer_here: bool,
		proven: bool,
		over_shell: bool,
		launcher_closed: i32,
		used_here: i32,
		opened: i32,
	) -> bool {
		let now = Instant::now();
		let activated = Activated {
			chosen,
			pointer_here,
			proven,
			over_shell,
			launcher_closed: launcher_closed as u64,
			used_here: used_here as u64,
			opened: opened as u64,
		};
		let ((bring, why), input) = {
			let mut input = self.input.lock().unwrap();
			(input.decide(activated, now), *input)
		};
		let (clicked, shortcut) = (input.clicked, input.shortcut);
		let input_ms = input
			.at
			.map_or(-1, |at| now.saturating_duration_since(at).as_millis() as i64);
		tracing::info!(
			"Window follow: window={window} bring={bring} why={why:?} input_ms={input_ms} clicked={clicked} \
			 over_shell={over_shell} shortcut={shortcut} launcher_ms={launcher_closed} chosen_by_kwin={chosen} \
			 proven={proven} pointer_here={pointer_here} used_here_ms={used_here} opened_ms={opened} log_only={LOG_ONLY}"
		);
		bring && !LOG_ONLY
	}

	/// The part a phone sees has changed. Without a size it's the whole monitor.
	fn part(&self, x: i32, y: i32, width: i32, height: i32) {
		self.part.send_replace((width > 0).then_some([x, y, width, height]));
	}

	/// The number of the active window, `WHOLE` or `ELSEWHERE`.
	fn front(&self, window: i32) {
		self.front.send_replace(window);
	}

	/// The script brings the answer to its last order and waits for the next one. An empty order means "ask again",
	/// because KWin gives up after 25 seconds.
	async fn next(&self, answer: String, #[zbus(connection)] bus: &Connection) -> String {
		self.answer(answer, || locked(bus).boxed()).await
	}
}

impl Script {
	async fn answer<'a>(
		&self,
		answer: String,
		locked: impl Fn() -> BoxFuture<'a, Option<bool>> + Send + Sync,
	) -> String {
		let mut mine = 0;
		self.asked.send_modify(|asked| {
			*asked = asked.wrapping_add(1);
			mine = *asked;
		});
		let mut asked = self.asked.subscribe();
		let until = tokio::time::Instant::now() + Duration::from_secs(10);
		let mut orders = self.orders.lock().await;
		// Without an answer the script asks anew, and the last order never got through.
		if let Some(waiting) = orders.1.take().filter(|_| !answer.is_empty()) {
			let _ = waiting.send(answer);
		}
		loop {
			// After Lumen stood still, several questions come at once. An order for an older one would be lost.
			let order = tokio::select! {
				biased;
				_ = asked.wait_for(|asked| *asked != mine) => break,
				order = timeout_at(until, orders.0.recv()) => order,
			};
			let Ok(Some((order, waiting))) = order else { break };
			if waiting.is_closed() {
				continue;
			}
			// The phone's shape tells and starts nothing, and "part" must not get out of step.
			if !order.starts_with("part") {
				let locked = locked().await;
				if locked != Some(false) {
					// A key goes to the lock screen, but not if nobody knows whether that's there.
					let sure = locked.is_some() || order != "front";
					let _ = waiting.send(if sure { LOCKED } else { "unknown" }.into());
					continue;
				}
			}
			orders.1 = Some(waiting);
			return order;
		}
		String::new()
	}
}

const SCREEN: &str = "org.freedesktop.ScreenSaver";

/// Whether the desktop is certainly unlocked, now and after every change. Not while nobody can tell.
pub(crate) async fn unlocked(open: watch::Sender<bool>) {
	loop {
		let _ = follow_lock(&open).await; // It ends with the bus.
		open.send_replace(false);
		tokio::time::sleep(Duration::from_secs(5)).await;
	}
}

async fn follow_lock(open: &watch::Sender<bool>) -> zbus::Result<()> {
	let bus = Builder::session()?
		.method_timeout(Duration::from_secs(5))
		.build()
		.await?;
	let screen = Proxy::new(&bus, SCREEN, "/ScreenSaver", SCREEN).await?;
	let mut lock = screen.receive_signal("ActiveChanged").await?;
	let mut restart = screen.receive_owner_changed().await?;
	loop {
		open.send_replace(locked(&bus).await == Some(false));
		let alive = tokio::select! {
			change = lock.next() => change.is_some(),
			change = restart.next() => change.is_some(),
		};
		open.send_replace(false); // Until it has answered.
		if !alive {
			return Ok(());
		}
	}
}

/// Whether the desktop is locked, if anybody can tell.
async fn locked(bus: &Connection) -> Option<bool> {
	let answer = bus
		.call_method(Some(SCREEN), "/ScreenSaver", Some(SCREEN), "GetActive", &())
		.await;
	answer.ok()?.body().deserialize().ok()
}

/// Dropping it closes the D-Bus connection, and the script in KWin returns the windows.
pub(crate) struct Follow {
	input: Arc<Mutex<Input>>,
	orders: mpsc::Sender<Order>,
	/// The part a phone sees, or nothing for the whole monitor.
	pub part: watch::Sender<Option<Part>>,
	/// The window with the keyboard while a phone sees a part.
	front: watch::Sender<i32>,
	task: tokio::task::JoinHandle<()>,
}

impl Follow {
	pub fn new(output: String) -> Self {
		let input = Arc::<Mutex<Input>>::default();
		let (orders, queue) = mpsc::channel(8);
		let (part, front) = (watch::Sender::default(), watch::Sender::default());
		let script = Script {
			input: input.clone(),
			orders: (queue, None).into(),
			asked: watch::Sender::default(),
			part: part.clone(),
			front: front.clone(),
		};
		let task = tokio::spawn(async move {
			if let Err(error) = run(script, &output).await {
				tracing::warn!("Windows on other monitors cannot come here: {error}");
			}
		});
		Self {
			input,
			orders,
			part,
			front,
			task,
		}
	}

	/// The phone's shape. Zeros, or one too small for the encoder, mean the whole monitor. False means the script isn't
	/// running.
	pub async fn shape(&self, [width, height]: [u16; 2]) -> bool {
		let whole = width.min(height) < 200;
		let order = if whole {
			"part".into()
		} else {
			format!("part\t{width}\t{height}")
		};
		let answer = self.order(order).await;
		if whole {
			self.part.send_if_modified(|part| part.take().is_some());
			self.front.send_replace(WHOLE);
		}
		answer.is_some()
	}

	/// Before a tap or key. While another window is active, the one a phone shows gets activated. True if something lay over it,
	/// and `None` if it may not be active now, or is gone.
	pub async fn uncover(&self) -> Option<bool> {
		let before = *self.front.borrow();
		if before == WHOLE {
			return Some(false);
		}
		// If the window has closed meanwhile, the key was meant for that one and not for what comes after it.
		let same = |window| window != WHOLE && (before == ELSEWHERE || window == before);
		// A burst of keys would otherwise keep what KWin has told waiting until it's over: the first turn brings the message in,
		// the second one handles it. What remains is the time KWin needs to tell, as with a keyboard at the desk.
		for _ in 0..TURNS {
			tokio::task::yield_now().await;
		}
		let now = *self.front.borrow();
		if now != ELSEWHERE {
			return same(now).then_some(false);
		}
		let front = async {
			let answer = self.order("front").await?;
			// It takes all keys, and the phone sees it.
			if answer == LOCKED {
				return Some(false);
			}
			let (covered, window) = answer.split_once(' ')?;
			// KWin tells when it's active: at once, or a moment later for one of X11. If another one is by then, or the phone sees
			// the whole monitor again, the window has closed meanwhile.
			let front = *self
				.front
				.subscribe()
				.wait_for(|front| *front != ELSEWHERE)
				.await
				.ok()?;
			(window.parse() == Ok(front) && same(front)).then_some(covered == "covered")
		};
		timeout(Duration::from_millis(300), front).await.ok()?
	}

	/// The script's answer to an order. `None` means the script isn't running.
	pub async fn order(&self, order: impl Into<String>) -> Option<String> {
		let (reply, answer) = oneshot::channel();
		let answer = async {
			self.orders.send((order.into(), reply)).await.ok()?;
			answer.await.ok()
		};
		timeout(Duration::from_secs(5), answer).await.ok()?
	}

	/// A native input record. Kind 5 forgets held keys.
	pub fn record(&self, kind: u8, a: u16, b: u16, c: u16) {
		self.input.lock().unwrap().record(kind, a, b, c, Instant::now());
	}
}

impl Drop for Follow {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Loads the script, and again whenever KWin restarts. Windows that came before a restart no longer know their way back.
async fn run(script: Script, output: &str) -> zbus::Result<()> {
	let front = script.front.clone();
	let bus = Builder::session()?.serve_at("/", script)?.build().await?;
	let dbus = DBusProxy::new(&bus).await?;
	let mut kwin = dbus.receive_name_owner_changed_with_args(&[(0, KWIN)]).await?;
	loop {
		front.send_replace(WHOLE); // What the last script told.
		if let Err(error) = load(&bus, output).await {
			tracing::warn!("Windows on other monitors cannot come here: {error}");
		}
		loop {
			// Without the session's bus there is no KWin to wait for.
			let Some(change) = kwin.next().await else { return Ok(()) };
			if change.args()?.new_owner().is_some() {
				break;
			}
		}
	}
}

async fn load(bus: &Connection, output: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
	const NAME: &str = "lumen-follow";
	let host = bus.unique_name().ok_or("no D-Bus name")?;
	let code = format!(
		"const HOST = {:?}, TARGET = {output:?};\n{}",
		host.as_str(),
		include_str!("follow.js")
	);
	let path = format!("{}/lumen-follow.js", std::env::var("XDG_RUNTIME_DIR")?);
	std::fs::write(&path, code)?;
	let scripting = Proxy::new(bus, KWIN, "/Scripting", "org.kde.kwin.Scripting").await?;
	for attempt in 0..30 {
		// The previous script may still be returning windows. Remove it if it never finishes.
		if attempt == 29 {
			scripting.call::<_, _, bool>("unloadScript", &NAME).await?;
		}
		// A KWin that has just started has no scripting yet.
		if scripting.call("loadScript", &(&path, NAME)).await.unwrap_or(-1) >= 0 {
			// Not the script's own `run`: KWin numbers scripts by their count, so an older one can have the same number.
			return Ok(scripting.call("start", &()).await?);
		}
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	Err("KWin did not take the script".into())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn follow(front: i32) -> (Follow, mpsc::Receiver<Order>) {
		let (orders, queue) = mpsc::channel(1);
		let follow = Follow {
			input: Arc::default(),
			orders,
			part: watch::Sender::default(),
			front: watch::Sender::new(front),
			task: tokio::spawn(async {}),
		};
		(follow, queue)
	}

	#[tokio::test]
	async fn a_key_never_goes_to_what_comes_after_its_window() {
		for (before, after, expected) in [
			(7, 7, Some(false)),
			(7, 8, None),
			(7, WHOLE, None),
			(ELSEWHERE, 7, Some(false)),
			(ELSEWHERE, WHOLE, None),
		] {
			let (follow, _queue) = follow(before);
			let front = follow.front.clone();
			tokio::spawn(async move { front.send_replace(after) });
			assert_eq!(follow.uncover().await, expected, "{before} {after}");
		}
	}

	/// The first question was dropped by KWin while Lumen stood still, and the second one is the script's new one.
	#[tokio::test(start_paused = true)]
	async fn an_order_goes_to_the_question_that_is_still_open() {
		let (orders, queue) = mpsc::channel(8);
		let script = Script {
			input: Arc::default(),
			orders: (queue, None).into(),
			asked: watch::Sender::default(),
			part: watch::Sender::default(),
			front: watch::Sender::default(),
		};
		let ask = |answer: &str| script.answer(answer.into(), || async { Some(false) }.boxed());
		let begun = tokio::time::Instant::now();
		let (reply, waiting) = oneshot::channel();
		let give = async {
			tokio::time::sleep(Duration::from_millis(20)).await;
			orders.send(("list".into(), reply)).await.unwrap();
		};
		let (dropped, open, ()) = tokio::join!(ask(""), ask(""), give);
		assert_eq!((dropped.as_str(), open.as_str()), ("", "list"));
		assert!(begun.elapsed() < Duration::from_secs(1));
		// It asks anew instead of answering: whoever gave the order hears that it wasn't carried out.
		let (_, heard) = tokio::join!(ask(""), waiting);
		assert!(heard.is_err());
	}

	/// Each time: what KWin answers, what it tells after that, and what may land there.
	#[tokio::test(start_paused = true)]
	async fn a_key_waits_until_the_phones_window_is_surely_active() {
		for (answer, told, expected) in [
			(Some("covered 7"), Some(7), Some(true)),
			(Some("clear 7"), Some(7), Some(false)),
			(Some(LOCKED), None, Some(false)),
			(Some("unknown"), None, None),
			(Some("covered 7"), None, None),
			// It has closed: another one, or whatever is on the whole monitor.
			(Some("covered 7"), Some(8), None),
			(Some("covered 7"), Some(WHOLE), None),
			(Some("gone"), Some(WHOLE), None),
			(None, None, None),
		] {
			let (follow, mut queue) = follow(ELSEWHERE);
			let kwin = async {
				let (order, reply) = queue.recv().await.unwrap();
				assert_eq!(order, "front");
				let kept = match answer {
					Some(answer) => reply.send(answer.into()).err().map(|_| unreachable!()),
					None => Some(reply),
				};
				tokio::time::sleep(Duration::from_millis(20)).await;
				if let Some(window) = told {
					follow.front.send_replace(window);
				}
				tokio::time::sleep(Duration::from_secs(1)).await;
				drop(kept);
			};
			let (landed, ()) = tokio::join!(follow.uncover(), kwin);
			assert_eq!(landed, expected, "{answer:?}");
		}
	}
}
