//! Native audio playout, pulled by the output device. Packets play in sequence order after an
//! adaptive delay. A missing packet is repaired from the exact copy a later packet carries when that
//! arrives in time, and otherwise concealed by Opus: in-band FEC from the next packet when it is
//! buffered, else PLC. Small playout-rate changes hold the delay on target and absorb clock drift.
use lumen_protocol::audio::copy;

pub const RATE: f64 = 48_000.0;
const FRAME: usize = 480;
const PACKET_S: f64 = 0.01;
/// Packets held at once (640 ms). Anything further ahead restarts the timeline.
const SLOTS: usize = 64;
pub const MAX_PACKET: usize = 512;
const MAX_TARGET: f64 = 0.2;
/// Until 50 packets have shown the jitter, start with at least this much delay.
const START_TARGET: f64 = 0.06;
/// Keep copies in time this long from the first packet, until losses are ruled out, and after each loss.
const START_S: f64 = 5.0;
const LOSSY_S: f64 = 60.0;
/// Playout rate stays within ±0.5%, removing 10 ms of excess delay in about 2 s at most. Under clock
/// drift it settles CORRECTION_S × drift below target: the margin covers 500 ppm and the 1 ms bins.
const MAX_ADJUST: f64 = 0.005;
const CORRECTION_S: f64 = 2.0;
const MARGIN: f64 = 0.002;
/// Forget arrival history over about 14 s (1/(1-f) packets), like WebRTC's NetEq.
const FORGET: f64 = 0.9993;
/// The fastest transit, the zero of the lateness histogram, rises this much per packet (2 ms/s) to
/// follow clock drift and slower routes.
const RISE: f64 = 0.00002;
/// Share of packets whose lateness the delay covers: near the peak of the last 14 s.
const QUANTILE: f64 = 0.9995;
/// Share of copies kept in time: a copy only matters when its packet is lost.
const COPY_QUANTILE: f64 = 0.99;
/// Concealment waits for a late packet until the delay is this far past the target.
const WAIT_S: f64 = 0.03;
/// The source itself paused if this long after the first packet behind the timeline still none came at
/// or after it. At the end of a stall of the network the newer ones follow within milliseconds.
const PAUSE_S: f64 = 0.02;
/// Keep enough in hand for the pauses that the connection had lately, up to this much.
const MAX_PAUSE: f64 = 0.165;
/// The viewers hold the picture back by at most this much until the sound is audible.
const MAX_HOLD: f64 = 0.3;
/// Arrival-to-playout telemetry in 1 ms bins.
const BINS: usize = 512;

#[derive(Clone, Copy)]
pub struct Arrival {
	seq: u16,
	len: u16,
	/// Carried in a later packet's padding.
	copy: bool,
	at: f64,
	data: [u8; MAX_PACKET],
}

impl Arrival {
	/// A packet received `at` seconds after the session epoch.
	pub fn new(seq: u16, packet: &[u8], at: f64) -> Option<Self> {
		let (mut data, len) = ([0; MAX_PACKET], packet.len() as u16);
		data.get_mut(..packet.len())
			.filter(|_| len > 0)?
			.copy_from_slice(packet);
		Some(Self {
			seq,
			len,
			copy: false,
			at,
			data,
		})
	}

	fn body(&self) -> &[u8] {
		&self.data[..usize::from(self.len)]
	}
}

/// Session totals. Frames are 10 ms.
#[derive(Default, Clone)]
pub struct Stats {
	pub received: u64,
	/// Originals that were already buffered from an earlier original.
	pub duplicate: u64,
	/// Originals that arrived after their frame was played or concealed.
	pub late: u64,
	pub played: u64,
	pub repaired: u64,
	pub concealed: u64,
	/// Buffered packets dropped after concealment because the delay had grown past the target.
	pub skipped: u64,
	pub underruns: u64,
	pub resyncs: u64,
	pub errors: u64,
	/// Runs of concealed output plus resyncs while playing: each is a potential audible event.
	pub interruptions: u64,
	pub first: Option<f64>,
	pub startup: Option<f64>,
	pub last: f64,
	/// Arrival to playout of each played frame.
	delay: Vec<u64>,
	pub ratio: (f64, f64),
	pub target: f64,
	pub jitter: f64,
}

impl Stats {
	fn delay_ms(&self, p: u64) -> usize {
		let (total, mut seen) = (self.delay.iter().sum::<u64>(), 0);
		let mut reached = self.delay.iter().map(|&n| {
			seen += n;
			total > 0 && seen * 100 >= total * p
		});
		reached.position(|r| r).unwrap_or(0)
	}

	/// One line with no private data.
	pub fn summary(&self) -> String {
		let s = self;
		let seconds = s.first.map_or(0.0, |first| s.last - first);
		let (received, played, repaired, concealed) = (s.received, s.played, s.repaired, s.concealed);
		let (skipped, late, duplicate, underruns) = (s.skipped, s.late, s.duplicate, s.underruns);
		let (resyncs, errors, interruptions) = (s.resyncs, s.errors, s.interruptions);
		let per_min = interruptions as f64 * 60.0 / seconds.max(1.0);
		let (startup, target, jitter) = (s.startup.unwrap_or(0.0) * 1e3, s.target * 1e3, s.jitter * 1e3);
		let (p50, p95, max) = (s.delay_ms(50), s.delay_ms(95), s.delay_ms(100));
		let (low, high) = ((s.ratio.0 - 1.0) * 1e6, (s.ratio.1 - 1.0) * 1e6);
		format!(
			"seconds={seconds:.0} received={received} played={played} repaired={repaired} concealed={concealed} \
			 skipped={skipped} late={late} duplicate={duplicate} underruns={underruns} resyncs={resyncs} \
			 errors={errors} interruptions={interruptions} interruptions_per_min={per_min:.2} startup_ms={startup:.0} \
			 delay_ms_p50/p95/max={p50}/{p95}/{max} target_ms={target:.0} jitter_p99.95_ms={jitter:.0} \
			 ratio_ppm={low:.0}/{high:.0}"
		)
	}
}

/// What the desktop's players are told about the way to the viewer's ear, in ms. Every change makes a film
/// adjust for some seconds, so small and short ones don't count.
#[derive(Default)]
pub struct Later {
	told: u32,
	device: Option<u32>,
	off: u32,
}

impl Later {
	/// Call once a second with the sound's delay in here and that of the output.
	pub fn next(&mut self, sound: u32, device: u32) -> u32 {
		// A picture takes about 20 ms from here to the screen.
		let delay = (sound + device).saturating_sub(20);
		let late = delay as i32 - self.told as i32;
		self.off = if (-45..=55).contains(&late) { 0 } else { self.off + 1 };
		if self.off == 5 || self.device.is_none_or(|known| known.abs_diff(device) > 45) {
			// People notice early sound sooner than late sound.
			*self = Self {
				told: delay.saturating_sub(10),
				device: Some(device),
				off: 0,
			};
		}
		self.told
	}
}

pub struct Playout {
	last_original: Option<(f64, f64)>,
	decoder: opus::Decoder,
	slots: Box<[Option<Arrival>; SLOTS]>,
	next: u16,
	playing: bool,
	/// The last frame was concealed with nothing buffered.
	dry: bool,
	/// The last frame was concealed, so dropping packets now adds no discontinuity.
	concealing: bool,
	/// When the first packet behind the timeline came, while none has at or after it, and the lateness
	/// known before.
	behind: Option<(f64, Jitter)>,
	/// How much further ahead of the clock the output has asked lately than in its last request.
	spare: f64,
	/// Interleaved stereo with one frame of history before `pos`.
	pcm: Vec<f32>,
	pos: f64,
	/// Keep copies in time to repair losses until then.
	lossy_until: f64,
	/// How many packets after its original a copy arrives. 1 without copies keeps the next packet in
	/// time for Opus in-band FEC.
	copy_distance: u16,
	jitter: Jitter,
	/// The output's own delay in seconds, as far as the picture waits for it here. Pauses don't count until it's known.
	pub output: f64,
	pub stats: Stats,
}

impl Playout {
	pub fn new() -> Option<Self> {
		let mut pcm = Vec::with_capacity(8 * FRAME);
		pcm.extend([0.0; 2]);
		Some(Self {
			last_original: None,
			decoder: opus::Decoder::new(48_000, opus::Channels::Stereo).ok()?,
			slots: Box::new([None; SLOTS]),
			next: 0,
			playing: false,
			dry: false,
			concealing: true,
			behind: None,
			spare: 0.0,
			pcm,
			pos: 1.0,
			lossy_until: f64::MIN,
			copy_distance: 1,
			jitter: Jitter {
				last: None,
				base: 0.0,
				histogram: [0.0; 101],
				samples: 0.0,
				stall: f64::MIN,
				pauses: [0.0; 2],
				since: 0.0,
			},
			output: f64::INFINITY,
			stats: Stats {
				delay: vec![0; BINS],
				ratio: (1.0, 1.0),
				..Default::default()
			},
		})
	}

	/// Every buffered packet is at or after `next`.
	fn buffered(&self) -> bool {
		self.slots.iter().any(Option::is_some)
	}

	fn push(&mut self, packet: Arrival, now: f64) {
		if !self.playing && now - packet.at > MAX_TARGET {
			return; // Queued while the device was stopped.
		}
		self.stats.received += 1;
		if self.stats.first.is_none() {
			self.stats.first = Some(packet.at);
			self.lossy_until = packet.at + START_S;
		}
		if let Some((distance, data)) = copy(packet.body())
			&& let Some(copy) = Arrival::new(packet.seq.wrapping_sub(distance.into()), data, packet.at)
		{
			self.copy_distance = distance.into();
			self.store(Arrival { copy: true, ..copy });
		}
		self.store(packet);
		self.jitter.arrive(packet.seq, packet.at); // After any restart.
	}

	fn store(&mut self, packet: Arrival) {
		let mut ahead = packet.seq.wrapping_sub(self.next) as i16;
		// Until playing, start from the earliest packet or copy.
		if !self.playing && (!self.buffered() || (ahead < 0 && ahead > -(SLOTS as i16) / 2)) {
			(self.next, ahead) = (packet.seq, 0);
		}
		if ahead < 0 {
			self.stats.late += u64::from(!packet.copy);
			return;
		}
		if ahead as usize >= SLOTS {
			if packet.copy {
				return;
			}
			// The sender restarted or jumped past the buffer: start again here.
			self.stats.resyncs += u64::from(self.playing);
			self.stats.interruptions += u64::from(self.playing);
			self.flush(packet.seq);
		}
		match &mut self.slots[usize::from(packet.seq) % SLOTS] {
			// An original after its copy means the copy repaired nothing.
			Some(held) if held.seq == packet.seq => {
				self.stats.duplicate += u64::from(!packet.copy && !held.copy);
				held.copy &= packet.copy;
			},
			slot => *slot = Some(packet),
		}
	}

	fn flush(&mut self, next: u16) {
		self.slots.fill(None);
		self.next = next;
		self.playing = false;
		self.dry = false;
		self.jitter.last = None;
		self.clear();
		let _ = self.decoder.reset_state();
	}

	/// Drop decoded audio and interpolation history: nothing decoded before a restart or pause plays after it.
	fn clear(&mut self) {
		self.last_original = None;
		self.pcm.clear();
		self.pcm.extend([0.0; 2]);
		self.pos = 1.0;
	}

	/// How long after its fastest expected arrival `next` starts playing, for output at `at`.
	fn delay(&self, at: f64) -> f64 {
		at + ((self.pcm.len() / 2) as f64 - self.pos) / RATE - self.jitter.expected(self.next)
	}

	/// Fill deinterleaved output `now` seconds after the session epoch, taking any queued packets first.
	pub fn render(&mut self, queue: impl IntoIterator<Item = Arrival>, left: &mut [f32], right: &mut [f32], now: f64) {
		// A stopped device leaves everything stale: start over rather than play old audio. After a
		// shorter pause, drop the decoded audio and skip what the pause delayed: that adds no discontinuity.
		let paused = now - self.stats.last > 0.05;
		if self.playing && now - self.stats.last > 0.2 {
			self.stats.resyncs += 1;
			self.stats.interruptions += 1;
			self.flush(self.next);
		} else if paused {
			self.clear();
		}
		self.concealing |= paused;
		// Outputs may ask unevenly: a phone's Bluetooth for 0 to 20 ms at a time, others for several blocks
		// at once. The furthest that a request ran ahead counts, and fades by 2 ms/s like the fastest transit.
		// At most 50 ms, the longest gap that isn't a pause: time an output loses for good must not add up.
		let block = left.len() as f64 / RATE;
		let passed = (now - self.stats.last) * (1.0 - RISE / PACKET_S);
		let reach = if paused { block } else { block.max(self.spare + passed) };
		self.spare = (reach - block).min(0.05);
		self.stats.last = now;
		let (late, known) = (self.stats.late, self.jitter);
		for packet in queue {
			self.push(packet, now);
		}
		// Originals came in only behind the timeline that ran on while dry: the source paused and
		// resumed in sequence, so restart from what arrives next instead of discarding it as late.
		// A stall can end that way for a moment too. Restarting then would measure the delay from a late
		// packet and hold it that much too high. Until that is clear, the late ones don't count.
		if !self.dry || self.buffered() {
			self.behind = None;
		} else if self.stats.late > late {
			let (since, known) = *self.behind.get_or_insert((now, known));
			if now - since > PAUSE_S {
				self.stats.resyncs += 1;
				self.jitter = known;
				self.flush(self.next);
			}
		}
		let lateness = self.behind.as_ref().map_or(&self.jitter, |(_, known)| known);
		// A packet is in time if it arrives by the render before its frame starts: cover nearly all
		// lateness plus that reach and, while losses occur, the lateness of the copy that follows.
		let jitter = lateness.quantile(QUANTILE);
		let copy = lateness.quantile(COPY_QUANTILE) + f64::from(self.copy_distance) * PACKET_S;
		let need = jitter.max(if now < self.lossy_until { copy } else { 0.0 });
		let start = if self.jitter.samples < 50.0 { START_TARGET } else { 0.0 };
		// The picture must be able to wait as long as the sound takes, so a slow output has less room for pauses.
		let room = MAX_PAUSE.min(MAX_HOLD - self.output);
		let pause = lateness.pauses[0].max(lateness.pauses[1]) + reach + MARGIN;
		let target = (need + reach + MARGIN).clamp(start, MAX_TARGET).max(pause.min(room));
		(self.stats.jitter, self.stats.target) = (jitter, target);
		let delay = self.delay(now);
		if !self.playing {
			if !self.buffered() || delay < target {
				left.fill(0.0);
				right.fill(0.0);
				return;
			}
			self.playing = true;
			self.concealing = true;
			self.stats.startup.get_or_insert(now - self.stats.first.unwrap_or(now));
		}
		let ratio = 1.0 + ((delay - target) / CORRECTION_S).clamp(-MAX_ADJUST, MAX_ADJUST);
		self.stats.ratio = (self.stats.ratio.0.min(ratio), self.stats.ratio.1.max(ratio));
		for (i, (l, r)) in left.iter_mut().zip(right.iter_mut()).enumerate() {
			while (self.pcm.len() / 2) as f64 - self.pos < 3.0 {
				// Compact before each frame, so no output block size grows the buffer.
				let used = self.pos as usize - 1;
				self.pcm.drain(..2 * used);
				self.pos -= used as f64;
				self.produce(now + i as f64 / RATE);
			}
			let at = self.pos as usize;
			let t = self.pos.fract() as f32;
			let p = &self.pcm[2 * at - 2..2 * at + 6];
			*l = cubic(p[0], p[2], p[4], p[6], t);
			*r = cubic(p[1], p[3], p[5], p[7], t);
			self.pos += ratio;
		}
	}

	/// Only original packets give a useful arrival time. A redundant copy arrived later.
	pub fn audible_delay(&self, left: &[f32], right: &[f32]) -> Option<f64> {
		let (at, delay) = self.last_original?;
		(self.playing
			&& !self.concealing
			&& self.stats.last - at < 0.05
			&& left.iter().chain(right).any(|v| v.abs() > 0.0001))
		.then_some(delay)
	}

	/// Decode or conceal the frame of `next`, for output at `at`.
	fn produce(&mut self, at: f64) {
		let mut pcm = [0f32; 2 * FRAME];
		loop {
			let next = self.next;
			let held = self.slots[usize::from(next) % SLOTS].take_if(|p| p.seq == next);
			let excess = self.delay(at) - self.stats.target;
			if held.is_none() && !self.buffered() {
				// Nothing buffered: conceal, and wait a little for it to arrive late.
				self.stats.underruns += u64::from(!self.dry);
				self.dry = true;
				if excess > WAIT_S {
					self.next = next.wrapping_add(1);
				}
				break self.conceal(None, &mut pcm);
			}
			self.dry = false;
			self.next = next.wrapping_add(1);
			if held.is_none_or(|p| p.copy) {
				self.lossy_until = at + LOSSY_S;
			}
			// After concealment, drop what only adds delay: lost frames it covered, then stale packets.
			if self.concealing && excess > if held.is_some() { 1.5 } else { 0.5 } * PACKET_S {
				self.stats.skipped += u64::from(held.is_some() && self.stats.played > 0);
				continue;
			}
			let Some(packet) = held else {
				let following = self.slots[usize::from(self.next) % SLOTS].filter(|p| p.seq == self.next);
				break self.conceal(following, &mut pcm);
			};
			if !matches!(self.decoder.decode_float(packet.body(), &mut pcm, false), Ok(FRAME)) {
				self.stats.errors += 1;
				break self.conceal(None, &mut pcm);
			}
			let ahead = (self.pcm.len() / 2) as f64 - self.pos;
			let seconds = at + ahead / RATE - packet.at;
			if !packet.copy {
				self.last_original = Some((at, seconds));
			}
			let delay = (seconds * 1000.0) as usize;
			self.stats.delay[delay.min(BINS - 1)] += 1;
			self.stats.played += 1;
			self.stats.repaired += u64::from(packet.copy);
			self.concealing = false;
			break;
		}
		self.pcm.extend_from_slice(&pcm);
	}

	/// Opus in-band FEC from the following packet if buffered (Opus itself falls back to PLC), else PLC.
	fn conceal(&mut self, following: Option<Arrival>, pcm: &mut [f32]) {
		if !following.is_some_and(|p| matches!(self.decoder.decode_float(p.body(), pcm, true), Ok(FRAME))) {
			let _ = self.decoder.decode_float(&[], pcm, false);
		}
		self.stats.interruptions += u64::from(!self.concealing);
		self.stats.concealed += 1;
		self.concealing = true;
	}
}

/// Catmull-Rom interpolation between `b` and `c`.
fn cubic(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
	b + 0.5 * t * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)))
}

/// Arrival lateness relative to the fastest recent packet, as an exponentially forgotten histogram.
#[derive(Clone, Copy)]
struct Jitter {
	/// The newest sequence number and its index since the start.
	last: Option<(u16, i64)>,
	base: f64,
	/// Lateness in 1 ms bins up to 100 ms.
	histogram: [f64; 101],
	samples: f64,
	/// When the last stalled packet arrived.
	stall: f64,
	/// The longest pause of the connection in this minute and in the one before, and when this one began.
	pauses: [f64; 2],
	since: f64,
}

impl Jitter {
	fn index(&self, seq: u16) -> i64 {
		self.last.map_or(0, |(s, i)| i + i64::from(seq.wrapping_sub(s) as i16))
	}

	/// When `seq` arrives if it is as fast as the fastest recent packet.
	fn expected(&self, seq: u16) -> f64 {
		self.base + self.index(seq) as f64 * PACKET_S
	}

	fn arrive(&mut self, seq: u16, at: f64) {
		let index = self.index(seq);
		let transit = at - index as f64 * PACKET_S;
		self.base = self.last.map_or(transit, |_| transit.min(self.base + RISE));
		if self.last.is_none_or(|(_, i)| index > i) {
			self.last = Some((seq, index));
		}
		// A stall is concealed and skipped, not sized for: ignore packets over 100 ms late and the burst
		// released with them, or the delay would hold up to 100 ms for 14 s.
		let late = transit - self.base;
		let bin = (late * 1000.0) as usize;
		if at - self.since > 60.0 {
			(self.pauses, self.since) = ([0.0, self.pauses[0]], at);
		}
		if bin >= self.histogram.len() {
			// The first packet after a pause is late by all of it. The later portions of a longer one may count too.
			if at - self.stall >= 0.005 && late <= MAX_PAUSE {
				self.pauses[0] = self.pauses[0].max(late);
			}
			self.stall = at;
		}
		if at - self.stall < 0.005 {
			return;
		}
		self.samples += 1.0;
		let forget = FORGET.min(1.0 - 1.0 / self.samples);
		self.histogram.iter_mut().for_each(|h| *h *= forget);
		self.histogram[bin] += 1.0 - forget;
	}

	/// The lateness that share `q` of packets stays within, in seconds.
	fn quantile(&self, q: f64) -> f64 {
		let mut sum = 0.0;
		let bin = self.histogram.iter().position(|&p| {
			sum += p;
			sum >= q
		});
		bin.unwrap_or(0) as f64 / 1000.0
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A steady two-tone signal as host packets, with copies if asked.
	fn packets(start: u16, count: usize, copies: bool) -> Vec<(u16, Vec<u8>)> {
		let mut encoder = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay).unwrap();
		encoder.set_vbr(false).unwrap();
		encoder.set_bitrate(opus::Bitrate::Bits(96_000)).unwrap();
		encoder.set_packet_loss_perc(20).unwrap();
		let mut sent: Vec<Vec<u8>> = Vec::new();
		(0..count)
			.map(|n| {
				let pcm: Vec<f32> = (0..2 * FRAME)
					.map(|i| {
						((n * FRAME + i / 2) as f32 * [440.0, 660.0][i % 2] / 48_000.0 * std::f32::consts::TAU).sin()
							* 0.3
					})
					.collect();
				let opus = encoder.encode_vec_float(&pcm, 400).unwrap();
				let mut packet = Vec::new();
				if !(copies && n >= 2 && lumen_protocol::audio::wrap(&opus, 2, &sent[n - 2], &mut packet)) {
					packet = opus.clone();
				}
				sent.push(opus);
				(start.wrapping_add(n as u16), packet)
			})
			.collect()
	}

	/// Deliver `packets` with `delay(n)` (None drops) and pull 512-frame blocks at `rate` until `end`.
	fn run(packets: &[(u16, Vec<u8>)], rate: f64, delay: impl Fn(usize) -> Option<f64>) -> (Playout, Vec<f32>) {
		play(Playout::new().unwrap(), packets, |_| (512, 512.0 / rate), delay)
	}

	/// The same for an output whose request `n` asks for `ask(n).0` frames, `ask(n).1` seconds before the next.
	fn play(
		mut playout: Playout,
		packets: &[(u16, Vec<u8>)],
		ask: impl Fn(usize) -> (usize, f64),
		delay: impl Fn(usize) -> Option<f64>,
	) -> (Playout, Vec<f32>) {
		let mut arrivals: Vec<Arrival> = packets
			.iter()
			.enumerate()
			.filter_map(|(n, (seq, data))| Arrival::new(*seq, data, n as f64 * PACKET_S + delay(n)?))
			.collect();
		arrivals.sort_by(|a, b| a.at.total_cmp(&b.at));
		let (mut left, mut right, mut output) = ([0f32; 960], [0f32; 960], Vec::new());
		let (mut next, mut now, mut request) = (0, 0.0, 0);
		while now < packets.len() as f64 * PACKET_S {
			let (frames, wait) = ask(request);
			let (left, right) = (&mut left[..frames], &mut right[..frames]);
			let ready = arrivals[next..].iter().take_while(|a| a.at <= now).count();
			playout.render(arrivals[next..next + ready].iter().copied(), left, right, now);
			next += ready;
			output.extend_from_slice(left);
			now += wait;
			request += 1;
		}
		(playout, output)
	}

	fn counts(s: &Stats) -> [u64; 8] {
		[
			s.repaired,
			s.concealed,
			s.underruns,
			s.late,
			s.skipped,
			s.duplicate,
			s.resyncs,
			s.errors,
		]
	}

	#[test]
	fn players_are_told_only_about_lasting_changes_of_the_delay() {
		let mut later = Later::default();
		let mut told = |seconds: usize, sound, device| (0..seconds).map(|_| later.next(sound, device)).last().unwrap();
		assert_eq!(told(1, 130, 1), 101); // At once, and then nothing up to 45 ms early or 55 late.
		assert_eq!((told(60, 175, 1), told(60, 76, 1)), (101, 101));
		assert_eq!((told(4, 185, 1), told(1, 130, 1), told(4, 185, 1)), (101, 101, 101)); // Too short.
		assert_eq!((told(1, 185, 1), told(60, 190, 1)), (156, 156));
		assert_eq!(told(1, 190, 183), 343); // Headphones on.
	}

	#[test]
	fn timing_requires_recent_audible_playout() {
		let (mut player, _) = run(&packets(0, 100, true), RATE, |_| Some(0.02));
		let (mut left, mut right) = ([0.0; FRAME], [0.0; FRAME]);
		assert_eq!(player.audible_delay(&left, &right), None);
		let now = player.stats.last;
		player.render([], &mut left, &mut right, now + 0.01);
		assert!((0.01..0.1).contains(&player.audible_delay(&left, &right).unwrap()));
		for n in 2..20 {
			player.render([], &mut left, &mut right, now + n as f64 * PACKET_S);
		}
		assert_eq!(player.audible_delay(&left, &right), None);
	}

	#[test]
	fn this_libopus_ignores_the_copy_in_padding() {
		// Old clients decode new hosts' packets exactly as the plain ones (run on the Mac's libopus too).
		let (wire, plain) = (packets(0, 50, true), packets(0, 50, false));
		let mut decoders = [(); 2].map(|_| opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap());
		let mut pcm = [[0f32; 2 * FRAME]; 2];
		for ((_, a), (_, b)) in wire.iter().zip(&plain) {
			for (decoder, (packet, out)) in decoders.iter_mut().zip([a, b].into_iter().zip(&mut pcm)) {
				assert_eq!(decoder.decode_float(packet, out, false).unwrap(), FRAME);
			}
			assert_eq!(pcm[0], pcm[1]);
		}
		assert!(wire[2].1.len() > plain[2].1.len() + 100);
	}

	#[test]
	fn jittered_reordered_stream_plays_without_gaps_across_wrap() {
		// Up to 25 ms of jitter reorders packets behind their copies; the sequence wraps mid-stream.
		let jitter = |n: usize| Some(0.02 + ((n * 7919) % 26) as f64 / 1000.0);
		let (mut playout, _) = run(&packets(u16::MAX - 300, 1000, true), RATE, jitter);
		let s = &playout.stats;
		// An original after its copy is neither a repair nor a duplicate.
		assert_eq!(counts(s), [0; 8], "{}", s.summary());
		// With no losses, the copies' extra delay lapses after 5 s and the delay follows the target down.
		assert!(s.played > 990 && s.target < 0.04, "{}", s.summary());
		assert!(playout.delay(s.last) < s.target + 0.002, "{}", s.summary());
		// Audio decoded before a 100 ms device pause never plays after it, and a long device block
		// compacts the decoded audio rather than growing it on the render thread.
		let capacity = playout.pcm.capacity();
		playout.pcm.fill(0.9);
		let (mut left, mut right) = ([0f32; 4096], [0f32; 4096]);
		playout.render([], &mut left, &mut right, playout.stats.last + 0.1);
		assert!(left.iter().all(|x| x.abs() < 0.5) && playout.pcm.capacity() == capacity);
	}

	#[test]
	fn an_uneven_output_gets_every_packet_in_time() {
		// Bluetooth on a phone fills its buffer at once, then asks for 960 frames every 20 ms, in two parts
		// whose shares keep changing.
		let phone = |n: usize| match (n, 15 + n / 2 * 15 % 930) {
			(..9, _) => (960, 0.0),
			(_, part) => ([960 - part, part][n % 2], 0.01),
		};
		let four = |n: usize| (512, if n % 4 == 3 { 2048.0 / RATE - 0.0003 } else { 0.0001 });
		// At first this one loses 30 ms every half second and never asks for them.
		let losing = |n: usize| match n {
			..500 if n.is_multiple_of(50) => (512, 512.0 / RATE + 0.03),
			_ => (512, 512.0 / RATE),
		};
		let packets = packets(0, 2500, true);
		for (playout, _) in [
			play(Playout::new().unwrap(), &packets, phone, |_| Some(0.02)),
			play(Playout::new().unwrap(), &packets, four, |_| Some(0.02)),
			play(Playout::new().unwrap(), &packets, losing, |_| Some(0.02)),
		] {
			let s = &playout.stats;
			assert_eq!((s.concealed, s.errors), (0, 0), "{}", s.summary());
			assert!(s.target < 0.05, "{}", s.summary());
		}
	}

	#[test]
	fn losses_keep_copies_in_time_and_are_concealed_without_them() {
		// The first loss after 10 clean seconds meets a delay sized for jitter only. Its concealment
		// keeps the copies in time, so the later losses, including a pair, are repaired exactly.
		let lost = [1000, 1600, 2000, 2001, 2500];
		let (playout, _) = run(&packets(0, 3000, true), RATE, |n| (!lost.contains(&n)).then_some(0.02));
		let s = &playout.stats;
		assert_eq!(counts(s), [4, 1, 0, 0, 0, 0, 0, 0], "{}", s.summary());
		// Without copies every loss is concealed, with the help of the next packet if it's buffered. That
		// is kept in time, so only the pair finds nothing buffered.
		let (plain, _) = run(&packets(0, 3000, false), RATE, |n| (!lost.contains(&n)).then_some(0.02));
		let p = &plain.stats;
		assert_eq!(counts(p), [0, 5, 1, 0, 0, 0, 0, 0], "{}", p.summary());
		assert!(p.target + 0.009 < s.target, "{} vs {}", p.summary(), s.summary());
	}

	#[test]
	fn a_stall_that_ends_in_portions_leaves_the_delay_on_target() {
		// Packets are held up for 205 ms and then come in three output blocks, all of the first two too
		// late to play. The second alone would do for a restart, 80 ms behind the packets in the third.
		let delay = |n| {
			let end = [3.205, 3.216, 3.227][usize::from(n > 304) + usize::from(n > 311)];
			Some(if (300..321).contains(&n) {
				end - n as f64 * PACKET_S
			} else {
				0.02
			})
		};
		let (playout, _) = run(&packets(0, 500, true), RATE, delay);
		let s = &playout.stats;
		assert_eq!((s.resyncs, s.underruns, s.errors), (0, 1, 0), "{}", s.summary());
		assert!(playout.delay(s.last) < s.target + 0.02, "{}", s.summary());
	}

	#[test]
	fn pauses_of_the_connection_are_bridged_while_the_picture_can_wait() {
		let packet = packets(0, 1, false).remove(0).1;
		let packets: Vec<_> = (0..13_000).map(|n| (n as u16, packet.clone())).collect();
		let run = |output: Option<f64>, seconds: usize, delay: fn(usize) -> f64| {
			let mut playout = Playout::new().unwrap();
			playout.output = output.unwrap_or(playout.output);
			play(
				playout,
				&packets[..100 * seconds],
				|_| (512, 512.0 / RATE),
				|n| Some(delay(n)),
			)
		};
		// Neither a packet that is 90 ms late nor an outage of 300 ms counts: not one sample changes.
		let other = |n: usize| match n {
			1000..1030 => 0.3 - 0.01 * (n - 1000) as f64,
			_ if n % 500 == 499 => 0.09,
			_ => 0.01 * (n % 3) as f64,
		};
		assert!(run(Some(0.02), 20, other).1 == run(None, 20, other).1);
		// For 50 s, nothing arrives for 150 ms every 7 s, and then everything at once.
		let pauses = |n: usize| {
			if n < 5000 {
				(0.15 - 0.01 * (n % 700) as f64).max(0.0)
			} else {
				0.0
			}
		};
		let end = |output, seconds| run(output, seconds, pauses).0.stats;
		let [unknown, fast, bluetooth] = [None, Some(0.02), Some(0.225)].map(|output| end(output, 56));
		assert_eq!(
			fast.concealed,
			end(Some(0.02), 36).concealed,
			"bridged after half a minute"
		);
		assert!(unknown.target < 0.02 && fast.target > 0.16 && fast.target <= MAX_PAUSE);
		// The picture can wait for 300 ms, so Bluetooth gets what is left of that.
		assert!((bluetooth.target - 0.075).abs() < 1e-9);
		let after = [None, Some(0.02)].map(|output| end(output, 130).target);
		assert_eq!(after[0], after[1], "back to normal some time later");
	}

	#[test]
	fn a_source_pause_restarts_rather_than_concealing_what_follows() {
		// The sender stops for a while and resumes in sequence, with no burst to catch up. The restart
		// waits a moment for newer packets. What the late ones were late by must not stay in the delay.
		for pause in [0.05, 0.06, 0.07, 0.1, 0.2] {
			let delay = |n| Some(0.02 + if n < 1000 { 0.0 } else { pause });
			let (playout, _) = run(&packets(0, 1500, true), RATE, delay);
			let s = &playout.stats;
			assert_eq!(
				(s.resyncs, s.underruns, s.errors),
				(1, 1, 0),
				"{pause}: {}",
				s.summary()
			);
			assert!(
				s.late < 5 && s.concealed as f64 * PACKET_S < pause + 0.05,
				"{pause}: {}",
				s.summary()
			);
			assert!(playout.delay(s.last) < 0.04, "{pause}: {}", s.summary());
		}
	}

	#[test]
	fn drift_is_absorbed_by_rate_not_drops() {
		for ppm in [-500.0, 500.0] {
			let (playout, _) = run(&packets(0, 3000, true), RATE * (1.0 + ppm * 1e-6), |_| Some(0.02));
			let s = &playout.stats;
			assert_eq!(counts(s), [0; 8], "{ppm}: {}", s.summary());
			assert!((s.ratio.0 - 1.0).abs() <= MAX_ADJUST && (s.ratio.1 - 1.0).abs() <= MAX_ADJUST);
			assert!(playout.delay(s.last) < s.target + 0.002, "{ppm}: {}", s.summary());
		}
	}

	#[test]
	fn stalls_conceal_then_skip_jumps_resync_and_stopped_devices_restart() {
		// 200 ms of packets held up and released together, then a sequence jump past the buffer.
		let mut list = packets(0, 600, false);
		for (n, packet) in list.iter_mut().enumerate().skip(400) {
			packet.0 = (n as u16).wrapping_add(30_000);
		}
		let (mut playout, output) = run(&list, RATE, |n| Some(if (150..170).contains(&n) { 0.22 } else { 0.02 }));
		let s = &playout.stats;
		// The held packets are concealed, then dropped as late or stale instead of adding 200 ms of delay.
		assert_eq!((s.resyncs, s.underruns), (1, 1), "{}", s.summary());
		assert!(s.concealed >= 15 && s.late + s.skipped >= 18, "{}", s.summary());
		assert!(s.played >= 570 && s.delay_ms(100) < 70, "{}", s.summary());
		assert!(output.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
		// A device that stopped rendering restarts without playing audio decoded before it stopped, and
		// doesn't ask for the time in between.
		let (mut left, mut right) = ([1f32; 512], [1f32; 512]);
		playout.render([], &mut left, &mut right, s.last + 0.5);
		assert_eq!((playout.stats.resyncs, &playout.pcm[..]), (2, &[0.0; 2][..]));
		assert!(playout.stats.target < 0.07, "{}", playout.stats.summary());
		assert!(left.iter().chain(&right).all(|&x| x == 0.0));
	}
}
