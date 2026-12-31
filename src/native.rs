//! Native QUIC session listener. Authenticates each enrolled peer before any display access or input.
use std::collections::VecDeque;
use std::io::{self, Error, ErrorKind};
use std::net::IpAddr;
use std::sync::{
	Arc,
	atomic::{AtomicU32, Ordering},
};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
#[cfg(not(target_os = "android"))]
use lumen_protocol::way;
use lumen_protocol::{
	HOST_DISCONNECTED, Listener, Request,
	clipboard::{Order, Step},
	features,
	media::{self, Feedback},
	tailnet,
};
use quinn::Connection;
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};
#[cfg(target_os = "linux")]
use {
	crate::{ShutdownReason, capture, config::Config, follow, input::Injector, session::stream::audio, tray},
	lumen_protocol::{clipboard::wayland, text},
	tokio::sync::oneshot,
};
#[cfg(not(target_os = "android"))]
use {
	futures_util::{StreamExt, stream::FuturesUnordered},
	lumen_protocol::{apps, part},
};

#[cfg(not(target_os = "linux"))]
use crate::host::{Config, Injector, Media, ShutdownReason, Streams, follow};
use crate::session::{
	manager::{Activity, Desktop, SessionShutdownReason},
	stream::video,
};

/// Poll once: a full shared queue costs this packet, never queued video or capture time.
/// With audio on, video leaves it a 1200-byte reserve, so this only happens when Quinn cannot send at all.
pub(crate) fn try_send(connection: &Connection, packet: Vec<u8>) -> Result<bool, quinn::SendDatagramError> {
	let send = std::pin::pin!(connection.send_datagram_wait(packet.into()));
	match send.poll(&mut Context::from_waker(Waker::noop())) {
		Poll::Ready(sent) => sent.map(|()| true),
		Poll::Pending => Ok(false),
	}
}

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
	let mut desktop = desktop;
	desktop.screen = config.output.as_str().into();
	tokio::spawn(async move {
		let _delay = delay;
		let mut reported = None;
		let mut retry = 1;
		let mut lending = Lending::default();
		let list = dir.join("native/paired.toml");
		let mut asked = false;
		// Plasma may finish login before Tailscale is ready.
		loop {
			if !asked {
				match crate::window::is_off(&list) {
					Ok(off) => drop(desktop.shared.send_replace(!off)),
					Err(error) => {
						tracing::warn!("Nobody can say whether this desktop is shared: {error}");
						tokio::select! {
							_ = shutdown.wait_shutdown_triggered() => return,
							_ = tokio::time::sleep(Duration::from_secs(5)) => continue,
						}
					},
				}
				asked = true;
			}
			if !*desktop.shared.borrow() {
				tracing::info!("This desktop isn't shared");
				let closed = tokio::select! {
					_ = shutdown.wait_shutdown_triggered() => return,
					closed = crate::window::closed(&list, &desktop) => closed,
				};
				if let Err(error) = closed {
					tracing::warn!("Lumen's window can't be answered: {error}");
					tokio::time::sleep(Duration::from_secs(5)).await;
				}
				continue;
			}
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
					while let Some((grant, applied)) = sessions(
						&mut listener,
						&identity,
						&config,
						&desktop,
						&shutdown,
						&mut pins,
						&mut lending,
					)
					.await
					{
						let result = grant.apply(&mut listener, &identity, config.native_peer);
						// The removed device may be the one we got ready for. Others ask again within seconds.
						crate::gpu::cool();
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
			if !*desktop.shared.borrow() {
				continue;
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
	lending: &mut Lending,
) -> Option<crate::grants::Update> {
	let mut waiting = Box::pin(authorized(listener, None, desktop));
	let mut next = None;
	let mut ended = None;
	// Outlives a session, so windows stay while a lost viewer reconnects.
	let mut windows: Option<(IpAddr, follow::Follow)> = None;
	let mut windows_until = Instant::now();
	// A viewer that was out of reach when somebody pressed Disconnect, and how many packets it had sent.
	let mut unaware: Option<(Connection, u64, Instant)> = None;
	#[cfg(target_os = "linux")]
	let mut last: Option<(IpAddr, String)> = None;
	loop {
		// Who had it until somebody else took it.
		#[cfg(target_os = "linux")]
		let before = last.take().filter(|_| next.is_some());
		let (request, checked, _name) = match next.take() {
			Some(request) => request,
			None => tokio::select! {
				biased;
				_ = shutdown.wait_shutdown_triggered() => return None,
				update = pins.recv() => return update,
				request = &mut waiting => request,
				_ = tokio::time::sleep_until(windows_until.into()), if windows.is_some() => {
					windows = None;
					continue;
				},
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
		// It doesn't know unless more packets came since, because Quinn answers those with the close.
		if let Some((old, heard, at)) = unaware.take_if(|(old, ..)| old.remote_address().ip() == ip)
			&& old.stats().udp_rx.datagrams == heard
			&& at.elapsed() < RETRIES
		{
			request.dismiss();
			continue;
		}
		let node = request.node.clone();
		let pin = request.peer_certificate().clone();
		let connection = tokio::select! {
			biased;
			_ = shutdown.wait_shutdown_triggered() => return None,
			update = pins.recv() => return update,
			res = async {
				// Ending the last session takes a while. Check a viewer that waited for it again.
				if ended.is_some_and(|at| checked < at) { verify(listener, &request).await?; }
				request.admit().await
			} => match res {
				Ok(connection) => connection,
				Err(_) => continue,
			},
		};
		waiting.set(authorized(listener, Some(ip), desktop));
		let started = Instant::now();
		tracing::info!("Native session launched");
		#[cfg(target_os = "linux")]
		if let Ok(dir) = crate::config::state_dir() {
			let (node, name) = (node.clone(), _name.clone());
			tokio::task::spawn_blocking(move || crate::window::remember(&dir.join("native/paired.toml"), &node, &name));
		}
		// Another device doesn't get the windows of the one before.
		windows = windows.filter(|(device, _)| *device == ip);
		#[cfg(target_os = "linux")]
		if config.input {
			let (_, windows) = windows.get_or_insert_with(|| (ip, follow::Follow::new(config.output.clone())));
			windows.record(5, 0, 0, 0);
		}
		#[cfg(target_os = "macos")]
		if config.shape().2 {
			windows.get_or_insert_with(|| (ip, config.windows()));
		} else {
			windows = None;
		}
		let telemetry = Arc::new(video::NativeTelemetry::default());
		let stop = ShutdownManager::new();
		let mut streams = Streams::default();
		let mut change = None;
		let mut message: &[u8] = b"session ended";
		let reason: u32 = {
			#[cfg(target_os = "linux")]
			let _shown = desktop.show(&_name); // In Lumen's own window as long as in the tray.
			#[cfg(target_os = "linux")]
			let disconnect = async {
				let before = before.filter(|(device, _)| *device != ip).map(|(_, name)| name);
				tokio::select! {
					() = tray::show(_name.clone()) => {},
					() = desktop.ending.notified() => {},
					() = crate::notice::taken_over(&_name, before) => {},
				}
			};
			// Disconnect in the app's menu. It ends the media too, so this must be looked at before `stop`.
			#[cfg(not(target_os = "linux"))]
			let disconnect = async {
				if stop.wait_shutdown_triggered().await != SessionShutdownReason::UserStopped {
					std::future::pending::<()>().await;
				}
			};
			let stats = telemetry.clone();
			let media = stream(
				config,
				&connection,
				&stop,
				&mut streams,
				(started, stats),
				&node,
				(windows.as_ref().map(|(_, windows)| windows), &mut *lending, desktop),
			);
			let rates = log_rates(&connection, &telemetry);
			tokio::pin!(media, rates, disconnect);
			loop {
				break tokio::select! {
					biased;
					// Somebody has ended it. Otherwise the host may come back, and the viewer should try.
					_ = shutdown.wait_shutdown_triggered() => {
						if !*desktop.shared.borrow() {
							message = HOST_DISCONNECTED;
							break 2;
						}
						0
					},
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
						// This desktop isn't shared any more. The viewer must not try by itself.
						#[cfg(target_os = "linux")]
						if !*desktop.shared.borrow() {
							message = HOST_DISCONNECTED;
							break 2;
						}
						3
					},
					_ = connection.closed() => 0,
					() = &mut disconnect => {
						tracing::info!("Disconnected at the desktop");
						// Does the viewer still answer? It ignores an empty packet, but acknowledges it.
						let heard = connection.stats().udp_rx.datagrams;
						let _ = try_send(&connection, vec![]);
						let answer = async {
							while connection.stats().udp_rx.datagrams == heard {
								tokio::time::sleep(Duration::from_millis(5)).await;
							}
						};
						// The session goes on meanwhile, so a held key still ends with its lease. Never end it here:
						// its input stream would close before the connection, and the viewer would reconnect by itself.
						let silent = tokio::select! {
							biased;
							_ = &mut media => true,
							answered = tokio::time::timeout(Duration::from_secs(1), answer) => answered.is_err(),
						};
						unaware = silent.then(|| (connection.clone(), heard, Instant::now()));
						// If the close gets lost, the answer to this makes Quinn repeat it.
						let _ = try_send(&connection, vec![]);
						tokio::time::sleep(Duration::from_millis(5)).await;
						message = HOST_DISCONNECTED;
						2
					},
					_ = stop.wait_shutdown_triggered() => 2,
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
		let closed = connection.close_reason();
		if message == HOST_DISCONNECTED || matches!(closed, Some(quinn::ConnectionError::ApplicationClosed(_))) {
			windows = None;
		}
		windows_until = Instant::now() + follow::GRACE;
		connection.close(reason.into(), message);
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		streams.stop();
		stop.wait_shutdown_complete().await;
		ended = Some(Instant::now());
		#[cfg(target_os = "linux")]
		crate::gpu::warm();
		log_summary(&connection, &telemetry, started.elapsed());
		tracing::info!("Native session stopped");
		#[cfg(target_os = "linux")]
		{
			last = Some((ip, _name));
			if !*desktop.shared.borrow() {
				return None;
			}
		}
		if reason == 3 {
			return change;
		}
	}
}

/// How long a viewer tries by itself: 10 s until it notices, 10 s of attempts, and 5 s for the last one.
const RETRIES: Duration = Duration::from_secs(25);

/// The device's name, or its address if Tailscale isn't asked.
async fn verify(listener: &Listener, request: &Request) -> io::Result<String> {
	if !request.node.is_empty() || (request.is_status() && !request.address().ip().is_loopback()) {
		let peer = tailnet::identify(listener.local_addr()?.ip(), request.address(), "udp").await?;
		if !request.node.is_empty() && peer.id != request.node {
			return Err(ErrorKind::PermissionDenied.into());
		}
		return Ok(peer.name);
	}
	Ok(request.address().ip().to_string())
}

/// One lender serves all sessions, because the user's copy can still be out when the next one starts.
#[derive(Default)]
pub(crate) struct Lending(Option<mpsc::Sender<Order>>);

impl Lending {
	/// Whether the user's copy may be out.
	fn out(&self) -> bool {
		self.0.as_ref().is_some_and(|lender| !lender.is_closed())
	}

	/// Ask for a text to be pasted into this process, or with None for the user's copy back, because they paste it there.
	/// If the lender fails, the steps end early.
	fn order(&mut self, text: Option<String>, pid: u32) -> Option<mpsc::Receiver<Step>> {
		if !self.out() {
			#[cfg(not(target_os = "linux"))]
			return None; // Nobody can lend the app's clipboard yet.
			#[cfg(target_os = "linux")]
			{
				let (orders, lender) = mpsc::channel(1);
				tokio::spawn(async move {
					if let Err(error) = wayland::lend(lender).await {
						tracing::warn!("Pasting characters stopped: {error}");
					}
				});
				self.0 = Some(orders);
			}
		}
		let (step, steps) = mpsc::channel(2);
		self.0.as_ref()?.try_send((text, pid, step)).ok().map(|()| steps)
	}
}

/// The request, when its check began, and the device's name.
async fn authorized(listener: &Listener, active: Option<IpAddr>, desktop: &Desktop) -> (Request, Instant, String) {
	let mut offers = lumen_protocol::Offers::new();
	loop {
		let Ok(request) = listener.request().await else {
			continue;
		};
		let checked = Instant::now();
		if let Ok(name) = verify(listener, &request).await {
			let busy = desktop.activity().map(|a| a == Activity::Pairing);
			// A viewer that asks for the state shows its list of desktops, and may connect next.
			#[cfg(target_os = "linux")]
			if request.is_status() && busy.is_none() {
				crate::gpu::warm();
			}
			if let Some(request) = request.resolve(active.filter(|_| busy == Some(false)), busy, &mut offers) {
				return (request, checked, name);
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
	fn pause(&self, paused: bool) {
		if let Some(video) = &self.video {
			video.pause(paused);
		}
		if let Some(audio) = &self.audio {
			audio.pause(paused);
		}
	}

	fn later(&self, ms: u16) {
		if let Some(audio) = &self.audio {
			audio.later(ms);
		}
	}

	fn stop(self) {
		if let Some(video) = self.video {
			video.stop();
		}
		if let Some(audio) = self.audio {
			audio.stop();
		}
	}
}

/// Characters that follow each other this closely are pasted together.
const RUN: Duration = Duration::from_millis(4);
#[cfg(target_os = "linux")]
const CURSOR_BURST: Duration = Duration::from_millis(300);

async fn stream(
	config: &Config,
	connection: &Connection,
	stop: &ShutdownManager<SessionShutdownReason>,
	streams: &mut Streams,
	(started, telemetry): (Instant, Arc<video::NativeTelemetry>),
	_node: &str,
	// They outlive a session.
	(windows, lending, desktop): (Option<&follow::Follow>, &mut Lending, &Desktop),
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
		let budget = ceiling.min(20_000_000) - audio_bps;
		let context = video::VideoStreamContext {
			width,
			height,
			fps,
			max_reference_frames: video::reference_frames(fps),
			configured_bitrate: budget,
			bitrate: budget * 80 / 100,
			fast_bitrate: ceiling - audio_bps,
		};
		// Clipboard and cursor shapes are available only during interactive sessions.
		let input_flags = 2 | 4 | media::INPUT_LEASE | media::INPUT_COPIES;
		let flags = u8::from(config.audio) | if config.input { input_flags } else { 0 };
		let flags = flags | media::FEC | media::PAUSABLE | features::ASK;
		media::display(connection, width as u16, height as u16, flags).await?;
		context
	};
	// The app has no clipboard, cursor shapes or pause for viewers yet.
	#[cfg(not(target_os = "linux"))]
	let input = {
		let (width, height, input) = config.shape();
		let keys = media::INPUT_LEASE | media::INPUT_COPIES;
		let flags = u8::from(config.audio) | if input { keys } else { 0 };
		media::display(connection, width, height, flags | media::FEC | features::ASK).await?;
		input
	};
	let decoded = Arc::new(AtomicU32::new(0));
	let sent = Arc::new(AtomicU32::new(0));
	#[cfg(target_os = "linux")]
	let (cursor, shapes) = watch::channel(None);
	#[cfg(target_os = "linux")]
	let (capturing, picture) = std::sync::mpsc::channel();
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
		#[cfg(target_os = "linux")]
		capturing: Some(capturing),
	};
	#[cfg(target_os = "linux")]
	let (video, mut injector) = {
		let video = video::start(config.output.clone(), context, destination, stop.clone())
			.map_err(|_| Error::other("failed to start video"))?;
		streams.video = Some(video.clone());
		if config.audio {
			streams.audio = audio::start(connection.clone(), stop.clone(), picture).ok();
		}
		let injector = if config.input {
			let output = config.output.clone();
			let (view, decoded) = (telemetry.view.subscribe(), decoded.clone());
			Some(
				tokio::task::spawn_blocking(move || Injector::new(&output, view, decoded))
					.await?
					.map_err(Error::other)?,
			)
		} else {
			None
		};
		(video, injector)
	};
	#[cfg(not(target_os = "linux"))]
	let (video, mut injector) = streams.start(config, input, _node, destination, stop)?;
	let (applied, copies) = watch::channel(0);
	#[cfg(target_os = "linux")]
	let (opened, text) = oneshot::channel();
	#[cfg(target_os = "linux")]
	let (pointers, others, clipboard, extras) = (
		send_cursors(connection, shapes),
		sort_streams(
			connection,
			opened,
			windows,
			(&video, &telemetry.view),
			(&desktop.way, config.input.then_some(&telemetry.text)),
		),
		wayland::host(connection, text, applied),
		config.input,
	);
	#[cfg(not(target_os = "linux"))]
	let (pointers, others, clipboard, extras) = {
		drop(applied);
		(
			std::future::pending::<()>(),
			answer(connection, &video, windows, desktop),
			std::future::pending::<io::Result<()>>(),
			false,
		)
	};
	tokio::pin!(pointers, others, clipboard);
	let mut sync_pointer = extras;
	let mut sync_text = extras;
	let mut pointer = Pointer::default();
	let mut records = Records::default();
	let mut floor = (Instant::now(), i32::MAX, i32::MAX);
	let mut last_path = (Instant::now(), 0, u32::MAX);
	let mut standstill = (None, 0);
	let mut quality = (Instant::now(), connection.stats().path);
	let mut later = Instant::now();
	let mut input = std::pin::pin!(read_input(connection, None, &copies));
	let mut leased = false;
	let mut renewed = Instant::now();
	let expiry = Duration::from_millis(300);
	let mut wake = tokio::time::interval(Duration::from_millis(100));
	// Characters the active program ignores go through the clipboard, several in a row at once. Records wait meanwhile.
	let mut steps = None::<mpsc::Receiver<Step>>;
	let mut ignored = (String::new(), None::<Instant>);
	// Records that act next, before the stream brings more. One copy can bring several.
	let mut due = VecDeque::new();
	let mut given_back = false;
	let refuse = |why: &[u8]| {
		let _ = try_send(connection, why.to_vec());
	};
	let mut reason = media::REFUSED;
	#[cfg(target_os = "linux")]
	let mut views = telemetry.view.subscribe();
	#[cfg(target_os = "macos")]
	let mut views = video.view.subscribe();
	#[cfg(target_os = "android")] // It always shows its whole screen.
	let mut views = watch::channel(()).1;
	loop {
		// Another character joins a run. Anything else ends it, or a moment without one.
		let over = match due.front() {
			Some(next) => character(next).is_none(),
			None => ignored.1.is_some_and(|end| end <= Instant::now()),
		};
		if steps.is_none() && over && !ignored.0.is_empty() {
			let pid = injector.as_ref().map_or(0, Injector::picky_process);
			steps = lending.order(Some(std::mem::take(&mut ignored.0)), pid);
			if steps.is_none() {
				refuse(media::REFUSED);
			}
		}
		tokio::select! {
			_ = tokio::time::sleep_until(ignored.1.unwrap_or_else(Instant::now).into()), if steps.is_none() && !ignored.0.is_empty() => {},
			step = async { steps.as_mut().unwrap().recv().await }, if steps.is_some() => match step {
				Some(Step::Paste(pressed)) => {
					// By now something may lie over the window a phone shows, or it may show another.
					reason = match windows {
						Some(windows) if windows.uncover().await.is_none() => media::ELSEWHERE,
						_ => media::REFUSED,
					};
					let there = reason == media::REFUSED;
					let _ = pressed.send(injector.as_mut().filter(|_| there).and_then(Injector::paste));
				},
				// The character is still needed, and the paste that waits would repeat it or take its place. Drop that.
				Some(Step::Done(false)) if given_back => {
					(steps, given_back, renewed) = (None, false, Instant::now());
					due.pop_front();
				},
				taken => {
					steps = None;
					// Only a character can be refused, not the user's copy on its way back.
					if !given_back && !matches!(taken, Some(Step::Done(true))) {
						refuse(std::mem::replace(&mut reason, media::REFUSED));
					}
				},
			},
			_ = &mut pointers, if sync_pointer => sync_pointer = false,
			// A held button must not drag from one view into the next.
			Ok(()) = views.changed() => {
				if let Some(handler) = &mut injector {
					handler.release_buttons();
				}
			},
			() = &mut others => unreachable!(),
			// Quinn looks at a full window only when woken. Repeating a limit does that and sends nothing.
			_ = wake.tick() => connection.set_max_concurrent_uni_streams(100u32.into()),
			// Don't inspect new selections until the client has decoded a fresh picture.
			result = &mut clipboard, if sync_text && decoded.load(Ordering::Relaxed) != 0 => {
				sync_text = false;
				if let Err(error) = result && connection.close_reason().is_none() {
					tracing::warn!("Clipboard unavailable: {error}");
				}
			},
			// Not while a record waits for the user's copy: for its V, Ctrl must still be down.
			_ = tokio::time::sleep_until((renewed + expiry).into()), if leased && (!given_back || due.is_empty()) => {
				if let Some(handler) = &mut injector {
					handler.native(5, 0, 0, 0);
				}
				if let Some(windows) = windows {
					windows.record(5, 0, 0, 0);
				}
				leased = false;
			},
			result = async {
				match due.pop_front() {
					Some(record) => Ok((None, record)),
					None => (&mut input).await.map(|(stream, record)| (Some(stream), record)),
				}
			}, if steps.is_none() => {
				let (stream, mut record) = result?;
				if stream.is_some() {
					input.set(read_input(connection, stream, &copies));
					// It is a sign of life even when a copy brought it first. A copy with nothing new is not.
					renewed = Instant::now();
					if !records.first(&record) {
						continue;
					}
				}
				let character = character(&record);
				if !ignored.0.is_empty() {
					match character {
						Some(c) => ignored = (ignored.0 + c.encode_utf8(&mut [0; 4]), Some(Instant::now() + RUN)),
						None => due.push_front(record),
					}
					continue;
				}
				let field = |i: usize| u16::from_be_bytes([record[i], record[i + 1]]);
				// Before the user pastes, their copy must be back.
				if !std::mem::take(&mut given_back)
					&& lending.out()
					&& let Some(handler) = &mut injector
					&& handler.pastes(record[4], field(6), field(8), field(10))
				{
					given_back = true;
					// As before every key, the window a phone shows comes to the front.
					if let Some(windows) = windows {
						windows.uncover().await;
					}
					steps = lending.order(None, handler.active_process());
					due.push_front(record);
					continue;
				}
				let paused = match (record[4], u16::from_be_bytes([record[6], record[7]])) {
					(5, media::PAUSE) => Some(true),
					(5, media::RESUME) => Some(false),
					_ => None,
				};
				if let Some(paused) = paused {
					tracing::info!("Viewer {}", if paused { "paused" } else { "resumed" });
					telemetry.home.paused.store(paused, Ordering::Relaxed);
					streams.pause(paused);
					record[6..8].fill(0); // Everything held is released either way.
				}
				let _event = (record[4] != 0).then(|| {
					telemetry.scrolled.store(record[4] == 4, Ordering::Relaxed);
					let arg = |i: usize| u16::from_be_bytes([record[i], record[i + 1]]);
					// Letting go of a key or button has no answer of its own. (3, _, 2..) is a character from the phone.
					let kind = (record[4], arg(8), arg(10));
					let pressed = matches!(kind, (2, _, 0x100..) | (3, 1, _) | (3, _, 2..) | (4 | 6, ..));
					let typed = matches!(kind, (3, _, 2..))
						|| injector.as_ref().is_some_and(|handler| kind.0 == 3 && kind.1 == 1 && handler.types(arg(6)));
					#[cfg(target_os = "linux")]
					if let Some(key) = match kind {
						(3, _, 2..) => Some(video::text::Key::Letter),
						(3 | 6, ..) if pressed => video::text::Key::of(arg(6), typed),
						_ => None,
					}
					.filter(|_| injector.is_some())
					{
						video::text::tell(&telemetry.text, || video::text::Event::Key(Instant::now(), key));
					}
					telemetry.input(pressed, typed)
				});
				if let Some(handler) = &mut injector {
					let seq = u32::from_be_bytes(record[..4].try_into().unwrap());
					let arg = |i: usize| u16::from_be_bytes([record[i], record[i + 1]]);
					if let Some(windows) = windows {
						windows.record(record[4], arg(6), arg(8), arg(10));
					}
					// Everything a program answers at once. Most act on a button only when it's released.
					if matches!((record[4], arg(8), arg(10)), (2 | 4 | 6, ..) | (3, 1, _) | (3, _, 2..)) {
						telemetry.acted();
					}
					// Something may lie over the window a phone shows. Then a tap or scroll only brings that window back,
					// and keys go there. `None`: nobody knows whether it's back, and a password must not land in another window.
					// Letting go never waits.
					let touch = record[4] == 4 || record[4] == 2 && arg(10) & 0x100 != 0;
					let key = matches!((record[4], arg(8), arg(10)), (6, ..) | (3, 1, _) | (3, _, 2..));
					let covered = match windows {
						Some(windows) if touch || key => windows.uncover().await,
						_ => Some(false),
					};
					if key && covered.is_none() {
						refuse(media::ELSEWHERE);
					} else if touch && covered != Some(false) {
						// Nothing under the finger gets this one.
					} else if record[4] == 4 {
						handler.native(1, arg(10), arg(12), 0);
						handler.native(4, arg(6), arg(8), 0);
					} else {
						handler.native(record[4], arg(6), arg(8), arg(10));
						if handler.refused() && let Some(c) = character {
							ignored = (c.into(), Some(Instant::now() + RUN));
						}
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
					if report.decoded != 0 && decoded.fetch_max(report.decoded, Ordering::Relaxed) == 0 {
						tracing::info!("First picture decoded by the viewer after {} ms", started.elapsed().as_millis());
					}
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
					let resumed = lumen_protocol::resumed(connection);
					if resumed != standstill.0 {
						standstill = (resumed, sent.load(Ordering::Relaxed));
					}
					// Neither lost pictures nor those that a standstill held back show what the link carries.
					if report.lost == 0 {
						video.learn(report.latest, queue, standstill.1);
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
				} else if let [media::LATER, high, low] = packet[..] && later.elapsed() >= Duration::from_millis(500) {
					later = Instant::now();
					streams.later(u16::from_be_bytes([high, low]));
				} else if packet.len() == 13 && packet[0] == 0x90 && let Some(handler) = &mut injector {
					let seq = u32::from_be_bytes(packet[1..5].try_into().unwrap());
					let x = u16::from_be_bytes([packet[5], packet[6]]);
					let y = u16::from_be_bytes([packet[7], packet[8]]);
					let required = u32::from_be_bytes(packet[9..].try_into().unwrap());
					if pointer.motion(seq, required, x, y) {
						let _drag = handler.dragging().then(|| telemetry.input(true, false));
						handler.native(1, x, y, 0);
					}
				} else if let [media::COPY, copy @ ..] = &packet[..]
					&& steps.is_none()
					&& ignored.0.is_empty()
					&& due.is_empty()
				{
					// Only while nothing waits: a paste should act right after the check of its text.
					// The stream or a later copy brings the same records again.
					due.extend(records.copied(copy, *copies.borrow()));
				}
			}
		}
	}
}

/// A phone as host offers nothing here.
#[cfg(target_os = "android")]
async fn answer(connection: &Connection, video: &Media, _: Option<&follow::Follow>, _: &Desktop) {
	while let Ok((output, mut input)) = connection.accept_bi().await {
		if input.read_u8().await.ok() == Some(features::QUESTION)
			&& let Ok(question) = features::answer(output, input, &[]).await
			&& let Some([width, height]) = features::size(&question)
		{
			video.wish(u32::from(width) << 16 | u32::from(height));
		}
	}
	std::future::pending().await
}

/// Pictures in the viewer's size and the list of open windows. Each stream is read by itself.
#[cfg(target_os = "macos")]
async fn answer(connection: &Connection, video: &Media, windows: Option<&follow::Follow>, desktop: &Desktop) {
	const LIST: u8 = apps::WINDOWS | apps::STARTS | apps::ICONS;
	let offer: &[u8] = match windows {
		Some(_) => &[
			features::SIZE,
			1,
			1,
			features::WAY,
			1,
			1,
			features::APPS,
			1,
			LIST,
			features::PART,
			1,
			1,
		],
		None => &[features::SIZE, 1, 1, features::WAY, 1, 1],
	};
	let read = async |(output, mut input): (_, quinn::RecvStream)| match input.read_u8().await.ok()? {
		features::QUESTION => {
			if let Ok(question) = features::answer(output, input, offer).await {
				if question.contains_key(&features::REPAIRS) {
					video.mends();
				}
				if let Some([width, height]) = features::size(&question) {
					video.wish(u32::from(width) << 16 | u32::from(height));
				}
			}
			None
		},
		kind @ (apps::STREAM | part::STREAM) => Some((kind, output, input)),
		way::STREAM => {
			let _ = way::serve(output, desktop.way.subscribe()).await;
			None
		},
		_ => None,
	};
	let mut open = FuturesUnordered::new();
	let mut session = windows.map(crate::host::apps::Session);
	let stop = video.stop();
	// One of each kind at a time: a new one ends the one before. They can arrive in another order.
	let (mut list, mut newest) = (None, 0);
	let (mut shape, mut latest) = (None, 0);
	loop {
		tokio::select! {
			streams = connection.accept_bi() => match streams {
				Ok(streams) => open.push(read(streams)),
				Err(_) => std::future::pending().await, // The session is ending.
			},
			Some(opened) = open.next() => {
				if let (Some((kind, output, input)), Some(windows)) = (opened, windows) {
					let id = output.id().index();
					if kind == apps::STREAM && id >= newest {
						newest = id;
						list = Some(Box::pin(crate::host::apps::open(windows, video.stop(), output, input)));
					} else if kind == part::STREAM && id >= latest {
						latest = id;
						shape = Some(Box::pin(crate::host::apps::show_part(windows, video, output, input)));
					}
				}
			},
			() = async { list.as_mut().unwrap().await }, if list.is_some() => list = None,
			() = async { shape.as_mut().unwrap().await }, if shape.is_some() => shape = None,
			// Somebody pressed Disconnect. The rest of the session can still take a second.
			_ = stop.wait_shutdown_triggered(), if session.is_some() => (list, shape, session) = (None, None, None),
		}
	}
}

/// The viewer's two-way streams, told apart by their first byte. Each is read by itself, so a lost packet in one never
/// holds up another. Unknown ones are reset.
#[cfg(target_os = "linux")]
async fn sort_streams(
	connection: &Connection,
	clipboard: oneshot::Sender<wayland::Streams>,
	windows: Option<&follow::Follow>,
	video: (&video::VideoStreamHandle, &watch::Sender<video::View>),
	told: (&watch::Sender<String>, Option<&video::text::Tap>),
) {
	let programs = crate::apps::Programs::new();
	let mut clipboard = Some(clipboard);
	let mut open = FuturesUnordered::new();
	loop {
		tokio::select! {
			streams = connection.accept_bi() => match streams {
				Ok(streams) => open.push(serve_stream(streams, windows, &programs, video, told)),
				Err(_) => std::future::pending().await, // The session is ending.
			},
			Some(text) = open.next() => {
				if let Some(text) = text && let Some(clipboard) = clipboard.take() {
					let _ = clipboard.send(text);
				}
			},
		}
	}
}

/// Hands back the clipboard's stream and serves all others to their end.
#[cfg(target_os = "linux")]
async fn serve_stream(
	(output, mut input): wayland::Streams,
	windows: Option<&follow::Follow>,
	programs: &crate::apps::Programs,
	video: (&video::VideoStreamHandle, &watch::Sender<video::View>),
	// Nobody types on a host that takes no input.
	(shown, tap): (&watch::Sender<String>, Option<&video::text::Tap>),
) -> Option<wayland::Streams> {
	match (input.read_u8().await.ok()?, windows) {
		(b'C', _) => return Some((output, input)),
		(features::QUESTION, _) => {
			// A phone that was cut off may have left its shape behind.
			let ready = match windows {
				Some(windows) => windows.shape([0; 2]).await,
				None => false,
			};
			let mut offer = vec![features::WAY, 1, 1];
			if tap.is_some() {
				offer.extend([features::TEXT, 1, 1]);
			}
			if ready {
				let list = apps::WINDOWS | apps::STARTS | apps::ICONS;
				offer.extend([features::APPS, 1, list, features::PART, 1, 1]);
			}
			let _ = features::answer(output, input, &offer).await;
		},
		(way::STREAM, _) => {
			let _ = way::serve(output, shown.subscribe()).await;
		},
		(apps::STREAM, Some(windows)) => {
			let _ = crate::apps::show(windows, programs, output, input).await;
		},
		(text::STREAM, _) => {
			if let Some(tap) = tap {
				let _ = video::text::serve(tap, (output, input)).await;
			}
		},
		(part::STREAM, Some(windows)) => {
			let _ = show_part(windows, video, (output, input)).await;
			windows.shape([0; 2]).await;
			video.0.show(None);
		},
		_ => {},
	}
	None
}

/// A phone says which shape it has, and hears which part of the monitor the pictures show from now on.
#[cfg(target_os = "linux")]
async fn show_part(
	windows: &follow::Follow,
	(video, view): (&video::VideoStreamHandle, &watch::Sender<video::View>),
	(mut output, mut input): wayland::Streams,
) -> io::Result<()> {
	let (mut parts, mut views) = (windows.part.subscribe(), view.subscribe());
	// The first window can have come before this stream.
	parts.mark_changed();
	let asked = async {
		loop {
			let shape = part::read(&mut input).await?;
			windows.shape(shape).await;
		}
	};
	let shown = async {
		loop {
			tokio::select! {
				Ok(()) = parts.changed() => video.show(*parts.borrow_and_update()),
				Ok(()) = views.changed() => {
					let part = views.borrow_and_update().pixels;
					part::write(&mut output, part).await?;
				},
			}
		}
	};
	tokio::select! {
		result = asked => result,
		result = shown => result,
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
	tracing::info!("Native session summary: {}", summary(connection, t, elapsed));
}

/// Goes into a log on any host, so never a device's name or address.
pub(crate) fn summary(connection: &Connection, t: &video::NativeTelemetry, elapsed: Duration) -> String {
	let seconds = elapsed.as_secs_f64().max(0.001);
	let [cap, coal, enc, sent, idr, inv, timeouts, _] = t.counts();
	let [missed, rescued, refused, stale] = [0, 1, 2, 3].map(|i| t.missed[i].load(Ordering::Relaxed));
	let stats = connection.stats();
	let path = stats.path;
	let avg = (stats.udp_tx.bytes as f64 * 0.008 / seconds).round() as u64;
	let peak = t.peak_target.load(Ordering::Relaxed) / 1000;
	// An app counts `cap` and `coal` itself, and the others can't happen there.
	let own = |fields: &[(&str, u64)]| -> String {
		let fields = fields.iter().filter(|_| cfg!(target_os = "linux"));
		fields.map(|(name, n)| format!(" {name}={n}")).collect()
	};
	let (cap, coal) = (own(&[("cap", cap)]), own(&[("coal", coal)]));
	let missed = own(&[
		("missed", missed),
		("rescued", rescued),
		("refused", refused),
		("stale", stale),
		("refused_rates", t.refused_rates.load(Ordering::Relaxed)),
	]);
	format!(
		"duration_s={seconds:.1}{cap} enc={enc} sent={sent}{coal} idr={idr} \
         inv={inv} timeouts={timeouts} avg_sent_kbps={avg} peak_target_kbps={peak} rtt_ms={} min_rtt_ms={} \
         lost_pkts={} sent_pkts={} cong={}{missed}",
		path.rtt.as_millis(),
		path.min_rtt.as_millis(),
		path.lost_packets,
		path.sent_packets,
		path.congestion_events
	)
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
	if !valid(&record) {
		return Err(ErrorKind::InvalidData.into());
	}
	if let Some(required) = paste(&record) {
		if !ready_to_paste(copies.clone(), required).await {
			record[4] = 0; // Skip a stale paste, never substitute an older clipboard.
		}
		record[10..12].fill(0);
	}
	Ok((stream, record))
}

/// What a record types that isn't a key.
fn character(record: &[u8; 14]) -> Option<char> {
	let field = |i: usize| u16::from_be_bytes([record[i], record[i + 1]]);
	(record[4] == 3 && field(10) >= 2)
		.then(|| char::from_u32(u32::from(field(10) - 2) << 16 | u32::from(field(6))))
		.flatten()
}

fn valid(record: &[u8; 14]) -> bool {
	record[5] <= 1 && (2..=6).contains(&record[4])
}

/// The clipboard text a paste needs, by its number.
fn paste(record: &[u8; 14]) -> Option<u16> {
	(record[4] == 6 && record[6..8] == 47u16.to_be_bytes()).then(|| u16::from_be_bytes([record[10], record[11]]))
}

async fn ready_to_paste(mut copies: watch::Receiver<u16>, required: u16) -> bool {
	let applied = copies.wait_for(|count| count.wrapping_sub(required) as i16 >= 0);
	matches!(tokio::time::timeout(Duration::from_secs(2), applied).await, Ok(Ok(n)) if *n == required)
}

/// A lost packet holds up the input stream for a round trip or more, so viewers repeat the newest
/// records in datagrams. Each acts once, in the order sent, whichever way it arrives first.
#[derive(Default)]
struct Records(u32);

impl Records {
	/// The number if it comes after the last record acted on.
	fn ahead(&self, number: &[u8]) -> Option<u32> {
		let seq = u32::from_be_bytes(number[..4].try_into().unwrap());
		(seq.wrapping_sub(self.0) as i32 > 0).then_some(seq)
	}

	fn first(&mut self, record: &[u8; 14]) -> bool {
		self.ahead(record).map(|seq| self.0 = seq).is_some()
	}

	/// The records of a copy that are due now. The stream brings what follows a gap or awaits its text.
	fn copied(&mut self, copy: &[u8], text: u16) -> Vec<[u8; 14]> {
		let mut due = Vec::new();
		let (before, mut rest) = copy.split_at_checked(4).unwrap_or((&[0; 4], &[]));
		if self.ahead(before).is_some() {
			return due;
		}
		while let Some(&kind) = rest.get(4)
			&& let Some((bytes, later)) = rest.split_at_checked(if kind == 4 { 14 } else { 12 })
		{
			let mut record = [0; 14];
			record[..bytes.len()].copy_from_slice(bytes);
			let needed = paste(&record);
			if !valid(&record) || needed.is_some_and(|n| n != text) && self.ahead(&record).is_some() {
				break;
			}
			if needed.is_some() {
				record[10..12].fill(0);
			}
			due.extend(self.first(&record).then_some(record));
			rest = later;
		}
		due
	}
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
			async { waiting.await.0.admit().await },
			connect(ip, &client, addr, &host.certificate)
		);
		assert!(admitted.is_ok() && session.is_ok());
		// The question made a graphics device ready. Without this, the test would wait for a minute.
		#[cfg(target_os = "linux")]
		crate::gpu::cool();
	}

	#[tokio::test]
	async fn the_next_session_reaches_the_lender_of_the_one_before() {
		let (orders, mut lender) = mpsc::channel(1);
		let mut lending = Lending(Some(orders));
		drop(lending.order(Some("ñ".into()), 7).unwrap()); // The session ends before its answer.
		let mut steps = lending.order(None, 8);
		assert!(steps.is_none()); // One order can wait at a time.
		let (text, pid, answer) = lender.recv().await.unwrap();
		assert_eq!((text.as_deref(), pid), (Some("ñ"), 7));
		assert!(answer.send(Step::Done(false)).await.is_err());
		steps = lending.order(None, 8);
		let (text, pid, answer) = lender.recv().await.unwrap();
		assert!(text.is_none() && pid == 8 && answer.send(Step::Done(true)).await.is_ok());
		assert!(matches!(steps.unwrap().recv().await, Some(Step::Done(true))));
		// It fails with an order in hand. The session must not wait for it.
		let mut steps = lending.order(Some("á".into()), 7).unwrap();
		drop(lender);
		assert!(steps.recv().await.is_none() && !lending.out());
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

	fn record(seq: u32, kind: u8, key: u8, text: u8) -> [u8; 14] {
		let [a, b, c, d] = seq.to_be_bytes();
		[a, b, c, d, kind, 1, 0, key, 0, 0, 0, text, 0, 0]
	}

	fn copy(before: u32, records: &[[u8; 14]]) -> Vec<u8> {
		let mut copy = before.to_be_bytes().to_vec();
		for r in records {
			copy.extend_from_slice(&r[..if r[4] == 4 { 14 } else { 12 }]);
		}
		copy
	}

	#[test]
	fn a_record_acts_once_and_in_order_whichever_way_it_arrives() {
		let mut random = 1u32;
		let mut pick = |n: usize| {
			random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
			(random >> 16) as usize % n
		};
		// Moves take numbers in between, and the numbers wrap.
		for start in [0, u32::MAX - 90] {
			let sent: Vec<_> = (0..80)
				.map(|i| record(start.wrapping_add(1 + 3 * i), [2, 3, 4, 5, 6][i as usize % 5], 30, 0))
				.collect();
			let (mut records, mut acted, mut stream) = (Records(start), Vec::new(), 0);
			while stream < sent.len() {
				if pick(4) == 0 {
					acted.extend(records.first(&sent[stream]).then_some(sent[stream]));
					stream += 1;
				} else {
					// A copy can be late, repeated, or ahead of a gap that only the stream fills.
					let first = pick(sent.len().min(stream + 8));
					let last = (first + 1 + pick(6)).min(sent.len());
					let before = first
						.checked_sub(1)
						.map_or(start, |i| start.wrapping_add(1 + 3 * i as u32));
					acted.extend(records.copied(&copy(before, &sent[first..last]), 0));
				}
			}
			assert_eq!(acted, sent);
		}
	}

	#[test]
	fn a_copy_never_passes_a_paste_whose_text_is_missing() {
		let sent = [record(5, 3, 30, 0), record(6, 6, 47, 9), record(7, 3, 30, 0)];
		let (packet, mut records) = (copy(4, &sent), Records(4));
		assert_eq!(records.copied(&packet, 8), sent[..1]);
		assert!(records.copied(&packet, 8).is_empty());
		// Once its text is there, it acts like any other record.
		let pasted = record(6, 6, 47, 0);
		assert_eq!(records.copied(&packet, 9), [pasted, sent[2]]);
		// A paste the stream already handled doesn't hold up the next key, whatever was copied since.
		assert_eq!(Records(6).copied(&packet, 10), sent[2..]);
		for cut in 0..16 {
			assert!(Records(4).copied(&packet[..cut], 9).is_empty());
		}
		for (at, bad) in [(8, 1), (8, 7), (9, 2)] {
			let mut packet = packet.clone();
			packet[at] = bad;
			assert!(Records(4).copied(&packet, 9).is_empty());
		}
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
	fn only_windows_the_viewer_asked_for_follow() {
		use follow::{Activated, Input};
		let (t, ms) = (Instant::now(), Duration::from_millis);
		let wayland = Activated {
			chosen: false,
			pointer_here: true,
			proven: true,
			over_shell: false,
			launcher_closed: 60_000,
			used_here: 60_000,
			opened: 60_000,
		};
		let x11 = Activated {
			proven: false,
			..wayland
		};
		let bar = Activated {
			over_shell: true,
			..x11
		};
		let menu = Activated {
			launcher_closed: 900,
			..x11
		};
		let click = [(2, 0, 0, 0x101), (2, 0, 0, 1)].as_slice();
		let letter = [(3, 30, 1, 0), (3, 30, 0, 0)].as_slice();
		let alt_tab = [(3, 56, 1, 0), (3, 15, 1, 0), (3, 15, 0, 0), (3, 56, 0, 0)].as_slice();
		let lost_alt = [(3, 56, 1, 0), (5, 0, 0, 0), (3, 15, 1, 0), (3, 15, 0, 0), (3, 56, 0, 0)].as_slice();
		for (events, after, window, follows) in [
			(click, 60, wayland, true),
			(click, 60, bar, true),
			(click, 60, x11, false),
			(click, 501, bar, false),
			(click, 1_999, wayland, true),
			(click, 2_001, wayland, false),
			(letter, 60, bar, false),    // The pointer only rests on the taskbar.
			(letter, 1_000, menu, true), // This key closed the launcher 900 ms ago.
			(letter, 800, menu, false),
			(alt_tab, 60, x11, true),
			(&alt_tab[..3], 60, x11, false), // Still choosing.
			(lost_alt, 60, x11, false),
			(&[(3, 125, 1, 0), (3, 4, 1, 0)], 60, x11, true), // Meta+3
			(&[(3, 56, 1, 0), (3, 33, 1, 0), (3, 56, 0, 0)], 60, x11, false), // Alt+F
			(&[], 60, wayland, false),
			(&[(4, 0, 120, 0)], 60, wayland, false),
		] {
			let input = || {
				let mut input = Input::default();
				events
					.iter()
					.for_each(|&(kind, a, b, c)| input.record(kind, a, b, c, t));
				input
			};
			let now = t + ms(after);
			let mut first = input();
			assert_eq!(first.decide(window, now).0, follows, "{events:?} {after}");
			// One click brings one window, and letting go is not another click.
			first.record(2, 0, 0, 1, now);
			assert!(!follows || !first.decide(wayland, now).0);
			for never in [
				Activated { chosen: true, ..window },
				Activated {
					pointer_here: false,
					..window
				},
				Activated {
					opened: after,
					..window
				},
			] {
				assert!(!input().decide(never, now).0, "{events:?} {after}");
			}
			// A click that did something here still lets KWin's own proof count, such as for a link.
			let busy = Activated {
				used_here: after - 1,
				..window
			};
			assert_eq!(input().decide(busy, now).0, follows && window.proven);
		}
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
