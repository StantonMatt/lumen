//! Replay Opus arrivals against the native 60 ms player queue on a simulated 48 kHz device.
use opus::{Application, Bitrate, Channels, Decoder, Encoder};
use std::{collections::VecDeque, io::BufRead};
const FS: f64 = 48000.0;
const FRAME: usize = 480;
const BLOCK: usize = 512;
fn source(i: usize) -> (f32, f32) {
	let t = i as f64 / FS;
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
	let mut encoder = Encoder::new(48000, Channels::Stereo, Application::LowDelay).unwrap();
	encoder.set_bitrate(Bitrate::Bits(96000)).unwrap();
	encoder.set_vbr(false).unwrap();
	let mut decoder = Decoder::new(48000, Channels::Stereo).unwrap();
	let arrivals: Vec<f64> = std::io::stdin()
		.lock()
		.lines()
		.map(|v| v.unwrap().parse().unwrap())
		.collect();
	assert_eq!(arrivals.len(), 12000);
	let mut sent = arrivals
		.iter()
		.enumerate()
		.filter_map(|(n, &t)| {
			let pcm: Vec<f32> = (n * FRAME..(n + 1) * FRAME)
				.flat_map(|i| {
					let (l, r) = source(i);
					[l, r]
				})
				.collect();
			let bytes = encoder.encode_vec_float(&pcm, 400).unwrap();
			(t >= 0.0).then_some((t, bytes))
		})
		.peekable();
	let missing = arrivals.iter().filter(|&&t| t < 0.0).count();
	let mut queued = VecDeque::new();
	let (mut started, mut dry, mut underruns, mut drops) = (false, false, 0, 0);
	let (mut left, mut right) = (Vec::new(), Vec::new());
	for i in (0..120 * 48000).step_by(BLOCK) {
		let render = i as f64 / FS;
		while let Some((_, bytes)) = sent.next_if(|(at, _)| *at <= render) {
			let mut out = [0i16; 960];
			assert_eq!(decoder.decode(&bytes, &mut out, false).unwrap(), 480);
			// The app keeps at most six scheduled 10 ms buffers, including the playing one.
			if queued.len().div_ceil(FRAME) >= 6 {
				drops += 1;
				continue;
			}
			queued.extend(
				out.chunks_exact(2)
					.map(|s| (s[0] as f32 / 32768.0, s[1] as f32 / 32768.0)),
			);
		}
		for _ in 0..BLOCK {
			let (l, r) = match queued.pop_front() {
				Some(sample) => {
					started = true;
					dry = false;
					sample
				},
				None => {
					if started && !dry {
						underruns += 1;
						dry = true;
					}
					(0.0, 0.0)
				},
			};
			left.push(l);
			right.push(r);
		}
	}
	let glitches = clicks(&left, &right, 0.20247);
	println!(
		"{{\"seconds\":120,\"underruns\":{underruns},\"concealed\":0,\"missing\":{},\"glitches\":{glitches},\"network_lost\":{missing},\"queue_drops\":{drops}}}",
		missing + drops
	);
}
