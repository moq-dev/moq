use super::{Event::*, *};
use klaw::{Disabled, Explore, Machine};

impl Machine for Model {
	type Event = Event;
	type Output = Write;

	fn step(&mut self, event: Event, out: &mut Vec<Write>) -> Result<(), Disabled> {
		out.extend(self.step(event));
		Ok(())
	}
}

impl Explore for Model {
	fn events(&self, out: &mut Vec<Event>) {
		self.events(out);
	}
}

/// Reach a real pending probe signature. Unlike a dial, a refusal or a
/// timeout must leave the serving session in place and permit another probe.
#[test]
fn a_failed_probe_signature_can_be_retried() {
	let trace = klaw::checker(Model::new(Restart::Redial, true))
		.find(|m, _| {
			matches!(
				m.live().and_then(|l| l.probe.as_ref()).map(|p| &p.state),
				Some(Probing::Signing { .. })
			)
		})
		.unwrap_or_else(|_| panic!("unbounded search"))
		.expect("per-dial probe signature");
	let mut replay = trace.replay();
	while replay.step().is_some() {}
	for failure in [Sign(false), Timeout] {
		let mut model = replay.state().clone();
		for event in [failure, Poll, ProbeDue, Poll, Sign(true), Poll, Probed(true)] {
			let mut enabled = Vec::new();
			model.events(&mut enabled);
			assert!(enabled.contains(&event));
			let write = model.step(event);
			if event == Probed(true) {
				assert!(matches!(write, Some(Write::Migrating(0, _))));
			} else {
				assert_eq!(write, None);
				assert!(model.live().unwrap().stage.established());
			}
		}
	}
}
