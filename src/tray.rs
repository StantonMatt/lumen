//! While a device is connected, Lumen's icon in the desktop's system tray says which one and can end its session.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use ksni::{MenuItem, OfflineReason, ToolTip, TrayMethods, menu::StandardItem};
use resvg::{tiny_skia, usvg};
use tokio::{sync::Notify, time::sleep};

/// Show the icon for the device with this name, until somebody presses Disconnect or this is dropped.
/// A missing or hanging tray holds up only this. When it is back, so is the icon.
pub(crate) async fn show(name: String) {
	let pressed = Arc::default();
	let item = Item { name, pressed };
	let shown = async {
		loop {
			match item.clone().spawn().await {
				Ok(tray) => {
					let tray = Open(tray);
					while !tray.0.is_closed() {
						sleep(Duration::from_secs(1)).await;
					}
				},
				Err(error) => tracing::debug!("No system tray: {error}"),
			}
			sleep(Duration::from_secs(1)).await;
		}
	};
	tokio::select! {
		() = item.pressed.notified() => {},
		() = shown => {},
	}
}

struct Open(ksni::Handle<Item>);

impl Drop for Open {
	fn drop(&mut self) {
		self.0.shutdown();
	}
}

#[derive(Clone)]
struct Item {
	/// From Tailscale: letters, digits and hyphens. Or the device's address.
	name: String,
	pressed: Arc<Notify>,
}

impl ksni::Tray for Item {
	const MENU_ON_ACTIVATE: bool = true;

	fn id(&self) -> String {
		"lumen".into()
	}

	/// It follows the panel's colours. install.sh brings the files.
	fn icon_name(&self) -> String {
		"org.lumen.client-tray-connected".into()
	}

	/// For panels that don't find the files.
	fn icon_pixmap(&self) -> Vec<ksni::Icon> {
		PICTURES.clone()
	}

	fn tool_tip(&self) -> ToolTip {
		let title = format!("{} is connected", self.name);
		ToolTip {
			title,
			..Default::default()
		}
	}

	fn menu(&self) -> Vec<MenuItem<Self>> {
		let device = StandardItem {
			label: self.name.clone(),
			enabled: false,
			..Default::default()
		};
		let disconnect = StandardItem {
			label: "Disconnect".into(),
			activate: Box::new(|item: &mut Self| item.pressed.notify_one()),
			..Default::default()
		};
		let mut menu = vec![device.into(), disconnect.into()];
		if let Some(file) = viewer() {
			let open = StandardItem {
				label: "Open Lumen".into(),
				activate: Box::new(move |_: &mut Self| open(&file)),
				..Default::default()
			};
			menu.extend([MenuItem::Separator, open.into()]);
		}
		menu
	}

	/// The tray went away. End this item. `show` makes a new one.
	fn watcher_offline(&self, _: OfflineReason) -> bool {
		false
	}
}

/// The entry of Lumen's own window in the launcher, if it's installed.
fn viewer() -> Option<PathBuf> {
	let shared = ["/usr/local/share", "/usr/share"].map(PathBuf::from);
	let mut places = dirs::data_dir().into_iter().chain(shared);
	places.find_map(|dir| Some(dir.join("applications/org.lumen.client.desktop")).filter(|file| file.exists()))
}

/// KDE gives it a systemd unit of its own, so it doesn't end with the host.
fn open(file: &Path) {
	let mut launcher = Command::new("kioclient");
	launcher.arg("exec").arg(file);
	launcher
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	match launcher.spawn() {
		Ok(mut launcher) => drop(std::thread::spawn(move || launcher.wait())),
		Err(error) => tracing::warn!("Lumen's window can't be opened: {error}"),
	}
}

/// Lumen's icon in the sizes panels use.
static PICTURES: LazyLock<Vec<ksni::Icon>> = LazyLock::new(|| {
	let draw = |side: u32| {
		let picture = picture(side);
		let mut data = colors(&picture);
		for pixel in data.chunks_exact_mut(4) {
			pixel.rotate_right(1); // Alpha comes first here.
		}
		let (width, height) = (side as i32, side as i32);
		ksni::Icon { width, height, data }
	};
	[22, 32, 44, 64].map(draw).into()
});

/// Lumen's icon, drawn from the file in the program itself.
pub(crate) fn picture(side: u32) -> tiny_skia::Pixmap {
	let svg = usvg::Tree::from_str(
		include_str!("../linux/icons/hicolor/scalable/apps/org.lumen.client.svg"),
		&usvg::Options::default(),
	)
	.expect("our own file");
	let mut picture = tiny_skia::Pixmap::new(side, side).expect("not empty");
	let scale = side as f32 / svg.size().width();
	let size = tiny_skia::Transform::from_scale(scale, scale);
	resvg::render(&svg, size, &mut picture.as_mut());
	picture
}

/// Red, green, blue and alpha of each pixel.
pub(crate) fn colors(picture: &tiny_skia::Pixmap) -> Vec<u8> {
	let colors = picture.pixels().iter().map(|p| p.demultiply());
	colors.flat_map(|c| [c.red(), c.green(), c.blue(), c.alpha()]).collect()
}
