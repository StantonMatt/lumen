use std::{
	collections::HashMap,
	future::pending,
	time::{Duration, Instant},
};

use futures_util::StreamExt;
use tokio::sync::{oneshot, watch};
use zbus::{Proxy, connection::Builder, fdo::DBusProxy, zvariant::Value};

use crate::question::{self, Question};

/// Whether the user allowed it, or `None` if the question went away without an answer from them. It's asked in a window, which
/// then waits for the other side as long as it lives. If the window doesn't come, or somebody has the screen read aloud, in a notice.
/// Never on a lock screen, and not if nobody can say whether it's there. `able` says whether the question can be seen. As long
/// as it can't, this tries again.
pub(crate) async fn approve(
	name: &str,
	replacing: bool,
	code: Option<[u8; 6]>,
	(screen, deadline): (&str, Instant),
	able: &watch::Sender<bool>,
) -> (Option<bool>, Option<Question>) {
	let (lock, open) = watch::channel(false);
	let digits = code.map(|digits| String::from_utf8_lossy(&digits).into_owned());
	let digits = digits.unwrap_or_default();
	let question = async {
		loop {
			// The first word about the lock takes a moment.
			let unlocked = || until(open.clone(), true);
			if !tokio::time::timeout(Duration::from_secs(1), unlocked())
				.await
				.unwrap_or(false)
			{
				able.send_replace(false);
				if !unlocked().await {
					pending::<()>().await;
				}
			}
			let ask = async {
				if let Some(program) = question::program()
					&& !read_aloud().await
				{
					let left = deadline.saturating_duration_since(Instant::now());
					let (again, seconds) = (u8::from(replacing), left.as_secs());
					let about = format!("{screen}\n{name}\n{digits}\n{again}\n{seconds}\n");
					let asked = question::ask(&program, &about, left, || asking(able)).await;
					if let Some((answer, window)) = asked {
						return Some((answer, Some(window)));
					}
				}
				let answer = notice(name, replacing, code, able.clone()).await;
				answer.map(|answer| (answer, None))
			};
			tokio::select! {
				biased;
				_ = until(open.clone(), false) => {},
				asked = ask => match asked {
					Some(answer) => return answer,
					None => {
						able.send_replace(false);
						tokio::time::sleep(Duration::from_secs(5)).await;
					},
				}
			}
		}
	};
	tokio::select! {
		biased;
		() = crate::follow::unlocked(lock) => pending().await,
		answer = question => answer,
	}
}

fn asking(able: &watch::Sender<bool>) {
	able.send_if_modified(|able| !std::mem::replace(able, true));
}

/// Whether it has come to that.
async fn until(mut open: watch::Receiver<bool>, wanted: bool) -> bool {
	open.wait_for(|open| *open == wanted).await.is_ok()
}

/// Whether a screen reader is running. It wouldn't read a window that never has the keyboard.
async fn read_aloud() -> bool {
	const STATUS: &str = "org.a11y.Status";
	let ask = async {
		let bus = Builder::session()?.build().await?;
		// Asking must not start that service.
		if !DBusProxy::new(&bus)
			.await?
			.name_has_owner("org.a11y.Bus".try_into()?)
			.await?
		{
			return Ok(false);
		}
		let properties = Some("org.freedesktop.DBus.Properties");
		let name = (STATUS, "ScreenReaderEnabled");
		let answer = bus
			.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", properties, "Get", &name)
			.await?;
		bool::try_from(answer.body().deserialize::<Value>()?).map_err(Into::into)
	};
	let answer: Result<zbus::Result<bool>, _> = tokio::time::timeout(Duration::from_secs(1), ask).await;
	matches!(answer, Ok(Ok(true)))
}

/// `None` if it can't be seen, or not any more.
async fn notice(name: &str, replacing: bool, code: Option<[u8; 6]>, able: watch::Sender<bool>) -> Option<Option<bool>> {
	let mut body = String::new();
	let title = match code {
		Some(digits) => {
			let code = String::from_utf8_lossy(&digits);
			body = format!("<b>{} {}</b>\n{name}\n", &code[..3], &code[3..]);
			"Allow only if the codes match".into()
		},
		None => format!("Allow pairing with {name}?"),
	};
	body.push_str("This device will be able to view and control your desktop, hear its sound and share copied text.");
	if replacing {
		body.push_str(" This replaces this device’s previous approval.");
	}
	let actions = &["deny", "Deny", "allow", "Allow"];
	ask(title, body, actions, 120_000, question::EARLY, move || asking(&able)).await
}

/// Says that another device has taken over, until somebody presses its Disconnect. Without one before it, never.
pub(crate) async fn taken_over(name: &str, before: Option<String>) {
	if let Some(before) = before {
		let title = format!("{} is connected now", crate::window::label(name));
		let body = format!("It took over from {}.", crate::window::label(&before));
		let early = Duration::from_millis(500);
		if ask(title, body, &["allow", "Disconnect"], 10_000, early, || {}).await == Some(Some(true)) {
			return;
		}
	}
	pending().await
}

/// `None` if it can't be seen, or not any more. `shown` is called once it can.
async fn ask(
	title: String,
	body: String,
	actions: &'static [&'static str],
	ms: i32,
	early: Duration,
	shown: impl FnOnce() + Send + 'static,
) -> Option<Option<bool>> {
	let (reply, decision) = oneshot::channel();
	// If cancelled during Notify, finish reading the ID so we can still dismiss it.
	tokio::spawn(async move {
		if let Err(error) = prompt(&title, body, actions, (ms, early), shown, reply).await {
			tracing::warn!("Desktop notice unavailable: {error}");
		}
	});
	decision.await.ok()
}

async fn prompt(
	title: &str,
	body: String,
	actions: &[&str],
	(ms, early): (i32, Duration),
	seen: impl FnOnce(),
	mut reply: oneshot::Sender<Option<bool>>,
) -> zbus::Result<()> {
	const SCREEN: &str = "org.freedesktop.ScreenSaver";
	const NOTIFY: &str = "org.freedesktop.Notifications";
	let bus = Builder::session()?
		.method_timeout(Duration::from_secs(5))
		.build()
		.await?;
	let screen = Proxy::new(&bus, SCREEN, "/ScreenSaver", SCREEN).await?;
	let mut lock = screen.receive_signal("ActiveChanged").await?;
	let mut restart = screen.receive_owner_changed().await?;
	let dbus = DBusProxy::new(&bus).await?;
	let mut changed = dbus.receive_name_owner_changed_with_args(&[(0, NOTIFY)]).await?;
	let owner = dbus.get_name_owner(NOTIFY.try_into()?).await?;
	let service = Proxy::new(&bus, owner, "/org/freedesktop/Notifications", NOTIFY).await?;
	let mut signals = service.receive_all_signals().await?;
	if screen.call::<_, _, bool>("GetActive", &()).await? || reply.is_closed() {
		return Ok(());
	}

	let picture = crate::tray::picture(64); // The files of an icon theme may not be there.
	let (side, data) = (picture.width() as i32, crate::tray::colors(&picture));
	let hints = HashMap::from([
		("desktop-entry", Value::from("lumen")),
		("image-data", Value::from((side, side, side * 4, true, 8, 4, data))),
	]);
	let issued = service
		.call_method("Notify", &("Lumen", 0u32, "", title, body, actions, hints, ms))
		.await?;
	let id: u32 = issued.body().deserialize()?;
	let shown = Instant::now();
	if id == 0 {
		return Ok(());
	}
	// If the screen has been locked meanwhile, nobody waits for it any more.
	if !reply.is_closed() {
		seen();
	}

	let action = async {
		while let Some(signal) = signals.next().await {
			if signal.recv_position() <= issued.recv_position() {
				continue;
			}
			match signal.header().member().map(|m| m.as_str()) {
				Some("ActionInvoked") => {
					let (which, key) = signal.body().deserialize::<(u32, String)>().ok()?;
					if which == id {
						let answer = pressed(&key, shown.elapsed(), early);
						if answer != Some(true) {
							return Some(answer);
						}
						let locked: bool = screen.call("GetActive", &()).await.ok()?;
						return (!locked).then_some(Some(true));
					}
				},
				Some("NotificationClosed") => {
					let (which, reason) = signal.body().deserialize::<(u32, u32)>().ok()?;
					if which == id {
						return Some(closed(reason));
					}
				},
				_ => {},
			}
		}
		None
	};
	let choice = tokio::select! {
		biased;
		_ = reply.closed() => None,
		_ = lock.next() => None,
		_ = restart.next() => None,
		_ = changed.next() => None,
		choice = action => choice,
	};
	if let Some(answer) = choice {
		let _ = reply.send(answer);
	}
	service.call_noreply("CloseNotification", &id).await
}

/// What a button says. "Allow" right after the prompt came was the second click on an earlier one in the same place:
/// no answer, because nobody has read this one yet.
fn pressed(key: &str, after: Duration, early: Duration) -> Option<bool> {
	(key != "allow" || after >= early).then_some(key == "allow")
}

/// What a closed prompt says. Only the user's own dismissal (2) is a "no". Expired (1), closed by a
/// call (3) and unknown (4) are no answer.
fn closed(reason: u32) -> Option<bool> {
	(reason == 2).then_some(false)
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	#[test]
	fn a_second_click_does_not_allow() {
		for (key, after, answer) in [
			("allow", 999, None),
			("allow", 1000, Some(true)),
			("deny", 0, Some(false)),
		] {
			assert_eq!(
				super::pressed(key, Duration::from_millis(after), super::question::EARLY),
				answer,
				"{key} {after}"
			);
		}
	}

	#[test]
	fn only_the_user_refuses_by_closing_the_prompt() {
		for (reason, answer) in [(1, None), (2, Some(false)), (3, None), (4, None)] {
			assert_eq!(super::closed(reason), answer, "{reason}");
		}
	}
}
