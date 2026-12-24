//! Video players show a picture when its sound is heard, by the delay that the sound output reports. A viewer hears
//! it later, so while somebody is connected, the output that Lumen records reports that much more.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::core::CoreRc;
use pw::loop_::Timeout;
use pw::main_loop::MainLoopRc;
use pw::node::{Node, NodeListener};
use pw::spa::param::ParamType;
use pw::spa::pod::{Object, Pod, Property, Value, serialize::PodSerializer};
use pw::spa::{sys::SPA_PROP_latencyOffsetNsec as OFFSET, utils};

/// Lumen adds its share to the offset that somebody may have set for an output themselves. Theirs are whole
/// microseconds, so the last three digits are free to say how many steps of 10 ms are Lumen's: 50,000,000 ns becomes
/// 320,000,027 for 270 ms more. That way it can always be taken out again, even after a crash, without a note anywhere.
const STEP: i64 = 10_000_001;
const MOST: i64 = 50;

fn steps(offset: i64) -> i64 {
	offset.rem_euclid(1000)
}

/// With its offset if Lumen can change that. The listener has to be dropped before the node.
type Output = (NodeListener, Node, Option<i64>);

#[derive(Default)]
pub struct Outputs {
	nodes: RefCell<HashMap<u32, Output>>,
	recorded: Cell<Option<u32>>,
	steps: Cell<i64>,
}

impl Outputs {
	/// `recorder` is the number of the stream that records.
	pub fn watch(core: &CoreRc, recorder: impl Fn() -> u32 + 'static) -> Result<(Rc<Self>, impl Sized), pw::Error> {
		let outputs = Rc::<Self>::default();
		let registry = core.get_registry_rc()?;
		let (all, found, gone) = (registry.clone(), outputs.clone(), outputs.clone());
		let listener = registry
			.add_listener_local()
			.global(move |global| {
				let prop = |key| global.props.and_then(|props| props.get(key));
				let number = |key| prop(key)?.parse().ok();
				if number("link.input.node") == Some(recorder()) {
					found.recorded.set(number("link.output.node"));
					found.apply();
				} else if prop("media.class") == Some("Audio/Sink")
					&& let Ok(node) = all.bind::<Node, _>(global)
				{
					let (id, outputs) = (global.id, Rc::downgrade(&found));
					let changed = move |_, _, _, _, props: Option<&Pod>| {
						let props = props.and_then(|props| props.as_object().ok());
						let offset =
							props.and_then(|props| props.find_prop(utils::Id(OFFSET))?.value().get_long().ok());
						if let (Some(outputs), Some(offset)) = (outputs.upgrade(), offset) {
							outputs.changed(id, offset);
						}
					};
					let listener = node.add_listener_local().param(changed).register();
					node.subscribe_params(&[ParamType::Props]);
					found.nodes.borrow_mut().insert(id, (listener, node, None));
				}
			})
			.global_remove(move |id| drop(gone.nodes.borrow_mut().remove(&id)))
			.register();
		Ok((outputs, listener))
	}

	fn changed(&self, id: u32, offset: i64) {
		// More than MOST can only be somebody's own offset in nanoseconds. That output is left alone.
		let usable = Some(offset).filter(|&offset| steps(offset) <= MOST);
		let known = |nodes: &mut HashMap<u32, Output>| std::mem::replace(&mut nodes.get_mut(&id)?.2, usable);
		let old = known(&mut self.nodes.borrow_mut());
		// Clear up after a crash, and come back after somebody set an offset. Never fight with another Lumen.
		if old.is_none() || steps(offset) == 0 {
			self.apply();
		}
	}

	/// Let players show their pictures this many ms later. Returns how many of them that can be.
	pub fn tell(&self, ms: u16) -> u16 {
		self.steps.set(i64::from(ms / 10).min(MOST));
		self.apply() as u16 * 10
	}

	fn apply(&self) -> i64 {
		let mut told = 0;
		for (&id, (_, node, offset)) in self.nodes.borrow_mut().iter_mut() {
			let Some(offset) = offset else { continue };
			let wanted = if self.recorded.get() == Some(id) {
				self.steps.get()
			} else {
				0
			};
			told += wanted;
			let more = wanted - steps(*offset);
			if more != 0 {
				*offset += more * STEP;
				let props = pod(Object {
					type_: utils::SpaTypes::ObjectParamProps.as_raw(),
					id: ParamType::Props.as_raw(),
					properties: vec![Property::new(OFFSET, Value::Long(*offset))],
				});
				node.set_param(ParamType::Props, 0, Pod::from_bytes(&props).expect("serialized above"));
			}
			// A viewer follows its connection in single steps. They would bury everything else in the log.
			if more.abs() > 1 {
				tracing::info!("Players now show their pictures {} ms later", wanted * 10);
			}
		}
		told
	}
}

pub fn pod(object: Object) -> Vec<u8> {
	PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
		.expect("serializing to memory does not fail")
		.0
		.into_inner()
}

pub fn connect() -> Result<(MainLoopRc, CoreRc), pw::Error> {
	pw::init();
	let main_loop = MainLoopRc::new(None)?;
	let core = pw::context::ContextRc::new(&main_loop, None)?.connect_rc(None)?;
	Ok((main_loop, core))
}

/// Wait until PipeWire has done everything asked of it. It drops what it hasn't read when a connection ends.
pub fn settle(main_loop: &MainLoopRc, core: &CoreRc) {
	let done = Rc::new(Cell::new(None));
	let seen = done.clone();
	let _listener = core
		.add_listener_local()
		.done(move |_, number| seen.set(Some(number)))
		.register();
	let asked = core.sync(0).ok();
	// Opening a sound card alone keeps it busy for 150 ms.
	let end = Instant::now() + Duration::from_secs(1);
	// Not with run(): a recording that fails meanwhile would quit it.
	while done.get() != asked && Instant::now() < end {
		main_loop.loop_().iterate(Timeout::Finite(Duration::from_millis(50)));
	}
}

/// Take Lumen's share out of every output, in case an earlier run ended without that.
pub fn restore() -> Result<(), pw::Error> {
	let (main_loop, core) = connect()?;
	let _outputs = Outputs::watch(&core, || u32::MAX)?;
	// Find the outputs, hear their offsets, change them.
	for _ in 0..3 {
		settle(&main_loop, &core);
	}
	Ok(())
}

#[test]
fn an_offset_says_how_much_of_it_is_lumens() {
	for own in [0, 50_000_000, -20_010_000] {
		for lumens in [0, 9, 27, MOST] {
			let offset = own + lumens * STEP;
			assert_eq!((steps(offset), offset - steps(offset) * STEP), (lumens, own));
		}
	}
}
