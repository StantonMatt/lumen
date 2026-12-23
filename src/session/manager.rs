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
}

pub(crate) struct Reservation(Desktop);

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
}

impl Drop for Reservation {
	fn drop(&mut self) {
		self.0.current.send_replace(None);
	}
}
