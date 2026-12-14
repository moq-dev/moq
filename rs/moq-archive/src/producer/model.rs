//! One track, a fixed atomic write order and a monotone LIST prefix. A lost
//! response is a crash after the write, a refused PUT a crash before it.
//! The host restarts failed runs and reopens failed readers. After the track
//! end commits the source never continues it (that would revoke the end).
use super::{Config, Held, Seal, resume, seal, track};
use crate::{
	Info,
	layout::{self, At, End},
};
use kla::{Disabled, Explore, Fair, Machine, Property};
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
	overwrite: bool,
	lost: bool,
}

fn marker(prefix: Prefix) -> Option<End> {
	(prefix >= Prefix::TrackEnd).then(|| {
		let bytes = End::Finish(At { group: 5, frame: 0 }).encode().unwrap();
		End::decode(&bytes).unwrap()
	})
}

fn classify(info: bool, media: bool, end: bool) -> resume::Resumed {
	let info = info.then(|| {
		let info = Info::new(0, None).unwrap();
		let bytes = info.encode().unwrap();
		(info, bytes)
	});
	resume::classify(Path::from("t/.info"), info, media, end)
}

impl Machine for Archive {
	type Event = Step;
	type Output = ();

	fn step(&mut self, event: Step, _: &mut Vec<()>) -> Result<(), Disabled> {
		use Prefix::*;
		match event {
			Step::Write if self.running && self.durable < BroadcastEnd => self.durable = self.durable.advance(),
			Step::Publish if self.listed < self.durable => self.listed = self.listed.advance(),
			Step::Crash if !self.healthy && self.running => self.running = false,
			Step::Restart(finish) if !self.running => {
				// A track the source no longer lists cannot complete on a stale
				// media-only snapshot. The host can restart after LIST catches up.
				if self.durable == TrackEnd && self.listed >= Info {
					let resume::Resumed::Held(mut track) =
						classify(true, self.listed >= Media, self.listed >= TrackEnd)
					else {
						unreachable!()
					};
					track.end = marker(self.listed);
					match seal(finish, track.end) {
						Seal::Wait => return Err(Disabled),
						Seal::Preserve => {}
						Seal::Finish => {
							let held = Held {
								end: track.end,
								reached: moq_net::track::Position::new(0, 0),
							};
							let (_, mode) = held.marker(finish, &Config::default()).unwrap();
							if mode == object_store::PutMode::Create && !self.overwrite {
								// AlreadyExists fails this run. Retry from a later snapshot.
								return Err(Disabled);
							}
							self.lost = true;
						}
					}
				}
				self.running = true;
			}
			Step::ReadError if !self.healthy && self.reader == Reader::Following => self.reader = Reader::Closed,
			Step::Open if self.reader == Reader::Closed && self.listed >= Info => self.reader = Reader::Following,
			Step::Refresh if self.reader == Reader::Following => {
				let end = crate::consumer::replay_end(self.listed == BroadcastEnd, marker(self.listed));
				if let Some(End::Finish(at)) = end
					&& !self.lost
				{
					self.reader = Reader::Ended(at.group);
				}
			}
			Step::Heal if !self.healthy => self.healthy = true,
			_ => return Err(Disabled),
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if let Reader::Ended(group) = self.reader
			&& (self.listed != Prefix::BroadcastEnd || group != 5)
		{
			return Err("NoInventedContent");
		}
		Ok(())
	}
}

impl Explore for Archive {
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
	fn fairness(&self, step: &Step) -> Option<Step> {
		(!matches!(step, Step::Crash | Step::ReadError)).then_some(*step)
	}
	fn strong(_: &Step) -> bool {
		false
	}
}

#[test]
fn committed_end_survives_crash() {
	let check = |overwrite| {
		kla::checker(Archive {
			durable: Prefix::Empty,
			listed: Prefix::Empty,
			running: true,
			reader: Reader::Closed,
			healthy: false,
			overwrite,
			lost: false,
		})
		.exact()
		.live(&[Property::leads_to(
			"CommittedEndPreserved",
			|s: &Archive| s.durable == Prefix::TrackEnd && !s.running,
			|s| s.reader == Reader::Ended(5),
		)])
	};
	check(false).unwrap();
	let Err(kla::Error::Violation(v)) = check(true) else {
		panic!("missed lost end")
	};
	assert_eq!(v.rule, "CommittedEndPreserved");
	assert!(v.cycle.is_some());
}

#[test]
fn lifecycle_and_dvr_restart() {
	for end in [false, true] {
		for media in [false, true] {
			assert!(matches!(classify(true, media, end), resume::Resumed::Held(_)));
			match classify(false, media, end) {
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
			.map(|seq| (seq, Path::from(layout::skip_name(seq).unwrap())))
			.collect();
		assert_eq!(resume::next_skip(&records).unwrap(), 3);
	}
}
