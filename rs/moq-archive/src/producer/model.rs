//! One track, a fixed atomic write order and a monotone LIST prefix. Model
//! recorder crashes before or after a write, including a lost response.
//! Track-local store refusals skip the track marker and are tested separately.
//! The host restarts failed runs and reopens failed readers. After the track
//! end commits the source never continues it (that would revoke the end).
use super::{Config, Held, Seal, resume, seal, track};
use crate::layout::{At, End};
use klaw::{Disabled, Fair, Fairness, Machine, Property};
use object_store::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Prefix {
	Empty,
	Info,
	Media,
	TrackEnd,
	BroadcastEnd,
}

impl Prefix {
	fn advance(self) -> Self {
		match self {
			Self::Empty => Self::Info,
			Self::Info => Self::Media,
			Self::Media => Self::TrackEnd,
			Self::TrackEnd => Self::BroadcastEnd,
			Self::BroadcastEnd => unreachable!(),
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Reader {
	Closed,
	Following,
	Ended(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
	Write,
	Publish,
	Crash,
	Restart(bool),
	ReadError,
	Open,
	Refresh,
	Heal,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Archive {
	durable: Prefix,
	listed: Prefix,
	running: bool,
	reader: Reader,
	healthy: bool,
	/// The stored end position.
	end: Option<u64>,
	assumption: Assumption,
	media: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Assumption {
	Normal,
	Overwrite,
	HiddenMedia,
}

impl Archive {
	/// Every end position a writer can store, each checked to survive a crash.
	const ENDS: [u64; 3] = [0, 4, 5];

	/// The recorder crashed once `end` was committed.
	fn committed(&self, end: u64) -> bool {
		!self.running && self.durable == Prefix::TrackEnd && self.end == Some(end)
	}

	fn marker(&self) -> Option<End> {
		if self.listed < Prefix::TrackEnd {
			return None;
		}
		let bytes = End::Finish(At {
			group: self.end.unwrap(),
			frame: 0,
		})
		.encode()
		.unwrap();
		Some(End::decode(&bytes).unwrap())
	}
}

impl Machine for Archive {
	type Event = Step;

	fn step(&self, event: Step, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		use Prefix::*;
		match event {
			Step::Write if self.running && self.durable < BroadcastEnd => {
				let next = cx.mutate();
				next.durable = self.durable.advance();
				if next.durable == Media {
					next.media = true;
				}
				if next.durable == TrackEnd {
					next.end = Some(5);
				}
			}
			Step::Publish if self.listed < self.durable => {
				cx.mutate().listed = if !self.media && self.listed == Info {
					TrackEnd
				} else {
					self.listed.advance()
				};
			}
			Step::Crash if !self.healthy && self.running && self.durable < BroadcastEnd => {
				cx.mutate().running = false;
			}
			Step::Restart(finish) if !self.running => {
				// Before a clean track end the source may resume recording.
				// A finishing host instead seals exactly the listed media.
				if self.listed == BroadcastEnd || (finish && self.listed == Empty) {
					return Err(Disabled);
				}
				if finish || self.durable >= TrackEnd {
					match seal(finish, self.marker()) {
						Seal::Wait => return Err(Disabled),
						Seal::Preserve => {}
						Seal::Finish => {
							let hidden = self.durable == Media && self.listed < Media;
							if hidden && self.assumption != Assumption::HiddenMedia {
								return Err(Disabled);
							}
							let reached = if self.media && self.listed >= Media { 4 } else { 0 };
							let held = Held::Unfinished(moq_net::track::Position::group(reached));
							let (End::Finish(at), mode) = held.marker(finish, &Config::default()).unwrap();
							if mode == object_store::PutMode::Create
								&& self.assumption != Assumption::Overwrite
								&& self.end.is_some_and(|end| end != at.group)
							{
								return Err(Disabled);
							}
							let next = cx.mutate();
							next.end = Some(at.group);
							next.durable = TrackEnd;
						}
					}
				}
				cx.mutate().running = true;
			}
			Step::ReadError if !self.healthy && self.reader == Reader::Following => {
				cx.mutate().reader = Reader::Closed;
			}
			Step::Open if self.reader == Reader::Closed && self.listed >= Info => {
				cx.mutate().reader = Reader::Following;
			}
			Step::Refresh if self.reader == Reader::Following => {
				let end = crate::consumer::replay_end(self.listed == BroadcastEnd, self.marker());
				if let Some(End::Finish(at)) = end {
					cx.mutate().reader = Reader::Ended(at.group);
				}
			}
			Step::Heal if !self.healthy => cx.mutate().healthy = true,
			_ => return Err(Disabled),
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if self.end.is_some_and(|end| !Self::ENDS.contains(&end)) {
			return Err("UnlistedEnd");
		}
		if let Reader::Ended(group) = self.reader
			&& (self.listed != Prefix::BroadcastEnd || Some(group) != self.end)
		{
			return Err("NoInventedContent");
		}
		// An overwrite breaks this too, but is there to break `CommittedEndPreserved`.
		if self.media && self.end.is_some_and(|end| end < 4) && self.assumption != Assumption::Overwrite {
			return Err("EndCoversMedia");
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Step>) {
		use Step::*;
		out.extend([
			Write,
			Publish,
			Crash,
			Restart(false),
			Restart(true),
			ReadError,
			Open,
			Refresh,
			Heal,
		]);
	}
	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

impl Fair for Archive {
	type Class = Step;
	fn fairness(&self, step: &Step, _: &Self, out: &mut Vec<Fairness<Step>>) {
		if !matches!(step, Step::Crash | Step::ReadError) {
			out.push(Fairness::Weak(*step));
		}
	}
}

#[test]
fn committed_end_survives_crash() {
	let check = |assumption| {
		klaw::checker(Archive {
			durable: Prefix::Empty,
			listed: Prefix::Empty,
			running: true,
			reader: Reader::Closed,
			healthy: false,
			assumption,
			media: false,
			end: None,
		})
		.live(&Archive::ENDS.map(|end| {
			Property::leads_to(
				"CommittedEndPreserved",
				move |s: &Archive| s.committed(end),
				move |s| s.reader == Reader::Ended(end),
			)
		}))
	};
	check(Assumption::Normal).unwrap();
	let klaw::Error::Violation(hidden) = check(Assumption::HiddenMedia).unwrap_err() else {
		panic!("missed hidden media")
	};
	assert_eq!(hidden.rule, "EndCoversMedia");
	let klaw::Error::Violation(v) = check(Assumption::Overwrite).unwrap_err() else {
		panic!("missed lost end")
	};
	assert_eq!(v.rule, "CommittedEndPreserved");
	assert!(v.cycle().is_some());
}

#[test]
fn lifecycle_and_dvr_restart() {
	for end in [false, true] {
		for media in [false, true] {
			match resume::expired(Path::from("t/.info"), media, end) {
				resume::Resumed::Expired(path) => assert!(media && path == Path::from("t/.info")),
				resume::Resumed::Gone { stored_end, next_skip } => {
					assert!(!media && stored_end == end && next_skip == 0)
				}
				resume::Resumed::Held(_) => panic!("served expired metadata"),
			}
		}
	}
	// Crash after any subset of eligible deletions, including no deletions.
	for mask in 0..8 {
		let records: Vec<_> = (0..3)
			.filter(|&seq| mask & (1 << seq) == 0 || !track::superseded(seq, 3))
			.collect();
		assert_eq!(resume::next_skip(records.last().copied()).unwrap(), 3);
	}
}
