//! A window the viewer activates on another monitor comes to the streamed one, and returns afterwards.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::{Connection, Proxy, connection::Builder};

/// Only log what would move, until real sessions show that windows of other programs never do.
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

struct Script(Arc<Mutex<Input>>);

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
			let mut input = self.0.lock().unwrap();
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
}

/// Dropping it closes the D-Bus connection, and the script in KWin returns the windows.
pub(crate) struct Follow {
	input: Arc<Mutex<Input>>,
	task: tokio::task::JoinHandle<()>,
}

impl Follow {
	pub fn new(output: String) -> Self {
		let input = Arc::<Mutex<Input>>::default();
		let script = Script(input.clone());
		let task = tokio::spawn(async move {
			match load(script, &output).await {
				Ok(_bus) => std::future::pending().await,
				Err(error) => tracing::warn!("Windows on other monitors will not follow: {error}"),
			}
		});
		Self { input, task }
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

async fn load(script: Script, output: &str) -> Result<Connection, Box<dyn std::error::Error + Send + Sync>> {
	const KWIN: &str = "org.kde.KWin";
	const NAME: &str = "lumen-follow";
	let bus = Builder::session()?.serve_at("/", script)?.build().await?;
	let host = bus.unique_name().ok_or("no D-Bus name")?;
	let code = format!(
		"const HOST = {:?}, TARGET = {output:?};\n{}",
		host.as_str(),
		include_str!("follow.js")
	);
	let path = format!("{}/lumen-follow.js", std::env::var("XDG_RUNTIME_DIR")?);
	std::fs::write(&path, code)?;
	let scripting = Proxy::new(&bus, KWIN, "/Scripting", "org.kde.kwin.Scripting").await?;
	// The previous script may still be returning windows. Remove it if it never finishes.
	let mut id = -1;
	for attempt in 0..30 {
		if attempt == 29 {
			scripting.call::<_, _, bool>("unloadScript", &NAME).await?;
		}
		id = scripting.call::<_, _, i32>("loadScript", &(&path, NAME)).await?;
		if id >= 0 {
			break;
		}
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	Proxy::new(&bus, KWIN, format!("/Scripting/Script{id}"), "org.kde.kwin.Script")
		.await?
		.call::<_, _, ()>("run", &())
		.await?;
	let _ = std::fs::remove_file(path);
	Ok(bus)
}
