//! Where one types. A viewer whose keyboard is open lets its picture follow that place, so that a line never leaves the
//! small part that's still visible.

/// First byte of the stream the viewer opens when its keyboard opens, and ends when that closes. It writes nothing else.
pub const STREAM: u8 = b'T';

/// x and y on the monitor in pixels, 2 bytes each, after a key that showed it.
pub type Place = [u16; 2];
