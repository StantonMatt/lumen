//! A native session holds the same desktop reservation as Moonlight. The listener
//! authenticates a single enrolled peer before any display access or input.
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
	tailnet::{self, PORT},
};
use quinn::Connection;
use tokio::sync::watch;

use crate::session::{
	manager::{Activity, Desktop, SessionShutdownReason},
	stream::{audio, video},
};
use crate::{ShutdownReason, capture, config::Config, input::Injector};

pub fn serve(config: Arc<Config>, desktop: Desktop, shutdown: ShutdownManager<ShutdownReason>) {
	let Ok(delay) = shutdown.delay_shutdown_token() else {
		return;
	};
	tokio::spawn(async move {
		let _delay = delay;
		let Ok(dir) = crate::config::state_dir() else { return };
		let Ok(bind) = config.address.parse::<IpAddr>() else {
			return;
		};
		if !bind.is_unspecified() && (bind.is_loopback() || lumen_protocol::check_path(bind, bind).is_err()) {
			return;
		}
		if [
			config.port,
			config.https_port(),
			config.rtsp_port(),
			config.video_port(),
			config.control_port(),
			config.audio_port(),
		]
		.contains(&PORT)
		{
			tracing::warn!("Native service disabled because Moonlight uses port {PORT}");
			return;
		}
		let mut reported = false;
		// Plasma may finish login before Tailscale is ready. Don't block Moonlight.
		loop {
			let start = async {
				let local = if bind.is_unspecified() {
					let v6 = config.native_peer.is_some_and(|ip| ip.is_ipv6());
					tailnet::Network::read()
						.await?
						.local
						.into_iter()
						.find(|ip| ip.is_ipv6() == v6)
						.ok_or(ErrorKind::AddrNotAvailable)?
				} else {
					bind
				};
				let server = crate::enrollment::serve(
					(local, PORT).into(),
					config.native_peer,
					&dir,
					desktop.clone(),
					shutdown.clone(),
				)?;
				Ok::<_, Error>((local, server))
			};
			let server = tokio::select! {
				_ = shutdown.wait_shutdown_triggered() => return,
				result = start => result,
			};
			match server {
				Ok((local, (identity, mut listener, mut node, mut pins))) => {
					reported = false;
					while let Some((grant, applied)) =
						sessions(&listener, node.as_deref(), &config, &desktop, &shutdown, &mut pins).await
					{
						node = grant.as_ref().map(|g| g.node.clone());
						let peer = grant.as_ref().map_or(local, |g| g.ip);
						let result = listener.set_pin(&identity, peer, grant.map(|g| g.certificate.into()));
						if let Err(error) = &result {
							tracing::error!("Native pairing could not be enabled: {error}");
						}
						let _ = applied.send(result);
					}
				},
				Err(error) if !reported => {
					tracing::warn!("Native listener unavailable, retrying: {error}");
					reported = true;
				},
				Err(_) => {},
			}
			tokio::select! {
				_ = shutdown.wait_shutdown_triggered() => return,
				_ = tokio::time::sleep(Duration::from_secs(5)) => {},
			}
		}
	});
}

// A new pin cancels pending admission and drains the old stream before the
// listener accepts the new peer.
async fn sessions(
	listener: &Listener,
	node: Option<&str>,
	config: &Config,
	desktop: &Desktop,
	shutdown: &ShutdownManager<ShutdownReason>,
	pins: &mut tokio::sync::mpsc::Receiver<crate::enrollment::Update>,
) -> Option<crate::enrollment::Update> {
	let mut waiting = std::pin::pin!(authorized(listener, node));
	let mut next = None;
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
		waiting.set(authorized(listener, node));
		let _owner = match desktop.reserve(Activity::Streaming) {
			Ok(owner) => owner,
			Err(busy) => {
				request.busy(busy == Activity::Pairing);
				continue;
			},
		};
		let connection = tokio::select! {
			biased;
			_ = shutdown.wait_shutdown_triggered() => return None,
			update = pins.recv() => return update,
			res = request.admit() => match res {
				Ok(connection) => connection,
				Err(_) => continue,
			},
		};
		tracing::info!("Native session launched");
		let stop = ShutdownManager::new();
		let mut video_handle = None;
		let mut audio_handle = None;
		let mut change = None;
		let reason: u32 = tokio::select! {
			biased;
			_ = shutdown.wait_shutdown_triggered() => 0,
			update = pins.recv() => { change = update; 3 },
			_ = stop.wait_shutdown_triggered() => 2,
			// Keep this future across teardown if the old session ends mid-handshake.
			replacement = &mut waiting => {
				next = Some(replacement);
				4
			},
			// Quinn can still yield buffered input after peer closure.
			_ = connection.closed() => 0,
			result = stream(config, &connection, &stop, &mut video_handle, &mut audio_handle) => {
				if let Err(error) = result && connection.close_reason().is_none() {
					tracing::warn!("Native stream stopped: {error}");
				}
				2
			},
		};
		connection.close(reason.into(), b"session ended");
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		if let Some(video) = video_handle {
			video.stop();
		}
		if let Some(audio) = audio_handle {
			audio.stop();
		}
		stop.wait_shutdown_complete().await;
		tracing::info!("Native session stopped");
		if reason == 3 {
			return change;
		}
	}
}

async fn authorized<'a>(listener: &'a Listener, node: Option<&str>) -> Request<'a> {
	loop {
		if let Ok(request) = listener.request().await {
			if let Some(id) = node {
				let Ok(local) = listener.local_addr() else { continue };
				let Ok(peer) = tailnet::identify(local.ip(), request.address(), "udp").await else {
					continue;
				};
				if peer.id != id {
					continue;
				}
			}
			return request;
		}
	}
}

async fn stream(
	config: &Config,
	connection: &Connection,
	stop: &ShutdownManager<SessionShutdownReason>,
	video_handle: &mut Option<video::VideoStreamHandle>,
	audio_handle: &mut Option<audio::AudioStreamHandle>,
) -> io::Result<()> {
	let output = config.output.clone();
	let (width, height, hz) = tokio::task::spawn_blocking(move || capture::output_mode(&output))
		.await?
		.map_err(Error::other)?;
	let fps = hz.clamp(1, 60);
	let ceiling = config.native_bitrate.clamp(500_000, 100_000_000);
	let budget = ceiling - if config.audio { audio::BITRATE + 72_000 } else { 0 };
	let context = video::VideoStreamContext {
		width,
		height,
		fps,
		max_reference_frames: crate::rtsp::reference_frames(0, fps),
		configured_bitrate: budget,
		bitrate: budget * 80 / 100,
		video_format: video::VideoFormat::Hevc,
		..Default::default()
	};
	// Clipboard and cursor shapes are available only during interactive sessions.
	let flags = u8::from(config.audio) | if config.input { 2 | 4 } else { 0 };
	media::display(connection, width as u16, height as u16, flags).await?;
	let decoded = Arc::new(AtomicU32::new(0));
	let sent = Arc::new(AtomicU32::new(0));
	let (cursor, shapes) = watch::channel(None);
	let destination = video::Native {
		cursor: config.input.then_some(cursor),
		sent: sent.clone(),
		connection: connection.clone(),
		decoded: decoded.clone(),
		runtime: tokio::runtime::Handle::current(),
	};
	let video = video::start(
		config.output.clone(),
		context,
		video::Destination::Native(destination),
		stop.clone(),
	)
	.map_err(|_| Error::other("failed to start video"))?;
	*video_handle = Some(video.clone());
	if config.audio {
		*audio_handle = audio::start_native(connection.clone(), stop.clone()).ok();
	}
	let mut injector = if config.input {
		let output = config.output.clone();
		Some(
			tokio::task::spawn_blocking(move || Injector::new_native(&output))
				.await?
				.map_err(Error::other)?,
		)
	} else {
		None
	};
	let mut pointers = std::pin::pin!(send_cursors(connection, shapes));
	let mut sync_pointer = config.input;
	let (applied, copies) = watch::channel(0);
	let mut clipboard = std::pin::pin!(crate::clipboard::sync(connection, applied));
	let mut sync_text = config.input;
	let mut pointer = Pointer::default();
	let mut floor = (Instant::now(), i32::MAX);
	let mut last_path = (Instant::now(), 0, u32::MAX);
	let mut input = std::pin::pin!(read_input(connection, None, &copies));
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
			result = &mut input => {
				let (stream, record) = result?;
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
					if matches!(record[4], 2 | 4 | 5) && let Some((x, y)) = pointer.barrier(seq) {
						handler.native(1, x, y, 0);
					}
				}
			},
			packet = connection.read_datagram() => {
				let packet = packet?;
				if let Some(report) = Feedback::parse(&packet) {
					if report.latest > sent.load(Ordering::Relaxed) || report.decoded > report.latest {
						continue;
					}
					decoded.fetch_max(report.decoded, Ordering::Relaxed);
					// Compare arrival offsets only within a short window. Clock offsets and routes can change.
					if floor.0.elapsed() > Duration::from_secs(30) {
						floor = (Instant::now(), report.delay_ms);
					}
					floor.1 = floor.1.min(report.delay_ms);
					let queue = report.delay_ms.saturating_sub(floor.1) as u32;
					let rtt = connection.rtt().as_millis() as u32;
					if queue.max(last_path.2) >= 10 || rtt != last_path.1 || last_path.0.elapsed() >= Duration::from_millis(100) {
						last_path = (Instant::now(), rtt, queue);
						video.report_path(rtt, queue);
					}
					if report.lost > 0 && report.lost <= report.latest {
						video.invalidate_reference_frames(report.lost, report.latest);
					}
				} else if packet.len() == 13 && packet[0] == 0x90 && let Some(handler) = &mut injector {
					let seq = u32::from_be_bytes(packet[1..5].try_into().unwrap());
					let x = u16::from_be_bytes([packet[5], packet[6]]);
					let y = u16::from_be_bytes([packet[7], packet[8]]);
					let required = u32::from_be_bytes(packet[9..].try_into().unwrap());
					if pointer.motion(seq, required, x, y) {
						handler.native(1, x, y, 0);
					}
				}
			}
		}
	}
}

async fn send_cursors(conn: &Connection, mut shapes: watch::Receiver<Option<capture::Cursor>>) -> io::Result<()> {
	use tokio::io::AsyncWriteExt;
	let mut output = conn.open_uni().await?;
	let _ = output.set_priority(-1);
	let mut next_at = Instant::now();
	while shapes.changed().await.is_ok() {
		// Coalesce animated bitmaps, but never wait to restore the local arrow.
		if next_at > Instant::now() {
			let _ = tokio::time::timeout_at(next_at.into(), shapes.wait_for(Option::is_none)).await;
		}
		let current = shapes.borrow_and_update().clone();
		if let Some(cursor) = current {
			output.write_u32(8 + cursor.rgba.len() as u32).await?;
			for field in [cursor.width, cursor.height, cursor.hotspot_x, cursor.hotspot_y] {
				output.write_u16(field).await?;
			}
			output.write_all(&cursor.rgba).await?;
			// Aim for 64 kB/s of animation, between one and ten updates a second.
			next_at = Instant::now() + Duration::from_millis((cursor.rgba.len() as u64 / 64).clamp(100, 1000));
		} else {
			output.write_u32(0).await?;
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
	if record[5] != 0 || !(2..=6).contains(&record[4]) {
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
}
