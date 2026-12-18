//! Replay the forward link against the native playout using a simulated 48 kHz output clock.
#[path = "../src/audio.rs"]
#[allow(dead_code)]
mod audio;
use audio::{Arrival, Playout, RATE};
use opus::{Application, Bitrate, Channels, Encoder};
use std::io::BufRead;
const FRAME: usize = 480;
const BLOCK: usize = 512;
// A 1024-frame capture callback can send three 480-frame packets together.
const DISTANCE: usize = 1024usize.div_ceil(FRAME);
fn source(i: usize) -> (f32, f32) {
	let t = i as f64 / RATE;
	let s = |f: f64, p: f64| (std::f64::consts::TAU * f * t + p).sin();
	let am = 0.85 + 0.15 * s(0.5, 0.0);
	(
		(am * (0.25 * s(220.0, 0.0) + 0.15 * s(660.0, 0.3) + 0.08 * s(1000.0, 1.1))) as f32,
		(am * (0.25 * s(330.0, 0.5) + 0.15 * s(550.0, 0.0) + 0.08 * s(880.0, 2.0))) as f32,
	)
}

/// Number of discontinuity events: |second difference| above `threshold` on either channel,
/// merged within 10 ms, ignoring the first 100 ms after the first audible output.
fn clicks(left: &[f32], right: &[f32], threshold: f32) -> u64 {
	let Some(first) = left.iter().position(|x| x.abs() > 1e-4) else {
		return 0;
	};
	let (mut events, mut last) = (0, 0usize);
	for n in (first + 4800).max(2)..left.len() {
		let d2 = |x: &[f32]| (x[n] - 2.0 * x[n - 1] + x[n - 2]).abs();
		if d2(left) > threshold || d2(right) > threshold {
			if events == 0 || n - last > FRAME {
				events += 1;
			}
			last = n;
		}
	}
	events
}
fn main() {
	let mut encoder = Encoder::new(48000, Channels::Stereo, Application::Audio).unwrap();
	encoder.set_bitrate(Bitrate::Bits(96000)).unwrap();
	encoder.set_vbr(false).unwrap();
	encoder.set_inband_fec(true).unwrap();
	encoder.set_packet_loss_perc(3).unwrap();
	let mut playout = Playout::new().unwrap();
	let mut copies = [const { Vec::new() }; DISTANCE];
	let arrivals: Vec<f64> = std::io::stdin()
		.lock()
		.lines()
		.map(|v| v.unwrap().parse().unwrap())
		.collect();
	assert_eq!(arrivals.len(), 12000);
	let network_lost = arrivals.iter().filter(|&&t| t < 0.0).count();
	let mut packets = arrivals
		.iter()
		.enumerate()
		.filter_map(|(n, &t)| {
			let pcm: Vec<_> = (n * FRAME..(n + 1) * FRAME)
				.flat_map(|i| {
					let (l, r) = source(i);
					[l, r]
				})
				.collect();
			let opus = encoder.encode_vec_float(&pcm, 400).unwrap();
			let mut bytes = Vec::new();
			if !lumen_protocol::audio::wrap(&opus, DISTANCE as u8, &copies[n % DISTANCE], &mut bytes) {
				bytes.extend(&opus);
			}
			copies[n % DISTANCE] = opus;
			(t >= 0.0).then(|| (t, Arrival::new(65000u16.wrapping_add(n as u16), &bytes, t).unwrap()))
		})
		.peekable();
	let (mut left, mut right) = (vec![0.; 120 * 48000], vec![0.; 120 * 48000]);
	for (block, (l, r)) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)).enumerate() {
		let now = (block * BLOCK) as f64 / RATE;
		let arrived = std::iter::from_fn(|| packets.next_if(|(at, _)| *at <= now).map(|(_, p)| p)).collect::<Vec<_>>();
		assert!(arrived.len() <= 64, "exceeded the client receive queue");
		playout.render(arrived, l, r, now);
	}
	let s = &playout.stats;
	eprintln!("{}", s.summary());
	assert!(s.played > 11000 && s.errors == 0);
	let glitches = clicks(&left, &right, 0.20247);
	println!(
		"{{\"seconds\":120,\"underruns\":{},\"concealed\":{},\"missing\":{},\"glitches\":{glitches},\"repairs\":{},\"network_lost\":{network_lost}}}",
		s.underruns, s.concealed, s.skipped, s.repaired
	);
}
