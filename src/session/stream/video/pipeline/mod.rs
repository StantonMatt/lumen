//! Video encoding and streaming pipeline.
//!
//! The capture thread runs the PipeWire loop: each frame KWin sends is imported and submitted to
//! pixelforge, and its buffer goes back to KWin as soon as the GPU has read it. The send thread
//! waits for each bitstream and paces QUIC datagrams independently of capture. When the queue
//! fills, capture keeps a copy of the newest unsubmitted picture.

mod adaptive;
mod copy;
mod encoder;
mod fast;
mod fec;
mod known;
mod tiles;

use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use ash::vk;
use async_shutdown::ShutdownManager;
use pipewire as pw;
use pixelforge::{DmaBufImage, EncodeFuture, Frame, PixelForgeError, VideoContext};
use tokio::sync::watch;

use super::{ANSWER, Native, NativeTelemetry, Priority, View};
use crate::capture::{self, Buffer, Screencast};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::VideoStreamContext;

use adaptive::AdaptiveRate;
use copy::FrameCopy;
use encoder::StreamEncoder;
use fast::Fast;
use known::Known;
use tiles::TileHash;

/// Two encoder slots and one frame of slack. Coalesce before encoding to keep the
/// prediction chain valid and bound latency even when sending takes longer than capture.
const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// Frames the queue to the send thread holds: the in-flight frames, plus key or recovery frames
/// the client asked for, which aren't held back by the in-flight limit.
const QUEUE_CAPACITY: usize = MAX_FRAMES_IN_FLIGHT + 2;

/// 32-pixel tiles that make a change a large one: a new window, not typing.
const LARGE_CHANGE: usize = 72;

/// Messages from the session and video sender to capture.
pub(crate) enum Command {
	/// This frame could not be read back and was not sent. Make the next one a key frame.
	Idr(u32),
	/// The client lost the frames `first..=last`.
	Invalidate(u32, u32),
	/// A send slot is available, even if KWin has no further damage.
	Sent,
	/// Progressive static refinement repeat for native streams when spare bandwidth is available.
	Refine(Instant),
	Path(u32, u32, bool),
	/// The newest picture, how many ms its first packet waited, and the last picture a standstill held back.
	Learn(u32, u32, u32),
	/// This frame came out oversized and was not sent. Encode the screen again without it.
	Again(u32),
	/// A picture held by the frame rate may go now.
	Due,
	Pause(bool),
	/// The part to show has changed.
	Show,
	/// End the stream.
	Stop,
}

fn lock_rate(rate: &Mutex<AdaptiveRate>) -> MutexGuard<'_, AdaptiveRate> {
	rate.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether an invalidation request for the lost display orders `first..=last`
/// repeats the last one answered, `answered = (its first lost display order,
/// the display order of the frame answering it)`. The client reports every frame
/// it drops until that answer reaches it; a request that reaches the answering
/// frame means the answer was lost too.
fn covered_by(answered: Option<(u64, u64)>, first: u64, last: u64) -> bool {
	answered.is_some_and(|(answered_first, answer)| first >= answered_first && last < answer)
}

/// NVIDIA's CBR sometimes starts a sudden change at its finest quantizer and spends 20 times the
/// budget. In the lab those frames took 82 KB or more, normal switches at 5.5 Mbps at most 52 KB.
fn oversized(bytes: usize, budget: usize) -> bool {
	bytes > 60_000.max(3 * budget)
}

/// The first display order to drop when the frame `thrown` isn't sent: an older loss it answered
/// stays lost. `None` if a later frame already does without it.
fn drop_from(answered: Option<(u64, u64)>, thrown: u64) -> Option<u64> {
	match answered {
		_ if covered_by(answered, thrown, thrown) => None,
		Some((first, answer)) if answer == thrown => Some(first),
		_ => Some(thrown),
	}
}

/// Whether a decoder can place the picture `next` when the last one it surely has is the one before `first`. It gets
/// only 8 bits of a number that grows by two with each picture, and takes the nearest number that fits.
fn in_reach(first: u64, next: u64) -> bool {
	2 * (next + 1 - first) < 256 / 2
}

/// A little over one redraw at 100 Hz.
const REDRAW: Duration = Duration::from_millis(11);

/// Limits KWin's captures to the stream's frame rate, with one picture to spare, so that a change
/// seldom waits for the picture before it. KWin captures every redraw, however many there are.
struct Turns {
	/// A little under 1/fps, so a screen at the stream's own rate never builds up a wait.
	interval: Duration,
	next: Instant,
	/// For urgent pictures, which only wait for each other. Without it, a sliding panel would send every redraw.
	next_urgent: Instant,
	/// The capture time of a picture that came too early.
	held: Option<Instant>,
	timer: bool,
}

impl Turns {
	/// How long a picture must wait. One that came too early gives the next redraw the chance to
	/// replace it, and goes itself if there is none.
	fn wait(&mut self, captured_at: Instant, urgent: bool, now: Instant) -> Duration {
		if urgent && self.next_urgent <= now + self.interval {
			return Duration::ZERO;
		}
		let turn = self.next.saturating_duration_since(now + self.interval);
		let redraw = (captured_at + REDRAW).saturating_duration_since(now);
		if turn.is_zero() && self.held != Some(captured_at) {
			return Duration::ZERO;
		}
		self.held = Some(captured_at);
		turn.max(redraw)
	}

	fn sent(&mut self, urgent: bool, now: Instant) {
		// A picture that skipped its wait must not make the next one wait longer.
		let latest = now + self.interval;
		self.next = self.next.clamp(now, latest) + self.interval;
		if urgent {
			self.next_urgent = self.next_urgent.clamp(now, latest) + self.interval;
		}
	}
}

/// Release a slot on every exit, including readback and packetization errors.
struct InFlightGuard<'a>(&'a pw::channel::Sender<Command>);

impl Drop for InFlightGuard<'_> {
	fn drop(&mut self) {
		let _ = self.0.send(Command::Sent);
	}
}

/// A submitted frame, on its way to the send thread.
struct Submitted {
	capture_pause: Duration,
	local: bool,
	small: bool,
	allowance: Option<usize>,
	/// When the capture thread got the frame from KWin.
	captured_at: Instant,
	/// When it was submitted to the encoder.
	submitted_at: Instant,
	arm_refresh: bool,
	refine: bool,
	burst: bool,
	/// The wire rate for a picture of a short movement.
	motion: Option<u64>,
	budget: usize,
	base: u32,
	future: EncodeFuture,
}

/// Stream `output` to the client until a `Stop` command, or until a part of the stream fails.
pub(super) fn run(
	output: &str,
	ctx: VideoStreamContext,
	mut destination: Native,
	commands_tx: pw::channel::Sender<Command>,
	commands_rx: pw::channel::Receiver<Command>,
	wanted: watch::Receiver<Option<[i32; 4]>>,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	let max_wire = ctx.configured_bitrate.max(ctx.bitrate);
	let mut rate_init = AdaptiveRate::new(max_wire, ctx.bitrate, ctx.fps, Instant::now());
	rate_init.fast = Fast::new(ctx.fast_bitrate as u64, Instant::now());
	let cursor = destination.cursor.clone();
	// Creating a device takes longer than waking the sound card, so the sound needn't wait then.
	let mut capturing = destination.capturing.take().filter(|_| crate::gpu::is_ready());
	let telemetry = destination.telemetry.clone();
	let decoded = destination.decoded.clone();
	let connection = destination.connection.clone();
	let adaptive = Arc::new(Mutex::new(rate_init));
	let (frames_tx, frames_rx) = mpsc::sync_channel(QUEUE_CAPACITY);
	let (commands, runtime) = (commands_tx.clone(), destination.runtime.clone());
	let sender = std::thread::Builder::new()
		.name("video-send".to_string())
		.spawn({
			let (rate, stop) = (adaptive.clone(), stop.clone());
			move || run_sender(frames_rx, destination, commands_tx, rate, stop)
		})
		.map_err(|e| format!("Failed to start the send thread: {e}"))?;

	telemetry.sync_rate(lock_rate(&adaptive).snapshot());
	// Each view has its own capture and encoder. The send thread, the pictures' numbers and the rate go on.
	let next = Rc::new(Cell::new(Some((0, 0))));
	let mut waiting = (commands_rx, VecDeque::new());
	let result = loop {
		let Some((before, in_flight)) = next.take() else {
			break Ok(());
		};
		// Only the newest wish counts, however many came while the last view ended.
		let part = *wanted.borrow();
		let screencast = Screencast::start(output, part, cursor.clone())?;
		let ((x, y), (width, height)) = (screencast.at, screencast.size);
		let view = View {
			part,
			pixels: [x, y, width, height].map(|n| n as u16),
			before,
		};
		if part.is_none() && (width, height) != (ctx.width, ctx.height) {
			return Err(format!(
				"{output} is {width}x{height}, the client asked for {}x{}; lumen cannot scale yet",
				ctx.width, ctx.height
			));
		}
		// The viewer can already move there while the encoder starts.
		telemetry.view.send_replace(view);
		let size = VideoStreamContext {
			width,
			height,
			..ctx.clone()
		};
		let open = || {
			let context = crate::gpu::video_context()?;
			let encoder = StreamEncoder::new(&context, &size).inspect_err(|_| crate::gpu::forget())?;
			Ok::<_, String>((context, encoder))
		};
		// The kept device can fail long after its last stream. Try once more with a new one.
		let (context, mut encoder) = open().or_else(|_| open())?;
		if !encoder.set_bitrate(lock_rate(&adaptive).encoder_bps(Instant::now()), false) {
			telemetry.refused_rates.fetch_add(1, Ordering::Relaxed);
		}
		telemetry
			.encoder
			.store(u64::from(encoder.current_bitrate()), Ordering::Relaxed);
		let modifiers = encoder.modifiers()?;
		let encoding = Encoding {
			copy: FrameCopy::new(&context, width, height)?,
			hash: None,
			known: Known::default(),
			held: None,
			capturing: capturing.take(),
			capture_pause: Duration::ZERO,
			dirty: vec![0; width.div_ceil(32) as usize * height.div_ceil(32) as usize],
			changed: vec![Instant::now(); width.div_ceil(32) as usize * height.div_ceil(32) as usize],
			imports: HashMap::new(),
			fps: ctx.fps,
			size: (width, height),
			encoder,
			context,
			frames: frames_tx.clone(),
			in_flight,
			adaptive: adaptive.clone(),
			connection: connection.clone(),
			telemetry: telemetry.clone(),
			stop: stop.clone(),
			owes_frame: false,
			paused: false,
			stale: true,
			view,
			part: wanted.clone(),
			next: next.clone(),
			submitted_count: before,
			last_invalidation: None,
			last_capture: None,
			motion: Motion::default(),
			decoded: decoded.clone(),
			turns: Turns {
				interval: Duration::from_millis(960 / u64::from(ctx.fps)),
				next: Instant::now(),
				next_urgent: Instant::now(),
				held: None,
				timer: false,
			},
			commands: commands.clone(),
			runtime: runtime.clone(),
		};
		match capture::run(&screencast, ctx.fps, &modifiers, waiting, encoding) {
			Ok(rest) => waiting = rest,
			Err(e) => break Err(e),
		}
	};
	drop(frames_tx);
	// The encoding is gone, so the send thread ends after the frames it has.
	let _ = stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
	let _ = sender.join();
	result
}

/// A captured picture. While it waits for its turn, `FrameCopy` has its image.
struct Picture {
	captured_at: Instant,
	damage: Option<Vec<[u32; 4]>>,
	/// It probably answers the viewer, so it doesn't wait for its turn behind an animation.
	urgent: bool,
}

/// The capture thread's state: KWin's frames go in, submitted frames go to the send thread.
struct Encoding {
	copy: FrameCopy,
	/// `None` before the first picture, or if it doesn't work.
	hash: Option<TileHash>,
	known: Known,
	/// The newest picture, if it had to wait.
	held: Option<Picture>,
	capturing: Option<mpsc::Sender<()>>,
	capture_pause: Duration,
	dirty: Vec<u8>,
	/// When a picture last changed each 32-pixel tile.
	changed: Vec<Instant>,
	/// The stream's buffers, imported. Dropped before the encoder, waiting for the frames that
	/// read them.
	imports: HashMap<usize, DmaBufImage>,
	encoder: StreamEncoder,
	fps: u32,
	size: (u32, u32),
	context: VideoContext,
	frames: mpsc::SyncSender<Submitted>,
	/// Frames submitted but not sent yet.
	in_flight: usize,
	adaptive: Arc<Mutex<AdaptiveRate>>,
	connection: quinn::Connection,
	telemetry: Arc<NativeTelemetry>,
	stop: ShutdownManager<SessionShutdownReason>,
	/// Whether the client waits for a key or recovery frame that the full queue held back. The
	/// next captured frame is that frame, and it isn't held back by the in-flight limit.
	owes_frame: bool,
	paused: bool,
	/// Until a view's first picture, and from a pause until the next one: there is none before, or it may show a screen
	/// that's gone.
	stale: bool,
	view: View,
	/// The part to show next.
	part: watch::Receiver<Option<[i32; 4]>>,
	/// Set when this view has ended for another: the frames submitted so far, and those still in flight.
	next: Rc<Cell<Option<(u64, usize)>>>,
	/// The display order the next submitted frame gets. The send thread numbers the frames it
	/// sends from 1, so the client's frame index `n` is display order `n - 1`.
	submitted_count: u64,
	/// The last invalidation answered, for `covered_by`.
	last_invalidation: Option<(u64, u64)>,
	/// Timestamp of the last real captured frame, to gate idle-resume bursts and static RFI.
	last_capture: Option<Instant>,
	motion: Motion,
	/// The last picture the viewer has decoded.
	decoded: Arc<AtomicU32>,
	turns: Turns,
	commands: pw::channel::Sender<Command>,
	runtime: tokio::runtime::Handle,
}

/// A typed letter is captured within this time.
const LETTER: Duration = Duration::from_millis(80);

/// A short movement that starts from a calm screen, such as a window being maximized. Its pictures may go at the pace of
/// sharpening, because they are few.
#[derive(Default)]
struct Motion {
	last: Option<Instant>,
	/// When it started, and its first picture.
	start: Option<(Instant, u32)>,
	/// The wire rate for the picture being submitted.
	bps: Option<u64>,
	/// Since when its pictures have changed about as much, and the largest of the last changes in pixels.
	even: Option<(Instant, usize)>,
}

impl Motion {
	/// Whether picture `id`, a large change, may take more. Not before the viewer has shown the movement's first picture, not
	/// for longer than such movements last, and not once somebody waits for the answer to an input.
	fn takes_more(&mut self, id: u32, decoded: u32, pressed: Option<Instant>, now: Instant) -> bool {
		let last = self.last.replace(now);
		if last.is_none_or(|t| now - t > Duration::from_millis(250)) {
			self.start = Some((now, id));
		}
		self.start.is_some_and(|(at, first)| {
			decoded >= first && now - at <= Duration::from_millis(300) && pressed.is_none_or(|t| t < at)
		})
	}

	/// Whether its last picture was only just before `now`. Letters come further apart.
	fn runs(&self, now: Instant) -> bool {
		self.last.is_some_and(|t| now - t < Duration::from_millis(70))
	}

	/// Whether it has gone on for more than a second, like a film. Its pictures then get half the size on a fast link: they
	/// are good enough, come sooner, and a letter doesn't wait for a full one. A clearly larger change right after somebody
	/// `acted`, such as a window over a film, begins anew. For a second each half minute the pictures are full, because
	/// small ones don't show what the link carries. Asked right after `takes_more`.
	fn lasts(&mut self, area: usize, acted: Option<Instant>, now: Instant) -> bool {
		let Some((start, _)) = self.start else {
			return false;
		};
		let answer = acted.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(500));
		let (since, most) = self
			.even
			.filter(|e| e.0 >= start && !(answer && area > e.1 * 3 / 2))
			.unwrap_or((now, area));
		self.even = Some((since, (most - most / 16).max(area)));
		!(now - since).as_secs().is_multiple_of(30)
	}
}

/// The changed pixels, if at least a fifth of the view's tiles changed, or nobody knows how much.
fn large(damage: Option<&[[u32; 4]]>, tiles: usize) -> Option<usize> {
	let area = |&[x, y, right, bottom]: &[u32; 4]| (right - x) as usize * (bottom - y) as usize;
	let all = tiles * 32 * 32;
	damage
		.map_or(Some(all), |rects| Some(rects.iter().map(area).sum::<usize>().min(all)))
		.filter(|area| area * 5 >= all)
}

/// Accumulate distinct 32-pixel tiles across small changes. Repeated caret blinks cost one tile.
fn allowance(dirty: &mut [u8], width: u32, damage: Option<&[[u32; 4]]>) -> Option<usize> {
	let Some(rects) = damage else {
		dirty.fill(0);
		return None;
	};
	let stride = width.div_ceil(32) as usize;
	for &[x, y, right, bottom] in rects {
		for row in y / 32..bottom.div_ceil(32) {
			let line = &mut dirty[row as usize * stride..];
			line[(x / 32) as usize..right.div_ceil(32) as usize].fill(1);
		}
	}
	let tiles = dirty.iter().map(|&v| v as usize).sum::<usize>();
	if tiles < LARGE_CHANGE {
		return Some(0);
	}
	dirty.fill(0);
	Some(tiles * 512)
}

/// Longer than the 40 ms between Kate's own repaints, shorter than the 60 ms between quick letters.
const STILL: Duration = Duration::from_millis(50);

/// Whether a picture changes a place that was still until now. What moves within its own place doesn't.
fn elsewhere(changed: &mut [Instant], width: u32, damage: Option<&[[u32; 4]]>, at: Instant) -> bool {
	let (stride, mut new) = (width.div_ceil(32) as usize, false);
	for &[x, y, right, bottom] in damage.unwrap_or_default() {
		for row in y / 32..bottom.div_ceil(32) {
			let line = &mut changed[row as usize * stride..];
			for tile in &mut line[(x / 32) as usize..right.div_ceil(32) as usize] {
				new |= at.saturating_duration_since(*tile) > STILL;
				*tile = at;
			}
		}
	}
	new
}

impl Encoding {
	/// Only capture increments the count, so a free slot guarantees a non-blocking send.
	fn send(&mut self, captured_at: Instant, future: EncodeFuture, flags: [bool; 3], allowance: Option<usize>) {
		let [arm_refresh, refine, burst] = flags;
		self.in_flight += 1;
		let base = match self.last_invalidation {
			Some((lost, answer)) if answer == self.submitted_count => lost,
			_ => self.submitted_count,
		} as u32;
		let local = !self.owes_frame && base != self.submitted_count as u32;
		self.submitted_count += 1;
		self.owes_frame = false;
		self.stale = false;
		let submitted = Submitted {
			capture_pause: self.capture_pause,
			local,
			small: allowance.is_some_and(|n| n < self.dirty.len() * 128),
			allowance,
			captured_at,
			submitted_at: Instant::now(),
			arm_refresh,
			refine,
			burst,
			motion: self.motion.bps.take(),
			budget: self.budget(),
			base,
			future,
		};
		// Only a send thread that ended fails this, never a full queue.
		if self.frames.try_send(submitted).is_err() {
			let _ = self.stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
		}
	}

	fn failed(&self, what: &str, error: PixelForgeError) {
		if matches!(error, PixelForgeError::DeviceLost) {
			tracing::error!("{what}: the GPU was lost");
			crate::gpu::forget();
			let _ = self.stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
		} else {
			tracing::warn!("{what}: {error}");
		}
	}

	/// Bytes for a picture at the encoder's bitrate.
	fn budget(&self) -> usize {
		(self.encoder.current_bitrate() / 8 / self.fps) as usize
	}

	/// Predict the next picture from the one before `first`. When no older one of this view is left, the encoder makes it
	/// a key frame itself. Each encoder counts from 0.
	fn without(&mut self, first: u64) {
		let survives = self.encoder.invalidate_reference_frames(first - self.view.before);
		self.last_invalidation = Some((first, self.submitted_count));
		// A still picture is repeated until the viewer answers, so a long outage gets this far.
		let near = in_reach(first, self.submitted_count);
		if !near {
			self.encoder.request_idr();
		}
		self.known.back_to(first, survives && near);
	}

	/// Wait for the hashes of `image`, KWin's or ours, and look its tiles up. If the picture was `sent`,
	/// it is on its way already.
	fn look(&mut self, image: vk::Image, kwin: bool, sent: bool, captured_at: Instant) {
		if sent && self.submitted_count == self.view.before + 1 {
			// Only now, because it can take 20 ms.
			match TileHash::new(&self.context, self.size.0, self.size.1) {
				Ok(hash) => self.hash.insert(hash).start(image, kwin),
				Err(e) => tracing::warn!("No tile hashes: {e}"),
			}
		}
		let start = Instant::now();
		match self.hash.as_mut().and_then(TileHash::finish) {
			Some(Ok(tiles)) if sent => {
				self.known.log.hashing.push(known::micros(start));
				let input = self.telemetry.priority.borrow().received;
				let asked = input.is_some_and(|at| captured_at < at + Duration::from_millis(500));
				self.known.log.scrolled = self.telemetry.scrolled.load(Ordering::Relaxed);
				self.known.picture(
					self.submitted_count - 1,
					captured_at,
					Some((tiles, asked)),
					self.budget(),
				);
			},
			// With one picture unseen, nothing it knows would be true any more.
			Some(Err(e)) => {
				tracing::warn!("No more tile hashes: {e}");
				self.hash = None;
				self.known = Known::default();
			},
			_ => {},
		}
	}

	fn set_bitrate(&mut self, bps: u32, refine: bool) {
		if !self.encoder.set_bitrate(bps, refine) {
			self.telemetry.refused_rates.fetch_add(1, Ordering::Relaxed);
		}
		if !refine {
			self.telemetry
				.encoder
				.store(u64::from(self.encoder.current_bitrate()), Ordering::Relaxed);
		}
	}

	fn rate_ready(&self, now: Instant) -> MutexGuard<'_, AdaptiveRate> {
		let mut rate = lock_rate(&self.adaptive);
		rate.passed(self.connection.rtt(), lumen_protocol::carried(&self.connection), now);
		rate.recover(now);
		rate
	}

	fn prepare(&mut self, optional: bool, at: Instant) -> bool {
		let n = self.submitted_count;
		let mut skip = false;
		let admitted = self.telemetry.priority.send_if_modified(|p| {
			skip = n > self.view.before && p.retired == n as u32;
			p.admit(n as u32 + 1, optional, at)
		});
		if admitted && skip {
			let first = self
				.last_invalidation
				.filter(|&(_, answer)| answer + 1 >= n)
				.map_or(n - 1, |(f, _)| f);
			self.without(first);
		}
		admitted
	}

	/// Whether a picture may go to the encoder now, and if so with the idle bonus or not.
	fn turn(&mut self, captured_at: Instant, (urgent, large): (bool, Option<usize>), now: Instant) -> Option<bool> {
		let wait = self.turns.wait(captured_at, urgent, now);
		if !wait.is_zero() && !self.owes_frame {
			if !std::mem::replace(&mut self.turns.timer, true) {
				let commands = self.commands.clone();
				self.runtime.spawn(async move {
					tokio::time::sleep(wait).await;
					let _ = commands.send(Command::Due);
				});
			}
			return None;
		}
		// A new view starts like a picture after a pause.
		let idle_gap = self.last_capture.map_or(self.view.before > 0, |t| {
			now.saturating_duration_since(t) >= Duration::from_millis(150)
		});
		let (id, decoded) = (self.submitted_count as u32 + 1, self.decoded.load(Ordering::Relaxed));
		let (pressed, typed, acted) = {
			let p = self.telemetry.priority.borrow();
			(p.pressed, p.typed, p.acted)
		};
		let typed = typed.is_some_and(|t| now.saturating_duration_since(t) < LETTER);
		let (bitrate, burst_bps, usual, most) = {
			let rate = self.rate_ready(now);
			if self.in_flight >= QUEUE_CAPACITY
				|| (!self.owes_frame
					&& (self.in_flight >= MAX_FRAMES_IN_FLIGHT || rate.paced_backlog(self.in_flight, now)))
			{
				return None;
			}
			let p = self.telemetry.priority.borrow();
			let quiet = p.quiet.max(p.bonus_after).is_some_and(|end| now < end);
			let burst = (idle_gap && !quiet && self.in_flight == 0 && !self.owes_frame)
				.then(|| rate.idle_burst_bps(large.is_none() && !typed, now))
				.flatten();
			(
				rate.frame_encoder_bps(self.in_flight, now),
				burst,
				rate.usual_encoder_bps(),
				rate.most_encoder_bps(),
			)
		};
		let runs = self.motion.runs(now);
		let more = large.is_some()
			&& self.motion.takes_more(id, decoded, pressed, now)
			&& burst_bps.is_none()
			&& !self.owes_frame
			&& self.in_flight < 2;
		let motion = more.then(|| lock_rate(&self.adaptive).motion_bps(now)).flatten();
		self.motion.bps = motion.map(|(wire, _)| wire);
		let video = motion.map(|(_, video)| video).or(burst_bps);
		// Never less than on a link that isn't fast. And no more for a small change, or while somebody waits for a letter:
		// it comes sooner in a small picture, and some editors repaint a quarter of the screen for it. A picture that also
		// has to repair a lost one needs its full size.
		let bitrate = match large {
			_ if bitrate <= usual || self.owes_frame => bitrate,
			None => usual,
			Some(area) => {
				let film = (bitrate / 2).max(usual);
				match (typed, self.motion.lasts(area, acted, now)) {
					// The most it could get without a fast link.
					(true, true) if runs => film.min(most),
					(true, _) => usual,
					(false, true) => film,
					(false, false) => bitrate,
				}
			},
		};
		self.set_bitrate(video.unwrap_or(bitrate), burst_bps.is_some());
		self.prepare(false, now);
		Some(burst_bps.is_some())
	}

	fn submitted(
		&mut self,
		result: Result<EncodeFuture, PixelForgeError>,
		picture: Picture,
		burst: bool,
		now: Instant,
	) -> bool {
		match result {
			Ok(future) => {
				self.last_capture = Some(picture.captured_at);
				self.turns.sent(picture.urgent, now);
				let credit = allowance(&mut self.dirty, self.size.0, picture.damage.as_deref());
				self.send(picture.captured_at, future, [true, false, burst], credit);
				true
			},
			Err(e) => {
				self.failed("Failed to encode a frame", e);
				false
			},
		}
	}

	/// Send the held picture if its turn has come.
	fn release_held(&mut self) {
		let now = Instant::now();
		let tiles = self.dirty.len();
		let held = self.held.as_ref();
		if let Some((at, kind)) = held.map(|p| (p.captured_at, (p.urgent, large(p.damage.as_deref(), tiles))))
			&& let Some(burst) = self.turn(at, kind, now)
			&& let Some(picture) = self.held.take()
		{
			let submitted = self.encoder.submit(Frame::image(self.copy.source()));
			let image = self.copy.image();
			if let Some(hash) = &mut self.hash {
				hash.start(image, false);
			}
			let sent = self.submitted(submitted, picture, burst, now);
			self.look(image, false, sent, at);
		}
	}

	fn repeat(&mut self, captured_at: Instant, arm_refresh: bool, refine: bool, bps: u32) {
		if self.stale || !arm_refresh && self.telemetry.priority.send_if_modified(|p| p.defer(captured_at)) {
			return;
		}
		self.set_bitrate(bps, refine);
		self.motion.bps = None;
		if !self.prepare(!arm_refresh, captured_at) {
			return;
		}
		match self.encoder.repeat() {
			Ok(future) => {
				self.send(captured_at, future, [arm_refresh, refine, false], None);
				self.known
					.picture(self.submitted_count - 1, Instant::now(), None, self.budget());
			},
			Err(e) => {
				if !arm_refresh {
					self.telemetry.priority.send_modify(|p| p.finish_optional(false));
				}
				self.failed("Failed to encode the last frame again", e);
			},
		}
	}
}

impl capture::Handler for Encoding {
	type Command = Command;

	fn captured(&mut self, coalesced: bool) {
		self.capturing = None;
		self.capture_pause = self.telemetry.priority.borrow().pause(Instant::now());
		self.telemetry.captured.fetch_add(1, Ordering::Relaxed);
		if coalesced {
			self.telemetry.coalesced.fetch_add(1, Ordering::Relaxed);
		}
	}

	fn missed(&mut self, what: capture::Missed, count: u64) {
		self.telemetry.missed[what as usize].fetch_add(count, Ordering::Relaxed);
	}

	fn wanted(&self) -> bool {
		!self.paused
	}

	fn frame(&mut self, buffer: &Buffer) {
		// PipeWire finishes its round after the view has ended. The next one counts from the numbers handed over.
		if self.paused || self.next.get().is_some() {
			return;
		}
		let now = Instant::now();
		let at = buffer.captured_at;
		let new = elsewhere(&mut self.changed, self.size.0, buffer.damage.as_deref(), at);
		let acted = self.telemetry.priority.borrow().acted;
		let mut picture = Picture {
			captured_at: at,
			damage: buffer.damage.clone(),
			urgent: new && acted.is_some_and(|t| (t..t + ANSWER).contains(&at)),
		};
		if let Some(old) = self.held.take() {
			picture.urgent |= old.urgent;
			self.telemetry.coalesced.fetch_add(1, Ordering::Relaxed);
			picture.damage = capture::merge(old.damage, picture.damage);
		}
		let kind = (picture.urgent, large(picture.damage.as_deref(), self.dirty.len()));
		let mut turn = self.turn(at, kind, now);
		if turn.is_none() {
			let Err(e) = self.copy.take(buffer) else {
				self.held = Some(picture);
				return;
			};
			// Better early than lost.
			tracing::warn!("Failed to keep a captured frame: {e}");
			self.owes_frame = true;
			turn = self.turn(at, kind, now);
		}
		let Some(burst) = turn else {
			return;
		};
		let image = match self.imports.entry(buffer.key()) {
			Entry::Occupied(entry) => entry.into_mut(),
			Entry::Vacant(entry) => match self.encoder.import(buffer) {
				Ok(image) => {
					tracing::debug!("Imported a capture buffer (zero copy: {})", image.is_zero_copy());
					entry.insert(image)
				},
				Err(e) => {
					tracing::warn!("Failed to import a captured frame: {e}");
					return;
				},
			},
		};
		let submitted = self.encoder.submit(Frame::external(image));
		// On the card this follows right behind the encoder's read, so there is hardly anything to wait for.
		let raw = image.image();
		if let Some(hash) = &mut self.hash {
			hash.start(raw, true);
		}
		// KWin draws into the buffer again once it's back, so both must be done reading it.
		if let Err(e) = encoder::wait_released(&self.context, image) {
			tracing::warn!("{e}");
		}
		let sent = self.submitted(submitted, picture, burst, now);
		self.look(raw, true, sent, buffer.captured_at);
	}

	fn buffer_removed(&mut self, key: usize) {
		self.imports.remove(&key);
		self.copy.forget(key);
	}

	fn format_changed(&mut self) {
		self.imports.clear();
		self.copy.forget_all();
	}

	fn command(&mut self, command: Command) -> bool {
		// It only measures, so no picture may go sooner because of it.
		let learns = matches!(command, Command::Learn(..));
		let go_on = self.handle(command);
		if go_on && !learns {
			self.release_held();
		}
		go_on
	}
}

impl Encoding {
	/// Whether this view is still the one to show. If not, it hands over to the next.
	fn stays(&self) -> bool {
		let stays = *self.part.borrow() == self.view.part;
		if !stays {
			self.next.set(Some((self.submitted_count, self.in_flight)));
		}
		stays
	}

	/// False ends the stream.
	fn handle(&mut self, command: Command) -> bool {
		let pending = self.held.is_some();
		match command {
			Command::Stop => return false,
			Command::Sent => self.in_flight -= 1,
			Command::Due => self.turns.timer = false,
			Command::Pause(paused) => {
				self.paused = paused;
				self.owes_frame = !paused;
				self.stale = true;
				self.held = None; // It shows the screen from before the pause.
				self.encoder.request_idr();
				self.known.forget(); // The app may have lost its pictures, and losses aren't reported meanwhile.
				// KWin sends a whole picture when its stream resumes, or the next view's stream starts.
				return paused || self.stays();
			},
			_ if self.paused => return true,
			Command::Show => return self.stays(),
			Command::Refine(issued) => {
				if self.in_flight == 0 && !pending && !self.owes_frame {
					let now = Instant::now();
					let bps = self.rate_ready(now).refine_encoder_bps(now, true);
					if let Some(bps) = bps {
						self.repeat(issued, false, true, bps);
					}
				}
				return true;
			},
			Command::Path(rtt, queue, fec) => {
				let mut rate = lock_rate(&self.adaptive);
				rate.peer_fec = fec;
				rate.report_path(rtt, queue, Instant::now());
				self.telemetry.sync_rate(rate.snapshot());
			},
			Command::Learn(latest, queue, held) => {
				lock_rate(&self.adaptive).learn(latest, queue, held, Instant::now());
				return true;
			},
			// This view started with a key frame, so a failed picture of the one before doesn't matter any more.
			Command::Idr(id) if u64::from(id) <= self.view.before => {},
			Command::Idr(id) => {
				tracing::debug!("IDR frame requested");
				self.encoder.request_idr();
				self.known.back_to(u64::from(id) - 1, false);
				self.owes_frame = true;
			},
			Command::Again(id) => {
				let thrown = u64::from(id) - 1;
				if thrown >= self.view.before
					&& let Some(first) = drop_from(self.last_invalidation, thrown)
				{
					self.without(first);
					self.owes_frame = true;
				}
			},
			Command::Invalidate(first, last) => {
				let first = u64::from(first.max(1)) - 1;
				let last = u64::from(last.max(1)) - 1;
				// This view started with a key frame, so earlier losses don't matter any more.
				if last < self.view.before {
					return true;
				}
				let first = first.max(self.view.before);
				let now = Instant::now();
				if covered_by(self.last_invalidation, first, last) {
					lock_rate(&self.adaptive).note_invalidation(now, true);
					return true;
				}
				tracing::debug!("Reference frame invalidation requested from display order {first}");
				{
					// The ACKs already show whether the link has just become slow.
					let mut rate = lock_rate(&self.adaptive);
					rate.passed(self.connection.rtt(), lumen_protocol::carried(&self.connection), now);
					rate.report_frame_loss(now);
					rate.note_invalidation(now, false);
				}
				self.telemetry.invalidations.fetch_add(1, Ordering::Relaxed);
				self.without(first);
				self.owes_frame = true;
			},
		}
		if self.owes_frame && !pending && self.in_flight < QUEUE_CAPACITY {
			let now = Instant::now();
			let cap = self.last_capture;
			let (normal, rfi) = {
				let r = self.rate_ready(now);
				let idle = cap.filter(|&t| now.saturating_duration_since(t) >= REFINE_START);
				(r.encoder_bps(now), idle.and_then(|_| r.refine_encoder_bps(now, false)))
			};
			let (bps, refine) = rfi.map_or((normal, false), |b| (b, true));
			self.repeat(cap.unwrap_or(now), true, refine, bps);
		}
		true
	}
}

/// Run `future` to completion on this thread.
fn block_on<F: Future>(future: F) -> F::Output {
	struct Unpark(std::thread::Thread);
	impl std::task::Wake for Unpark {
		fn wake(self: Arc<Self>) {
			self.0.unpark();
		}
	}
	let waker = Arc::new(Unpark(std::thread::current())).into();
	let mut context = std::task::Context::from_waker(&waker);
	let mut future = std::pin::pin!(future);
	loop {
		if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
			return output;
		}
		std::thread::park();
	}
}

/// The send thread: waits for each frame's bitstream and paces QUIC datagrams to the client.
fn run_sender(
	frames: mpsc::Receiver<Submitted>,
	native: Native,
	commands: pw::channel::Sender<Command>,
	adaptive: Arc<Mutex<AdaptiveRate>>,
	stop: ShutdownManager<SessionShutdownReason>,
) {
	let mut frame_number = 0u32;
	let mut last_sent = 0u32;
	let mut epoch = None;
	let mut stats = Stats::default();
	// The oversized frame thrown away last, until a frame that doesn't need it arrives.
	let mut again = None;

	let mut static_refine = StaticRefine::opening(Instant::now());
	loop {
		let deadline = static_refine.deadline(last_sent.saturating_sub(native.ack()));
		let frame = if let Some(at) = deadline {
			match frames.recv_timeout(at.saturating_duration_since(Instant::now())) {
				Ok(frame) => frame,
				Err(mpsc::RecvTimeoutError::Timeout) => {
					let now = Instant::now();
					static_refine.pause(native.telemetry.priority.borrow().pause(now));
					if now >= static_refine.due && !lock_rate(&adaptive).has_room(native.ack(), now) {
						static_refine.due = now + Duration::from_millis(4);
					}
					if let Some(command) = static_refine.on_timeout(native.ack(), last_sent, now) {
						let _ = commands.send(command);
					}
					continue;
				},
				Err(mpsc::RecvTimeoutError::Disconnected) => break,
			}
		} else if let Ok(frame) = frames.recv() {
			frame
		} else {
			break;
		};

		let _slot = InFlightGuard(&commands);
		let packet = match block_on(encoder::resolve(frame.future)) {
			Ok(packet) => packet,
			Err(e) => {
				// A frame whose bitstream overflowed its buffer was truncated and is not sent.
				// The next frame must be a keyframe to keep the client's reference chain decodable.
				// Its number is used, so that frame numbers keep matching display orders.
				tracing::warn!("Failed to read back an encoded frame: {e}; requesting IDR");
				frame_number += 1;
				last_sent = frame_number;
				native.telemetry.priority.send_modify(|p| p.optional = 0);
				static_refine.await_recovery(Instant::now());
				let _ = commands.send(Command::Idr(frame_number));
				continue;
			},
		};
		let encoded_at = Instant::now();

		frame_number += 1;
		let t = &native.telemetry;
		if t.encoded.fetch_add(1, Ordering::Relaxed) == 0 {
			// Every thread of the stream runs by now, the encoder's own included.
			native.runtime.spawn(crate::priority::raise());
		}
		t.payload.fetch_add(packet.data.len() as u64, Ordering::Relaxed);
		if packet.key_frame {
			t.keyframes.fetch_add(1, Ordering::Relaxed);
		}
		let base = if packet.key_frame { 0 } else { frame.base };
		let recovery = frame.arm_refresh && (packet.key_frame || (!frame.local && base != frame_number - 1));
		let capture = frame.arm_refresh.then_some((frame.captured_at, frame.allowance));
		static_refine.encoded(frame_number, capture, recovery.then_some(base));
		let budget = {
			let mut rate = lock_rate(&adaptive);
			rate.passed(
				native.connection.rtt(),
				lumen_protocol::carried(&native.connection),
				encoded_at,
			);
			// The fast rate is four fifths of what the link has carried.
			let proven = rate.fast.rate(encoded_at).unwrap_or(0) * 5 / 4;
			lumen_protocol::proven(&native.connection, proven);
			rate.expect(frame.budget, encoded_at);
			rate.budget_left(frame.budget, frame.submitted_at, encoded_at)
		};
		if !frame.arm_refresh && budget < frame.budget {
			t.priority.send_modify(Priority::retire);
		}
		let retry = again.is_none() && !packet.key_frame && !frame.refine && oversized(packet.data.len(), budget);
		if retry {
			tracing::debug!(target: "lumen::native", "Oversized frame: {} bytes, budget {}", packet.data.len(), budget);
			again = Some(frame_number);
			let _ = commands.send(Command::Again(frame_number));
		}
		if retry || again.is_some_and(|id| base >= id) {
			continue;
		}
		again = None;
		let picture = lumen_protocol::media::Picture {
			id: frame_number,
			base,
			data: &packet.data,
			sent_ms: epoch.get_or_insert(encoded_at).elapsed().as_millis() as u32,
		};
		native.sent.store(frame_number, Ordering::Relaxed);
		let kind = (frame.refine, frame.burst, !frame.arm_refresh);
		let result = native.transmit(picture, kind, frame.motion, &adaptive);
		if !frame.arm_refresh {
			t.priority
				.send_modify(|p| p.finish_optional(!matches!(result, Ok(true))));
		}
		let sent_ok = match result {
			Ok(false) => continue,
			Ok(true) => true,
			Err(e) if e.kind() == std::io::ErrorKind::TimedOut => false,
			Err(_) => {
				let _ = stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
				break;
			},
		};
		let now = Instant::now();
		if frame.arm_refresh && Some(frame.captured_at) > static_refine.last_cap {
			static_refine.capture_pause = frame.capture_pause;
			if sent_ok {
				t.priority
					.send_modify(|p| p.response(frame.captured_at, frame.small, now));
			}
		}
		static_refine.pause(t.priority.borrow().pause(now));
		last_sent = frame_number;
		if sent_ok { &t.sent } else { &t.timeouts }.fetch_add(1, Ordering::Relaxed);
		let pr = {
			let rate = lock_rate(&adaptive);
			static_refine.quick = rate.fast.rate(now).is_some();
			static_refine.stretch(rate.refine_stretch(now));
			(rate.pace_wait(now), native.connection.rtt())
		};
		if frame.arm_refresh {
			static_refine.arm(frame.allowance, recovery, now);
		}
		static_refine.on_frame(
			(frame.refine, frame.arm_refresh),
			(packet.data.len(), frame.budget),
			sent_ok,
			(base != frame_number - 1).then_some(frame_number),
			pr,
			(frame.captured_at, now),
		);
		let sent_at = Instant::now();
		stats.record(
			sent_at - frame.captured_at,
			encoded_at - frame.submitted_at,
			packet.wall_latency,
			packet.data.len(),
			packet.key_frame,
		);
	}
	{
		let ((f, ratio), (most, full), (more, asked), fast) = {
			let rate = lock_rate(&adaptive);
			let fast = rate.fast.summary(Instant::now());
			(rate.fec_telemetry(), rate.link_seen, rate.movements, fast)
		};
		let ovh_pm = f.parity_wire.saturating_mul(1000).checked_div(f.data_wire).unwrap_or(0);
		tracing::info!(
			target: "lumen::native",
			"Native FEC summary: planned frames={} protected={} data_pkts={} parity_pkts={} data_wire={} parity_wire={} ovh_pm={} ratio={ratio:.3} headroom_waits={} (completed sends) blackouts={}",
			f.frames, f.protected, f.data_pkts, f.parity_pkts, f.data_wire, f.parity_wire, ovh_pm, f.headroom_waits, f.blackouts
		);
		// Zero means never measured, or never full.
		tracing::info!(target: "lumen::native", "Native link summary: most_carried_kbps={} last_full_kbps={} movements={more}/{asked}", most / 1000, full / 1000);
		tracing::info!(target: "lumen::native", "Native fast link summary: {fast}");
	}
	tracing::debug!("Video send thread stopped.");
}

impl Native {
	fn ack(&self) -> u32 {
		self.decoded.load(Ordering::Relaxed)
	}

	fn transmit(
		&self,
		mut picture: lumen_protocol::media::Picture<'_>,
		(refine, burst, optional): (bool, bool, bool),
		motion: Option<u64>,
		rate: &Mutex<AdaptiveRate>,
	) -> std::io::Result<bool> {
		let id = picture.id;
		let priority = &self.telemetry.priority;
		let proceed = || !optional || priority.borrow().retired != id;
		if !proceed() {
			return Ok(false);
		}
		let mtu = self
			.connection
			.max_datagram_size()
			.filter(|size| *size >= 600)
			.ok_or(std::io::ErrorKind::Unsupported)?;
		let (now, is_key) = (Instant::now(), picture.base == 0);
		let recovery = is_key || picture.base != picture.id - 1;
		let path = self.connection.stats().path;
		let (parity, bytes, pace, delay) = {
			let mut rate = lock_rate(rate);
			let used_burst = burst && rate.consume_idle_burst(picture.data.len(), now);
			if burst {
				tracing::debug!(id, used_burst, "Idle bonus: >=150ms, free slot, outside input hold");
			}
			let stats = [path.sent_packets, path.lost_packets, path.congestion_events];
			let (parity, bytes, (bps, at)) = rate.plan_native_frame(
				(picture.data_shards(mtu), picture.wire_size(mtu)),
				|m| picture.wire_size_with_parity(mtu, m),
				(recovery, refine || used_burst, optional),
				motion,
				stats,
				now,
			);
			let tight = is_key
				|| ((refine || used_burst) && path.rtt > Duration::from_millis(8))
				|| rate.congested_burst(now)
				|| picture.id <= 30;
			let burst = if tight { 4_800 } else { 8_400 };
			self.telemetry.sync_rate(rate.snapshot());
			let delay = if bytes > 8_000 {
				at.saturating_duration_since(now).min(Duration::from_millis(45))
			} else {
				Duration::ZERO
			};
			// Losing one packet of the first picture would cost a second one, and no loss is known yet.
			// Viewers that can't use parity ignore it.
			let parity = if picture.id > 1 {
				parity
			} else {
				(picture.data_shards(mtu) / 10).max(2)
			};
			// The first keyframe has no earlier media to protect.
			let pace = (picture.id > 1).then_some((if is_key { bps.max(1_000_000) } else { bps }, burst));
			(parity, bytes, pace, delay)
		};
		let pace_ms = pace.map_or(0, |(b, burst)| (bytes.saturating_sub(burst) as u64 * 8_000) / b.max(1));
		let (lo, pad, hi) = if is_key { (500, 300, 1_500) } else { (120, 90, 280) };
		let wait = (delay.as_millis() as u64 + pace_ms + pad).clamp(lo, hi);
		let mut handed = (0, 0);
		let mut begun = !optional;
		// Asked before every packet, right after the first one got its time.
		let proceed = || {
			if !std::mem::replace(&mut begun, true) {
				lock_rate(rate).begin_optional(id, Instant::now());
			}
			proceed()
		};
		let result = self.runtime.block_on(async {
			let mut input = priority.subscribe();
			let send = async {
				if delay >= Duration::from_millis(1) {
					let t0 = Instant::now();
					tokio::time::sleep(delay).await;
					picture.sent_ms = picture.sent_ms.wrapping_add(t0.elapsed().as_millis() as u32);
				}
				let audio = (self.datagram_capacity, self.audio);
				picture
					.send_paced_fec(&self.connection, (mtu, parity), pace, audio, &mut handed, proceed)
					.await
			};
			tokio::select! {
				biased;
				_ = input.wait_for(|p| p.retired == id), if optional => Ok(0),
				r = tokio::time::timeout(Duration::from_millis(wait), send) => r?,
			}
		});
		if optional && let Some((bps, _)) = pace {
			let size = (picture.wire_size(mtu), picture.data_shards(mtu));
			lock_rate(rate).charge_optional(handed, size, (bps, now));
		}
		let waits = result?;
		if waits > 0 {
			lock_rate(rate).note_headroom_waits(waits);
		}
		Ok(handed.1 >= picture.data_shards(mtu))
	}
}

/// Per-frame timings, summarized in the log every 5 seconds (at debug level).
#[derive(Default)]
struct Stats {
	since: Option<Instant>,
	/// Capture to sent, capture-thread submit to bitstream on this thread, and pixelforge's own
	/// submit to bitstream, in µs.
	total: Vec<u64>,
	encode_wait: Vec<u64>,
	encode: Vec<u64>,
	bytes: usize,
	keyframes: usize,
}

impl Stats {
	fn record(&mut self, total: Duration, encode_wait: Duration, encode: Duration, bytes: usize, key_frame: bool) {
		if !tracing::enabled!(tracing::Level::DEBUG) {
			return;
		}
		let since = *self.since.get_or_insert_with(Instant::now);
		self.total.push(total.as_micros() as u64);
		self.encode_wait.push(encode_wait.as_micros() as u64);
		self.encode.push(encode.as_micros() as u64);
		self.bytes += bytes;
		self.keyframes += usize::from(key_frame);
		let elapsed = since.elapsed();
		if elapsed < Duration::from_secs(5) {
			return;
		}
		let percentiles = |values: &mut Vec<u64>| {
			values.sort_unstable();
			let at = |p: f64| values[((values.len() - 1) as f64 * p) as usize];
			(at(0.5), at(0.95), at(0.99))
		};
		tracing::debug!(
			frames = self.total.len(),
			fps = (self.total.len() as f64 / elapsed.as_secs_f64()).round() as u32,
			kbps = (self.bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1000.0).round() as u64,
			keyframes = self.keyframes,
			total_us = ?percentiles(&mut self.total),
			encode_wait_us = ?percentiles(&mut self.encode_wait),
			encode_us = ?percentiles(&mut self.encode),
			"Frame latency (p50, p95, p99)"
		);
		*self = Self::default();
	}
}

const REFINE_START: Duration = Duration::from_millis(40);
/// On a fast link, after a pause. In a movement a little more than the time between two pictures, so that it's clear that
/// it's over. A film has to wait longer: at 24 a second its pictures come 33 and 50 ms apart in turn.
const QUICK_START: Duration = Duration::from_millis(20);
const REFINE_DONE_BYTES: usize = 4_096;
/// For a session's first picture. Desktop screens take 0.2 to 0.6 MB to VMAF 95, a dense page of text 0.9.
const OPENING_BYTES: usize = 1_000_000;

/// Progressive static convergence schedule and ACK timeout tracker for native streams.
#[derive(Clone)]
struct StaticRefine {
	// None keeps the original schedule for recovery or unknown damage.
	remaining: Option<usize>,
	capture_pause: Duration,
	paused: Duration,
	step: u8,
	due: Instant,
	stop_at: Instant,
	ack_due: Instant,
	// Skip invalidated frames only for refinement. Retries still use the actual ACK.
	ack_floor: u32,
	/// The newest encoded picture, and whether it answers a loss.
	newest: (u32, bool),
	/// It's a change too small to earn passes, such as a caret's, and answers no loss.
	small: bool,
	/// Such pictures since the round began.
	beside: Vec<u32>,
	/// The passes of the current screen, by picture.
	passes: Vec<u32>,
	/// The last picture the viewer had confirmed when nothing came back in time.
	asked: Option<u32>,
	last_cap: Option<Instant>,
	start: Duration,
	/// The screen has not changed since the session began.
	opening: bool,
	/// The link is fast.
	quick: bool,
	/// How much longer than usual a round may take.
	stretch: f64,
}

impl StaticRefine {
	fn new(now: Instant) -> Self {
		Self {
			remaining: None,
			capture_pause: Duration::ZERO,
			paused: Duration::ZERO,
			step: 0,
			due: now,
			stop_at: now,
			ack_due: now,
			ack_floor: 0,
			newest: (0, false),
			small: false,
			beside: Vec::new(),
			passes: Vec::new(),
			asked: None,
			last_cap: None,
			start: REFINE_START,
			opening: false,
			quick: false,
			stretch: 1.0,
		}
	}

	/// Sharpen a session's first picture at once and until it is sharp. Nobody could have used it yet.
	fn opening(now: Instant) -> Self {
		Self {
			start: Duration::ZERO,
			opening: true,
			..Self::new(now)
		}
	}

	fn arm(&mut self, allowance: Option<usize>, recovery: bool, now: Instant) {
		let fallback = self.step > 0 && now < self.stop_at && self.remaining.is_none();
		let left = self.remaining.unwrap_or(0);
		let opening = self.remaining.unwrap_or(OPENING_BYTES);
		self.remaining = allowance
			.filter(|_| !recovery && !fallback)
			.map(|n| n.max(left))
			.or((self.opening && recovery && opening > 0).then_some(opening));
	}

	/// Picture `id` is encoded, but may still be thrown away. A new screen starts without passes. After a loss, the viewer
	/// has only those up to `base`.
	fn encoded(&mut self, id: u32, capture: Option<(Instant, Option<usize>)>, base: Option<u32>) {
		self.newest = (id, base.is_some());
		self.small = base.is_none() && capture.is_some_and(|(_, allowance)| allowance == Some(0));
		let new = capture.is_some_and(|(at, allowance)| Some(at) > self.last_cap && allowance != Some(0));
		self.passes.retain(|&pass| !new && base.is_none_or(|base| pass <= base));
		// Such as the first picture of another view. It gets a round of its own, not the rest of the session's first one.
		if base.is_some() && capture.zip(self.last_cap).is_some_and(|((at, _), last)| at > last) {
			self.opening = false;
		}
	}

	fn on_frame(
		&mut self,
		(refine, arm): (bool, bool),
		(bytes, budget): (usize, usize),
		sent_ok: bool,
		recovery: Option<u32>,
		(pace, rtt): (Duration, Duration),
		(cap, now): (Instant, Instant),
	) {
		if sent_ok && let Some(id) = recovery {
			self.ack_floor = id.saturating_sub(1);
		}
		self.ack_due = now + Duration::from_millis(120).max(2 * rtt);
		// A caret or a spinner must not restart the wait for the rest of the screen.
		if self.small && sent_ok && self.step > 0 && now < self.stop_at && !self.opening {
			self.last_cap = Some(cap);
			self.beside.push(self.newest.0);
			return;
		}
		// A recovery reuses the capture timestamp and must not change the measured cadence.
		if arm
			&& let Some(prev) = self.last_cap.replace(cap)
			&& cap > prev
		{
			self.opening = false;
			let (gap, ms) = (cap.saturating_duration_since(prev), Duration::from_millis);
			let target = if self.quick && gap <= ms(20) {
				(gap + ms(4)).max(QUICK_START)
			} else if self.quick && gap <= ms(85) {
				gap + ms(12)
			} else if self.quick {
				QUICK_START
			} else if gap <= ms(85) {
				(gap + ms(20)).max(REFINE_START)
			} else {
				REFINE_START
			};
			self.start = if gap >= ms(150) || target >= self.start {
				target
			} else {
				self.start
					.saturating_sub(ms(if self.quick { 2 } else { 4 }))
					.max(target)
			};
			// What repainted during the last round and goes on starts no other.
			if self.small && sent_ok && !self.beside.is_empty() && gap <= ms(100) {
				self.remaining = Some(0);
			}
		}
		let (id, repair) = self.newest;
		let mut late = Duration::ZERO;
		if repair {
			// Only the passes the viewer lacks follow, and their half second starts now.
			(self.step, self.capture_pause) = (self.passes.len().min(100) as u8, self.paused);
			late = now.saturating_duration_since(cap);
		} else if arm {
			self.step = 0;
			self.beside.clear();
		}
		let wait = pace.max(Duration::from_millis(4));
		let stop = if arm {
			let round = if self.opening {
				Duration::from_secs(3)
			} else {
				Duration::from_millis(500).mul_f64(self.stretch)
			};
			cap + round + self.paused.saturating_sub(self.capture_pause)
		} else {
			self.stop_at
		};
		let stop = stop + late;
		if refine && !arm && sent_ok {
			self.passes.push(id);
			self.remaining = self.remaining.map(|left| left.saturating_sub(bytes));
			// Once the opening's bytes are spent, a loss gets the usual schedule.
			self.opening &= self.remaining != Some(0);
		}
		let done = REFINE_DONE_BYTES.min(budget / 4);
		let more = f64::from(self.step) < 8.0 * self.stretch || self.opening;
		let cont = sent_ok && now < stop && (arm || (refine && more)) && !(refine && bytes <= done);
		if !cont || !more || self.remaining == Some(0) {
			self.step = 0;
			if refine && !arm && sent_ok {
				self.passes.resize(100, id); // The round is over, so a viewer with this picture lacks nothing.
			}
		} else if arm {
			(self.step, self.due, self.stop_at) = (self.step + 1, (cap + self.start).max(now + wait), stop);
		} else {
			(self.step, self.due) = (self.step.saturating_add(1), now + wait);
		}
	}

	fn deadline(&self, unacked: u32) -> Option<Instant> {
		let ack = (unacked > 0).then_some(self.ack_due);
		ack.into_iter().chain((self.step > 0).then_some(self.due)).min()
	}

	/// The time of a running round follows, as a link is often found full only in the middle of it.
	fn stretch(&mut self, stretch: f64) {
		if self.step > 0 && !self.opening {
			let usual = Duration::from_millis(500);
			self.stop_at = self.stop_at + usual.mul_f64(stretch) - usual.mul_f64(self.stretch);
		}
		self.stretch = stretch;
	}

	fn await_recovery(&mut self, now: Instant) {
		self.step = 0;
		self.ack_due = now + Duration::from_millis(120);
	}

	fn pause(&mut self, total: Duration) {
		self.stop_at += total.saturating_sub(self.paused);
		self.paused = total;
	}

	fn on_timeout(&mut self, ack: u32, frame_number: u32, now: Instant) -> Option<Command> {
		let unacked = frame_number.saturating_sub(ack);
		if unacked > 0 && now >= self.ack_due {
			// Packets are often only held up. A repair would then replace the passes the viewer is about to get by a softer
			// picture, so send another pass first. If the others are lost, the viewer reports it.
			let first = self.asked.replace(ack) != Some(ack);
			if first && self.step > 0 && self.passes.last() == Some(&frame_number) {
				self.ack_due = now + Duration::from_millis(120);
				return Some(Command::Refine(now));
			}
			self.await_recovery(now);
			return Some(Command::Invalidate(ack + 1, frame_number));
		}
		if self.step > 0 && now >= self.due {
			if now >= self.stop_at {
				self.step = 0;
			} else {
				let seen = ack.max(self.ack_floor);
				// At 60 a second, more than three of these small pictures are always on their way.
				let small = self.beside.iter().filter(|&&id| id > seen).count() as u32;
				let inflight = frame_number.saturating_sub(seen + small);
				let cap = if ack < self.ack_floor { 2 } else { 3 };
				self.due = now + Duration::from_millis(if inflight > cap { 16 } else { 20 });
				return (inflight <= cap).then_some(Command::Refine(now));
			}
		}
		None
	}
}

#[cfg(test)]
mod tests {
	use super::{Command, Motion, REFINE_DONE_BYTES, REFINE_START, StaticRefine, covered_by};
	use std::time::{Duration, Instant};

	#[test]
	fn turns_pass_changes_at_once_and_limit_only_a_steady_excess() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let run = |gap: u64, count: u64, urgent: &dyn Fn(u64) -> bool| {
			let mut turns = super::Turns {
				interval: ms(16),
				next: t,
				next_urgent: t,
				held: None,
				timer: false,
			};
			let (mut sent, mut held) = (Vec::new(), None);
			// A picture is looked at when it arrives and then every millisecond, as commands do.
			for i in 0..gap * count + 40 {
				if i % gap == 0 && i < gap * count {
					held = Some(i);
				}
				if let Some(at) = held
					&& turns.wait(t + ms(at), urgent(at), t + ms(i)).is_zero()
				{
					turns.sent(urgent(at), t + ms(i));
					sent.push((at, i));
					held = None;
				}
			}
			sent
		};
		// Two changes 5 ms apart, and a 60 Hz screen: nothing waits.
		assert_eq!(run(5, 2, &|_| false), [(0, 0), (5, 5)]);
		assert!(run(17, 600, &|_| false).iter().all(|(at, i)| at == i));
		for (gap, urgent) in [(1, false), (5, false), (10, false), (10, true)] {
			let sent = run(gap, 1000, &|_| urgent);
			let span = gap * 1000;
			assert!(sent.len() as u64 <= span / 16 + 3, "{gap}: {}", sent.len());
			assert!(sent.iter().all(|(at, i)| i - at <= 16));
			// The last change always goes out.
			assert_eq!(sent.last().unwrap().0, span - gap);
		}
		// At 100 Hz most pictures leave the moment they are drawn.
		let sent = run(10, 1000, &|_| false);
		assert!(sent.iter().filter(|(at, i)| at == i).count() * 10 > sent.len() * 9);
		// Beside such an animation, a caret and the letter behind it go at once.
		let answer = |at: u64| at % 110 < 20;
		let sent = run(10, 1000, &answer);
		assert_eq!(sent.iter().filter(|(at, i)| answer(*at) && at == i).count(), 182);
	}

	#[test]
	fn damage_accumulates_once_per_tile_and_resets_on_missing_metadata() {
		let (mut dirty, single) = ([0; 80], [[1, 0, 2, 20]]);
		let mut mark = |rects| super::allowance(&mut dirty, 2560, rects);
		let more = [[32, 0, 2304, 31], [33, 2, 65, 20]];
		assert_eq!(mark(Some(&single)), Some(0));
		assert_eq!(mark(None), None);
		assert_eq!(mark(Some(&more)), Some(0));
		assert_eq!(mark(Some(&single)), Some(72 * 512));
		assert_eq!(mark(Some(&single)), Some(0));
	}

	#[test]
	fn a_letter_beside_an_animation_is_elsewhere() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let (mut changed, spinner, letter) = ([t - ms(60); 160], [640, 0, 688, 48], [32, 40, 41, 60]);
		let mut new = |rects: &[[u32; 4]], at| super::elsewhere(&mut changed, 2560, Some(rects), t + ms(at));
		assert!(new(&[spinner], 0));
		assert!((1..10).all(|i| !new(&[spinner], i * 10)));
		// Together with the spinner, and again once its own place has been still.
		assert!(new(&[spinner, letter], 100) && !new(&[letter], 110) && new(&[letter], 170));
		assert!(!super::elsewhere(&mut changed, 2560, None, t + ms(300)));
	}

	#[test]
	fn limits_pause_credit_and_missing_damage_restores_refinement() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let mut r = StaticRefine::new(t);
		let frame = |r: &mut StaticRefine, arm: bool, bytes, at| {
			let now = t + ms(at);
			r.on_frame((!arm, arm), (bytes, 32_000), true, None, (ms(0), ms(20)), (now, now))
		};
		r.arm(Some(100_000), false, t);
		frame(&mut r, true, 5000, 0);
		for i in 1..=8 {
			frame(&mut r, false, 10_000, i * 40);
		}
		assert_eq!((r.step, r.remaining), (0, Some(20_000)));
		r.arm(Some(0), false, t + ms(500));
		frame(&mut r, true, 5000, 500);
		assert_eq!((r.step, r.remaining), (1, Some(20_000)));
		assert!(r.on_timeout(1, 1, t + ms(1000)).is_none());
		frame(&mut r, true, 5000, 1100);
		frame(&mut r, false, 21_000, 1140);
		assert_eq!((r.step, r.remaining), (0, Some(0)));
		for (n, recovery, step) in [(Some(0), false, 0), (None, false, 1), (Some(0), true, 1)] {
			r.arm(n, recovery, t + ms(1500));
			frame(&mut r, true, 5000, 1500);
			assert_eq!(r.step, step);
			r.arm(Some(0), false, if recovery { r.stop_at } else { t + ms(1550) });
			assert_eq!(r.remaining.is_none(), step > 0 && !recovery);
		}
	}

	#[test]
	fn the_first_picture_is_sharpened_at_once_and_until_sharp_but_the_second_as_usual() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let frame = |r: &mut StaticRefine, arm: bool, bytes, cap, at| {
			let timing = (Duration::ZERO, ms(20));
			r.on_frame(
				(!arm, arm),
				(bytes, 32_000),
				true,
				None,
				timing,
				(t + ms(cap), t + ms(at)),
			)
		};
		let mut r = StaticRefine::opening(t);
		r.arm(None, true, t);
		frame(&mut r, true, 40_000, 0, 10);
		assert_eq!(r.due, t + ms(14));
		for i in 1..=15 {
			frame(&mut r, false, 60_000, 0, i * 100);
			assert!(r.step > 0, "stopped after {i}");
		}
		let mut spent = r.clone();
		frame(&mut spent, false, 100_000, 0, 1600);
		assert_eq!((spent.step, spent.remaining), (0, Some(0)));
		// A loss after that is repaired, but starts no new round without a byte limit.
		let mut lost = spent.clone();
		lost.arm(None, true, t + ms(1700));
		frame(&mut lost, true, 40_000, 0, 1700);
		assert_eq!(lost.step, 0);
		// A change of unknown extent gets the usual schedule, not what the first picture left over.
		spent.arm(None, false, t + ms(1700));
		assert_eq!(spent.remaining, None);
		let mut sharp = r.clone();
		frame(&mut sharp, false, REFINE_DONE_BYTES, 0, 2100);
		assert_eq!(sharp.step, 0);
		let mut late = r.clone();
		frame(&mut late, false, 60_000, 0, 3000);
		assert_eq!(late.step, 0);
		r.arm(Some(0), false, t + ms(2110));
		frame(&mut r, true, 2_000, 2100, 2110);
		assert_eq!((r.due, r.stop_at), (t + ms(2140), t + ms(2600)));
		for i in 1..=8 {
			frame(&mut r, false, 10_000, 2100, 2110 + i * 50);
		}
		assert_eq!((r.step, r.remaining), (0, Some(20_000)));
		// Another view starts with a key frame like the session, but takes nothing over from its first picture.
		let mut views = StaticRefine::opening(t);
		for (id, left) in [(1, Some(super::OPENING_BYTES)), (2, None)] {
			let at = t + ms(100 * u64::from(id));
			send(&mut views, id, Some((at, Some(20_000))), Some(0), Some(40_000), at);
			assert_eq!((views.step, views.remaining), (1, left));
		}
	}

	/// What `run_sender` does with a picture. `base` is the last one the viewer has, if this one answers a loss. `bytes` is
	/// `None` if it's thrown away for its size, and 0 if its sending takes too long.
	fn send(
		r: &mut StaticRefine,
		id: u32,
		capture: Option<(Instant, Option<usize>)>,
		base: Option<u32>,
		bytes: Option<usize>,
		now: Instant,
	) {
		r.encoded(id, capture, base);
		let Some(bytes) = bytes else {
			return;
		};
		if let Some((_, allowance)) = capture {
			r.arm(allowance, base.is_some(), now);
		}
		let kind = (capture.is_none() || base.is_some(), capture.is_some());
		let (cap, recovery) = (capture.map_or(now, |c| c.0), base.map(|_| id));
		let timing = (Duration::ZERO, Duration::from_millis(30));
		r.on_frame(kind, (bytes, 32_000), bytes > 0, recovery, timing, (cap, now));
	}

	#[test]
	fn a_screen_gets_the_passes_its_viewer_lacks_and_no_others() {
		let (t, ms, full) = (Instant::now(), Duration::from_millis, Some(20_000));
		let (large, small, repeat) = (Some(1_000_000), Some(0), None);
		// Window 10 and its passes up to `last` arrive, that one with these bytes. Then picture 30, a capture with this damage,
		// is sent, isn't, or is thrown away, and picture 31 answers from `base`, or 30 does so itself.
		for (last, bytes, damage, sent, base, passes) in [
			(18, 20_000, small, full, 18, 0),    // A letter on a finished window.
			(13, 1_000, small, full, 13, 0),     // The same, but it was sharp after three passes.
			(18, 20_000, small, full, 0, 8),     // The answer is a key frame.
			(12, 20_000, small, full, 12, 6),    // A letter after two passes.
			(10, 20_000, small, full, 9, 8),     // The window itself never arrived.
			(18, 20_000, large, full, 18, 8),    // Another window.
			(18, 20_000, large, Some(0), 18, 8), // Its sending took too long.
			(18, 20_000, large, None, 18, 8),    // It was thrown away for its size.
		] {
			for (repairs, itself) in [(1, false), (3, false), (1, true)] {
				let mut r = StaticRefine::new(t);
				send(&mut r, 10, Some((t, large)), None, full, t);
				for id in 11..=last {
					let bytes = if id == last { bytes } else { 20_000 };
					send(&mut r, id, None, None, Some(bytes), t + ms(10));
				}
				// Nothing comes back. Another pass goes first if one is on its way, but only once.
				let mut silent = r.clone();
				let first = silent.on_timeout(9, last, silent.ack_due);
				assert_eq!(matches!(first, Some(Command::Refine(_))), last == 12);
				let second = silent.on_timeout(9, last, silent.ack_due);
				assert!(matches!(second, Some(Command::Invalidate(10, _))));

				// Input held the passes back for a while. The half second for them still starts with the answer.
				let (cap, now) = (t + ms(1000), t + ms(10_000));
				r.pause(ms(700));
				if itself {
					send(&mut r, 30, Some((cap, damage)), Some(base), full, now);
				} else {
					send(&mut r, 30, Some((cap, damage)), None, sent, cap);
					for id in 31..31 + repairs {
						send(&mut r, id, Some((cap, repeat)), Some(base), full, now);
						// No pass is on its way, so the next repair comes at once.
						let next = r.clone().on_timeout(9, id, r.ack_due);
						assert!(matches!(next, Some(Command::Invalidate(10, _))));
					}
				}
				assert!(passes == 0 || r.stop_at == now + ms(500));
				let (mut id, mut count) = (40, 0);
				while matches!(r.on_timeout(id, id, r.due), Some(Command::Refine(_))) {
					(id, count) = (id + 1, count + 1);
					send(&mut r, id, None, None, full, now + ms(20));
				}
				let case = (last, bytes, damage, sent, base, repairs, itself);
				assert_eq!(count, passes, "{case:?}");
			}
		}
	}

	#[test]
	fn only_an_even_movement_without_a_pause_lasts() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		// Pictures from a time on, one each so many ms, and the area they change.
		let run = |from: u64, n: u64, each: u64, area: usize| (0..n).map(move |k| (from + k * each, area));
		let film = |from, n| run(from, n, 42, 800_000);
		let window = |at| run(at, 1, 1, 3_600_000);
		// When somebody acted, the pictures, and whether the last one belongs to a long movement.
		type Case<'a> = (&'a [u64], Vec<(u64, usize)>, bool);
		let cases: [Case; 11] = [
			// An animation, scrolling twice with a pause, a film, a film after a pause.
			(&[0], run(0, 15, 17, 3_000_000).collect(), false),
			(
				&[0, 1190],
				run(0, 50, 17, 3_000_000).chain(run(1200, 50, 17, 3_000_000)).collect(),
				false,
			),
			(&[], film(0, 60).collect(), true),
			(&[], film(0, 60).chain(run(2800, 1, 1, 800_000)).collect(), false),
			// A window over the film, the film again, a second window, and one right after a page has loaded.
			(&[2490], film(0, 59).chain(window(2500)).collect(), false),
			(
				&[2490],
				film(0, 59).chain(window(2500)).chain(film(2542, 30)).collect(),
				true,
			),
			(
				&[2490, 4990],
				film(0, 59)
					.chain(window(2500))
					.chain(film(2542, 58))
					.chain(window(5000))
					.collect(),
				false,
			),
			(
				&[2990],
				window(0).chain(film(42, 70)).chain(window(3000)).collect(),
				false,
			),
			// A subtitle, and merged pictures twice as large, also while somebody types.
			(&[2490], film(0, 59).chain(run(2500, 1, 1, 1_000_000)).collect(), true),
			(&[], film(0, 59).chain(run(2500, 1, 1, 1_600_000)).collect(), true),
			// A second of full pictures each half minute shows what the link carries.
			(&[], film(0, 719).collect(), false),
		];
		for (acted, pictures, long) in cases {
			let (mut m, mut last) = (Motion::default(), false);
			for &(at, area) in &pictures {
				let acted = acted.iter().rfind(|&&a| a <= at).map(|&a| t + ms(a));
				m.takes_more(1, 1, None, t + ms(at));
				last = m.lasts(area, acted, t + ms(at));
			}
			assert_eq!(last, long, "{acted:?} {:?}", pictures.last());
		}
	}

	#[test]
	fn a_short_movement_takes_more_from_its_first_report_until_an_input_or_300_ms() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		// After a large change at 0 ms, a movement starts, with a picture every 20 ms. The viewer reports each 50 ms later.
		// Somebody presses a key or button. When does the first picture take more, and when the last?
		for (start, pressed, more) in [
			(300, 290, Some((360, 600))), // The click that started it.
			(300, 450, Some((360, 440))),
			(250, 240, None), // Still the movement from before.
		] {
			let mut m = Motion::default();
			assert!(!m.takes_more(1, 0, None, t));
			let takes_more = |&n: &u64| {
				let (id, at) = (2 + n as u32, start + 20 * n);
				let press = (pressed <= at).then(|| t + ms(pressed));
				m.takes_more(id, id.saturating_sub(3).max(1), press, t + ms(at))
			};
			let taken: Vec<_> = (0..30).filter(takes_more).map(|n| start + 20 * n).collect();
			assert_eq!(taken.first().copied().zip(taken.last().copied()), more);
		}
		// A film's next picture comes sooner than a letter's.
		let mut m = super::Motion::default();
		m.takes_more(1, 0, None, t);
		assert!(m.runs(t + ms(69)) && !m.runs(t + ms(70)));
		// A view of 10 x 10 tiles.
		for (damage, large) in [
			(None, true),
			(Some(vec![[0, 0, 320, 64]]), true),
			(Some(vec![[0, 0, 320, 32], [0, 100, 320, 132]]), true),
			(Some(vec![[0, 0, 320, 63]]), false),
			(Some(vec![]), false),
		] {
			assert_eq!(super::large(damage.as_deref(), 100).is_some(), large, "{damage:?}");
		}
	}

	#[test]
	fn a_small_spot_that_keeps_repainting_delays_no_pass_and_starts_no_second_round() {
		let (t, ms, small, large) = (Instant::now(), Duration::from_millis, Some(0), Some(400_000));
		let (sent, unsent) = ((None, Some(2_000)), (None, Some(0)));
		// Picture 10 is a new window, and another comes after 1.6 s. Something repaints every `gap` ms, and that may go wrong
		// once, after two passes. Each pass takes `long` ms.
		for (mut r, gap, damage, third, long, passes, by) in [
			(StaticRefine::new(t), 40, small, sent, 40, 8, 400),
			(StaticRefine::new(t), 16, small, sent, 40, 8, 400), // A spinner. Four or five of its pictures are unanswered.
			(StaticRefine::new(t), 16, small, sent, 62, 7, 500), // The half second is over before the eighth pass.
			(StaticRefine::new(t), 40, small, (Some(12), Some(20_000)), 40, 9, 500), // The second pass was lost.
			(StaticRefine::new(t), 40, small, unsent, 40, 10, 600),
			(StaticRefine::new(t), 40, large, sent, 40, 0, 0), // The whole window keeps changing.
			(StaticRefine::new(t), 200, small, sent, 40, 20, 1100), // A blinking caret: another round until the bytes are spent.
			(StaticRefine::opening(t), 40, small, sent, 40, 9, 500), // It ends the first picture's long round.
		] {
			let (mut id, mut seen, mut at, mut out) = (10, 9, Vec::new(), vec![(0, 10)]);
			send(&mut r, id, Some((t, large)), None, Some(20_000), t);
			for n in 1..3000 {
				let now = t + ms(n);
				if n % gap == 0 {
					id += 1;
					out.push((n, id));
					let (base, bytes) = if n == 120 { third } else { sent };
					let damage = if n == 1600 { large } else { damage };
					send(&mut r, id, Some((now, damage)), base, bytes, now);
				}
				if let Some(answer) = out.iter().rfind(|o| o.0 + 60 == n) {
					seen = answer.1;
				}
				if let Some(Command::Refine(_)) = r.on_timeout(seen, id, now) {
					id += 1;
					at.push(n);
					out.push((n + long, id)); // The next one waits for its turn on the link.
					send(&mut r, id, None, None, Some(20_000), now + ms(long));
				}
			}
			let first = at.iter().filter(|&&n| n < by).count();
			let next = at.iter().filter(|&&n| n > 1600).count();
			assert_eq!((first, at.len() - first), (passes, next), "{gap} {damage:?} {at:?}");
			assert_eq!(next > 0, damage == small, "{gap} {damage:?} {at:?}");
		}
	}

	#[test]
	fn on_a_fast_link_the_first_pass_follows_sooner_but_not_within_a_movement() {
		let t = Instant::now();
		// When the pictures of a second come, in screen refreshes of 16.7 ms, and the wait after the last one.
		for (each, quick, wait) in [
			(&[1][..], false, 40),
			(&[1], true, 21),
			(&[2], true, 45),             // A film with 30 pictures a second,
			(&[2, 3], true, 58),          // 24,
			(&[2, 2, 3], true, 58),       // 25,
			(&[1, 1, 1, 1, 2], true, 41), // and 50.
		] {
			let mut r = StaticRefine::new(t);
			r.quick = quick;
			let (mut at, mut id) = (0, 0);
			for n in 0..60 {
				// Captures come up to 2 ms late.
				let now = t + Duration::from_micros(16_667 * at + [0, 1_900, 700][n % 3]);
				// At the start it can't know yet.
				assert!(n < 8 || r.due > now, "{each:?} {n}: {:?} late", now - r.due);
				id += 1;
				send(&mut r, id, Some((now, Some(1_000_000))), None, Some(100_000), now);
				at += each[n % each.len()];
			}
			let found = (r.due - r.last_cap.unwrap()).as_millis() as i64;
			assert!((found - wait).abs() <= 4, "{each:?} {quick}: {found}");
			// A single picture after a pause.
			let now = t + Duration::from_secs(5);
			send(&mut r, id + 1, Some((now, Some(1_000_000))), None, Some(100_000), now);
			assert_eq!(r.due - now, Duration::from_millis(if quick { 20 } else { 40 }));
		}
	}

	#[test]
	fn a_round_ends_when_half_of_all_pictures_are_lost() {
		let (t, large, full) = (Instant::now(), Some(1_000_000), Some(20_000));
		for seed in 1..=50u64 {
			let mut noise = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
			let mut arrives = || {
				noise ^= noise << 13;
				noise ^= noise >> 7;
				noise ^= noise << 17;
				noise & 1 == 0
			};
			let mut r = StaticRefine::new(t);
			// `has` is the last picture the viewer could show. It reports at once when it can't show the one that arrives.
			let (mut id, mut has, mut passes, mut report) = (10, 9, 0, false);
			send(&mut r, id, Some((t, large)), None, full, t);
			if arrives() {
				has = id;
			}
			while let Some(at) = r.deadline(id - has) {
				let base = match r.on_timeout(has, id, at) {
					_ if std::mem::take(&mut report) => Some(has),
					Some(Command::Invalidate(..)) => Some(has),
					Some(_) => None,
					None => continue,
				};
				id += 1;
				send(&mut r, id, base.map(|_| (t, None)), base, full, at);
				if arrives() {
					if base.is_some() || has == id - 1 {
						(has, passes) = (id, passes + u32::from(base.is_none()));
					} else {
						report = true;
					}
				}
			}
			assert!(passes == 8 && id < 200, "seed {seed}: {passes} passes, {id} pictures");
		}
	}

	#[test]
	fn overlapping_holds_preserve_all_remaining_steps_without_moving_ack_deadlines() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let (mut r, mut p) = (StaticRefine::new(t), super::super::Priority::default());
		r.arm(Some(90_000), false, t);
		for i in [20, 170, 370] {
			p.receive(t + ms(i));
			p.until = Some(t + ms(i + 250));
			r.pause(p.pause(t + ms(i + 100)));
		}
		let handoff = t + ms(470);
		r.on_frame((false, true), (4_000, 9_000), true, None, (ms(0), ms(40)), (t, handoff));
		r.pause(p.pause(t + ms(620)));
		assert_eq!((r.stop_at, r.ack_due), (t + ms(1100), t + ms(590)));
		for i in 0..8 {
			let now = t + ms(620 + 50 * i);
			assert!(matches!(r.on_timeout(4, 4, now), Some(Command::Refine(_))));
			r.on_frame((true, false), (10_000, 9_000), true, None, (ms(0), ms(40)), (now, now));
		}
		assert_eq!((r.step, r.remaining), (0, Some(10_000)));
	}

	#[test]
	fn oversized_separates_the_fault_from_hard_pages_and_high_budgets() {
		// Faults at 3 and 5.5 Mbps, a new page at 3 Mbps, an idle bonus, motion at 20 Mbps.
		for (bytes, budget, bad) in [
			(162_000, 5_000, true),
			(82_000, 9_167, true),
			(31_000, 5_000, false),
			(39_000, 30_480, false),
			(90_000, 33_333, false),
		] {
			assert_eq!(super::oversized(bytes, budget), bad, "{bytes} of {budget}");
		}
	}

	#[test]
	fn a_thrown_frame_keeps_the_loss_it_answered() {
		for (answered, first) in [
			(None, Some(20)),
			(Some((10, 15)), Some(20)),
			(Some((10, 20)), Some(10)),
			(Some((10, 21)), None),
		] {
			assert_eq!(super::drop_from(answered, 20), first, "{answered:?}");
		}
	}

	#[test]
	fn a_decoder_finds_the_number_of_every_picture_in_reach() {
		// HEVC 8.3.1.
		let found = |last: i64, next: i64| match next % 256 - last % 256 {
			ahead if ahead <= -128 => last + ahead + 256,
			ahead if ahead > 128 => last + ahead - 256,
			ahead => last + ahead,
		};
		for last in 0..128 {
			for next in last + 1..last + 64 {
				assert!(super::in_reach(last as u64 + 1, next as u64));
				assert_eq!(found(2 * last, 2 * next), 2 * next);
			}
			assert!(!super::in_reach(last as u64 + 1, last as u64 + 64));
		}
		// Recorded after seven seconds without a link: 70 pictures ahead.
		assert_eq!(found(106, 246), -10);
		assert!(!super::in_reach(54, 123));
	}

	#[test]
	fn covered_by_skips_only_repeats_of_the_answered_loss() {
		// The loss from display order 10 was answered by the frame at 20.
		let answered = Some((10, 20));
		assert!(covered_by(answered, 10, 10));
		assert!(covered_by(answered, 12, 19));
		// The answer itself was lost.
		assert!(!covered_by(answered, 12, 20));
		// Loss from before the answered one.
		assert!(!covered_by(answered, 8, 9));
		assert!(!covered_by(None, 1, 2));
	}

	#[test]
	fn a_full_link_gets_more_of_its_smaller_passes() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		// How much longer a round may take at its start and later, its passes, and when it ends at the latest.
		for (start, later, passes, last) in [
			(1.0, 1.0, 8, 500),
			(2.4, 2.4, 20, 1200),
			(1.0, 2.4, 20, 1200),
			(2.4, 1.0, 8, 500),
			(1.0, 8.0, 64, 4000),
		] {
			let mut r = StaticRefine::new(t);
			r.stretch(start);
			let frame = |r: &mut StaticRefine, arm: bool| {
				r.on_frame((!arm, arm), (25_000, 30_000), true, None, (ms(0), ms(30)), (t, t))
			};
			frame(&mut r, true);
			r.stretch(later);
			let mut sent = 0;
			while r.step > 0 {
				frame(&mut r, false);
				sent += 1;
			}
			assert_eq!((sent, r.stop_at), (passes, t + ms(last)));
		}
	}

	#[test]
	fn static_refine_converges_yields_to_motion_polls_unacked_and_preserves_rfi() {
		let (mut t, ms) = (Instant::now(), Duration::from_millis);
		let mut r = StaticRefine::new(t);
		let timing = (Duration::ZERO, ms(30));
		for _ in 0..8 {
			r.on_frame((false, true), (12_000, 32_000), true, None, timing, (t, t));
			t += ms(16);
			assert!(r.on_timeout(10, 10, t).is_none());
		}
		t += REFINE_START;
		assert!(matches!(r.on_timeout(10, 10, t), Some(Command::Refine(_))));
		r.on_frame((true, false), (24_000, 32_000), true, None, (ms(20), ms(30)), (t, t));
		// Handover backlog (unacked > 3) polls in 16 ms steps rather than sleeping 120 ms ack_due.
		assert_eq!(r.deadline(4), Some(t + ms(20)));
		assert!(r.on_timeout(6, 10, t + ms(20)).is_none());
		assert_eq!(r.deadline(4), Some(t + ms(36)));
		assert!(matches!(r.on_timeout(10, 10, t + ms(36)), Some(Command::Refine(_))));
		// Static RFI preserves capture anchor and lets up to 2 post-recovery refines pipeline before ACK.
		let (cap, rec) = (t, (ms(10), ms(30)));
		let rfi = |r: &mut StaticRefine, a, id, dt| {
			r.on_frame((true, a), (20_000, 32_000), true, id, rec, (cap, cap + ms(dt)))
		};
		rfi(&mut r, true, Some(11), 250);
		assert_eq!(r.deadline(5), Some(cap + ms(260)));
		assert!(matches!(r.on_timeout(6, 11, cap + ms(260)), Some(Command::Refine(_))));
		rfi(&mut r, false, None, 280);
		assert!(matches!(r.on_timeout(6, 12, cap + ms(290)), Some(Command::Refine(_))));
		assert!(r.on_timeout(6, 13, cap + ms(310)).is_none());
		assert!(matches!(
			r.on_timeout(6, 13, cap + ms(405)),
			Some(Command::Invalidate(7, 13))
		));
		rfi(&mut r, true, Some(14), 420);
		assert!(r.on_timeout(14, 14, cap + ms(510)).is_none() && r.deadline(0).is_none());
		r.on_frame((false, true), (12_000, 32_000), true, None, timing, (t, t));
		r.on_frame((true, false), (REFINE_DONE_BYTES, 32_000), true, None, timing, (t, t));
		assert!(r.deadline(0).is_none());
		assert!(matches!(
			r.on_timeout(8, 12, t + ms(130)),
			Some(Command::Invalidate(9, 12))
		));
		// A failed readback already requested an IDR. Give it time to arrive.
		r.await_recovery(t + ms(500));
		assert!(r.on_timeout(12, 13, t + ms(500)).is_none());
		assert_eq!(r.deadline(1), Some(t + ms(620)));
	}

	#[test]
	fn refinement_yields_to_20_and_24_hz_then_resets_after_idle() {
		let ms = Duration::from_millis;
		for gaps in [[50, 50, 50, 50], [33, 50, 33, 50]] {
			let mut t = Instant::now();
			let mut r = StaticRefine::new(t);
			let capture = |r: &mut StaticRefine, t| {
				r.on_frame((false, true), (12_000, 32_000), true, None, (ms(0), ms(20)), (t, t))
			};
			capture(&mut r, t);
			for gap in gaps {
				t += ms(gap);
				capture(&mut r, t);
				assert!(r.deadline(0).unwrap() > t + ms(50));
			}
			assert!(matches!(r.on_timeout(1, 1, t + ms(75)), Some(Command::Refine(_))));
			t += ms(200);
			capture(&mut r, t);
			assert_eq!(r.deadline(0), Some(t + REFINE_START));
		}
	}

	#[test]
	fn convergence_scales_with_the_encoder_budget() {
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let mut r = StaticRefine::new(t);
		let timing = (ms(15), ms(20));
		r.on_frame((false, true), (2_000, 3_333), true, None, timing, (t, t));
		for (bytes, at, more) in [(3_300, 40, true), (833, 60, false)] {
			r.on_frame((true, false), (bytes, 3_333), true, None, timing, (t, t + ms(at)));
			assert_eq!(r.deadline(0).is_some(), more);
		}
	}
}
