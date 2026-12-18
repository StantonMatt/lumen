//! Native audio redundancy inside the existing `0x80 | seq | Opus` datagram. A host may carry a
//! copy of an earlier packet in Opus code-3 padding, which every Opus decoder skips, so older
//! clients decode the primary frame unchanged and newer clients can repair a lost packet.

/// Opus padding extension ID (experimental range). libopus uses 124 and 126 for its own.
const EXTENSION: u8 = 120;

/// Write `primary`, a single-frame code-0 packet, as a code-3 packet whose padding carries `copy`,
/// the packet sent `distance` sequence numbers earlier. Returns false and writes nothing otherwise.
pub fn wrap(primary: &[u8], distance: u8, copy: &[u8], out: &mut Vec<u8>) -> bool {
	let Some((&toc, frame)) = primary.split_first() else {
		return false;
	};
	if toc & 3 != 0 || distance == 0 || copy.is_empty() {
		return false;
	}
	// One CBR frame with padding. Each 255 adds 254 bytes; the final byte adds its value.
	out.extend([toc | 3, 0x41]);
	let mut padding = 2 + copy.len();
	while padding > 254 {
		out.push(255);
		padding -= 254;
	}
	out.push(padding as u8);
	out.extend_from_slice(frame);
	out.extend([EXTENSION << 1, distance]);
	out.extend_from_slice(copy);
	true
}

/// The copy carried in `packet`'s padding and how many sequence numbers earlier it was first sent.
pub fn copy(packet: &[u8]) -> Option<(u8, &[u8])> {
	let [toc, count, rest @ ..] = packet else {
		return None;
	};
	if toc & 3 != 3 || count & 0x40 == 0 {
		return None;
	}
	let (mut rest, mut padding) = (rest, 0);
	loop {
		let (&byte, tail) = rest.split_first()?;
		rest = tail;
		padding += usize::from(byte.min(254));
		if byte < 255 {
			break;
		}
	}
	match &rest[rest.len().checked_sub(padding)?..] {
		[id, distance, copy @ ..] if *id == EXTENSION << 1 && *distance > 0 && !copy.is_empty() => {
			Some((*distance, copy))
		},
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn copies_round_trip_and_reject_other_packets() {
		for size in [1, 120, 252, 253, 300, 600] {
			let earlier = vec![7u8; size];
			let mut packet = Vec::new();
			assert!(wrap(&[0xf4, 1, 2, 3], 2, &earlier, &mut packet));
			assert_eq!(
				(packet[0], &packet[packet.len() - size - 5..packet.len() - size - 2]),
				(0xf7, &[1, 2, 3][..])
			);
			assert_eq!(copy(&packet), Some((2, &earlier[..])), "{size}");
		}
		let mut packet = Vec::new();
		assert!(!wrap(&[0xf5, 1], 2, &[1], &mut packet) && !wrap(&[0xf4, 1], 0, &[1], &mut packet));
		assert!(!wrap(&[], 2, &[1], &mut packet) && !wrap(&[0xf4], 2, &[], &mut packet) && packet.is_empty());
		// Plain, unpadded, foreign-extension and truncated packets carry no copy.
		for packet in [
			&[0xf4, 1, 2][..],
			&[0xf7, 0x01, 9],
			&[0xf7, 0x41, 3, 9, 0xf8, 2, 1],
			&[0xf7, 0x41, 9, 1],
		] {
			assert_eq!(copy(packet), None);
		}
		assert_eq!(copy(&[0xf7, 0x41, 3, 0xf0, 0, 1]), None); // Distance zero.
	}
}
