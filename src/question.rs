//! The question whether a device may control this desktop, in a window of its own. The host starts it itself and gives it one
//! end of a pair of sockets, which has no name. So no other program can answer.
use std::os::{fd::OwnedFd, unix::net};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;

/// How long the window may take until it's on the screen.
const COMES: Duration = Duration::from_millis(1500);
/// It opens where somebody may be clicking just now. An answer this early is none.
pub(crate) const EARLY: Duration = Duration::from_secs(1);

/// The window stays as long as this lives.
pub(crate) struct Question {
	line: UnixStream,
	child: Child,
}

impl Question {
	/// Whether somebody has changed their mind after "Allow". Otherwise the window has gone.
	pub async fn withdrawn(&mut self) -> bool {
		self.line.read_u8().await.is_ok_and(|said| said == b'N')
	}
}

/// The window's program, beside this one. It's only there where Plasma's layers are.
pub(crate) fn program() -> Option<PathBuf> {
	let beside = std::env::current_exe().ok()?.with_file_name("lumen-ask");
	beside.exists().then_some(beside)
}

/// What somebody has answered, if anything. `seen` is called once the window is there. `None` if the window didn't come. Then it's gone for good.
pub(crate) async fn ask(
	program: &Path,
	about: &str,
	lasts: Duration,
	seen: impl FnOnce(),
) -> Option<(Option<bool>, Question)> {
	let mut question = start(program)?;
	let comes = async {
		question.line.write_all(about.as_bytes()).await?;
		question.line.read_u8().await
	};
	if !matches!(timeout(COMES, comes).await, Ok(Ok(b'S'))) {
		let _ = question.child.kill().await; // It has ended when this returns.
		return None;
	}
	seen();
	let shown = Instant::now();
	let answer = match timeout(lasts, question.line.read_u8()).await {
		_ if shown.elapsed() < EARLY => None,
		Ok(Ok(b'Y')) => Some(true),
		Ok(Ok(b'N')) => Some(false),
		_ => None,
	};
	Some((answer, question))
}

fn start(program: &Path) -> Option<Question> {
	let (host, window) = net::UnixStream::pair().ok()?;
	host.set_nonblocking(true).ok()?;
	let child = Command::new(program)
		.stdin(Stdio::from(OwnedFd::from(window)))
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.kill_on_drop(true)
		.spawn();
	Some(Question {
		line: UnixStream::from_std(host).ok()?,
		child: child.ok()?,
	})
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::os::unix::fs::PermissionsExt;

	use super::*;

	#[tokio::test]
	async fn only_a_window_that_was_seen_for_a_second_answers() {
		let dir = std::env::temp_dir().join(format!("lumen-question-{}", std::process::id()));
		fs::create_dir_all(&dir).unwrap();
		let gone = |pid: &str| !Path::new("/proc").join(pid.trim()).exists();
		let long = Duration::from_secs(3);
		let cases = [
			(
				"allowed",
				"printf S; sleep 1.1; printf Y; sleep 9",
				long,
				true,
				Some(true),
			),
			(
				"denied",
				"printf S; sleep 1.1; printf N; sleep 9",
				long,
				true,
				Some(false),
			),
			("too early", "printf S; sleep .8; printf Y; sleep 9", long, true, None),
			("closed", "printf S; sleep 1.1", long, true, None),
			("nonsense", "printf S; sleep 1.1; printf y; sleep 9", long, true, None),
			(
				"time is up",
				"printf S; sleep 9",
				Duration::from_millis(1200),
				true,
				None,
			),
			("never comes", "sleep 9", long, false, None),
			(
				"comes too late",
				"sleep 1.6; printf S; sleep 1.1; printf Y",
				long,
				false,
				None,
			),
			(
				"comes just then",
				"sleep 1.49; printf S; sleep 9",
				Duration::from_millis(1100),
				false,
				None,
			),
			("ends at once", "exit 1", long, false, None),
			("answers without a window", "printf Y", long, false, None),
		];
		let check = async |(name, script, lasts, comes, expected): (&str, &str, Duration, bool, Option<bool>)| {
			let (program, pid) = (dir.join(name), dir.join(format!("{name}.pid")));
			fs::write(
				&program,
				format!(
					"#!/bin/sh\necho $$ > '{}'\nread about\n[ \"$about\" = galaxy ] || exit 1\nexec >&0\n{script}\n",
					pid.display()
				),
			)
			.unwrap();
			fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
			let outcome = ask(&program, "galaxy\n", lasts, || {}).await;
			let pid = fs::read_to_string(&pid).unwrap();
			if name == "comes just then" {
				// Either way is right, but never a window and a notice.
				assert!(outcome.is_some() || gone(&pid), "{name}");
			} else {
				assert_eq!(
					outcome.as_ref().map(|(answer, _)| *answer),
					comes.then_some(expected),
					"{name}"
				);
			}
			assert!(outcome.is_some() || gone(&pid), "{name}");
			drop(outcome);
			for _ in 0..200 {
				if gone(&pid) {
					break;
				}
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
			assert!(gone(&pid), "{name}: the window outlives its question");
		};
		futures_util::future::join_all(cases.map(check)).await;
		assert!(ask(&dir.join("none"), "galaxy\n", long, || {}).await.is_none());
		fs::remove_dir_all(dir).unwrap();
	}
}
