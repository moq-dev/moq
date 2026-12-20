//! Two independent sessions contributing to the same origin. Stall the
//! reader on one while the other loses or violates its announcement stream.
use super::*;
use crate::lite::test_transport::{Close, ScriptedSession};
use klaw::{Disabled, Explore, Machine};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	Start,
	Sync,
	Read,
	Fail(Failure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Failure {
	Duplicate,
	Reset,
	Fin,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Announce(Vec<Event>);

impl Announce {
	async fn replay(&self) {
		const V: Version = Version::Lite07;
		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let waiter = &kio::Waiter::noop();
		let sync = wire(lite::AnnounceBroadcast::Synced { prefix: 0 });
		let peer = ScriptedSession::new(announce_script(
			V,
			&[&announce_ok(V, 0), &announce_start(V, "other"), &sync],
		));
		let good = ScriptedSession::new(announce_script(V, &[&announce_ok(V, 0)]));
		let (mut other, _) = prefix_on(V, peer.clone(), origin.clone());
		let (mut healthy, consumer) = prefix_on(V, good.clone(), origin);
		let Announcing::Routes(run) = &other else {
			unreachable!()
		};
		let slots = run.1.announces.clone();
		let free = slots.available();
		let mut cursor = consumer.scope("live", &crate::Prefixes::all()).unwrap().routes();
		assert!(other.poll(waiter).is_pending());
		consumer
			.scope("other", &crate::Prefixes::all())
			.unwrap()
			.routes()
			.assert_next_active("");
		assert!(slots.available() < free);
		let mut other = Some(other);
		let mut synced = false;
		let mut read = false;
		for &event in &self.0 {
			match event {
				Event::Start => good.push(&announce_script(V, &[&announce_start(V, "live")])),
				Event::Sync => {
					good.push(&announce_script(V, &[&sync]));
					synced = true;
				}
				Event::Read => {
					cursor.assert_next_active("");
					read = true;
				}
				Event::Fail(failure) => {
					let mut failed = other.take().unwrap();
					match failure {
						Failure::Duplicate => peer.push(&announce_script(V, &[&sync])),
						Failure::Reset => peer.close(Close::ResetStream(7)),
						Failure::Fin => peer.close(Close::Fin),
					}
					let result = failed.poll(waiter);
					match failure {
						Failure::Fin => assert!(result.is_pending()),
						_ => assert!(
							matches!(result, Poll::Ready(Err(Error::ProtocolViolation))),
							"{result:?}"
						),
					}
					drop(failed);
					assert_eq!(slots.available(), free);
				}
			}
			assert!(healthy.poll(waiter).is_pending());
			assert!(good.log.closes().is_empty());
			assert_eq!(cursor.is_synced(), synced && read, "{:?}", self.0);
		}
	}
}

impl Machine for Announce {
	type Event = Event;
	type Output = ();
	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.0.push(event);
		kio::clock::sim::run_seeded(0, self.replay());
		Ok(())
	}
}

impl Explore for Announce {
	fn quiet(&self) -> Result<(), &'static str> {
		if self.0.len() == 4 {
			Ok(())
		} else {
			Err("PrematureStop")
		}
	}

	fn events(&self, out: &mut Vec<Event>) {
		use Event::*;
		if self.0.contains(&Start) {
			for e in [Sync, Read] {
				if !self.0.contains(&e) {
					out.push(e);
				}
			}
		} else {
			out.push(Start);
		}
		if !self.0.iter().any(|e| matches!(e, Fail(_))) {
			out.extend([Failure::Duplicate, Failure::Reset, Failure::Fin].map(Fail));
		}
	}
}

#[test]
fn a_failed_announcer_cannot_block_a_sibling() {
	let stats = klaw::checker(Announce::default()).check().unwrap();
	// Two orders of Read/Sync, each with four places for each failure.
	assert_eq!(stats.distinct, 1 + 1 + 2 + 2 + 3 * (1 + 2 + 6 + 8));
}
