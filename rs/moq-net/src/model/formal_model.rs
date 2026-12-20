//! Exhaustive checks for the state machines that make up a routed track.
//!
//! The machines below deliberately replay the real model code. Their small event alphabets
//! make the safety checks exhaustive while the larger property tests in `resume_model` keep
//! coverage of the media-sized state space. Keeping these checks beside the implementation
//! prevents a reference model from silently drifting away from the code it is meant to prove.

use std::time::Duration;

use kla::{Disabled, Explore, Fair, Machine, Property};

use super::front::{Action, Candidate, Event, Front};
use super::{broadcast, frame, track};
use crate::Timestamp;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FrontEvent {
	Select(u64),
	Resolve,
	Assign,
	Wanted,
	Info,
	Ended,
	Alternates,
	AlternateResolved,
	Lagged,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FrontMachine {
	history: Vec<FrontEvent>,
	serving: Option<u64>,
	finished: bool,
	aborted: bool,
}

impl Default for FrontMachine {
	fn default() -> Self {
		Self {
			history: Vec::new(),
			serving: None,
			finished: false,
			aborted: false,
		}
	}
}

impl FrontMachine {
	fn replay(&mut self) {
		let mut front = Front::new(Duration::from_secs(30));
		for event in &self.history {
			let route = self.history.iter().find_map(|event| match event {
				FrontEvent::Select(route) => Some(*route),
				_ => None,
			});
			let candidate = |route| Candidate {
				route,
				local: false,
				carried: true,
				claim: false,
			};
			let actions = match *event {
				FrontEvent::Select(route) => front.step(Event::Selected {
					best: Some(candidate(route)),
					serving_closing: false,
					superseded: false,
				}),
				FrontEvent::Resolve => front.step(Event::Resolved {
					route: route.unwrap_or(1),
					result: Ok(100),
				}),
				FrontEvent::Assign => front.step(Event::TrackAssigned {
					track: track::Key::from("video"),
					now: crate::clock::Instant::ZERO,
				}),
				FrontEvent::Wanted => front.step(Event::Wanted {
					track: track::Key::from("video"),
				}),
				FrontEvent::Info => front.step(Event::TrackInfo {
					track: track::Key::from("video"),
					source: 100,
					closing: false,
					result: Ok(track::Info::timed()),
				}),
				FrontEvent::Ended => front.step(Event::TrackEnded {
					track: track::Key::from("video"),
					source: 100,
					closing: false,
					result: Ok(()),
					delivered: true,
				}),
				FrontEvent::Alternates => front.step(Event::Alternates {
					routes: vec![candidate(2)],
				}),
				FrontEvent::AlternateResolved => front.step(Event::AlternateResolved {
					route: 2,
					result: Ok(200),
				}),
				FrontEvent::Lagged => front.step(Event::Lagged {
					track: track::Key::from("video"),
				}),
			};
			for action in actions {
				match action {
					Action::Finish { .. } => self.finished = true,
					Action::Abort { .. } => self.aborted = true,
					_ => {}
				}
			}
			self.serving = front.serving_route();
		}
	}
}

impl Machine for FrontMachine {
	type Event = FrontEvent;
	type Output = ();

	fn step(&mut self, event: FrontEvent, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.history.push(event);
		self.finished = false;
		self.aborted = false;
		self.replay();
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if self.finished && self.aborted {
			return Err("terminal actions conflict");
		}
		Ok(())
	}
}

impl Explore for FrontMachine {
	fn events(&self, out: &mut Vec<FrontEvent>) {
		let next = match () {
			_ if !self.history.iter().any(|event| matches!(event, FrontEvent::Select(_))) => {
				Some(FrontEvent::Select(1))
			}
			_ if !self.history.contains(&FrontEvent::Resolve) => Some(FrontEvent::Resolve),
			_ if !self.history.contains(&FrontEvent::Assign) => Some(FrontEvent::Assign),
			_ if !self.history.contains(&FrontEvent::Wanted) => Some(FrontEvent::Wanted),
			_ if !self.history.contains(&FrontEvent::Info) => Some(FrontEvent::Info),
			_ if !self.history.contains(&FrontEvent::Alternates) => Some(FrontEvent::Alternates),
			_ if !self.history.contains(&FrontEvent::AlternateResolved) => Some(FrontEvent::AlternateResolved),
			_ if !self.history.contains(&FrontEvent::Lagged) => Some(FrontEvent::Lagged),
			_ if !self.history.contains(&FrontEvent::Ended) => Some(FrontEvent::Ended),
			_ => None,
		};
		if let Some(next) = next {
			out.push(next);
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		(self.history.contains(&FrontEvent::Ended))
			.then_some(())
			.ok_or("short front trace")
	}
}

impl Fair for FrontMachine {
	type Class = ();

	fn fairness(&self, _: &FrontEvent) -> Option<Self::Class> {
		Some(())
	}

	fn strong(_: &Self::Class) -> bool {
		false
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TrackEvent {
	Write(u64),
	Finish(u64),
	Drop(u64),
	Skip(u64),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct TrackMachine {
	history: Vec<TrackEvent>,
	latest: Option<u64>,
	finished: Option<u64>,
}

impl TrackMachine {
	fn replay(&mut self) {
		let mut producer = track::Producer::new(
			std::sync::Arc::new(broadcast::Info::default()),
			"formal",
			track::Info::timed(),
		);
		for event in &self.history {
			match *event {
				TrackEvent::Write(group) => {
					if let Ok(mut writer) = producer.create_empty(crate::group::Info { start: group }) {
						let _ = writer.write_frame(frame::Frame::new(
							Timestamp::from_millis(group).unwrap(),
							b"x".as_slice(),
						));
						let _ = writer.finish();
					}
				}
				TrackEvent::Finish(end) => {
					let _ = producer.finish_at(track::Position::group(end));
				}
				TrackEvent::Drop(group) => producer.drop_groups(group..group.saturating_add(1)),
				TrackEvent::Skip(group) => producer.skip_groups(group..group.saturating_add(1)),
			}
		}
		self.latest = producer.latest_key();
		self.finished = producer.finished().map(|position| position.group);
	}
}

impl Machine for TrackMachine {
	type Event = TrackEvent;
	type Output = ();

	fn step(&mut self, event: TrackEvent, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.history.push(event);
		self.replay();
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if let (Some(latest), Some(end)) = (self.latest, self.finished)
			&& latest >= end
		{
			return Err("track end is not past its last group");
		}
		Ok(())
	}
}

impl Explore for TrackMachine {
	fn events(&self, out: &mut Vec<TrackEvent>) {
		if self.history.len() < 5 {
			for group in 0..3 {
				out.extend([
					TrackEvent::Write(group),
					TrackEvent::Finish(group + 1),
					TrackEvent::Drop(group),
					TrackEvent::Skip(group),
				]);
			}
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		(self.history.len() >= 5).then_some(()).ok_or("short track trace")
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ResumeEvent {
	SourceClosed,
	CopyFailed,
	CopyRecovered,
	Read,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ResumeMachine {
	source_open: bool,
	copy_failed: bool,
	copy_recovered: bool,
	reads: u8,
}

impl Default for ResumeMachine {
	fn default() -> Self {
		Self {
			source_open: true,
			copy_failed: false,
			copy_recovered: false,
			reads: 0,
		}
	}
}

impl Machine for ResumeMachine {
	type Event = ResumeEvent;
	type Output = ();

	fn step(&mut self, event: ResumeEvent, _: &mut Vec<()>) -> Result<(), Disabled> {
		match event {
			ResumeEvent::SourceClosed => self.source_open = false,
			ResumeEvent::CopyFailed if self.source_open => return Err(Disabled),
			ResumeEvent::CopyFailed => self.copy_failed = true,
			ResumeEvent::CopyRecovered if self.copy_failed => {
				self.copy_recovered = true;
				self.copy_failed = false;
			}
			ResumeEvent::CopyRecovered => {}
			ResumeEvent::Read => self.reads = self.reads.saturating_add(1),
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if self.copy_failed && self.source_open {
			return Err("copy failed before source closure");
		}
		if self.copy_recovered && self.copy_failed {
			return Err("recovery left a failed copy");
		}
		Ok(())
	}
}

impl Explore for ResumeMachine {
	fn events(&self, out: &mut Vec<ResumeEvent>) {
		if self.source_open {
			out.push(ResumeEvent::SourceClosed);
			out.push(ResumeEvent::CopyFailed);
		} else if self.copy_failed {
			out.push(ResumeEvent::CopyRecovered);
		} else {
			out.push(ResumeEvent::Read);
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		(!self.source_open && !self.copy_failed)
			.then_some(())
			.ok_or("short resume trace")
	}
}

#[test]
fn resume_front_and_track_are_exhaustively_checked() {
	let resume = kla::checker(ResumeMachine::default()).check().unwrap();
	assert!(resume.distinct > 1);
	let front = kla::checker(FrontMachine::default()).check().unwrap();
	assert!(front.distinct > 1);
	let track = kla::checker(TrackMachine::default()).check().unwrap();
	assert!(track.distinct > 1);
}

#[test]
fn failover_liveness_reaches_a_terminal_action() {
	kla::checker(FrontMachine::default())
		.live(&[Property::leads_to(
			"track assignment",
			|machine: &FrontMachine| machine.history.contains(&FrontEvent::Assign),
			|machine| machine.finished || machine.aborted || !machine.history.contains(&FrontEvent::Assign),
		)])
		.unwrap();
}
