//! "Open apps" on a Mac. The app knows the windows and programs, and answers one question after another.
//! Titles go to the viewer only. Never log them.
use std::{ffi::c_void, rc::Rc, time::Duration};

use lumen_protocol::apps::{self, List, message, request};
use quinn::{RecvStream, SendStream};
use tokio::{
	sync::{Semaphore, oneshot},
	time::timeout,
};

use super::{Sink, ptr, slice, stream::Stop};

#[path = "../../../src/apps/serve.rs"]
mod serve;

/// What the app is asked besides the viewer's own requests, all but the first without an answer.
const LIST: u8 = 0;
/// The session is over. Windows that came stay for now, but no other may follow.
const ENDED: u8 = 253;
/// The list was closed. Nothing of it may be kept.
const CLOSED: u8 = 254;
/// Windows return to where they were.
const LEAVE: u8 = 255;

/// The app's answer to one question.
pub struct Reply {
	answer: oneshot::Sender<Vec<u8>>,
	stop: Stop,
}
pub(crate) type Ask = unsafe extern "C" fn(*mut c_void, *mut Reply, u32, u16);

fn tell(sink: &Sink, ask: Ask, kind: u8) {
	unsafe { ask(sink.context, ptr::null_mut(), kind.into(), 0) };
}

/// Dropping it sends windows back that came to the shared screen.
pub(crate) struct Follow {
	sink: Rc<Sink>,
	ask: Ask,
}

impl Follow {
	pub(super) fn new(sink: Rc<Sink>, ask: Ask) -> Self {
		Self { sink, ask }
	}

	/// These two are only for the way windows follow in KWin.
	pub fn record(&self, _: u8, _: u16, _: u16, _: u16) {}
	pub async fn uncover(&self) -> Option<bool> {
		Some(false)
	}
}

impl Drop for Follow {
	fn drop(&mut self) {
		tell(&self.sink, self.ask, LEAVE);
	}
}

/// Dropping it says that the session is over.
pub(crate) struct Session<'a>(pub &'a Follow);

impl Drop for Session<'_> {
	fn drop(&mut self) {
		tell(&self.0.sink, self.0.ask, ENDED);
	}
}

/// One list, from open to closed. The app knows the programs and their ids.
pub(crate) struct Programs {
	sink: Rc<Sink>,
	ask: Ask,
	stop: Stop,
	/// How many icons are asked for at once.
	icons: Semaphore,
}

/// Runs until the viewer closes the list. Dropping it before that ends it too.
pub(crate) async fn open(desktop: &Follow, stop: Stop, output: SendStream, input: RecvStream) {
	let programs = Programs {
		sink: desktop.sink.clone(),
		ask: desktop.ask,
		stop,
		icons: Semaphore::new(3),
	};
	// A viewer that closes the list takes back what it still waits for.
	let closed = output.stopped();
	tokio::select! {
		_ = closed => {},
		_ = serve::show(desktop, &programs, output, input) => {},
	}
}

impl Drop for Programs {
	fn drop(&mut self) {
		tell(&self.sink, self.ask, CLOSED);
	}
}

impl Programs {
	/// Whoever drops this takes the question back.
	async fn ask(&self, kind: u8, id: u16) -> Option<Vec<u8>> {
		let (answer, answered) = oneshot::channel();
		let reply = Reply {
			answer,
			stop: self.stop.clone(),
		};
		unsafe { (self.ask)(self.sink.context, Box::into_raw(Box::new(reply)), kind.into(), id) };
		// The first start of a program takes a while.
		let wait = Duration::from_secs(if kind == request::START { 10 } else { 5 });
		timeout(wait, answered).await.ok()?.ok()
	}

	async fn windows(&self, _: &Follow) -> Option<List> {
		List::decode(&self.ask(LIST, 0).await?)
	}

	async fn bring(&self, _: &Follow, id: u16) -> u8 {
		let answer = self.ask(request::BRING, id).await;
		answer.and_then(|a| a.first().copied()).unwrap_or(apps::FAILED)
	}

	async fn start(&self, _: &Follow, id: u16) -> Option<()> {
		(self.ask(request::START, id).await? == [apps::DONE]).then_some(())
	}

	async fn icon(&self, _: &Follow, id: u16) -> Vec<u8> {
		let _turn = self.icons.acquire().await;
		let png = self.ask(request::ICON, id).await.unwrap_or_default();
		let icon = [&id.to_be_bytes()[..], &png].concat();
		apps::check(message::ICON, icon, &mut vec![]).unwrap_or_default()
	}

	async fn to_start(&self, _: &Follow) -> Vec<(u16, String)> {
		let names = self.ask(request::PROGRAMS, 0).await.unwrap_or_default();
		apps::read_names(&names).unwrap_or_default()
	}

	async fn shape(&self, _: &Follow, _: [u16; 2]) {}
}

/// Whether the viewer is still connected, has that list open and waits. Ask right before anything it leads to.
/// # Safety
/// Only before the answer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_wanted(reply: &Reply) -> bool {
	!reply.answer.is_closed() && !reply.stop.is_shutdown_triggered()
}

/// # Safety
/// Answer each question once, on any thread. The bytes must be readable for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lumen_host_reply(reply: Box<Reply>, data: *const u8, n: usize) {
	let answer = if n > 0 {
		unsafe { slice::from_raw_parts(data, n) }.to_vec()
	} else {
		Vec::new()
	};
	let _ = reply.answer.send(answer);
}
