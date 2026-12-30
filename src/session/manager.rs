use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionShutdownReason {
	/// The client or host asked to stop.
	UserStopped,
	/// The video stream ended.
	VideoStopped,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Activity {
	Streaming,
	Pairing,
}

#[derive(Clone, Default)]
pub(crate) struct Desktop {
	current: watch::Sender<Option<Activity>>,
	/// The device that is connected, empty if there is none. Elsewhere the app itself knows.
	#[cfg(target_os = "linux")]
	viewer: watch::Sender<String>,
	/// What this computer's own viewer shows in front, see `lumen_protocol::way`. A phone doesn't say it.
	#[cfg(not(target_os = "android"))]
	pub way: watch::Sender<String>,
}

pub(crate) struct Reservation(Desktop);
/// As long as this lives, the desktop says that this device is connected.
#[cfg(target_os = "linux")]
pub(crate) struct Shown(Desktop);

impl Desktop {
	pub fn reserve(&self, activity: Activity) -> Result<Reservation, Activity> {
		let mut owner = None;
		self.current.send_modify(|current| {
			owner = *current;
			current.get_or_insert(activity);
		});
		owner.map_or_else(|| Ok(Reservation(self.clone())), Err)
	}

	pub fn activity(&self) -> Option<Activity> {
		*self.current.borrow()
	}

	pub fn changes(&self) -> watch::Receiver<Option<Activity>> {
		self.current.subscribe()
	}

	#[cfg(target_os = "linux")]
	pub fn show(&self, name: &str) -> Shown {
		self.viewer.send_replace(name.into());
		Shown(self.clone())
	}

	#[cfg(target_os = "linux")]
	pub fn viewer(&self) -> watch::Receiver<String> {
		self.viewer.subscribe()
	}
}

#[cfg(target_os = "linux")]
impl Drop for Shown {
	fn drop(&mut self) {
		self.0.viewer.send_replace(String::new());
	}
}

impl Drop for Reservation {
	fn drop(&mut self) {
		self.0.current.send_replace(None);
	}
}
