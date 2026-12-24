//! A phone can look at a part of the monitor in its own shape instead of the whole monitor.
//! It says which shape it wants, and the host says which part the pictures show from now on.
use std::io::{self, Error};

use quinn::{RecvStream, SendStream};

/// First byte of the stream.
pub const STREAM: u8 = b'S';

/// Width and height, 2 bytes each, in the desktop's own units: pixels, unless the monitor has a scale. Zeros ask for the
/// whole monitor.
pub type Shape = [u16; 2];
/// Its place on the monitor and its size: x, y, width and height, 2 bytes each, in pixels.
pub type Part = [u16; 4];

/// Whether the place is on a monitor of that size.
pub fn fits([x, y, width, height]: Part, monitor: [u16; 2]) -> bool {
	let inside = |at: u16, length: u16, all: u16| length > 0 && at <= all && length <= all - at;
	inside(x, width, monitor[0]) && inside(y, height, monitor[1])
}

pub async fn write<const N: usize>(output: &mut SendStream, numbers: [u16; N]) -> io::Result<()> {
	let bytes: Vec<u8> = numbers.into_iter().flat_map(u16::to_be_bytes).collect();
	output.write_all(&bytes).await.map_err(Error::other)
}

pub async fn read<const N: usize>(input: &mut RecvStream) -> io::Result<[u16; N]> {
	let mut numbers = [[0; 2]; N];
	input
		.read_exact(numbers.as_flattened_mut())
		.await
		.map_err(Error::other)?;
	Ok(numbers.map(u16::from_be_bytes))
}

#[cfg(test)]
mod tests {
	#[test]
	fn a_place_must_be_on_the_monitor() {
		for (place, fits) in [
			([2020, 550, 540, 890], true),
			([0, 0, 2560, 1440], true),
			([0, 0, 0, 890], false),
			([0, 0, 540, 0], false),
			([2021, 550, 540, 890], false),
			([2020, 551, 540, 890], false),
			([u16::MAX, 0, u16::MAX, 1], false),
		] {
			assert_eq!(super::fits(place, [2560, 1440]), fits, "{place:?}");
		}
	}
}
