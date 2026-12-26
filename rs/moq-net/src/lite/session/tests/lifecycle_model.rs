//! A token may be withdrawn or its link drained at any stage, including
//! before credit and between a retry deadline and its new stream.

use super::*;
use crate::lite::test_transport::Close;
use klaw::{Disabled, Explore, Machine};
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

#[derive(Default)]
struct Wake(AtomicBool);

impl std::task::Wake for Wake {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Event {
	Credit,
	BlockedWrite,
	Grant,
	Evict,
	Retry,
	Withdraw,
	Drain(bool),
	Malformed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
enum Stage {
	#[default]
	Open,
	Run,
	Retry,
	Done,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
struct Presentation {
	events: Vec<Event>,
	stage: Stage,
	opens: usize,
}

impl Presentation {
	async fn replay(&mut self) {
		let handle = crate::auth::Handle::new();
		let link = crate::auth::Link::attach(&handle, true, false).unwrap();
		let (goaway, protocol) = crate::goaway::Handle::new(true);
		let goaway = Arc::new(goaway);
		link.drain_with(goaway.clone());
		let mut credential = Some(handle.add(bytes::Bytes::from_static(b"model")).unwrap());
		let waiter = &kio::Waiter::noop();
		let Poll::Ready(Some((id, token))) = link.poll_opening(waiter) else {
			panic!("missing token")
		};
		assert_eq!(id, credential.as_ref().unwrap().id());
		let mut transport = ScriptedSession::new(Vec::new()).without_credit();
		if self.events.contains(&Event::BlockedWrite) {
			transport = transport.with_send_window(0);
		}
		let wake = Arc::new(Wake::default());
		let waiter = &kio::Waiter::new(wake.clone().into());
		let mut task = PresentToken {
			stats: Default::default(),
			runtime: crate::clock::sim(),
			session: Transport::new(transport.clone()),
			version: Version::Lite07,
			handle: link,
			violation: kio::Lock::new(None),
			id,
			open: Default::default(),
			state: PresentState::Open { token, answered: false },
		};
		assert!(kio::Task::poll(&mut task, waiter).is_pending());
		for &event in &self.events {
			use Event::*;
			let opens = transport.log.bi_opens();
			match event {
				Credit | BlockedWrite => transport.grant_credit(),
				Grant => transport.push(&empty_grant(task.version)),
				Evict => transport.close(Close::Evicted),
				Retry => {
					transport.reopen();
					kio::clock::sim::advance(std::time::Duration::from_secs(1)).await;
				}
				Withdraw => {
					wake.0.store(false, Ordering::Relaxed);
					drop(credential.take());
					assert!(
						wake.0.load(Ordering::Relaxed),
						"withdrawal did not wake {:?}",
						self.events
					);
				}
				Drain(true) => goaway.send(crate::goaway::Goaway::new()).unwrap(),
				Drain(false) => protocol.record(crate::goaway::Goaway::new()).unwrap(),
				Malformed => transport.push(&[99]),
			}
			let done = kio::Task::poll(&mut task, waiter).is_ready();
			self.opens = transport.log.bi_opens();
			self.stage = match task.state {
				PresentState::Open { .. } => Stage::Open,
				PresentState::Run { .. } => Stage::Run,
				PresentState::Retry { .. } => Stage::Retry,
				PresentState::Done => Stage::Done,
			};
			assert_eq!(done, self.stage == Stage::Done);
			assert_eq!(task.violation.lock().is_some(), event == Malformed);
			if goaway.draining() || credential.is_none() {
				assert_eq!(self.opens, opens, "late presentation: {:?}", self.events);
			}
			if matches!(event, Withdraw | Malformed) {
				assert!(done, "stranded presentation: {:?}", self.events);
			}
		}
	}
}

impl Machine for Presentation {
	type Event = Event;
	type Output = ();
	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.events.push(event);
		kio::clock::sim::run_seeded(0, self.replay());
		Ok(())
	}
}

impl Explore for Presentation {
	fn quiet(&self) -> Result<(), &'static str> {
		if self.stage == Stage::Done {
			Ok(())
		} else {
			Err("PrematureStop")
		}
	}

	fn events(&self, out: &mut Vec<Event>) {
		use Event::*;
		match self.stage {
			Stage::Open => out.extend([Credit, BlockedWrite]),
			Stage::Run if self.events.contains(&BlockedWrite) => {}
			Stage::Run => {
				out.push(Malformed);
				if !self.events.contains(&Evict) {
					out.push(Evict);
				}
				if !self.events.contains(&Grant) {
					out.push(Grant);
				}
			}
			Stage::Retry => out.push(Retry),
			Stage::Done => return,
		}
		out.push(Withdraw);
		if !self.events.iter().any(|e| matches!(e, Drain(_))) {
			out.extend([Drain(true), Drain(false)]);
		}
	}
}

#[test]
fn a_presentation_never_outlives_withdrawal() {
	let search = || klaw::checker(Presentation::default());
	search().check().unwrap();
	assert!(
		search()
			.find(|m, _| m.opens == 2 && m.stage == Stage::Run)
			.unwrap()
			.is_some()
	);
}
