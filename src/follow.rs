//! Windows on other monitors come to the streamed one and return afterwards: those the viewer activates by itself, and
//! those it picks in "Open apps". A script inside KWin does both.

use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{timeout, timeout_at};
use zbus::{Connection, Proxy, connection::Builder, fdo::DBusProxy};

/// For windows the viewer activates: only log what would move, until real sessions show that windows of other programs
/// never do. "Open apps" doesn't depend on it.
const LOG_ONLY: bool = true;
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
	part: watch::Sender<Option<Part>>,
	covered: Arc<AtomicBool>,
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

	/// While a phone sees a part: whether the active window is one it picked.
	fn front(&self, picked: bool) {
		self.covered.store(!picked, Ordering::Relaxed);
	}

	/// The script brings the answer to its last order and waits for the next one. An empty order means "ask again",
	/// because KWin gives up after 25 seconds.
	async fn next(&self, answer: String, #[zbus(connection)] bus: &Connection) -> String {
		let until = tokio::time::Instant::now() + Duration::from_secs(10);
		let mut orders = self.orders.lock().await;
		if let Some(waiting) = orders.1.take() {
			let _ = waiting.send(answer);
		}
		while let Ok(Some((order, waiting))) = timeout_at(until, orders.0.recv()).await {
			if waiting.is_closed() {
				continue;
			}
			// The phone's shape tells and starts nothing, and "part" must not get out of step.
			if !order.starts_with("part") && locked(bus).await {
				let _ = waiting.send("locked".into());
				continue;
			}
			orders.1 = Some(waiting);
			return order;
		}
		String::new()
	}
}

/// Whether the desktop is locked. If nobody can tell, take it as locked.
async fn locked(bus: &Connection) -> bool {
	const SCREEN: &str = "org.freedesktop.ScreenSaver";
	let answer = bus
		.call_method(Some(SCREEN), "/ScreenSaver", Some(SCREEN), "GetActive", &())
		.await;
	answer.map_or(true, |answer| answer.body().deserialize().unwrap_or(true))
}

/// Dropping it closes the D-Bus connection, and the script in KWin returns the windows.
pub(crate) struct Follow {
	input: Arc<Mutex<Input>>,
	orders: mpsc::Sender<Order>,
	/// The part a phone sees, or nothing for the whole monitor.
	pub part: watch::Sender<Option<Part>>,
	covered: Arc<AtomicBool>,
	task: tokio::task::JoinHandle<()>,
}

impl Follow {
	pub fn new(output: String) -> Self {
		let input = Arc::<Mutex<Input>>::default();
		let (orders, queue) = mpsc::channel(8);
		let (part, covered) = (watch::Sender::default(), Arc::<AtomicBool>::default());
		let script = Script {
			input: input.clone(),
			orders: (queue, None).into(),
			part: part.clone(),
			covered: covered.clone(),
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
			covered,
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
			self.covered.store(false, Ordering::Relaxed);
		}
		answer.is_some()
	}

	/// If another window is active, activate the one a phone shows. True if something lay over it.
	pub async fn uncover(&self) -> bool {
		if !self.covered.load(Ordering::Relaxed) {
			return false;
		}
		let answer = timeout(Duration::from_millis(100), self.order("front")).await;
		matches!(answer, Ok(Some(answer)) if answer == "covered")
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
	let bus = Builder::session()?.serve_at("/", script)?.build().await?;
	let dbus = DBusProxy::new(&bus).await?;
	let mut kwin = dbus.receive_name_owner_changed_with_args(&[(0, KWIN)]).await?;
	loop {
		if let Err(error) = load(&bus, output).await {
			tracing::warn!("Windows on other monitors cannot come here: {error}");
		}
		while let Some(change) = kwin.next().await {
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
