//! Native keyboard and mouse input, injected through KWin's `org_kde_kwin_fake_input`.

use std::sync::{
	Arc,
	atomic::{AtomicU32, Ordering},
};

use fake::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use tokio::sync::watch;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, backend::ObjectId};
use wayland_protocols_plasma::keystate::client::org_kde_kwin_keystate::{self as keystate, OrgKdeKwinKeystate};

use crate::capture::{self, Wayland};
use crate::session::stream::video::View;

mod focus;

/// KDE's own description. The one in `wayland-protocols-plasma` lacks version 6, `keyboard_keysym`.
#[allow(dead_code, non_camel_case_types, unused_imports, clippy::all)]
pub(crate) mod fake {
	use wayland_client::{self, protocol::*};
	pub mod __interfaces {
		use wayland_client::{backend as wayland_backend, protocol::__interfaces::*};
		wayland_scanner::generate_interfaces!("src/input/fake-input.xml");
	}
	use self::__interfaces::*;
	wayland_scanner::generate_client_code!("src/input/fake-input.xml");
}

/// evdev codes.
const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_RIGHTSHIFT: u32 = 54;
const KEY_CAPSLOCK: u32 = 58;
const KEY_RIGHTCTRL: u32 = 97;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// Linux scroll units per wheel detent (120 native units per detent).
const SCROLL_UNITS_PER_DETENT: f64 = 15.0;

/// A position in a `width`x`height` view of the stream, in KWin's global coordinates, given the
/// streamed output's `(x, y, width, height)` there. Kept inside the output.
fn to_global(x: i32, y: i32, width: i32, height: i32, output: (i32, i32, i32, i32)) -> Option<(f64, f64)> {
	if width <= 0 || height <= 0 {
		return None;
	}
	let (ox, oy, ow, oh) = output;
	// Wayland's fixed point has 1/256 precision; the right and bottom edges belong to the next output.
	let map = |value: i32, extent: i32, origin: i32, size: i32| {
		let fraction = (f64::from(value) / f64::from(extent)).clamp(0.0, 1.0);
		f64::from(origin) + (fraction * f64::from(size)).min(f64::from(size) - 1.0 / 256.0)
	};
	Some((map(x, width, ox, ow), map(y, height, oy, oh)))
}

/// Physical keys on the Mac keyboard, including ISO, JIS, keypad and F13–F20.
fn native_key(code: u16) -> bool {
	matches!(code, 1..=69 | 71..=83 | 86..=89 | 96..=98 | 100 | 102..=111 | 117 | 121..=127 | 183..=190)
}

/// The X11 name of a character: its own code in Latin-1, a marked code point elsewhere.
fn keysym(code: u32) -> Option<u32> {
	char::from_u32(code).filter(|c| !c.is_control()).map(|c| match c {
		'\0'..='ÿ' | '€' => code, // Layouts know the euro sign by its older name.
		_ => 0x0100_0000 | code,
	})
}

/// Toggle only when KWin reported the opposite of the client's Caps Lock, never when unknown.
fn caps_toggle(reported: Option<u32>, client: bool) -> bool {
	match reported.map(keystate::State::try_from) {
		Some(Ok(keystate::State::Locked)) => !client,
		Some(Ok(keystate::State::Unlocked)) => client,
		_ => false,
	}
}

/// Send only missing keys, leaving held modifiers untouched. Reject conflicting modifiers.
fn shortcut(held: &[u32], code: u16, shifted: u16, terminal: impl FnOnce() -> bool) -> Vec<u32> {
	let shift = match (code, shifted) {
		(30 | 44 | 45, 0) => false, // A, Z, X
		(44 | 47, 1) => true,       // Shift-Z, Shift-V
		(46 | 47, 0) => terminal(), // C, V
		_ => return vec![],
	};
	let code = u32::from(code);
	let shift_held = held.iter().any(|&k| matches!(k, KEY_LEFTSHIFT | KEY_RIGHTSHIFT));
	if held.contains(&code) || held.iter().any(|k| matches!(k, 56 | 100 | 125 | 126)) || (shift_held && !shift) {
		return vec![];
	}
	let mut chord = Vec::new();
	if !held.iter().any(|&k| matches!(k, KEY_LEFTCTRL | KEY_RIGHTCTRL)) {
		chord.push(KEY_LEFTCTRL);
	}
	if shift && !shift_held {
		chord.push(KEY_LEFTSHIFT);
	}
	chord.push(code);
	chord
}

/// Escape, Ctrl, Alt, Meta, the lock and F keys, and those between the letters and the keypad write nothing. The right Alt
/// (100) is no shortcut: many layouts have it as AltGr.
fn types(held: &[u32], code: u16) -> bool {
	let shortcut = held.iter().any(|k| matches!(k, 29 | 56 | 97 | 125 | 126));
	!shortcut
		&& matches!(code, 2..=28 | 30..=41 | 43..=53 | 55 | 57 | 71..=83 | 86 | 89 | 96 | 98 | 110 | 111 | 117 | 121 | 124)
}

/// Whether an input record pastes.
fn pastes(held: &[u32], kind: u8, a: u16, b: u16, c: u16) -> bool {
	let held = |keys: [u32; 2]| keys.iter().any(|key| held.contains(key));
	match (kind, a, b, c) {
		(6, 47, ..) => true, // V
		(3, 47, 1, 0) => held([KEY_LEFTCTRL, KEY_RIGHTCTRL]),
		(3, 110, 1, 0) => held([KEY_LEFTSHIFT, KEY_RIGHTSHIFT]),
		_ => false,
	}
}

/// Injects a client's input into KWin. Dropping it releases what the client still holds.
pub(crate) struct Injector {
	connection: Connection,
	queue: EventQueue<Wayland>,
	state: Wayland,
	device: OrgKdeKwinFakeInput,
	/// The streamed output's index in `state.outputs`.
	output: usize,
	/// What the pictures show now, and the last picture the client has decoded.
	view: watch::Receiver<View>,
	decoded: Arc<AtomicU32>,
	keys: Vec<u32>,
	buttons: Vec<u32>,
	focus: Option<(EventQueue<focus::Focus>, focus::Focus)>,
	/// The active app ignored a character since the last look.
	refused: bool,
	/// The window that got the last character, and its process, if its app ignores some.
	picky: Option<(ObjectId, u32)>,
}

impl Injector {
	/// A fake input device on KWin for the client streaming `output`.
	pub fn new(output: &str, view: watch::Receiver<View>, decoded: Arc<AtomicU32>) -> Result<Self, String> {
		let (connection, queue, state, output) = capture::connect(output, true)?;
		let device = state.fake_input.clone().ok_or(
			"KWin did not offer org_kde_kwin_fake_input: run ./install.sh, then \
			 log out and in",
		)?;
		device.authenticate("lumen".to_string(), "Input from a native client".to_string());
		let focus = focus::subscribe(&connection)?;
		if state.keystate.is_none() {
			tracing::warn!("KWin did not offer org_kde_kwin_keystate, so Caps Lock will not follow the client");
		}
		Ok(Self {
			connection,
			queue,
			state,
			device,
			output,
			view,
			decoded,
			keys: Vec::new(),
			buttons: Vec::new(),
			focus,
			refused: false,
			picky: None,
		})
	}

	fn refresh(&mut self) {
		// Keep up with output changes, and keep KWin's events from piling up unread.
		if let Some(guard) = self.connection.prepare_read() {
			let _ = guard.read();
		}
		let _ = self.queue.dispatch_pending(&mut self.state);
		if let Some((queue, state)) = &mut self.focus {
			let _ = queue.dispatch_pending(state);
		}
	}

	pub fn refused(&mut self) -> bool {
		std::mem::take(&mut self.refused)
	}

	/// Paste what the app ignored, and say whether its window was still active right afterwards. None if it wasn't before.
	pub fn paste(&mut self) -> Option<bool> {
		(self.active() == self.picky).then(|| {
			self.native(6, 47, 0, 0);
			self.active() == self.picky
		})
	}

	/// The active window and its process.
	fn active(&mut self) -> Option<(ObjectId, u32)> {
		self.focus.as_mut().and_then(|(queue, state)| state.active(queue))
	}

	/// The process of the active window, or 0.
	pub fn active_process(&mut self) -> u32 {
		self.active().map_or(0, |(_, pid)| pid)
	}

	/// The process of the window that got the last character, or 0.
	pub fn picky_process(&self) -> u32 {
		self.picky.as_ref().map_or(0, |(_, pid)| *pid)
	}

	pub fn dragging(&self) -> bool {
		!self.buttons.is_empty()
	}

	pub fn holding(&self) -> bool {
		!self.keys.is_empty() || !self.buttons.is_empty()
	}

	pub fn pastes(&self, kind: u8, a: u16, b: u16, c: u16) -> bool {
		pastes(&self.keys, kind, a, b, c)
	}

	/// Inject a native input record. A click carries its own position in case a motion datagram was lost.
	pub fn native(&mut self, kind: u8, a: u16, b: u16, c: u16) {
		self.refresh();
		// Until the client has seen the current view, its pointer means another place.
		let before = self.view.borrow().before;
		if matches!(kind, 1 | 2 | 4) && before != 0 && u64::from(self.decoded.load(Ordering::Relaxed)) <= before {
			return;
		}
		match (kind, a, b, c) {
			(1, _, _, 0) | (2, _, _, 1..=3 | 0x101..=0x103) => {
				let extent = i32::from(u16::MAX);
				if kind == 2 {
					let code = [BTN_LEFT, BTN_MIDDLE, BTN_RIGHT][usize::from(c & 0xff) - 1];
					// A release after lease expiry must not warp the pointer back.
					if c & 0x100 == 0 && !self.buttons.contains(&code) {
						return;
					}
					self.move_to(a.into(), b.into(), extent, extent);
					self.button(code, c & 0x100 != 0);
				} else {
					self.move_to(a.into(), b.into(), extent, extent);
				}
			},
			(3, _, 0..=1, 0) if native_key(a) => self.key(a.into(), b == 1),
			(3, 58, 0..=1, 1) => self.sync_caps(b == 1),
			(3, _, 0, 2..=18) if self.device.version() >= 6 => {
				// KWin finds the character in the keyboard layout, or adds it for one press of a spare key.
				if let Some(symbol) = keysym(u32::from(c - 2) << 16 | u32::from(a)) {
					// Chromium ignores that spare key.
					self.picky = self.focus.as_mut().and_then(|(queue, state)| state.chromium(queue));
					let picky = self.picky.is_some();
					if picky && symbol == 0x20ac {
						self.refused = true; // It may sit on a key of its own that Chromium ignores too.
						return;
					}
					let before = self.state.layouts;
					self.device.keyboard_keysym(symbol, 1);
					self.device.keyboard_keysym(symbol, 0);
					self.refused =
						picky && self.queue.roundtrip(&mut self.state).is_ok() && self.state.layouts != before;
				}
			},
			(4, _, _, 0) => {
				if a != 0 {
					self.scroll(a as i16, false);
				}
				if b != 0 {
					self.scroll(b as i16, true);
				}
			},
			(5, 0, 0, 0) => self.release_all(),
			(6, _, _, 0) => {
				let chord = shortcut(&self.keys, a, b, || {
					self.focus.as_mut().is_some_and(|(queue, state)| state.terminal(queue))
				});
				for &key in &chord {
					self.device.keyboard_key(key, 1);
				}
				for key in chord.into_iter().rev() {
					self.device.keyboard_key(key, 0);
				}
			},
			_ => {},
		}
		self.flush();
	}

	fn flush(&self) {
		if let Err(e) = self.connection.flush() {
			tracing::warn!("Failed to send input to KWin: {e}");
		}
	}

	fn move_to(&self, x: i32, y: i32, width: i32, height: i32) {
		let output = self.state.outputs.get(self.output).map(|o| o.logical);
		let output = output.map(|whole| {
			let part = |[x, y, width, height]: [i32; 4]| (whole.0 + x, whole.1 + y, width, height);
			self.view.borrow().part.map_or(whole, part)
		});
		if let Some((x, y)) = output.and_then(|output| to_global(x, y, width, height, output)) {
			self.device.pointer_motion_absolute(x, y);
		}
	}

	fn button(&mut self, code: u32, pressed: bool) {
		if pressed != self.buttons.contains(&code) {
			self.buttons.retain(|&b| b != code);
			if pressed {
				self.buttons.push(code);
			}
			self.device.button(code, pressed.into());
		}
	}

	fn scroll(&self, amount: i16, horizontal: bool) {
		let value = f64::from(amount) / 120.0 * SCROLL_UNITS_PER_DETENT;
		// wl_pointer axes: 0 vertical (positive down), 1 horizontal (positive right).
		self.device
			.axis(horizontal.into(), if horizontal { value } else { -value });
	}

	/// Whether this key would write something now: no shortcut, and none that only moves the page or the cursor.
	pub fn types(&self, code: u16) -> bool {
		types(&self.keys, code)
	}

	/// Press or release a key once: repeated presses are dropped.
	fn key(&mut self, code: u32, pressed: bool) {
		if pressed == self.keys.contains(&code) {
			return;
		}
		self.keys.retain(|&k| k != code);
		if pressed {
			self.keys.push(code);
		}
		self.device.keyboard_key(code, pressed.into());
	}

	/// Match the client's Caps Lock. Stop if a toggle does not take, as with a remapped key.
	fn sync_caps(&mut self, on: bool) {
		if !caps_toggle(self.caps(), on) {
			return;
		}
		self.device.keyboard_key(KEY_CAPSLOCK, 1);
		self.device.keyboard_key(KEY_CAPSLOCK, 0);
		if caps_toggle(self.caps(), on) {
			tracing::warn!("Caps Lock did not follow the client, no longer matching it");
			self.state.keystate = None;
		}
	}

	/// KWin's current Caps Lock state, after the input already sent.
	fn caps(&mut self) -> Option<u32> {
		self.state.caps = None;
		self.state.keystate.as_ref()?.fetchStates();
		self.queue.roundtrip(&mut self.state).ok()?;
		self.state.caps
	}

	fn release_all(&mut self) {
		if self.holding() {
			tracing::info!(
				"Released {} keys and {} buttons the client held.",
				self.keys.len(),
				self.buttons.len()
			);
		}
		for code in self.keys.drain(..) {
			self.device.keyboard_key(code, 0);
		}
		self.release_buttons();
	}

	/// End a drag where it is.
	pub fn release_buttons(&mut self) {
		for code in self.buttons.drain(..) {
			self.device.button(code, 0);
		}
		self.flush();
	}
}

impl Drop for Injector {
	fn drop(&mut self) {
		self.release_all();
		// A hangup can discard the last tap or release before KWin dispatches it.
		let _ = self.queue.roundtrip(&mut self.state);
		if self.device.version() >= 5 {
			self.device.destroy();
		}
		let _ = self.connection.flush();
	}
}

impl Dispatch<OrgKdeKwinKeystate, ()> for Wayland {
	fn event(
		state: &mut Self,
		_: &OrgKdeKwinKeystate,
		event: keystate::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let keystate::Event::StateChanged { key, state: lock } = event
			&& key == keystate::Key::Capslock as u32
		{
			state.caps = Some(lock);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn native_accepts_keyboard_keys_only() {
		for code in [1, 42, 54, 86, 96, 97, 100, 117, 121, 125, 126, 127, 190] {
			assert!(native_key(code));
		}
		for code in [0, 84, 99, 112, 113, 116, 142, 0x110, 0x130, u16::MAX] {
			assert!(!native_key(code));
		}
	}

	#[test]
	fn a_letter_types_and_a_shortcut_or_an_arrow_doesnt() {
		// A letter, Enter, Space, Backspace and a keypad digit, also with Shift or AltGr.
		for code in [30, 28, 57, 14, 79] {
			assert!(
				[None, Some(KEY_LEFTSHIFT), Some(100)]
					.iter()
					.all(|held| types(held.as_slice(), code)),
				"{code}"
			);
			assert!(![29, 56, 125].iter().any(|&held| types(&[held], code)), "{code}");
		}
		// Escape, Ctrl, Alt, Caps Lock, F5, an arrow, Page Down and Meta.
		for code in [1, 29, 56, 58, 63, 103, 109, 125] {
			assert!(!types(&[], code), "{code}");
		}
	}

	#[test]
	fn characters_get_the_names_layouts_use() {
		for (c, symbol) in [('ñ', 0xf1), ('€', 0x20ac), ('ő', 0x0100_0151), ('😀', 0x0101_f600)] {
			assert_eq!(keysym(c.into()), Some(symbol));
		}
		for code in [0, 9, 0x7f, 0x9f, 0xd800, 0x11_0000] {
			assert_eq!(keysym(code), None);
		}
	}

	#[test]
	fn caps_toggles_only_on_known_disagreement() {
		// KWin reports 0 unlocked, 1 latched, 2 locked, 3 pressed.
		for (reported, client, toggle) in [
			(Some(0), true, true),
			(Some(2), false, true),
			(Some(0), false, false),
			(Some(2), true, false),
			(None, true, false),
			(None, false, false),
			(Some(1), true, false),
			(Some(3), false, false),
		] {
			assert_eq!(caps_toggle(reported, client), toggle, "{reported:?} {client}");
		}
	}

	#[test]
	fn only_the_shortcuts_paste() {
		for (held, (kind, a, b, c), uses) in [
			(None, (2, 9, 9, 0x101), false),
			(None, (6, 47, 0, 0), true),
			(None, (6, 46, 0, 0), false),
			(Some(97), (3, 47, 1, 0), true),
			(Some(29), (3, 46, 1, 0), false),
			(Some(97), (3, 47, 0, 0), false),
			(None, (3, 47, 1, 0), false),
			(Some(42), (3, 110, 1, 0), true),
			(Some(97), (3, 110, 1, 0), false),
		] {
			assert_eq!(pastes(held.as_slice(), kind, a, b, c), uses, "{held:?} {kind} {a}");
		}
	}

	#[test]
	fn native_shortcuts_respect_focus_and_held_keys() {
		for key in [46, 47] {
			assert_eq!(shortcut(&[], key, 0, || false), [29, key.into()]);
			assert_eq!(shortcut(&[], key, 0, || true), [29, 42, key.into()]);
			if key == 47 {
				assert_eq!(shortcut(&[], key, 1, || false), [29, 42, 47]);
			} else {
				assert!(shortcut(&[], key, 1, || false).is_empty());
			}
		}
		for key in [30, 44, 45] {
			assert_eq!(shortcut(&[], key, 0, || true), [29, key.into()]);
		}
		assert_eq!(shortcut(&[], 44, 1, || false), [29, 42, 44]);
		assert_eq!(shortcut(&[97, 54], 44, 1, || false), [44]);
		assert_eq!(shortcut(&[29], 46, 0, || true), [42, 46]);
		for held in [42, 46, 56, 126] {
			assert!(shortcut(&[held], 46, 0, || false).is_empty());
		}
		for (code, shift) in [(30, 1), (44, 2), (48, 0), (116, 0)] {
			assert!(shortcut(&[], code, shift, || true).is_empty());
		}
	}

	#[test]
	fn maps_positions_into_the_output() {
		let lg = (0, 0, 2560, 1440);
		let dell = (6000, 195, 1920, 1080);
		assert_eq!(to_global(1280, 720, 2560, 1440, lg), Some((1280.0, 720.0)));
		assert_eq!(to_global(0, 0, 1920, 1080, dell), Some((6000.0, 195.0)));
		assert_eq!(to_global(960, 540, 1920, 1080, dell), Some((6960.0, 735.0)));
		// A client view of another size scales; the far edges stay on the output.
		assert_eq!(to_global(640, 360, 1280, 720, dell), Some((6960.0, 735.0)));
		let edge = 1.0 / 256.0;
		assert_eq!(
			to_global(65535, 65535, 65535, 65535, dell),
			Some((7920.0 - edge, 1275.0 - edge))
		);
		assert_eq!(
			to_global(1920, 1080, 1920, 1080, dell),
			Some((7920.0 - edge, 1275.0 - edge))
		);
		assert_eq!(to_global(-5, 3000, 1920, 1080, dell), Some((6000.0, 1275.0 - edge)));
		// A scaled output: logical size differs from the mode.
		assert_eq!(
			to_global(2560, 0, 2560, 1440, (2560, 0, 1280, 720)),
			Some((3840.0 - edge, 0.0))
		);
		assert_eq!(to_global(1, 1, 0, 1080, dell), None);
	}
}
