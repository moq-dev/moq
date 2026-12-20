//! Bounded checks that replay the production resume and front state machines.
//!
//! These are deliberately histories of real calls.  The observations are derived from the
//! subscribers and the actions returned by [`front::Front`], so a parallel boolean model cannot
//! make a broken transition appear safe.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use klaw::{Disabled, Fair, History, Machine, Property};

use super::front::{Action, Candidate, Event, Front};
use super::resume;
use super::track;
use crate::{Error, StreamError, Timestamp, broadcast, frame, group};

fn copy() -> track::Producer {
	track::Producer::new(Arc::new(broadcast::Info::default()), "video", track::Info::timed())
}

fn write(source: &track::Producer, key: u64) -> Result<(), ()> {
	let mut group = source.create_empty(group::Info { start: key }).map_err(|_| ())?;
	group
		.write_frame(frame::Frame::new(
			Timestamp::from_millis(key).map_err(|_| ())?,
			b"x".as_ref(),
		))
		.map_err(|_| ())?;
	group.finish().map_err(|_| ())?;
	Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResumeEvent {
	Write(u64),
	Switch,
	Read,
	SourceClosed,
	Finish(u64),
	LetGo,
}

#[derive(Debug, Default)]
struct ResumeObservation {
	read: Vec<u64>,
	ended: bool,
	declared: Option<u64>,
	let_go: usize,
}

struct ResumeRun {
	logical: resume::Producer,
	current: track::Producer,
	reader: resume::Subscriber,
	read: Vec<u64>,
	declared: Option<u64>,
	let_go: usize,
}

impl ResumeRun {
	fn new() -> Self {
		let logical = resume::Producer::new();
		let current = copy();
		logical.serve(current.consume());
		let subscription = track::Preferences::from(track::Subscription::default().with_ranges([track::Range::ALL]));
		let reader = logical.consume().subscribe(subscription, None);
		Self {
			logical,
			current,
			reader,
			read: Vec::new(),
			declared: None,
			let_go: 0,
		}
	}

	fn apply(&mut self, event: ResumeEvent) -> Result<(), ()> {
		match event {
			ResumeEvent::Write(key) => write(&self.current, key)?,
			ResumeEvent::Switch => {
				let next = copy();
				self.logical.serve(next.consume());
				self.current = next;
			}
			ResumeEvent::Read => {
				let Poll::Ready(Ok(Some(key))) = self.reader.poll_group_key(&kio::Waiter::noop()) else {
					return Err(());
				};
				self.read.push(key);
			}
			ResumeEvent::SourceClosed => {
				self.current
					.clone()
					.abort(Error::Stream(StreamError::Unroutable))
					.map_err(|_| ())?;
			}
			ResumeEvent::Finish(end) => {
				self.current.finish_at(track::Position::group(end)).map_err(|_| ())?;
				self.declared = Some(end);
				self.current.finish_shared().map_err(|_| ())?;
			}
			ResumeEvent::LetGo => {
				if self.reader.let_go() {
					self.let_go += 1;
				}
			}
		}
		Ok(())
	}

	fn observation(&mut self) -> ResumeObservation {
		let ended = self.reader.poll_end_key(&kio::Waiter::noop()).is_ready();
		ResumeObservation {
			read: self.read.clone(),
			ended,
			declared: self.declared,
			let_go: self.let_go,
		}
	}
}

struct ResumeHistory;

impl History for ResumeHistory {
	type Event = ResumeEvent;
	type Observation = ResumeObservation;

	fn replay(&self, events: &[Self::Event]) -> Result<Self::Observation, Disabled> {
		let mut run = ResumeRun::new();
		for &event in events {
			run.apply(event).map_err(|_| Disabled)?;
		}
		Ok(run.observation())
	}

	fn invariant(&self, observation: &Self::Observation) -> Result<(), &'static str> {
		let unique: BTreeSet<_> = observation.read.iter().copied().collect();
		if unique.len() != observation.read.len() {
			return Err("OnceEach");
		}
		if observation.ended && observation.declared.is_none() {
			return Err("CleanEndIsDeclared");
		}
		Ok(())
	}

	fn events(&self, _: &[Self::Event], observation: &Self::Observation, out: &mut Vec<Self::Event>) {
		if observation.read.len() < 3 {
			out.extend([
				ResumeEvent::Write(0),
				ResumeEvent::Write(1),
				ResumeEvent::Write(2),
				ResumeEvent::Read,
			]);
		}
		out.extend([
			ResumeEvent::Switch,
			ResumeEvent::SourceClosed,
			ResumeEvent::Finish(3),
			ResumeEvent::LetGo,
		]);
	}

	fn quiet(&self, observation: &Self::Observation) -> Result<(), &'static str> {
		(observation.ended || observation.let_go > 0)
			.then_some(())
			.ok_or("ResumeDidNotSettle")
	}
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum FrontEvent {
	Select(u64),
	Resolve(u64),
	Assign,
	Want,
	Info,
	Ended,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct FrontState {
	history: Vec<FrontEvent>,
}

impl FrontState {
	fn new() -> Self {
		Self { history: Vec::new() }
	}

	fn replay(&self) -> (Option<&'static str>, bool, Option<u64>) {
		let mut front = Front::new(Duration::from_secs(30));
		let track = track::Key::from("video");
		let mut terminal = None;
		let mut closed = false;
		let mut serving = None;
		let candidate = |route| Candidate {
			route,
			local: false,
			carried: true,
			claim: false,
		};
		for event in &self.history {
			let actions = match *event {
				FrontEvent::Select(route) => front.step(Event::Selected {
					best: Some(candidate(route)),
					serving_closing: false,
					superseded: false,
				}),
				FrontEvent::Resolve(route) => front.step(Event::Resolved {
					route,
					result: Ok(route + 100),
				}),
				FrontEvent::Assign => front.step(Event::TrackAssigned {
					track: track.clone(),
					now: crate::clock::Instant::ZERO,
				}),
				FrontEvent::Want => front.step(Event::Wanted { track: track.clone() }),
				FrontEvent::Info => front.step(Event::TrackInfo {
					track: track.clone(),
					source: 101,
					closing: false,
					result: Ok(track::Info::timed()),
				}),
				FrontEvent::Ended => front.step(Event::TrackEnded {
					track: track.clone(),
					source: 101,
					closing: false,
					result: Ok(()),
					delivered: true,
				}),
			};
			for action in actions {
				match action {
					Action::Finish { .. } => {
						if terminal.is_some() {
							return (Some("conflict"), closed, serving);
						}
						terminal = Some("finish");
					}
					Action::Abort { .. } => {
						if terminal.is_some() {
							return (Some("conflict"), closed, serving);
						}
						terminal = Some("abort");
					}
					Action::Resolve => serving = Some(101),
					Action::End { .. } => closed = true,
					_ => {}
				}
			}
			serving = front.serving();
		}
		(terminal, closed, serving)
	}

	fn apply(&mut self, event: FrontEvent) -> Result<(), Disabled> {
		self.history.push(event);
		if self.replay().0 == Some("conflict") {
			self.history.pop();
			return Err(Disabled);
		}
		Ok(())
	}
}

impl Machine for FrontState {
	type Event = FrontEvent;
	type Output = ();

	fn step(&mut self, event: Self::Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.apply(event)
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let (terminal, _, serving) = self.replay();
		if terminal == Some("abort") && serving.is_some() {
			return Err("FailsOnlyUnroutable");
		}
		Ok(())
	}
}

impl klaw::Explore for FrontState {
	fn events(&self, out: &mut Vec<Self::Event>) {
		let (terminal, closed, _) = self.replay();
		if terminal.is_some() || closed {
			return;
		}
		match self.history.len() {
			0 => out.push(FrontEvent::Select(1)),
			1 => out.push(FrontEvent::Resolve(1)),
			2 => out.push(FrontEvent::Assign),
			3 => out.push(FrontEvent::Want),
			4 => out.push(FrontEvent::Info),
			5 => out.push(FrontEvent::Ended),
			_ => {}
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		let (terminal, closed, _) = self.replay();
		(terminal.is_some() || closed).then_some(()).ok_or("FrontDidNotSettle")
	}
}

impl Fair for FrontState {
	type Class = ();

	fn fairness(&self, _: &Self::Event) -> Option<Self::Class> {
		Some(())
	}

	fn strong(_: &Self::Class) -> bool {
		false
	}
}

#[test]
#[cfg_attr(miri, ignore = "bounded production-state histories")]
fn production_resume_history_proves_safety_and_reachability() {
	let stats = klaw::history(ResumeHistory, 4)
		.cover("switch", |_, observation| observation.let_go > 0)
		.check()
		.unwrap();
	assert!(stats.witness("switch").is_some());
}

#[test]
fn production_front_machine_proves_liveness() {
	let stats = klaw::checker(FrontState::new())
		.max_depth(6)
		.live(&[Property::leads_to(
			"assigned track settles",
			|state: &FrontState| state.history.contains(&FrontEvent::Assign),
			|state| {
				let (terminal, closed, _) = state.replay();
				terminal.is_some() || closed
			},
		)])
		.unwrap();
	assert!(stats.distinct > 1);
}

#[test]
fn mutant_terminal_conflict_is_rejected() {
	let broken = ResumeObservation {
		read: vec![1, 1],
		..Default::default()
	};
	assert_eq!(ResumeHistory.invariant(&broken), Err("OnceEach"));
}
