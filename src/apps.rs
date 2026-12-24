//! "Open apps": a viewer sees the desktop's windows while it shows the list, brings one over, or starts a program.
//! Titles go to that viewer only. Never log them.
use std::collections::HashSet;
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream::FuturesUnordered};
use lumen_protocol::apps::{self, List, Window, message, request};
use quinn::{RecvStream, SendStream};
use resvg::{tiny_skia, usvg};
use tokio::process::Command;
use tokio::sync::{OnceCell, Semaphore};
use tokio::time::{MissedTickBehavior, timeout};

use crate::follow::Follow;

/// Programs that ask for passwords and permissions. No such list is complete, so the script also leaves out windows
/// hidden from screen sharing and modal dialogs without a parent.
const PROMPTS: [&str; 7] = [
	"polkit",
	"kwallet",
	"ksecret",
	"secretprompter",
	"askpass",
	"pinentry",
	"portal",
];

struct Program {
	/// Name of its desktop file, or what KWin calls it if it has none.
	app: String,
	class: String,
	name: String,
	icon: String,
	/// Its desktop file, if the launcher shows it.
	file: Option<PathBuf>,
}

/// Installed programs, then others as their windows show up. A place in here is the program's id for the session.
pub(crate) struct Programs {
	all: OnceCell<Mutex<Vec<Program>>>,
	/// How many icons are drawn at once.
	icons: Semaphore,
}

impl Programs {
	pub fn new() -> Self {
		Self {
			all: OnceCell::new(),
			icons: Semaphore::new(3),
		}
	}

	async fn all(&self) -> &Mutex<Vec<Program>> {
		let read = async || tokio::task::spawn_blocking(installed).await.unwrap_or_default().into();
		self.all.get_or_init(read).await
	}

	/// Those the launcher shows, by name.
	async fn to_start(&self) -> Vec<(u16, String)> {
		let all = self.all().await.lock().unwrap();
		let shown = all.iter().enumerate().filter(|(_, p)| p.file.is_some());
		let mut shown: Vec<_> = shown.map(|(id, p)| (id as u16, p.name.clone())).collect();
		shown.sort_by_key(|(_, name)| name.to_lowercase());
		shown.truncate(apps::MOST_PROGRAMS);
		shown
	}

	async fn start(&self, desktop: &Follow, id: u16) -> Option<()> {
		let (file, order) = {
			let all = self.all().await.lock().unwrap();
			let program = all.get(usize::from(id))?;
			let order = format!("start\t{}\t{}", program.app, program.class);
			(program.file.clone()?, order)
		};
		if desktop.order(order).await? != "ready" {
			return None;
		}
		// KDE gives the program a systemd unit of its own, so it doesn't end with Lumen.
		let mut launcher = Command::new("kioclient");
		launcher.arg("exec").arg(file).kill_on_drop(true);
		launcher
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::null());
		// The viewer may close the list before KDE is done.
		let done = tokio::spawn(async move { timeout(Duration::from_secs(10), launcher.status()).await });
		if let Ok(Ok(Ok(status))) = done.await
			&& status.success()
		{
			return Some(());
		}
		desktop.order("start").await; // Without names, so the script no longer waits for a window.
		None
	}

	/// The id and a PNG of 96 by 96 pixels, or nothing after the id.
	async fn icon(&self, id: u16) -> Vec<u8> {
		let program = usize::from(id);
		let name = self.all().await.lock().unwrap().get(program).map(|p| p.icon.clone());
		let _turn = self.icons.acquire().await;
		let png = async {
			// A broken icon can need any amount of memory, so another process draws it: `lumen icon FILE`.
			let mut painter = Command::new("prlimit");
			painter
				.args(["--as=300000000", "--core=0"])
				.arg(format!("/proc/{}/exe", std::process::id()))
				.arg("icon")
				.arg(find_icon(&name?).await?)
				.kill_on_drop(true);
			let drawn = timeout(Duration::from_secs(2), painter.output()).await.ok()?.ok()?;
			Some(drawn.stdout)
		};
		[&id.to_be_bytes()[..], &png.await.unwrap_or_default()].concat()
	}
}

/// A desktop file or an icon can be a pipe, a device or huge.
fn read_small(path: &Path) -> Option<Vec<u8>> {
	let file = std::fs::metadata(path).ok()?;
	(file.is_file() && file.len() <= 1 << 20).then(|| std::fs::read(path).ok())?
}

fn installed() -> Vec<Program> {
	let shared = std::env::var_os("XDG_DATA_DIRS").unwrap_or("/usr/local/share:/usr/share".into());
	let mut programs = Vec::<Program>::new();
	// The user's own files come first and hide others of the same name.
	for dir in dirs::data_dir().into_iter().chain(std::env::split_paths(&shared)) {
		for file in std::fs::read_dir(dir.join("applications"))
			.into_iter()
			.flatten()
			.flatten()
		{
			let path = file.path();
			let name = file.file_name();
			let Some(app) = name.to_str().and_then(|name| name.strip_suffix(".desktop")) else {
				continue;
			};
			if !programs.iter().any(|p| p.app == app)
				&& let Some(text) = read_small(&path)
			{
				programs.push(program(app, &String::from_utf8_lossy(&text), Some(path)));
			}
		}
	}
	programs
}

fn program(app: &str, text: &str, file: Option<PathBuf>) -> Program {
	let entry = text.lines().skip_while(|line| *line != "[Desktop Entry]").skip(1);
	let entry = entry.take_while(|line| !line.starts_with('['));
	let value = |key| {
		let mut pairs = entry.clone().filter_map(|line| line.split_once('='));
		pairs.find(|(k, _)| k.trim() == key).map(|(_, value)| value.trim())
	};
	let is = |key| value(key).is_some_and(|value| value.eq_ignore_ascii_case("true"));
	let kde = |key| value(key).map(|desktops| desktops.split(';').any(|desktop| desktop == "KDE"));
	let path = std::env::var_os("PATH").unwrap_or_default();
	let exists = |command: &str| std::env::split_paths(&path).any(|dir| dir.join(command).exists());
	let shown = value("Type") == Some("Application")
		&& !is("NoDisplay")
		&& !is("Hidden")
		&& kde("OnlyShowIn") != Some(false)
		&& kde("NotShowIn") != Some(true)
		&& value("TryExec").is_none_or(exists);
	Program {
		app: app.into(),
		class: value("StartupWMClass").unwrap_or_default().into(),
		name: value("Name").unwrap_or(app).into(),
		icon: value("Icon").unwrap_or_default().into(),
		file: file.filter(|_| shown),
	}
}

/// Only icons of installed themes, never a path.
async fn find_icon(name: &str) -> Option<PathBuf> {
	if name.is_empty() || name.contains('/') {
		return None;
	}
	let mut finder = Command::new("kiconfinder6");
	finder
		.arg("--")
		.arg(name)
		.env("QT_QPA_PLATFORM", "offscreen")
		.kill_on_drop(true);
	let found = timeout(Duration::from_secs(2), finder.output()).await.ok()?.ok()?;
	let found = String::from_utf8(found.stdout).ok()?;
	// It prefers pictures of 48 pixels. Take a larger one of the same icon.
	let sizes = ["256x256", "128x128", "96x96", "64x64", "48x48"];
	let files = sizes.map(|size| PathBuf::from(found.trim().replace("48x48", size)));
	files.into_iter().find(|file| file.is_file())
}

/// A PNG of the icon.
pub(crate) fn draw(file: &Path) -> Option<Vec<u8>> {
	const SIDE: u32 = 96;
	let data = read_small(file)?;
	let mut icon = tiny_skia::Pixmap::new(SIDE, SIDE)?;
	let fit = |width: f32, height: f32| {
		let scale = SIDE as f32 / width.max(height);
		tiny_skia::Transform::from_scale(scale, scale)
	};
	if data.starts_with(b"\x89PNG") {
		let picture = tiny_skia::Pixmap::decode_png(&data).ok()?;
		let fit = fit(picture.width() as f32, picture.height() as f32);
		let paint = tiny_skia::PixmapPaint {
			quality: tiny_skia::FilterQuality::Bicubic,
			..Default::default()
		};
		icon.draw_pixmap(0, 0, picture.as_ref(), &paint, fit, None);
	} else {
		// Its links could name any file.
		let mut options = usvg::Options::default();
		options.image_href_resolver.resolve_string = Box::new(|_, _| None);
		let picture = usvg::Tree::from_data(&data, &options).ok()?;
		let fit = fit(picture.size().width(), picture.size().height());
		resvg::render(&picture, fit, &mut icon.as_mut());
	}
	icon.encode_png().ok()
}

/// The script's answer: how many monitors there are and which one is streamed, then a window per line.
fn list(programs: &mut Vec<Program>, rows: &str) -> List {
	let (head, rows) = rows.split_once('\n').unwrap_or((rows, ""));
	let mut list = List::default();
	if let Some((monitors, seen)) = head.split_once('\t') {
		(list.monitors, list.seen) = (monitors.parse().unwrap_or(0), seen.parse().unwrap_or(255));
	}
	for row in rows.lines() {
		let [id, app, monitor, flags, title] = row.splitn(5, '\t').collect::<Vec<_>>()[..] else {
			continue;
		};
		let (Ok(id), Ok(monitor), Ok(flags)) = (id.parse(), monitor.parse(), flags.parse()) else {
			continue;
		};
		if list.windows.len() == apps::MOST_WINDOWS || PROMPTS.iter().any(|prompt| app.to_lowercase().contains(prompt))
		{
			continue;
		}
		// KWin can hand on a path. Its folders stay here.
		let app = app.rsplit('/').next().unwrap_or(app).trim_end_matches(".desktop");
		let same = |name: &str| !app.is_empty() && name.eq_ignore_ascii_case(app);
		let known = programs.iter().position(|p| p.app == app);
		let known = known.or_else(|| programs.iter().position(|p| same(&p.app) || same(&p.class)));
		let place = known.unwrap_or_else(|| {
			programs.push(program(app, "", None));
			programs.len() - 1
		});
		if !list.programs.iter().any(|p| usize::from(p.0) == place) {
			list.programs.push((place as u16, programs[place].name.clone()));
		}
		list.windows.push(Window {
			id,
			program: place as u16,
			monitor,
			flags,
			title: title.into(),
		});
	}
	list
}

async fn read_request(mut input: RecvStream) -> io::Result<(RecvStream, u8, u16)> {
	let mut request = [0; 3];
	input.read_exact(&mut request).await.map_err(Error::other)?;
	Ok((input, request[0], u16::from_be_bytes([request[1], request[2]])))
}

/// Runs until the viewer closes the list.
pub(crate) async fn show(
	desktop: &Follow,
	programs: &Programs,
	mut output: SendStream,
	input: RecvStream,
) -> io::Result<()> {
	let (opened, mut windows, mut brought, mut started) = (Instant::now(), 0, 0, 0);
	let (mut sent, mut listed, mut width) = (Vec::new(), Vec::new(), 0);
	let (mut icons, mut asked) = (FuturesUnordered::new(), HashSet::new());
	let mut tick = tokio::time::interval(Duration::from_millis(500));
	tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
	let mut next = std::pin::pin!(read_request(input));
	let result = loop {
		let (kind, id) = tokio::select! {
			_ = tick.tick() => {
				let Some(rows) = desktop.order("list").await else { break Err(ErrorKind::TimedOut.into()) };
				let list = if rows == "locked" {
					List { locked: true, ..List::default() }
				} else {
					list(&mut programs.all().await.lock().unwrap(), &rows)
				};
				windows = windows.max(list.windows.len());
				listed = list.windows.iter().map(|w| w.id).collect();
				let list = list.encode();
				if list != sent {
					apps::write(&mut output, message::WINDOWS, &list).await?;
					sent = list;
				}
				continue;
			},
			Some(icon) = icons.next() => {
				let icon: Vec<u8> = icon;
				apps::write(&mut output, message::ICON, &icon).await?;
				continue;
			},
			request = &mut next => {
				let Ok((input, kind, id)) = request else { break Ok(()) };
				next.set(read_request(input));
				(kind, id)
			},
		};
		let end = match kind {
			// Never one that was left out, whatever number a viewer guesses.
			request::BRING if !listed.contains(&id) => apps::GONE,
			request::BRING => match desktop.order(id.to_string()).await.as_deref() {
				Some("moved") => apps::DONE,
				Some("here") => apps::HERE,
				Some("gone") => apps::GONE,
				_ => apps::FAILED,
			},
			request::START => programs.start(desktop, id).await.map_or(apps::FAILED, |()| apps::DONE),
			request::ICON => {
				if asked.insert(id) {
					icons.push(programs.icon(id));
				}
				continue;
			},
			request::WIDTH => {
				width = id;
				continue;
			},
			// Once a part is shown, only the stream `S` changes the shape. This one can be older by now.
			request::HEIGHT if desktop.part.borrow().is_none() => {
				desktop.shape([width, id]).await;
				continue;
			},
			request::PROGRAMS => {
				let names = apps::names(&programs.to_start().await);
				apps::write(&mut output, message::PROGRAMS, &names).await?;
				continue;
			},
			_ => continue,
		};
		brought += u32::from(kind == request::BRING && end == apps::DONE);
		started += u32::from(kind == request::START && end == apps::DONE);
		let id = id.to_be_bytes();
		apps::write(&mut output, message::RESULT, &[kind, id[0], id[1], end]).await?;
	};
	let (seconds, icons) = (opened.elapsed().as_secs(), asked.len());
	tracing::info!("Open apps: open_s={seconds} windows={windows} brought={brought} started={started} icons={icons}");
	result
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_ordinary_windows_reach_the_viewer_under_their_program() {
		let photos = "[Desktop Entry]\nName=Photos\nStartupWMClass=Shotwell\n[Desktop Action New]\nName=New Window\n";
		let photos = program("org.gnome.Shotwell", photos, None);
		let mut programs = vec![photos, program("mail", "Name=No entry", None)];
		let rows = [
			"3\t0",
			"1\torg.gnome.Shotwell\t0\t4\tNorth coast.jpg",
			"2\tshotwell\t1\t1\tBeach\twith a tab",
			"3\t/home/someone/Apps/Tool.desktop\t2\t0\tTool",
			"4\torg.kde.polkit-kde-authentication-agent-1\t0\t0\tPassword",
			"5\tmail\t2\t10\tInbox",
			"6\t\t2\t0\tNo name",
			"broken",
		];
		let shown = list(&mut programs, &rows.join("\n"));
		assert_eq!((shown.monitors, shown.seen), (3, 0));
		let names = [(0, "Photos"), (2, "Tool"), (1, "mail"), (3, "")].map(|(id, name)| (id, name.to_owned()));
		assert_eq!(shown.programs, names);
		let window = |(id, program, monitor, flags, title): (u16, u16, u8, u8, &str)| Window {
			id,
			program,
			monitor,
			flags,
			title: title.into(),
		};
		let windows = [
			(1, 0, 0, 4, "North coast.jpg"),
			(2, 0, 1, 1, "Beach\twith a tab"),
			(3, 2, 2, 0, "Tool"),
			(5, 1, 2, 10, "Inbox"),
			(6, 3, 2, 0, "No name"),
		];
		assert_eq!(shown.windows, windows.map(window));
		let many: String = (0..300).map(|n| format!("\n{n}\tmail\t0\t0\t")).collect();
		assert_eq!(list(&mut programs, &format!("1\t0{many}")).windows.len(), 200);
	}

	#[test]
	fn the_launcher_decides_what_can_be_started() {
		for (entry, shown) in [
			("Type=Application", true),
			("Type=Link", false),
			("Type=Application\nNoDisplay=true", false),
			("Type=Application\nHidden=True", false),
			("Type=Application\nOnlyShowIn=GNOME;", false),
			("Type=Application\nOnlyShowIn=GNOME;KDE;", true),
			("Type=Application\nNotShowIn=KDE;", false),
			("Type=Application\nTryExec=sh", true),
			("Type=Application\nTryExec=/no/such/program", false),
			("Type=Application\n[Desktop Action New]\nNoDisplay=true", true),
		] {
			let text = format!("# A comment\n[Desktop Entry]\n{entry}\n");
			let program = program("app", &text, Some("/app.desktop".into()));
			assert_eq!(program.file.is_some(), shown, "{entry}");
		}
	}

	#[test]
	fn icons_arrive_in_one_size_and_read_nothing_else() {
		let dir = std::env::temp_dir().join(format!("lumen-icons-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let (file, other) = (dir.join("icon"), dir.join("other.svg"));
		let svg = |inside: &str| {
			format!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="22" height="22">{inside}</svg>"##).into_bytes()
		};
		let square = svg(r##"<path d="M0 0h22v22H0z"/>"##);
		std::fs::write(&other, &square).unwrap();
		let link = svg(&format!(
			r##"<image width="22" height="22" href="{}"/>"##,
			other.display()
		));
		let png = |side| tiny_skia::Pixmap::new(side, side).unwrap().encode_png().unwrap();
		let large = vec![b' '; (1 << 20) + 1];
		for (data, drawn) in [
			(png(48), true),
			(square, true),
			(b"GIF89a".to_vec(), false),
			(large, false),
		] {
			std::fs::write(&file, data).unwrap();
			let content = [&[0, 7][..], &draw(&file).unwrap_or_default()].concat();
			let shown = apps::check(message::ICON, content, &mut vec![]).unwrap();
			assert_eq!(shown.len() > 2, drawn);
		}
		std::fs::write(&file, link).unwrap();
		let icon = tiny_skia::Pixmap::decode_png(&draw(&file).unwrap()).unwrap();
		assert!(icon.data().iter().all(|&byte| byte == 0), "drew another file");
		std::fs::remove_dir_all(dir).unwrap();
	}
}
