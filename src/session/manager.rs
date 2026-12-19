use std::sync::{Arc, Mutex};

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

	pub fn activity(&self) -> Option<Activity> {
		*self.current.lock().unwrap()
	}
}

impl Drop for Reservation {
	fn drop(&mut self) {
		*self.0.current.lock().unwrap() = None;
	}
}

#[test]
fn desktop_reservation_excludes_concurrent_streaming_and_pairing() {
	let desktop = Desktop::default();
	let stream = desktop.reserve(Activity::Streaming).unwrap();
	assert_eq!(desktop.reserve(Activity::Pairing).err(), Some(Activity::Streaming));
	assert_eq!(desktop.reserve(Activity::Streaming).err(), Some(Activity::Streaming));
	drop(stream);
	let pairing = desktop.reserve(Activity::Pairing).unwrap();
	assert_eq!(desktop.reserve(Activity::Streaming).err(), Some(Activity::Pairing));
	drop(pairing);
	assert!(desktop.reserve(Activity::Streaming).is_ok());
}
