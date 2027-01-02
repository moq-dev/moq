//! Tracks of two producers sharing one budget, each recording frames of any size and sometimes
//! reading a stored object back, over the real [`Ledger`].
//!
//! The model decides only what a track does between ledger calls, as `producer::track` does: it
//! charges a frame beside what it holds, or stores that first, and queues while holding nothing.
//! The store settles every write, and a held object is flushed at its deadline. Frames arrive and
//! refreshes fall due whenever they like, or never.
use klaw::{Disabled, Fair, Fairness, Machine, Property};

use super::Ledger;

/// The largest frame, standing in for [`MIN`](super::MIN).
const LARGEST: u64 = 2;
const TRACKS: [u64; 4] = [0, 1, 2, 3];
const TOTAL: u64 = 10;
/// Each pair of tracks shares a producer in a different group.
const PRODUCERS: [u64; 4] = [12, 12, 15, 15];
const LEVELS: [u64; 5] = [TOTAL, 11, 12, 14, 15];

/// What a track does when a frame finds no room beside the object it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Rule {
	/// Store the object, then queue: what the recorder does.
	StoreFirst,
	/// Queue at once, and store the object only after.
	HoldAndWait,
	/// Take any room there is, past the tracks queued for it.
	Barge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Track {
	/// Building an object of this size, zero for none.
	Building(u64),
	/// Queued for this much, still holding the rest.
	Waiting { bytes: u64, held: u64 },
	/// Storing what it held, with this frame next.
	Storing { held: u64, next: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
	/// A frame or a refresh asks for this much.
	Ask(usize, u64),
	/// The object reached its flush deadline.
	Flush(usize),
	/// The write settled, stored or failed.
	Settle(usize),
	/// The track stops waiting: a finish, or a frame the cache evicted.
	Cancel(usize),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Recorders {
	ledger: Ledger,
	tracks: [Track; 4],
	rule: Rule,
}

impl Recorders {
	/// A total of `total`, with two competing groups whose combined demand exceeds it.
	fn new(rule: Rule, total: u64, producer: u64) -> Self {
		let mut ledger = Ledger::default();
		ledger.open(TOTAL, None, total);
		ledger.open(11, Some(TOTAL), total);
		ledger.open(12, Some(11), producer);
		ledger.open(14, Some(TOTAL), total);
		ledger.open(15, Some(14), producer);
		Self {
			ledger,
			tracks: [Track::Building(0); 4],
			rule,
		}
	}

	fn waiting(&self, track: usize) -> bool {
		matches!(self.tracks[track], Track::Waiting { .. })
	}

	/// Every ticket admitted now holds its bytes.
	fn admit(&mut self, admitted: Vec<u64>) {
		for ticket in admitted {
			let track = &mut self.tracks[ticket as usize];
			let Track::Waiting { bytes, held } = *track else {
				panic!("admitted a track that is not waiting");
			};
			*track = Track::Building(bytes + held);
		}
	}

	fn queue(&mut self, track: usize, bytes: u64, held: u64) {
		self.tracks[track] = Track::Waiting { bytes, held };
		let mut admitted = Vec::new();
		self.ledger.claim(track as u64, PRODUCERS[track], bytes, &mut admitted);
		self.admit(admitted);
	}

	/// Charge `bytes` if they fit, whoever waits.
	fn barge(&mut self, track: usize, bytes: u64) -> bool {
		let path: Vec<u64> = self.ledger.path(PRODUCERS[track]).collect();
		let fits = path.iter().all(|id| self.ledger.levels[id].fits(bytes));
		for id in path.iter().filter(|_| fits) {
			self.ledger.level(*id).used += bytes;
		}
		fits
	}
}

impl Machine for Recorders {
	type Event = Step;

	fn step(&self, event: Step, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		match event {
			Step::Ask(track, bytes) => {
				let Track::Building(held) = self.tracks[track] else {
					return Err(Disabled);
				};
				// An object that would outgrow the largest is stored before the frame joins another.
				let joins = held + bytes <= LARGEST;
				let next = cx.mutate();
				let charged = match self.rule {
					Rule::Barge => joins && next.barge(track, bytes),
					_ => joins && next.ledger.try_charge(PRODUCERS[track], bytes),
				};
				match (charged, held, self.rule) {
					(true, ..) => next.tracks[track] = Track::Building(held + bytes),
					(false, 0, _) => next.queue(track, bytes, 0),
					(false, _, Rule::HoldAndWait) if joins => next.queue(track, bytes, held),
					(false, ..) => next.tracks[track] = Track::Storing { held, next: bytes },
				}
			}
			Step::Flush(track) => {
				let Track::Building(held @ 1..) = self.tracks[track] else {
					return Err(Disabled);
				};
				cx.mutate().tracks[track] = Track::Storing { held, next: 0 };
			}
			Step::Settle(track) => {
				let Track::Storing { held, next: bytes } = self.tracks[track] else {
					return Err(Disabled);
				};
				let next = cx.mutate();
				next.tracks[track] = Track::Building(0);
				let mut admitted = Vec::new();
				next.ledger.release(PRODUCERS[track], held, &mut admitted);
				next.admit(admitted);
				if bytes > 0 {
					next.queue(track, bytes, 0);
				}
			}
			Step::Cancel(track) => {
				let Track::Waiting { held, .. } = self.tracks[track] else {
					return Err(Disabled);
				};
				let next = cx.mutate();
				next.tracks[track] = Track::Building(held);
				let mut admitted = Vec::new();
				next.ledger.cancel(track as u64, &mut admitted);
				next.admit(admitted);
			}
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		for id in LEVELS {
			let account = &self.ledger.levels[&id];
			if account.used > account.limit {
				return Err("WithinLimit");
			}
			// What the tracks below hold, and the tickets that passed this level.
			let held = TRACKS.iter().filter(|&&track| {
				let from = PRODUCERS[track as usize];
				self.ledger.path(from).any(|level| level == id)
			});
			let held: u64 = held
				.map(|&track| match self.tracks[track as usize] {
					Track::Building(held) | Track::Storing { held, .. } => held,
					Track::Waiting { bytes, held } => {
						let at = self.ledger.tickets[&track].at;
						let passed = self.ledger.path(at).all(|level| level != id);
						held + if passed { bytes } else { 0 }
					}
				})
				.sum();
			if held != account.used {
				return Err("ChargedIsHeld");
			}
			// Nobody is kept waiting by a level with room for them.
			if let Some(front) = account.queue.front()
				&& account.fits(self.ledger.tickets[front].bytes)
			{
				return Err("NoLostWake");
			}
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Step>) {
		for track in 0..TRACKS.len() {
			out.extend((1..=LARGEST).map(|bytes| Step::Ask(track, bytes)));
			out.extend([Step::Flush(track), Step::Settle(track), Step::Cancel(track)]);
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

impl Fair for Recorders {
	type Class = Step;

	fn fairness(&self, step: &Step, _: &Self, out: &mut Vec<Fairness<Step>>) {
		// The store and the flush deadline always come. A source or a finish owes nothing.
		if matches!(step, Step::Flush(_) | Step::Settle(_)) {
			out.push(Fairness::Weak(*step));
		}
	}
}

/// Whether every track that waits is admitted, or gives up, however the others behave.
fn check(rule: Rule, total: u64, producer: u64) -> Result<(), &'static str> {
	let admitted = TRACKS.map(|track| {
		let track = track as usize;
		Property::leads_to(
			"Admitted",
			move |s: &Recorders| s.waiting(track),
			move |s| !s.waiting(track),
		)
	});
	match klaw::checker(Recorders::new(rule, total, producer)).live(&admitted) {
		Ok(_) => Ok(()),
		Err(klaw::Error::Violation(violation)) => Err(violation.rule),
		Err(err) => panic!("{err:?}"),
	}
}

/// Two distinct groups can exhaust the total while each still fits its own limit.
#[test]
fn competing_groups_queue_at_the_total() {
	let mut model = Recorders::new(Rule::StoreFirst, 3, 2);
	let last = TRACKS.len() - 1;
	model.queue(0, 2, 0);
	model.queue(last, 2, 0);
	assert_eq!(model.ledger.tickets[&TRACKS[last]].at, TOTAL);
	model.invariant().unwrap();
}

#[test]
fn every_waiting_track_is_admitted() {
	// As small as shares get, and with the total between one and two producers' shares.
	for (total, producer) in [(2, 2), (3, 2), (3, 3), (4, 2)] {
		check(Rule::StoreFirst, total, producer).unwrap();
	}
}

#[test]
fn a_track_that_waits_while_holding_can_deadlock() {
	assert_eq!(check(Rule::HoldAndWait, 2, 2), Err("Admitted"));
}

#[test]
fn a_track_that_barges_can_starve_another() {
	assert_eq!(check(Rule::Barge, 2, 2), Err("Admitted"));
}

/// Why no share may be below [`MIN`](super::MIN).
#[test]
fn a_share_below_the_largest_frame_never_admits_it() {
	assert_eq!(check(Rule::StoreFirst, 2, 1), Err("Admitted"));
}
