//! KWin's active window and app ID determine whether copy and paste need Shift.

use std::collections::HashMap;

use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window::{
	self as window, OrgKdePlasmaWindow as Window,
};
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::{
	self as manager, OrgKdePlasmaWindowManagement as Manager,
};

#[derive(Default)]
struct Status {
	ready: bool,
	active: bool,
	terminal: bool,
	pid: u32,
}

#[derive(Default)]
pub(super) struct Focus {
	windows: HashMap<ObjectId, Status>,
}

pub(super) fn subscribe(connection: &Connection) -> Result<Option<(EventQueue<Focus>, Focus)>, String> {
	let (globals, mut queue) = registry_queue_init(connection).map_err(|e| e.to_string())?;
	if globals.bind::<Manager, _, _>(&queue.handle(), 13..=13, ()).is_err() {
		tracing::warn!("KWin did not offer org_kde_plasma_window_management v13, using standard copy and paste");
		return Ok(None);
	}
	let mut focus = Focus::default();
	// Enumerate windows and request their initial state.
	queue.roundtrip(&mut focus).map_err(|e| e.to_string())?;
	queue.flush().map_err(|e| e.to_string())?;
	Ok(Some((queue, focus)))
}

impl Focus {
	pub(super) fn terminal(&mut self, queue: &mut EventQueue<Self>) -> bool {
		// A click can have changed focus just before the shortcut, even for known windows.
		if queue.roundtrip(self).is_err() {
			return false;
		}
		// The roundtrip may itself have discovered a new window.
		if self.windows.values().any(|status| !status.ready) && queue.roundtrip(self).is_err() {
			return false;
		}
		self.windows.values().any(|status| status.active && status.terminal)
	}

	/// The active window and its process.
	pub(super) fn active(&mut self, queue: &mut EventQueue<Self>) -> Option<(ObjectId, u32)> {
		self.terminal(queue); // Brings the windows up to date.
		let mut windows = self.windows.iter();
		windows
			.find(|(_, status)| status.active)
			.map(|(id, status)| (id.clone(), status.pid))
	}

	/// The active window if it belongs to Chrome, Chromium or an Electron app. They ship this file beside their program.
	pub(super) fn chromium(&mut self, queue: &mut EventQueue<Self>) -> Option<(ObjectId, u32)> {
		let (window, pid) = self.active(queue)?;
		let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
		let beside = exe.with_file_name("chrome_100_percent.pak");
		// A Flatpak app has its own file system.
		let found = std::path::Path::new(&format!("/proc/{pid}/root{}", beside.display())).exists();
		found.then_some((window, pid))
	}
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Focus {
	fn event(
		_: &mut Self,
		_: &wl_registry::WlRegistry,
		_: wl_registry::Event,
		_: &GlobalListContents,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<Manager, ()> for Focus {
	fn event(
		state: &mut Self,
		manager: &Manager,
		event: manager::Event,
		_: &(),
		_: &Connection,
		qh: &QueueHandle<Self>,
	) {
		if let manager::Event::WindowWithUuid { uuid, .. } = event {
			let window = manager.get_window_by_uuid(uuid, qh, ());
			state.windows.insert(window.id(), Status::default());
		}
	}
}

impl Dispatch<Window, ()> for Focus {
	fn event(state: &mut Self, window: &Window, event: window::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
		let Some(status) = state.windows.get_mut(&window.id()) else {
			return;
		};
		match event {
			window::Event::AppIdChanged { app_id } => status.terminal = terminal_app(&app_id),
			window::Event::StateChanged { flags } => status.active = flags & manager::State::Active as u32 != 0,
			window::Event::PidChanged { pid } => status.pid = pid,
			window::Event::InitialState => status.ready = true,
			window::Event::Unmapped => {
				state.windows.remove(&window.id());
				window.destroy();
			},
			_ => {},
		}
	}
}

fn terminal_app(id: &str) -> bool {
	[
		"org.kde.konsole",
		"konsole",
		"org.kde.yakuake",
		"yakuake",
		"org.gnome.terminal",
		"gnome-terminal-server",
		"org.gnome.console",
		"org.gnome.ptyxis",
		"alacritty",
		"kitty",
		"foot",
		"footclient",
		"com.mitchellh.ghostty",
		"org.wezfurlong.wezterm",
		"xfce4-terminal",
		"xterm",
	]
	.contains(&id.to_ascii_lowercase().as_str())
}

#[test]
fn recognizes_only_complete_terminal_app_ids() {
	for app in ["org.kde.konsole", "Alacritty", "org.gnome.Terminal"] {
		assert!(terminal_app(app));
	}
	for app in ["", "code", "org.kde.konsole.editor", "com.example.terminal"] {
		assert!(!terminal_app(app));
	}
}
