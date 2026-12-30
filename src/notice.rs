use std::{
	collections::HashMap,
	future::pending,
	time::{Duration, Instant},
};

use futures_util::StreamExt;
use tokio::sync::oneshot;
use zbus::{Proxy, connection::Builder, fdo::DBusProxy, zvariant::Value};

/// Whether the user allowed it, or `None` if the prompt went away without an answer from them.
pub(crate) async fn approve(name: &str, replacing: bool, code: Option<[u8; 6]>) -> Option<bool> {
	let (reply, decision) = oneshot::channel();
	let mut body = String::new();
	let title = match code {
		Some(digits) => {
			let code = String::from_utf8_lossy(&digits);
			body = format!("<b>{} {}</b>\n{name}\n", &code[..3], &code[3..]);
			"Allow only if the codes match".into()
		},
		None => format!("Allow pairing with {name}?"),
	};
	// If cancelled during Notify, finish reading the ID so we can still dismiss it.
	tokio::spawn(async move {
		if let Err(error) = prompt(&title, body, replacing, reply).await {
			tracing::warn!("Desktop approval unavailable: {error}");
		}
	});
	match decision.await {
		Ok(answer) => answer,
		Err(_) => pending().await, // Keep the independent CLI approval available.
	}
}

async fn prompt(
	title: &str,
	mut body: String,
	replacing: bool,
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

	body.push_str("This device will be able to view and control your desktop, hear audio and share clipboard text.");
	if replacing {
		body.push_str(" This replaces this device’s previous approval.");
	}
	let actions = vec!["deny", "Deny", "allow", "Allow"];
	let hints = HashMap::from([("desktop-entry", Value::from("lumen"))]);
	let issued = service
		.call_method("Notify", &("Lumen", 0u32, "", title, body, actions, hints, 120_000i32))
		.await?;
	let id: u32 = issued.body().deserialize()?;
	let shown = Instant::now();
	if id == 0 {
		return Ok(());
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
						let answer = pressed(&key, shown.elapsed());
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
fn pressed(key: &str, after: Duration) -> Option<bool> {
	(key != "allow" || after >= Duration::from_millis(500)).then_some(key == "allow")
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
			("allow", 499, None),
			("allow", 500, Some(true)),
			("deny", 0, Some(false)),
		] {
			assert_eq!(
				super::pressed(key, Duration::from_millis(after)),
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
