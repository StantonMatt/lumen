//! Native and Moonlight keyboard and mouse input, injected through KWin's `org_kde_kwin_fake_input`.
//! Moonlight parsing follows Moonshine's `control/input`.

use wayland_client::{Connection, EventQueue, Proxy};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;

use crate::capture::{self, Wayland};

mod focus;

/// evdev codes.
const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_RIGHTSHIFT: u32 = 54;
const KEY_RIGHTCTRL: u32 = 97;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// Linux scroll units per wheel detent; Moonlight sends 120 per detent.
const SCROLL_UNITS_PER_DETENT: f64 = 15.0;

/// An input event from Moonlight (`NV_INPUT_HEADER` magic and payload).
#[derive(Debug, PartialEq)]
enum Event {
	/// An evdev key.
	Key {
		code: u32,
		pressed: bool,
	},
	/// A position in a `width`x`height` view of the stream.
	MoveTo {
		x: i16,
		y: i16,
		width: i16,
		height: i16,
	},
	Move {
		dx: i16,
		dy: i16,
	},
	/// An evdev button.
	Button {
		code: u32,
		pressed: bool,
	},
	/// In 1/120 detents, positive up or right.
	Scroll {
		amount: i16,
		horizontal: bool,
	},
	Text(String),
}

fn be16(payload: &[u8], at: usize) -> Option<i16> {
	Some(i16::from_be_bytes(payload.get(at..at + 2)?.try_into().ok()?))
}

/// The event in an input message, or `None` for events lumen ignores (gamepads, touch, pens)
/// or can't read.
fn parse(message: &[u8]) -> Option<Event> {
	let magic = u32::from_le_bytes(message.get(..4)?.try_into().ok()?);
	let payload = &message[4..];
	Some(match magic {
		// Flags (u8), Windows virtual key (u16 LE, high bits are flags), modifiers, padding.
		0x03 | 0x04 => Event::Key {
			code: evdev_key(*payload.get(1)?)?,
			pressed: magic == 0x03,
		},
		0x05 => Event::MoveTo {
			x: be16(payload, 0)?,
			y: be16(payload, 2)?,
			width: be16(payload, 6)?,
			height: be16(payload, 8)?,
		},
		0x07 => Event::Move {
			dx: be16(payload, 0)?,
			dy: be16(payload, 2)?,
		},
		0x08 | 0x09 => Event::Button {
			code: match payload.first()? {
				1 => BTN_LEFT,
				2 => BTN_MIDDLE,
				3 => BTN_RIGHT,
				4 => BTN_SIDE,
				5 => BTN_EXTRA,
				_ => return None,
			},
			pressed: magic == 0x08,
		},
		0x0a => Event::Scroll {
			amount: be16(payload, 0)?,
			horizontal: false,
		},
		0x5500_0001 => Event::Scroll {
			amount: be16(payload, 0)?,
			horizontal: true,
		},
		0x17 => Event::Text(String::from_utf8(payload.to_vec()).ok()?),
		_ => return None,
	})
}

/// The evdev key for a Windows virtual key code.
fn evdev_key(vk: u8) -> Option<u32> {
	const LETTERS: [u32; 26] = [
		30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44,
	];
	const NUMPAD: [u32; 10] = [82, 79, 80, 81, 75, 76, 77, 71, 72, 73];
	Some(match vk {
		b'0' => 11,
		b'1'..=b'9' => u32::from(vk - b'1') + 2,
		b'A'..=b'Z' => LETTERS[usize::from(vk - b'A')],
		0x60..=0x69 => NUMPAD[usize::from(vk - 0x60)],
		0x70..=0x79 => u32::from(vk - 0x70) + 59, // F1-F10
		0x7a => 87,
		0x7b => 88,
		0x7c..=0x87 => u32::from(vk - 0x7c) + 183, // F13-F24
		0x08 => 14,                                // Backspace
		0x09 => 15,                                // Tab
		0x0d => 28,                                // Return
		0x10 | 0xa0 => 42,                         // Shift
		0xa1 => 54,
		0x11 | 0xa2 => 29, // Control
		0xa3 => 97,
		0x12 | 0xa4 => 56, // Alt
		0xa5 => 100,
		0x13 => 119, // Pause
		0x14 => 58,  // Caps Lock
		0x1b => 1,   // Escape
		0x20 => 57,  // Space
		0x21 => 104, // Page Up
		0x22 => 109,
		0x23 => 107, // End
		0x24 => 102, // Home
		0x25 => 105, // Left
		0x26 => 103,
		0x27 => 106,
		0x28 => 108,
		0x2c => 99,  // Print Screen
		0x2d => 110, // Insert
		0x2e => 111, // Delete
		0x5b => 125, // Meta
		0x5c => 126,
		0x5d => 127, // Menu
		0x6a => 55,  // Numpad *
		0x6b => 78,
		0x6d => 74,
		0x6e => 83,
		0x6f => 98,
		0x90 => 69,  // Num Lock
		0x91 => 70,  // Scroll Lock
		0xad => 113, // Mute
		0xae => 114,
		0xaf => 115,
		0xb0 => 163, // Next track
		0xb1 => 165,
		0xb2 => 166,
		0xb3 => 164, // Play/pause
		0xba => 39,  // ;
		0xbb => 13,  // =
		0xbc => 51,  // ,
		0xbd => 12,  // -
		0xbe => 52,  // .
		0xbf => 53,  // /
		0xc0 => 41,  // `
		0xdb => 26,  // [
		0xdc => 43,  // \
		0xdd => 27,  // ]
		0xde => 40,  // '
		0xe2 => 86,  // Non-US \
		_ => return None,
	})
}

/// The evdev key and whether it needs Shift for an ASCII character on a US layout.
fn ascii_key(c: char) -> Option<(u32, bool)> {
	const SHIFTED: &str = ")!@#$%^&*(";
	let (vk, shift) = match c {
		'a'..='z' => (c.to_ascii_uppercase() as u8, false),
		'A'..='Z' => (c as u8, true),
		'0'..='9' => (c as u8, false),
		'\n' => (0x0d, false),
		'\t' => (0x09, false),
		' ' => (0x20, false),
		_ if SHIFTED.contains(c) => (b'0' + SHIFTED.find(c)? as u8, true),
		_ => {
			const PUNCTUATION: [(u8, char, char); 11] = [
				(0xba, ';', ':'),
				(0xbb, '=', '+'),
				(0xbc, ',', '<'),
				(0xbd, '-', '_'),
				(0xbe, '.', '>'),
				(0xbf, '/', '?'),
				(0xc0, '`', '~'),
				(0xdb, '[', '{'),
				(0xdc, '\\', '|'),
				(0xdd, ']', '}'),
				(0xde, '\'', '"'),
			];
			let &(vk, plain, _) = PUNCTUATION
				.iter()
				.find(|(_, plain, shifted)| c == *plain || c == *shifted)?;
			(vk, c != plain)
		},
	};
	Some((evdev_key(vk)?, shift))
}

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

/// Send only missing keys, leaving held modifiers untouched. Reject conflicting modifiers.
fn shortcut(held: &[u32], code: u16, shifted: u16, terminal: impl FnOnce() -> bool) -> Vec<u32> {
	let shift = match (code, shifted) {
		(30 | 44 | 45, 0) => false, // A, Z, X
		(44, 1) => true,            // Shift-Z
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

/// Injects a client's input into KWin. Dropping it releases what the client still holds.
pub(crate) struct Injector {
	connection: Connection,
	queue: EventQueue<Wayland>,
	state: Wayland,
	device: OrgKdeKwinFakeInput,
	/// The streamed output's index in `state.outputs`.
	output: usize,
	keys: Vec<u32>,
	buttons: Vec<u32>,
	focus: Option<(EventQueue<focus::Focus>, focus::Focus)>,
}

impl Injector {
	pub fn new(output: &str) -> Result<Self, String> {
		Self::open(output, "Moonlight")
	}

	pub fn new_native(output: &str) -> Result<Self, String> {
		let mut injector = Self::open(output, "native")?;
		injector.focus = focus::subscribe(&injector.connection)?;
		Ok(injector)
	}

	/// A fake input device on KWin for the client streaming `output`.
	fn open(output: &str, client: &str) -> Result<Self, String> {
		let (connection, queue, state, output) = capture::connect(output, true)?;
		let device = state.fake_input.clone().ok_or(
			"KWin did not offer org_kde_kwin_fake_input: add it to the lumen .desktop file from the README, then \
			 log out and in",
		)?;
		device.authenticate("lumen".to_string(), format!("Input from a {client} client"));
		Ok(Self {
			connection,
			queue,
			state,
			device,
			output,
			keys: Vec::new(),
			buttons: Vec::new(),
			focus: None,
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

	/// Inject a native input record. A click carries its own position in case a motion datagram was lost.
	pub fn native(&mut self, kind: u8, a: u16, b: u16, c: u16) {
		self.refresh();
		match (kind, a, b, c) {
			(1, _, _, 0) | (2, _, _, 1..=3 | 0x101..=0x103) => {
				let extent = i32::from(u16::MAX);
				self.move_to(a.into(), b.into(), extent, extent);
				if kind == 2 {
					let code = [BTN_LEFT, BTN_MIDDLE, BTN_RIGHT][usize::from(c & 0xff) - 1];
					self.button(code, c & 0x100 != 0);
				}
			},
			(3, _, 0..=1, 0) if native_key(a) => self.key(a.into(), b == 1),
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

	/// Inject the event in a Moonlight input message.
	pub fn handle(&mut self, message: &[u8]) {
		self.refresh();
		let Some(event) = parse(message) else {
			tracing::trace!("Ignored input message {message:02x?}");
			return;
		};
		tracing::trace!("Input: {event:?}");
		match event {
			Event::Key { code, pressed } => self.key(code, pressed),
			Event::MoveTo { x, y, width, height } => {
				self.move_to(x.into(), y.into(), width.into(), height.into());
			},
			Event::Move { dx, dy } => self.device.pointer_motion(f64::from(dx), f64::from(dy)),
			Event::Button { code, pressed } => self.button(code, pressed),
			Event::Scroll { amount, horizontal } => self.scroll(amount, horizontal),
			Event::Text(text) => {
				for c in text.chars() {
					let Some((code, shift)) = ascii_key(c) else {
						tracing::debug!("Can't type {c:?}: only ASCII text is supported.");
						continue;
					};
					let shift = shift && !self.keys.contains(&KEY_LEFTSHIFT);
					if shift {
						self.device.keyboard_key(KEY_LEFTSHIFT, 1);
					}
					self.device.keyboard_key(code, 1);
					self.device.keyboard_key(code, 0);
					if shift {
						self.device.keyboard_key(KEY_LEFTSHIFT, 0);
					}
				}
			},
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

	/// Press or release a key once: repeated presses (Moonlight's key repeat) are dropped.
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

	fn release_all(&mut self) {
		if !self.keys.is_empty() || !self.buttons.is_empty() {
			tracing::info!(
				"Released {} keys and {} buttons the client held.",
				self.keys.len(),
				self.buttons.len()
			);
		}
		for code in self.keys.drain(..) {
			self.device.keyboard_key(code, 0);
		}
		for code in self.buttons.drain(..) {
			self.device.button(code, 0);
		}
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

#[cfg(test)]
mod tests {
	use super::*;

	fn message(magic: u32, payload: &[u8]) -> Vec<u8> {
		[&magic.to_le_bytes()[..], payload].concat()
	}

	#[test]
	fn parses_moonlight_events() {
		let cases = [
			(
				message(3, &[0, b'A', 0x80, 0, 0, 0]),
				Some(Event::Key {
					code: 30,
					pressed: true,
				}),
			),
			(
				message(4, &[0, 0xa5, 0x80, 0, 0, 0]),
				Some(Event::Key {
					code: 100,
					pressed: false,
				}),
			),
			(message(3, &[0, 0xff, 0x80, 0, 0, 0]), None),
			(
				message(5, &[0x01, 0x00, 0xff, 0xfe, 0, 0, 0x0a, 0x00, 0x05, 0xa0]),
				Some(Event::MoveTo {
					x: 256,
					y: -2,
					width: 2560,
					height: 1440,
				}),
			),
			(
				message(7, &[0xff, 0xfb, 0x00, 0x03]),
				Some(Event::Move { dx: -5, dy: 3 }),
			),
			(
				message(8, &[3]),
				Some(Event::Button {
					code: BTN_RIGHT,
					pressed: true,
				}),
			),
			(
				message(9, &[5]),
				Some(Event::Button {
					code: BTN_EXTRA,
					pressed: false,
				}),
			),
			(message(9, &[9]), None),
			(
				message(0x0a, &[0xff, 0x88, 0xff, 0x88]),
				Some(Event::Scroll {
					amount: -120,
					horizontal: false,
				}),
			),
			(
				message(0x5500_0001, &[0x00, 0x1e]),
				Some(Event::Scroll {
					amount: 30,
					horizontal: true,
				}),
			),
			(
				message(0x17, "héllo".as_bytes()),
				Some(Event::Text("héllo".to_string())),
			),
			(message(0x17, &[0xff]), None),
			(message(0x0c, &[0; 20]), None), // gamepad
			(message(5, &[0, 1]), None),     // short
			(vec![3, 0], None),
		];
		for (bytes, expected) in cases {
			assert_eq!(parse(&bytes), expected, "{bytes:02x?}");
		}
	}

	#[test]
	fn maps_keys_and_text() {
		assert_eq!(evdev_key(b'0'), Some(11));
		assert_eq!(evdev_key(b'9'), Some(10));
		assert_eq!(evdev_key(b'Z'), Some(44));
		assert_eq!(evdev_key(0x7b), Some(88)); // F12
		assert_eq!(evdev_key(0x87), Some(194)); // F24
		assert_eq!(evdev_key(0x69), Some(73)); // Numpad 9
		assert_eq!(evdev_key(0x07), None);
		assert_eq!(ascii_key('q'), Some((16, false)));
		assert_eq!(ascii_key('Q'), Some((16, true)));
		assert_eq!(ascii_key('@'), Some((3, true)));
		assert_eq!(ascii_key(')'), Some((11, true)));
		assert_eq!(ascii_key('"'), Some((40, true)));
		assert_eq!(ascii_key('\''), Some((40, false)));
		assert_eq!(ascii_key('\n'), Some((28, false)));
		assert_eq!(ascii_key('é'), None);
	}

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
	fn native_shortcuts_respect_focus_and_held_keys() {
		for key in [46, 47] {
			assert_eq!(shortcut(&[], key, 0, || false), [29, key.into()]);
			assert_eq!(shortcut(&[], key, 0, || true), [29, 42, key.into()]);
			assert!(shortcut(&[], key, 1, || false).is_empty());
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
