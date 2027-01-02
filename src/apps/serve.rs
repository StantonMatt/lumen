//! One open list, the same on every host. What windows and programs there are, the module above knows.
use std::collections::HashSet;
use std::io::{self, Error, ErrorKind};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream::FuturesUnordered};
use lumen_protocol::apps::{self, message, request};
use quinn::{RecvStream, SendStream};
use tokio::time::MissedTickBehavior;

use super::{Follow, Programs};

async fn read_request(mut input: RecvStream) -> io::Result<(RecvStream, u8, u16)> {
	let mut request = [0; 3];
	input.read_exact(&mut request).await.map_err(Error::other)?;
	Ok((input, request[0], u16::from_be_bytes([request[1], request[2]])))
}

/// Runs until the viewer closes the list.
pub(crate) async fn show(
	desktop: &Follow,
	programs: &Programs,
	mut output: SendStream,
	input: RecvStream,
) -> io::Result<()> {
	let (opened, mut windows, mut brought, mut started) = (Instant::now(), 0, 0, 0);
	let (mut sent, mut listed, mut width) = (Vec::new(), Vec::new(), 0);
	let (mut icons, mut asked) = (FuturesUnordered::new(), HashSet::new());
	// The programs this viewer was told of, and those of them it may start. Any other id is a guess.
	let (mut told, mut offered) = (HashSet::new(), HashSet::new());
	let mut tick = tokio::time::interval(Duration::from_millis(500));
	tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
	let mut next = std::pin::pin!(read_request(input));
	let result = loop {
		let (kind, id) = tokio::select! {
			_ = tick.tick() => {
				let Some(list) = programs.windows(desktop).await else { break Err(ErrorKind::TimedOut.into()) };
				windows = windows.max(list.windows.len());
				listed = list.windows.iter().map(|w| w.id).collect();
				told.extend(list.programs.iter().map(|p| p.0));
				let list = list.encode();
				if list != sent {
					apps::write(&mut output, message::WINDOWS, &list).await?;
					sent = list;
				}
				continue;
			},
			Some(icon) = icons.next() => {
				let icon: Vec<u8> = icon;
				apps::write(&mut output, message::ICON, &icon).await?;
				continue;
			},
			request = &mut next => {
				let Ok((input, kind, id)) = request else { break Ok(()) };
				next.set(read_request(input));
				(kind, id)
			},
		};
		let end = match kind {
			// Never one that was left out, whatever number a viewer guesses.
			request::BRING if !listed.contains(&id) => apps::GONE,
			request::BRING => programs.bring(desktop, id).await,
			request::START if !offered.contains(&id) => apps::FAILED,
			request::START => programs.start(desktop, id).await.map_or(apps::FAILED, |()| apps::DONE),
			request::ICON => {
				if told.contains(&id) && asked.insert(id) {
					icons.push(programs.icon(desktop, id));
				}
				continue;
			},
			request::WIDTH => {
				width = id;
				continue;
			},
			request::HEIGHT => {
				programs.shape(desktop, [width, id]).await;
				continue;
			},
			request::PROGRAMS => {
				let programs = programs.to_start(desktop).await;
				offered = programs.iter().map(|p| p.0).collect();
				told.extend(&offered);
				apps::write(&mut output, message::PROGRAMS, &apps::names(&programs)).await?;
				continue;
			},
			_ => continue,
		};
		brought += u32::from(kind == request::BRING && end == apps::DONE);
		started += u32::from(kind == request::START && end == apps::DONE);
		let id = id.to_be_bytes();
		apps::write(&mut output, message::RESULT, &[kind, id[0], id[1], end]).await?;
	};
	let (seconds, icons) = (opened.elapsed().as_secs(), asked.len());
	tracing::info!("Open apps: open_s={seconds} windows={windows} brought={brought} started={started} icons={icons}");
	result
}
