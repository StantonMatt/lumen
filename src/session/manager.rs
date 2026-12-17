use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use tokio::sync::watch;

use crate::ShutdownReason;
use crate::config::Config;
use crate::session::SessionContext;
use crate::session::stream::audio::{self, AudioStreamContext, AudioStreamHandle};
use crate::session::stream::control;
use crate::session::stream::video::{self, UdpGsoSocket, VideoStreamContext, VideoStreamHandle};

/// How long a launched session waits for the client's RTSP PLAY.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a stopping session may take to release its ports and GPU.
const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionShutdownReason {
	/// lumen is shutting down.
	ManagerShutdown,
	/// The client asked to stop.
	UserStopped,
	/// The client launched but didn't start streaming.
	NotStarted,
	/// The video stream ended.
	VideoStopped,
	/// The control stream ended: the client left.
	ControlStreamStopped,
}

/// The sockets a session binds at launch, for the client to find when it starts streaming.
struct Sockets {
	video: UdpGsoSocket,
	control: tokio_enet::Host,
	audio: std::net::UdpSocket,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Activity {
	Streaming,
	Pairing,
}

#[derive(Clone, Default)]
pub(crate) struct Desktop {
	current: Arc<Mutex<Option<Activity>>>,
}

pub(crate) struct Reservation(Desktop);

impl Desktop {
	pub fn reserve(&self, activity: Activity) -> Result<Reservation, Activity> {
		let mut current = self.current.lock().unwrap();
		if let Some(owner) = *current {
			return Err(owner);
		}
		*current = Some(activity);
		Ok(Reservation(self.clone()))
	}
}

impl Drop for Reservation {
	fn drop(&mut self) {
		*self.0.current.lock().unwrap() = None;
	}
}

struct Session {
	_desktop: Reservation,
	id: u64,
	context: SessionContext,
	keys_rx: watch::Receiver<crate::session::SessionKeyData>,
	_keys_tx: watch::Sender<crate::session::SessionKeyData>,
	/// Taken when the streams start.
	sockets: Option<Sockets>,
	/// From RTSP ANNOUNCE.
	stream_context: Option<(VideoStreamContext, AudioStreamContext)>,
	/// Set once the streams run.
	video: Option<VideoStreamHandle>,
	audio: Option<AudioStreamHandle>,
	/// The audio socket when audio is off, bound so that the client's pings are not answered
	/// with ICMP errors.
	_idle_audio_socket: Option<std::net::UdpSocket>,
	stop: ShutdownManager<SessionShutdownReason>,
}

/// The one session lumen streams at a time: launched over HTTPS, negotiated over RTSP, then
/// streaming until the client leaves.
#[derive(Clone)]
pub struct SessionManager {
	pub(crate) desktop: Desktop,
	session: Arc<Mutex<Option<Session>>>,
	config: Arc<Config>,
	shutdown: ShutdownManager<ShutdownReason>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl SessionManager {
	pub fn new(config: Arc<Config>, shutdown: ShutdownManager<ShutdownReason>) -> Self {
		Self {
			session: Default::default(),
			desktop: Default::default(),
			config,
			shutdown,
		}
	}

	fn lock(&self) -> MutexGuard<'_, Option<Session>> {
		self.session.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The current session's context, if there is one.
	pub fn context(&self) -> Option<SessionContext> {
		self.lock().as_ref().map(|session| session.context.clone())
	}

	/// Start a session for a client: bind its sockets and wait for RTSP. A session that is
	/// stopping is waited for first, so a client can start again as soon as it left.
	pub async fn launch(&self, context: SessionContext) -> Result<(), String> {
		if self
			.lock()
			.as_ref()
			.is_some_and(|session| session.stop.is_shutdown_triggered())
		{
			self.stop().await;
		}
		let mut guard = self.lock();
		if guard.is_some() {
			return Err("Another client is streaming. End that session, then retry.".to_string());
		}
		let desktop = self.desktop.reserve(Activity::Streaming).map_err(|owner| match owner {
			Activity::Pairing => "Lumen is pairing a Mac. Finish or cancel pairing in Lumen, then retry.",
			Activity::Streaming => "Another client is streaming. End that session, then retry.",
		})?;
		let config = &self.config;
		let failed = |what: &str| format!("Failed to bind the {what} port; is another host using it?");
		let sockets = Sockets {
			video: UdpGsoSocket::new(&config.address, config.video_port(), context.client_ip)
				.map_err(|()| failed("video"))?,
			control: control::bind(&config.address, config.control_port()).map_err(|()| failed("control"))?,
			audio: std::net::UdpSocket::bind((config.address.as_str(), config.audio_port()))
				.map_err(|_| failed("audio"))?,
		};
		let (keys_tx, keys_rx) = watch::channel(context.keys.clone());
		let session = Session {
			_desktop: desktop,
			id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
			context,
			keys_rx,
			_keys_tx: keys_tx,
			sockets: Some(sockets),
			stream_context: None,
			video: None,
			audio: None,
			_idle_audio_socket: None,
			stop: ShutdownManager::new(),
		};
		self.spawn_watchdog(session.id, session.stop.clone());
		*guard = Some(session);
		tracing::info!("Session launched, waiting for RTSP.");
		Ok(())
	}

	/// Set the streams from RTSP ANNOUNCE.
	pub fn set_stream_context(&self, video: VideoStreamContext, audio: AudioStreamContext) -> Result<(), ()> {
		match self.lock().as_mut() {
			Some(session) if session.video.is_none() => {
				session.stream_context = Some((video, audio));
				Ok(())
			},
			_ => {
				tracing::warn!("RTSP ANNOUNCE without a launched session.");
				Err(())
			},
		}
	}

	/// Start the streams (RTSP PLAY).
	pub fn start(&self) -> Result<(), ()> {
		let mut guard = self.lock();
		let Some(session) = guard.as_mut() else {
			tracing::warn!("RTSP PLAY without a launched session.");
			return Err(());
		};
		let (Some(sockets), Some((context, audio_context))) = (session.sockets.take(), session.stream_context.take())
		else {
			tracing::warn!("RTSP PLAY before ANNOUNCE, or twice.");
			return Err(());
		};
		let video = video::start(
			self.config.output.clone(),
			context,
			video::Destination::Moonlight(session.keys_rx.clone(), sockets.video),
			session.stop.clone(),
		)
		.inspect_err(|()| {
			let _ = session.stop.trigger_shutdown(SessionShutdownReason::VideoStopped);
		})?;
		tokio::spawn(control::run_control_loop(
			sockets.control,
			session.context.client_ip,
			session.keys_rx.clone(),
			video.clone(),
			self.config.input.then(|| self.config.output.clone()),
			session.stop.clone(),
		));
		session.video = Some(video);
		if self.config.audio {
			session.audio = audio::start(
				audio_context,
				session.keys_rx.clone(),
				sockets.audio,
				session.context.client_ip,
				session.stop.clone(),
			)
			.ok();
		} else {
			session._idle_audio_socket = Some(sockets.audio);
		}
		tracing::info!("Streaming.");
		Ok(())
	}

	/// Stop the session, if any, and wait until it has released its ports and GPU and is gone.
	pub async fn stop(&self) {
		let (id, stop) = match self.lock().as_ref() {
			Some(session) => (session.id, session.stop.clone()),
			None => return,
		};
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		if tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, stop.wait_shutdown_complete())
			.await
			.is_ok()
		{
			self.lock().take_if(|session| session.id == id);
		}
	}

	/// Tear the session down once it stops for any reason, and stop it when lumen shuts down or
	/// the client never starts streaming.
	fn spawn_watchdog(&self, id: u64, stop: ShutdownManager<SessionShutdownReason>) {
		let manager = self.clone();
		tokio::spawn(async move {
			// lumen exits only after the session's threads are done with the GPU.
			let _delay = manager.shutdown.delay_shutdown_token().ok();
			let launch_timeout = async {
				tokio::time::sleep(LAUNCH_TIMEOUT).await;
				if manager.lock().as_ref().is_some_and(|session| session.video.is_none()) {
					tracing::warn!("The client did not start streaming within {LAUNCH_TIMEOUT:?}.");
					let _ = stop.trigger_shutdown(SessionShutdownReason::NotStarted);
				}
				std::future::pending::<()>().await
			};
			tokio::select! {
				reason = stop.wait_shutdown_triggered() => tracing::info!("Session stopped: {reason:?}"),
				_ = manager.shutdown.wait_shutdown_triggered() => {
					let _ = stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
				},
				_ = launch_timeout => {},
			}
			let streams = manager
				.lock()
				.as_ref()
				.filter(|session| session.id == id)
				.map(|session| (session.video.clone(), session.audio.clone()));
			if let Some((video, audio)) = streams {
				video.inspect(VideoStreamHandle::stop);
				audio.inspect(AudioStreamHandle::stop);
			}
			if tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, stop.wait_shutdown_complete())
				.await
				.is_err()
			{
				tracing::error!("The session took over {SESSION_SHUTDOWN_TIMEOUT:?} to stop.");
				// A timed-out capture still owns the desktop until its workers exit.
				stop.wait_shutdown_complete().await;
			}
			manager.lock().take_if(|session| session.id == id);
		});
	}
}

#[tokio::test]
async fn moonlight_cannot_launch_while_native_owns_the_desktop() {
	let manager = SessionManager::new(Arc::new(Config::default()), ShutdownManager::new());
	let native = manager.desktop.reserve(Activity::Streaming).unwrap();
	let context = SessionContext {
		application_id: 1,
		client_ip: std::net::Ipv4Addr::LOCALHOST.into(),
		keys: crate::session::SessionKeyData {
			remote_input_key: vec![0; 16],
			remote_input_key_id: 0,
		},
	};
	assert_eq!(
		manager.launch(context.clone()).await.unwrap_err(),
		"Another client is streaming. End that session, then retry."
	);
	drop(native);
	let _approval = manager.desktop.reserve(Activity::Pairing).unwrap();
	assert!(manager.launch(context).await.unwrap_err().contains("pairing"));
	assert!(manager.context().is_none());
}
