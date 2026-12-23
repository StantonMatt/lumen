//! Real-time priority for the threads that every key and picture passes through, so a busy desktop
//! doesn't hold them up. rtkit grants it to a user service without root.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use zbus::{Connection, Proxy};

/// Thread names, cut to the kernel's 15 characters. Input and all network traffic run on `lumen`.
/// The graphics driver's own threads carry the name of the thread that started them.
const THREADS: [&str; 5] = ["lumen", "video-capture", "video-send", "pixelforge-enco", "audio"];
/// The kernel ends the process if one of the threads runs this long without a pause. Whenever a stream
/// opens, PipeWire sets rtkit's maximum of 200 ms for the whole process, with no warning before it. A
/// lower limit can't be raised again without root, so PipeWire's attempt fails and the warning stays.
const LIMIT_US: libc::rlim_t = 190_000;
/// When the kernel warns the thread. In measured sessions the longest stretch was 10 ms.
const WARNING_US: libc::rlim_t = 100_000;

/// Threads that got the kernel's warning.
static STEPPED_DOWN: AtomicU32 = AtomicU32::new(0);

/// Raise the running threads. Lumen works without it, so a refusal is only logged.
pub async fn raise() {
	let warned = STEPPED_DOWN.swap(0, Ordering::Relaxed);
	if warned > 0 {
		tracing::warn!(
			"{warned} threads ran for {} ms without a pause and lost real-time priority",
			WARNING_US / 1000
		);
	}
	if request().await.is_err() {
		// rtkit takes 25 requests in 20 seconds, from all of the user's programs together.
		tokio::time::sleep(Duration::from_secs(30)).await;
		if let Err(e) = request().await {
			tracing::warn!("No real-time priority, a busy desktop can delay the stream: {e}");
		}
	}
}

/// The kernel's warning, on the thread that ran too long: go back to normal priority.
extern "C" fn step_down(_: libc::c_int) {
	let normal = libc::sched_param { sched_priority: 0 };
	// SAFETY: a system call that signal handlers may make. 0 is this thread. Without root, it can't
	// drop the flag that rtkit set.
	unsafe { libc::sched_setscheduler(0, libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK, &normal) };
	// The kernel has just moved the warning beyond the limit. The next thread needs one too.
	limit();
	STEPPED_DOWN.fetch_add(1, Ordering::Relaxed);
}

fn limit() -> bool {
	let limit = libc::rlimit {
		rlim_cur: WARNING_US,
		rlim_max: LIMIT_US,
	};
	// SAFETY: reads the struct for the length of the call.
	unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &limit) == 0 }
}

async fn request() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
	// SAFETY: the handler makes only system calls and changes an atomic.
	let old = unsafe { libc::signal(libc::SIGXCPU, step_down as *const () as libc::sighandler_t) };
	if old == libc::SIG_ERR || !limit() {
		return Err(std::io::Error::last_os_error().into());
	}
	let bus = Connection::system().await?;
	let name = "org.freedesktop.RealtimeKit1";
	let rtkit = Proxy::new(&bus, name, "/org/freedesktop/RealtimeKit1", name).await?;
	let mut result = Ok(());
	for task in std::fs::read_dir("/proc/self/task")?.flatten() {
		let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
		if THREADS.contains(&comm.trim_end()) {
			let thread: u64 = task.file_name().to_string_lossy().parse()?;
			// A driver thread may have ended by now. Still raise the others.
			if let Err(e) = rtkit.call_method("MakeThreadRealtime", &(thread, 1u32)).await {
				result = Err(e.into());
			}
		}
	}
	result
}
