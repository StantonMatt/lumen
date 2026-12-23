//! Native QUIC session listener. Authenticates each enrolled peer before any display access or input.
use std::io::{self, Error, ErrorKind};
use std::net::IpAddr;
use std::sync::{
	Arc,
	atomic::{AtomicU32, Ordering},
};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use lumen_protocol::{
	Listener, Request,
	media::{self, Feedback},
	tailnet,
};
use quinn::Connection;
use tokio::sync::watch;

#[cfg(target_os = "macos")]
use crate::host::{Config, ShutdownReason, Streams};
#[cfg(target_os = "linux")]
use crate::session::stream::audio;
use crate::session::{
	manager::{Activity, Desktop, SessionShutdownReason},
	stream::video,
};
#[cfg(target_os = "linux")]
use crate::{ShutdownReason, capture, config::Config, input::Injector};

#[cfg(target_os = "linux")]
pub fn serve(config: Arc<Config>, desktop: Desktop, shutdown: ShutdownManager<ShutdownReason>) -> Result<(), ()> {
	let dir = crate::config::state_dir()?;
	let bind: IpAddr = config
		.address
		.parse()
		.map_err(|_| tracing::error!("Invalid listen address '{}'", config.address))?;
	if !bind.is_unspecified() && (bind.is_loopback() || lumen_protocol::check_path(bind, bind).is_err()) {
		tracing::error!("Listen address '{}' is not a usable Tailscale address", config.address);
		return Err(());
	}
	let Ok(delay) = shutdown.delay_shutdown_token() else {
		return Err(());
	};
	tokio::spawn(async move {
		let _delay = delay;
		let mut reported = None;
		let mut retry = 1;
		// Plasma may finish login before Tailscale is ready.
		loop {
			let start = async {
				let local = if bind.is_unspecified() {
					let v6 = config.native_peer.is_some_and(|ip| ip.is_ipv6());
					tailnet::Network::read()
						.await
						.map_err(|e| ("Tailscale status", e))?
						.local
						.into_iter()
						.find(|ip| ip.is_ipv6() == v6)
						.ok_or(("Tailscale address", Error::from(ErrorKind::AddrNotAvailable)))?
				} else {
					bind
				};
				let server = crate::enrollment::serve(
					(local, tailnet::PORT).into(),
					config.native_peer,
					&dir,
					desktop.clone(),
					shutdown.clone(),
				)
				.map_err(|e| ("Native listener setup", e))?;
				Ok::<_, (&str, Error)>((local, server))
			};
			let server = tokio::select! {
				_ = shutdown.wait_shutdown_triggered() => return,
				result = start => result,
			};
			match server {
				Ok((_, (identity, mut listener, mut pins))) => {
					tracing::info!("lumen is ready. Streaming output {}.", config.output);
					reported = None;
					retry = 1;
					while let Some((grant, applied)) =
						sessions(&mut listener, &identity, &config, &desktop, &shutdown, &mut pins).await
					{
						let result = grant.apply(&mut listener, &identity, config.native_peer);
						if let Err(error) = &result {
							tracing::error!("Native pairing could not be enabled: {error}");
						}
						let _ = applied.send(result);
					}
				},
				Err((stage, error)) if reported != Some((stage, error.kind())) => {
					tracing::warn!("{stage} unavailable, retrying: {error}");
					reported = Some((stage, error.kind()));
				},
				Err(_) => {},
			}
			tokio::select! {
				_ = shutdown.wait_shutdown_triggered() => return,
				_ = tokio::time::sleep(Duration::from_secs(retry)) => {},
			}
			retry = (retry * 2).min(4);
		}
	});
	Ok(())
}

// Every grant update invalidates pending admission. Keep an unaffected stream alive.
pub(crate) async fn sessions(
	listener: &mut Listener,
	identity: &lumen_protocol::Identity,
	config: &Config,
	desktop: &Desktop,
	shutdown: &ShutdownManager<ShutdownReason>,
	pins: &mut tokio::sync::mpsc::Receiver<crate::grants::Update>,
) -> Option<crate::grants::Update> {
	let mut waiting = Box::pin(authorized(listener, None, desktop));
	let mut next = None;
	let mut drained = false;
	loop {
		let request = match next.take() {
			Some(request) => request,
			None => tokio::select! {
				biased;
				_ = shutdown.wait_shutdown_triggered() => return None,
				update = pins.recv() => return update,
				request = &mut waiting => request,
			},
		};
		waiting.set(authorized(listener, None, desktop));
		let _owner = match desktop.reserve(Activity::Streaming) {
			Ok(owner) => owner,
			Err(busy) => {
				request.busy(busy == Activity::Pairing);
				continue;
			},
		};
		let ip = request.address().ip();
		let node = request.node.clone();
		let pin = request.peer_certificate().clone();
		let connection = tokio::select! {
			biased;
			_ = shutdown.wait_shutdown_triggered() => return None,
			update = pins.recv() => return update,
			res = async {
				if std::mem::take(&mut drained) { verify(listener, &request).await?; }
				request.admit().await
			} => match res {
				Ok(connection) => connection,
				Err(_) => continue,
			},
		};
		waiting.set(authorized(listener, Some(ip), desktop));
		tracing::info!("Native session launched");
		let started = Instant::now();
		let telemetry = Arc::new(video::NativeTelemetry::default());
		let stop = ShutdownManager::new();
		let mut streams = Streams::default();
		let mut change = None;
		let mut message: &[u8] = b"session ended";
		let reason: u32 = {
			let stats = telemetry.clone();
			let media = stream(config, &connection, &stop, &mut streams, stats, &node);
			let rates = log_rates(&connection, &telemetry);
			tokio::pin!(media, rates);
			loop {
				break tokio::select! {
					biased;
					_ = shutdown.wait_shutdown_triggered() => 0,
					update = pins.recv() => {
						if let Some((grants, applied)) = update {
							if grants.devices.iter().any(|g| g.ip == ip && g.node == node && g.certificate == pin.as_ref()) {
								drop(waiting);
								let result = grants.apply(listener, identity, config.native_peer);
								waiting = Box::pin(authorized(listener, Some(ip), desktop));
								let _ = applied.send(result);
								continue;
							} else {
								change = Some((grants, applied));
							}
						}
						3
					},
					cause = stop.wait_shutdown_triggered() => {
						if cause == SessionShutdownReason::UserStopped {
							message = lumen_protocol::HOST_DISCONNECTED;
						}
						2
					},
					_ = connection.closed() => 0,
					// Keep this future across teardown if the old session ends mid-handshake.
					replacement = &mut waiting => {
						next = Some(replacement);
						4
					},
					_ = &mut rates, if tracing::enabled!(tracing::Level::DEBUG) => unreachable!(),
					result = &mut media => {
						if let Err(error) = result && connection.close_reason().is_none() {
							tracing::warn!("Native stream stopped: {error}");
						}
						2
					},
				};
			}
		};
		connection.close(reason.into(), message);
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		streams.stop();
		stop.wait_shutdown_complete().await;
		drained = true;
		log_summary(&connection, &telemetry, started.elapsed());
		tracing::info!("Native session stopped");
		if reason == 3 {
			return change;
		}
	}
}

async fn verify(listener: &Listener, request: &Request) -> io::Result<()> {
	if !request.node.is_empty() || (request.is_status() && !request.address().ip().is_loopback()) {
		let peer = tailnet::identify(listener.local_addr()?.ip(), request.address(), "udp").await?;
		if !request.node.is_empty() && peer.id != request.node {
			return Err(ErrorKind::PermissionDenied.into());
		}
	}
	Ok(())
}

async fn authorized(listener: &Listener, active: Option<IpAddr>, desktop: &Desktop) -> Request {
	let mut offers = lumen_protocol::Offers::new();
	loop {
		if let Ok(request) = listener.request().await
			&& verify(listener, &request).await.is_ok()
		{
			let busy = desktop.activity().map(|a| a == Activity::Pairing);
			if let Some(request) = request.resolve(active.filter(|_| busy == Some(false)), busy, &mut offers) {
				return request;
			}
		}
	}
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct Streams {
	video: Option<video::VideoStreamHandle>,
	audio: Option<audio::AudioStreamHandle>,
}

#[cfg(target_os = "linux")]
impl Streams {
	fn stop(self) {
		if let Some(video) = self.video {
			video.stop();
		}
		if let Some(audio) = self.audio {
			audio.stop();
		}
	}
}

#[cfg(target_os = "linux")]
const CURSOR_BURST: Duration = Duration::from_millis(300);

async fn stream(
	config: &Config,
	connection: &Connection,
	stop: &ShutdownManager<SessionShutdownReason>,
	streams: &mut Streams,
	telemetry: Arc<video::NativeTelemetry>,
	_node: &str,
) -> io::Result<()> {
	#[cfg(target_os = "linux")]
	let context = {
		let output = config.output.clone();
		let (width, height, hz) = tokio::task::spawn_blocking(move || capture::output_mode(&output))
			.await?
			.map_err(Error::other)?;
		let fps = hz.clamp(1, 60);
		let ceiling = config.native_bitrate.clamp(500_000, 100_000_000);
		let audio_bps = if config.audio { audio::NATIVE_WIRE_BPS } else { 0 };
		let budget = ceiling - audio_bps;
		let context = video::VideoStreamContext {
			width,
			height,
			fps,
			max_reference_frames: video::reference_frames(fps),
			configured_bitrate: budget,
			bitrate: budget * 80 / 100,
		};
		// Clipboard and cursor shapes are available only during interactive sessions.
		let flags = u8::from(config.audio) | if config.input { 2 | 4 | media::INPUT_LEASE } else { 0 };
		media::display(connection, width as u16, height as u16, flags | media::FEC).await?;
		context
	};
	#[cfg(target_os = "macos")]
	media::display(
		connection,
		config.width,
		config.height,
		1 | media::INPUT_LEASE | media::FEC,
	)
	.await?;
	let decoded = Arc::new(AtomicU32::new(0));
	let sent = Arc::new(AtomicU32::new(0));
	#[cfg(target_os = "linux")]
	let (cursor, shapes) = watch::channel(None);
	let destination = video::Native {
		#[cfg(target_os = "linux")]
		cursor: config.input.then_some(cursor),
		sent: sent.clone(),
		connection: connection.clone(),
		decoded: decoded.clone(),
		telemetry: telemetry.clone(),
		runtime: tokio::runtime::Handle::current(),
		audio: config.audio,
		datagram_capacity: connection.datagram_send_buffer_space(),
	};
	#[cfg(target_os = "linux")]
	let (video, mut injector) = {
		let video = video::start(config.output.clone(), context, destination, stop.clone())
			.map_err(|_| Error::other("failed to start video"))?;
		streams.video = Some(video.clone());
		if config.audio {
			streams.audio = audio::start(connection.clone(), stop.clone()).ok();
		}
		let injector = if config.input {
			let output = config.output.clone();
			Some(
				tokio::task::spawn_blocking(move || Injector::new(&output))
					.await?
					.map_err(Error::other)?,
			)
		} else {
			None
		};
		(video, injector)
	};
	#[cfg(target_os = "macos")]
	let (video, mut injector) = streams.start(config, _node, destination, stop)?;
	let (applied, copies) = watch::channel(0);
	#[cfg(target_os = "linux")]
	let (pointers, clipboard, extras) = (
		send_cursors(connection, shapes),
		lumen_protocol::clipboard::wayland::host(connection, applied),
		config.input,
	);
	#[cfg(target_os = "macos")]
	let (pointers, clipboard, extras) = {
		drop(applied);
		(
			std::future::pending::<()>(),
			std::future::pending::<io::Result<()>>(),
			false,
		)
	};
	tokio::pin!(pointers, clipboard);
	let mut sync_pointer = extras;
	let mut sync_text = extras;
	let mut pointer = Pointer::default();
	let mut floor = (Instant::now(), i32::MAX, i32::MAX);
	let mut last_path = (Instant::now(), 0, u32::MAX);
	let mut quality = (Instant::now(), connection.stats().path);
	let mut input = std::pin::pin!(read_input(connection, None, &copies));
	let mut leased = false;
	let mut renewed = Instant::now();
	let expiry = Duration::from_millis(300);
	loop {
		tokio::select! {
			_ = &mut pointers, if sync_pointer => sync_pointer = false,
			// Don't inspect new selections until the client has decoded a fresh picture.
			result = &mut clipboard, if sync_text && decoded.load(Ordering::Relaxed) != 0 => {
				sync_text = false;
				if let Err(error) = result && connection.close_reason().is_none() {
					tracing::warn!("Clipboard unavailable: {error}");
				}
			},
			_ = tokio::time::sleep_until((renewed + expiry).into()), if leased => {
				if let Some(handler) = &mut injector {
					handler.native(5, 0, 0, 0);
				}
				leased = false;
			},
			result = &mut input => {
				let (stream, record) = result?;
				let _event = (record[4] != 0).then(|| telemetry.input());
				input.set(read_input(connection, Some(stream), &copies));
				if let Some(handler) = &mut injector {
					let seq = u32::from_be_bytes(record[..4].try_into().unwrap());
					let arg = |i: usize| u16::from_be_bytes([record[i], record[i + 1]]);
					if record[4] == 4 {
						handler.native(1, arg(10), arg(12), 0);
						handler.native(4, arg(6), arg(8), 0);
					} else {
						handler.native(record[4], arg(6), arg(8), arg(10));
					}
					leased = record[5] != 0 && handler.holding();
					renewed = Instant::now();
					if matches!(record[4], 2 | 4 | 5) && let Some((x, y)) = pointer.barrier(seq) {
						handler.native(1, x, y, 0);
					}
				}
			},
			packet = connection.read_datagram() => {
				let packet = packet?;
				if leased && packet.as_ref() == media::HELD {
					renewed = Instant::now();
				} else if let Some(report) = Feedback::parse(&packet) {
					if report.latest > sent.load(Ordering::Relaxed) || report.decoded > report.latest {
						continue;
					}
					decoded.fetch_max(report.decoded, Ordering::Relaxed);
					// Compare arrival offsets across two sliding 30s halves so rollover never pins a spike.
					if floor.0.elapsed() > Duration::from_secs(30) {
						floor = (Instant::now(), floor.2.min(report.delay_ms), report.delay_ms);
					} else {
						floor.2 = floor.2.min(report.delay_ms);
					}
					floor.1 = floor.1.min(report.delay_ms);
					let queue = report.delay_ms.saturating_sub(floor.1) as u32;
					let rtt = connection.rtt().as_millis() as u32;
					if queue.max(last_path.2) >= 10 || rtt != last_path.1 || last_path.0.elapsed() >= Duration::from_millis(100) {
						last_path = (Instant::now(), rtt, queue);
						video.report_path(rtt, queue, report.fec);
					}
					if report.lost > 0 && report.lost <= report.latest {
						video.invalidate_reference_frames(report.lost, report.latest);
					}
				} else if packet[..] == [media::QUALITY] && quality.0.elapsed() >= Duration::from_millis(500) {
					let path = connection.stats().path;
					let sent = path.sent_packets.saturating_sub(quality.1.sent_packets);
					let lost = path.lost_packets.saturating_sub(quality.1.lost_packets);
					quality = (Instant::now(), path);
					media::report_quality(connection, sent, lost).await;
				} else if packet.len() == 13 && packet[0] == 0x90 && let Some(handler) = &mut injector {
					let seq = u32::from_be_bytes(packet[1..5].try_into().unwrap());
					let x = u16::from_be_bytes([packet[5], packet[6]]);
					let y = u16::from_be_bytes([packet[7], packet[8]]);
					let required = u32::from_be_bytes(packet[9..].try_into().unwrap());
					if pointer.motion(seq, required, x, y) {
						let _drag = handler.dragging().then(|| telemetry.input());
						handler.native(1, x, y, 0);
					}
				}
			}
		}
	}
}

async fn log_rates(connection: &Connection, t: &video::NativeTelemetry) {
	let mut timer = tokio::time::interval(Duration::from_secs(1));
	timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	timer.reset();
	let (mut last, mut prev, mut counts) = (Instant::now(), connection.stats(), [0; 8]);
	loop {
		timer.tick().await;
		let (now, stats, frames) = (Instant::now(), connection.stats(), t.counts());
		let seconds = now.duration_since(last).as_secs_f64().max(0.001);
		let [cap, coal, enc, sent, idr, inv, timeouts, bytes] = std::array::from_fn(|i| frames[i] - counts[i]);
		let sent_kbps = ((stats.udp_tx.bytes - prev.udp_tx.bytes) as f64 * 0.008 / seconds).round() as u64;
		let path = stats.path;
		let lost = path.lost_packets.saturating_sub(prev.path.lost_packets);
		let cong = path.congestion_events.saturating_sub(prev.path.congestion_events);
		(last, prev, counts) = (now, stats, frames);

		let target = t.target.load(Ordering::Relaxed) / 1000;
		let encoder = t.encoder.load(Ordering::Relaxed) / 1000;
		let estimate = if sent > 0 {
			t.estimated_video.load(Ordering::Relaxed) / 1000
		} else {
			0
		};
		let queue = t.queue_ms.load(Ordering::Relaxed);
		let avg_kb = bytes as f64 / enc.max(1) as f64 / 1024.0;
		tracing::debug!(
			"Native 1s: target_kbps={target} enc_kbps={encoder} sent_kbps={sent_kbps} est_video_kbps={estimate} \
             cwnd_kb={} rtt_ms={} min_rtt_ms={} qdelay_ms={queue} lost_pkts={lost} cong={cong} \
             cap={cap} enc={enc} sent={sent} coal={coal} idr={idr} inv={inv} timeouts={timeouts} avg_kb={avg_kb:.1}",
			path.cwnd / 1024,
			path.rtt.as_millis(),
			path.min_rtt.as_millis()
		);
	}
}

fn log_summary(connection: &Connection, t: &video::NativeTelemetry, elapsed: Duration) {
	let seconds = elapsed.as_secs_f64().max(0.001);
	let [cap, coal, enc, sent, idr, inv, timeouts, _] = t.counts();
	let stats = connection.stats();
	let path = stats.path;
	let avg = (stats.udp_tx.bytes as f64 * 0.008 / seconds).round() as u64;
	let peak = t.peak_target.load(Ordering::Relaxed) / 1000;
	tracing::info!(
		"Native session summary: duration_s={seconds:.1} cap={cap} enc={enc} sent={sent} coal={coal} idr={idr} \
         inv={inv} timeouts={timeouts} avg_sent_kbps={avg} peak_target_kbps={peak} rtt_ms={} min_rtt_ms={} \
         lost_pkts={} sent_pkts={} cong={}",
		path.rtt.as_millis(),
		path.min_rtt.as_millis(),
		path.lost_packets,
		path.sent_packets,
		path.congestion_events
	);
}

#[cfg(target_os = "linux")]
fn cursor_pace_wake(next_at: Instant, now: Instant) -> Option<Instant> {
	next_at.checked_sub(CURSOR_BURST).filter(|&wake| wake > now)
}

#[cfg(target_os = "linux")]
async fn send_cursors(conn: &Connection, mut shapes: watch::Receiver<Option<capture::Cursor>>) -> io::Result<()> {
	let mut output = conn.open_uni().await?;
	let _ = output.set_priority(-1);
	let mut next_at = Instant::now();
	let mut header = [0u8; 12];
	while shapes.changed().await.is_ok() {
		// Allow a short burst of distinct shapes with no wait, while pacing sustained animation.
		if let Some(wake) = cursor_pace_wake(next_at, Instant::now()) {
			let _ = tokio::time::timeout_at(wake.into(), shapes.wait_for(Option::is_none)).await;
		}
		let current = shapes.borrow_and_update().clone();
		if let Some(cursor) = current {
			header[..4].copy_from_slice(&(8 + cursor.rgba.len() as u32).to_be_bytes());
			header[4..6].copy_from_slice(&cursor.width.to_be_bytes());
			header[6..8].copy_from_slice(&cursor.height.to_be_bytes());
			header[8..10].copy_from_slice(&cursor.hotspot_x.to_be_bytes());
			header[10..12].copy_from_slice(&cursor.hotspot_y.to_be_bytes());
			output.write_all(&header).await?;
			output.write_all(&cursor.rgba).await?;
			// Aim for 64 kB/s sustained animation (1-10 Hz); CURSOR_BURST covers discrete transitions.
			let cost = Duration::from_millis((cursor.rgba.len() as u64 / 64).clamp(100, 1000));
			next_at = next_at.max(Instant::now()) + cost;
		} else {
			output.write_all(&0u32.to_be_bytes()).await?;
			next_at = Instant::now();
		}
	}
	Ok(())
}

// Keep a partially read record across datagrams. Deliver each transition before reading FIN.
async fn read_input(
	connection: &Connection,
	stream: Option<quinn::RecvStream>,
	copies: &watch::Receiver<u16>,
) -> io::Result<(quinn::RecvStream, [u8; 14])> {
	let mut stream = match stream {
		Some(stream) => stream,
		None => {
			let mut stream = connection.accept_uni().await?;
			let mut kind = [0];
			stream.read_exact(&mut kind).await.map_err(Error::other)?;
			if kind != [b'I'] {
				return Err(ErrorKind::InvalidData.into());
			}
			stream
		},
	};
	let mut record = [0; 14];
	stream.read_exact(&mut record[..12]).await.map_err(Error::other)?;
	if record[4] == 4 {
		stream.read_exact(&mut record[12..]).await.map_err(Error::other)?;
	}
	if record[5] > 1 || !(2..=6).contains(&record[4]) {
		return Err(ErrorKind::InvalidData.into());
	}
	if record[4] == 6 && record[6..8] == 47u16.to_be_bytes() {
		let required = u16::from_be_bytes([record[10], record[11]]);
		if !ready_to_paste(copies.clone(), required).await {
			record[4] = 0; // Skip a stale paste, never substitute an older clipboard.
		}
		record[10..12].fill(0);
	}
	Ok((stream, record))
}

async fn ready_to_paste(mut copies: watch::Receiver<u16>, required: u16) -> bool {
	let applied = copies.wait_for(|count| count.wrapping_sub(required) as i16 >= 0);
	matches!(tokio::time::timeout(Duration::from_secs(2), applied).await, Ok(Ok(n)) if *n == required)
}

// A move can arrive before the reliable click or scroll it follows. Hold
// only the newest one and never turn a click into a drag by applying it early.
#[derive(Default)]
struct Pointer {
	latest: u32,
	applied: u32,
	pending: Option<(u32, u16, u16)>,
}

impl Pointer {
	fn motion(&mut self, seq: u32, required: u32, x: u16, y: u16) -> bool {
		if seq.wrapping_sub(self.latest) as i32 <= 0 {
			return false;
		}
		self.latest = seq;
		self.pending = (required != self.applied).then_some((required, x, y));
		self.pending.is_none()
	}

	fn barrier(&mut self, seq: u32) -> Option<(u16, u16)> {
		self.applied = seq;
		if seq.wrapping_sub(self.latest) as i32 > 0 {
			self.latest = seq;
			self.pending = None;
		}
		self.pending.take_if(|p| p.0 == seq).map(|(_, x, y)| (x, y))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use lumen_protocol::{connect, pair::generate_identity, status};

	#[tokio::test]
	async fn a_status_check_never_reaches_admission_or_replaces_the_session() {
		let (host, client) = (generate_identity().unwrap(), generate_identity().unwrap());
		let ip = IpAddr::from([127, 0, 0, 1]);
		let listener = Listener::bind((ip, 0).into(), &host, ip, client.certificate.clone()).unwrap();
		let addr = listener.local_addr().unwrap();
		let desktop = Desktop::default();
		let mut waiting = std::pin::pin!(authorized(&listener, None, &desktop));
		for (activity, expected) in [
			(Some(Activity::Streaming), Some(ErrorKind::ResourceBusy)),
			(Some(Activity::Pairing), Some(ErrorKind::WouldBlock)),
			(None, None),
		] {
			let _held = activity.map(|a| desktop.reserve(a).unwrap());
			let answer = tokio::select! {
				_ = &mut waiting => panic!("a status check reached admission"),
				answer = status(ip, &client, addr, &host.certificate) => answer,
			};
			assert_eq!(answer.err().map(|e| e.kind()), expected);
		}
		let (admitted, session) = tokio::join!(
			async { waiting.await.admit().await },
			connect(ip, &client, addr, &host.certificate)
		);
		assert!(admitted.is_ok() && session.is_ok());
	}

	#[tokio::test]
	async fn paste_waits_for_its_own_selection() {
		let (applied, copies) = watch::channel(u16::MAX);
		let mut pending = std::pin::pin!(ready_to_paste(copies.clone(), 0));
		tokio::select! {
			biased;
			_ = &mut pending => panic!("paste passed the pending copy"),
			_ = std::future::ready(()) => {}
		}
		applied.send(0).unwrap();
		assert!(pending.await);
		assert!(!ready_to_paste(copies.clone(), u16::MAX).await);
		drop(applied);
		assert!(!ready_to_paste(copies, 1).await);
	}

	#[test]
	fn motion_waits_for_the_button_transition_it_follows() {
		let mut cursor = Pointer::default();
		assert!(cursor.motion(1, 0, 1, 1));
		assert!(!cursor.motion(9, 8, 1, 2));
		assert_eq!(cursor.barrier(7), None);
		assert!(!cursor.motion(6, 0, 0, 0));
		assert_eq!(cursor.barrier(8), Some((1, 2)));
		assert!(cursor.motion(10, 8, 3, 4));
		assert_eq!(cursor.barrier(12), None);
		assert!(!cursor.motion(11, 8, 0, 0));
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn cursor_burst_allows_discrete_changes_then_paces_sustained_animation() {
		let t0 = Instant::now();
		let cost = Duration::from_millis(144); // 48x48 RGBA at 64 kB/s
		let mut next_at = t0;
		// Three rapid discrete shape changes (30 ms apart) fire with zero delay.
		for i in 0..3u64 {
			let now = t0 + Duration::from_millis(i * 30);
			assert_eq!(cursor_pace_wake(next_at, now), None);
			next_at = next_at.max(now) + cost;
		}
		// Fourth rapid change exhausts burst and paces to preserve sustained 64 kB/s cap.
		let fourth = t0 + Duration::from_millis(90);
		let wake = cursor_pace_wake(next_at, fourth).expect("should pace after burst");
		assert_eq!(wake.duration_since(fourth), Duration::from_millis(42));
	}
}
