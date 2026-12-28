//! The Vulkan instance lumen keeps once it has used it, and the device it keeps for a while.
//!
//! Creating an instance for every stream makes the Vulkan loader unload the
//! driver after each stream and load it again for the next one. NVIDIA's driver
//! does not survive that: `libnvidia-tls.so` uses static TLS, which glibc does
//! not give back on unload, so after about 26 reloads `vkCreateInstance` fails
//! with `VK_ERROR_INCOMPATIBLE_DRIVER`. So the instance is made once and kept.
//!
//! Creating a device takes 90 to 450 ms, and a viewer would wait for it. But an
//! idle one still wakes the processor over 100 times a second. So there is one
//! while a viewer streams or looks at its list of desktops, and a minute longer.
//! A stream frees its memory when it drops its encoder. But pixelforge keeps three
//! semaphores of it until the device goes, and each holds an open file.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use pixelforge::{Codec, VideoContext, VideoContextBuilder, VideoInstance};

const KEEP: Duration = Duration::from_secs(60);

/// How many views the kept device has shown.
static VIEWS: AtomicU32 = AtomicU32::new(0);
static INSTANCE: Mutex<Option<VideoInstance>> = Mutex::new(None);
/// Locked while a device is created.
static DEVICE: Mutex<Option<VideoContext>> = Mutex::new(None);
/// Never locked for long: 0.1 s while the device is dropped.
static LEASE: Mutex<Lease> = Mutex::new(Lease {
	until: None,
	watched: false,
});

static CHANGED: Condvar = Condvar::new();

struct Lease {
	/// When to drop the device. `None` while a stream uses it.
	until: Option<Instant>,
	/// A thread waits for that.
	watched: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn builder() -> VideoContextBuilder {
	VideoContextBuilder::new().app_name("lumen")
}

/// The kept device, or a new one if there is none or it was lost.
fn ready() -> Result<VideoContext, String> {
	let mut device = lock(&DEVICE);
	if let Some(context) = &*device {
		let _queues = context.lock_all_queues();
		// SAFETY: no other call uses the device's queues while all of them are locked.
		if unsafe { context.device().device_wait_idle() }.is_ok() {
			return Ok(context.clone());
		}
	}
	let instance = {
		let mut instance = lock(&INSTANCE);
		match instance.as_ref() {
			Some(instance) => instance.clone(),
			None => instance
				.insert(builder().build_instance().map_err(|e| e.to_string())?)
				.clone(),
		}
	};
	let context = builder()
		.require_encode(Codec::H265)
		.build_on(&instance)
		.map_err(|e| e.to_string())?;
	Ok(device.insert(context).clone())
}

/// Whether a stream gets its device without waiting.
pub fn is_ready() -> bool {
	DEVICE.try_lock().is_ok_and(|device| device.is_some())
}

/// The context for a stream, which can encode HEVC. Call `warm` when the stream is over.
pub fn video_context() -> Result<VideoContext, String> {
	lock(&LEASE).until = None;
	// At most 750 of those files. The host may open 1,024. Don't raise that, NVIDIA's libraries call select().
	// The new device delays this view, but only after 250 without a minute's pause.
	if VIEWS.load(Ordering::Relaxed) >= 250 {
		forget();
	}
	VIEWS.fetch_add(1, Ordering::Relaxed);
	ready()
}

/// Give the next stream a new device, after this one failed.
pub fn forget() {
	*lock(&DEVICE) = None;
	VIEWS.store(0, Ordering::Relaxed);
}

/// A viewer may connect soon. Have a device ready for a minute. If that fails, the stream tries again.
pub fn warm() {
	let mut lease = lock(&LEASE);
	lease.until = Some(Instant::now() + KEEP);
	if std::mem::replace(&mut lease.watched, true) {
		return;
	}
	// Not a thread of our own: the process waits for this one before it ends.
	tokio::task::spawn_blocking(|| {
		let _ = ready();
		let mut lease = lock(&LEASE);
		loop {
			let left = lease.until.map(|t| t.saturating_duration_since(Instant::now()));
			if left == Some(Duration::ZERO) {
				break;
			}
			let woken = CHANGED.wait_timeout(lease, left.unwrap_or(KEEP));
			lease = woken.unwrap_or_else(PoisonError::into_inner).0;
		}
		forget();
		lease.watched = false;
	});
}

/// Nobody may connect any more. Drop the device now.
pub fn cool() {
	lock(&LEASE).until = Some(Instant::now());
	CHANGED.notify_all();
}
