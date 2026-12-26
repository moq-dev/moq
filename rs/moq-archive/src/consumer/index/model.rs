//! Two immutable media objects, separated by a hole. PUT visibility advances
//! in order. Each deleted key may independently linger in any LIST. Once the
//! store heals, a fair fill retries in place and a full refresh converges.
use super::{Index, Listing, confirmation};
use crate::consumer::track::Hole;
use crate::layout::{Entry, Frame, Name, Object, Table};
use crate::{Info, layout};
use klaw::{Disabled, Explore, Fair, Machine, Property};
use object_store::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Mutation {
	None,
	/// Regression fixed by https://github.com/moq-dev/moq/pull/11005.
	DropOnGetError,
	InventSkip,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Reader {
	index: Index,
	written: u8,
	visible: u8,
	deleted: u8,
	/// Indexed keys whose on-demand GET needs another attempt.
	retry: u8,
	healthy: bool,
	mutation: Mutation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
	Put,
	Publish,
	Delete(u8),
	Refresh(u8),
	GetErr(u8, Option<u8>),
	Read(u8),
	Heal,
}

fn listing(i: u8) -> Listing {
	let start = layout::Start {
		group: u64::from(i) * 3,
		frame: 0,
	};
	(
		(start.group, 0),
		super::Stored {
			path: Path::from("t").join(start.name().unwrap()),
			modified: kio::clock::Wall::UNIX_EPOCH,
		},
	)
}

fn media(i: u8, version: u64) -> Object {
	let object = Object {
		frame_start: 0,
		entries: vec![Entry {
			sequence: listing(i).0.0,
			end: None,
			frames: vec![Frame {
				timestamp: None,
				payload: vec![i].into(),
			}],
		}],
		skips: (version == 3).then(|| {
			if i == 1 {
				std::iter::once(2..3).collect()
			} else {
				vec![]
			}
		}),
	};
	Object::decode(object.encode(version, false).unwrap(), false).unwrap()
}

impl Reader {
	fn new(mutation: Mutation) -> Self {
		let index = Index::new(Path::from("t"), Path::from(".skips/t"), &Info::new(0, None).unwrap()).unwrap();
		Self {
			index,
			written: 0,
			visible: 0,
			deleted: 0,
			retry: 0,
			healthy: false,
			mutation,
		}
	}

	fn snapshot(&self, stale: u8) -> Vec<Listing> {
		(0..self.visible)
			.filter(|i| (self.deleted & !stale) & (1 << i) == 0)
			.map(listing)
			.collect()
	}

	fn caught_up(&self) -> bool {
		self.retry == 0 && self.visible == self.written && self.index.objects == self.snapshot(0).into_iter().collect()
	}
}

impl Machine for Reader {
	type Event = Step;
	type Output = (u64, u8);

	fn step(&mut self, step: Step, out: &mut Vec<Self::Output>) -> Result<(), Disabled> {
		match step {
			Step::Put => self.written += 1,
			Step::Publish => self.visible += 1,
			Step::Delete(i) => self.deleted |= 1 << i,
			Step::Heal => self.healthy = true,
			Step::Refresh(stale) => self.index.reconcile(self.index.known, &self.snapshot(stale)),
			Step::GetErr(i, response) => {
				self.retry |= 1 << i;
				let (start, object) = listing(i);
				// None is a LIST failure, never an exhausted listing.
				let gone = response.and_then(|stale| {
					self.snapshot(stale)
						.iter()
						.map(|(_, stored)| Some(&stored.path))
						.chain([None])
						.find_map(|next| confirmation(&object.path, next))
				});
				if self.mutation == Mutation::DropOnGetError {
					self.index.remove(start);
				} else if gone == Some(true) {
					if self.index.objects.range(..start).next_back().is_none() {
						self.index
							.reconcile(self.index.known, &self.snapshot(response.unwrap()));
					} else {
						// Cancellation can leave the second full reconciliation outstanding.
						self.index.remove(start);
					}
				}
			}
			Step::Read(i) => {
				self.retry &= !(1 << i);
				let (start, path) = self.index.at(listing(i).0).unwrap();
				let Name::Object(key) = Name::parse(path.filename().unwrap()).unwrap() else {
					unreachable!()
				};
				let object = media((key.group / 3).try_into().unwrap(), 3);
				out.push((start.0, object.entries[0].frames[0].payload[0]));
			}
		}
		for i in 0..self.visible {
			if !self.index.objects.contains_key(&listing(i).0) {
				self.retry &= !(1 << i);
			}
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if self
			.index
			.objects
			.keys()
			.any(|&(group, _)| group >= u64::from(self.written) * 3)
		{
			return Err("NoInventedContent");
		}
		if self.index.len() == 2 && self.deleted == 0 {
			let mut index = self.index.clone();
			if self.mutation == Mutation::InventSkip {
				index.skips.insert(1..2);
			}
			check_hole(&mut index, 3, 3, false)?;
		}
		Ok(())
	}
}

impl Explore for Reader {
	fn events(&self, out: &mut Vec<Step>) {
		if self.written < 2 {
			out.push(Step::Put);
		}
		if self.visible < self.written {
			out.push(Step::Publish);
		}
		if !self.healthy {
			out.push(Step::Heal);
		}
		for i in 0..self.written {
			let present = self.deleted & (1 << i) == 0;
			if present {
				out.push(Step::Delete(i));
			}
			if !self.index.objects.contains_key(&listing(i).0) {
				continue;
			}
			if present {
				out.push(Step::Read(i));
			}
			if !self.healthy {
				out.push(Step::GetErr(i, None));
			}
			if !present || !self.healthy {
				for stale in self.stale() {
					out.push(Step::GetErr(i, Some(stale)));
				}
			}
		}
		out.extend(self.stale().map(Step::Refresh));
	}

	fn transition(&self, step: &Step, next: &Self, out: &[Self::Output]) -> Result<(), &'static str> {
		if let Step::GetErr(i, response) = *step {
			let absent = response.is_some_and(|lag| self.deleted & !lag & (1 << i) != 0);
			if next.index.objects.contains_key(&listing(i).0) == absent {
				return Err("PrunedConfirmedByList");
			}
			if absent && !next.index.skips_due {
				return Err("SkipCleanup");
			}
		}
		for &(group, byte) in out {
			if byte >= self.written || group != u64::from(byte) * 3 || self.deleted & (1 << byte) != 0 {
				return Err("NoInventedContent");
			}
		}
		Ok(())
	}
}

impl Reader {
	fn stale(&self) -> impl Iterator<Item = u8> {
		(0..=self.deleted).filter(|mask| mask & !self.deleted == 0 && (!self.healthy || *mask == 0))
	}
}

impl Fair for Reader {
	type Class = Step;
	fn fairness(&self, step: &Step) -> Option<Step> {
		matches!(step, Step::Heal | Step::Publish | Step::Refresh(0) | Step::Read(_)).then_some(*step)
	}
	fn strong(_: &Step) -> bool {
		false
	}
}

fn check_hole(index: &mut Index, left: u64, right: u64, recorded: bool) -> Result<(), &'static str> {
	let table = |i, version| {
		let bytes = media(i, version).encode(version, false).unwrap();
		Table::decode(&bytes, bytes.len() as u64, false).unwrap().unwrap()
	};
	let hole = Hole::new(1..3, Some(&table(0, left)), Some(&table(1, right)), index);
	match hole {
		Hole::Unrecorded(range) if (left == 2 || right == 2) && range == (1..3) => Ok(()),
		Hole::Recorded { skipped, lost } if left == 3 && right == 3 => {
			let first = if recorded { 1 } else { 2 };
			if skipped.iter().eq(std::iter::once(&(first..3)))
				&& lost == (1..first).map(|i| i..i + 1).collect::<Vec<_>>()
			{
				return Ok(());
			}
			Err("NoInventedContent")
		}
		_ => Err("NoInventedContent"),
	}
}

#[test]
fn retention_and_read_faults() {
	klaw::checker(Reader::new(Mutation::None))
		.exact()
		.live(&[Property::settles("FillsRecover", Reader::caught_up)])
		.unwrap();
}

#[test]
fn hole_verdicts_and_loss_cleanup() {
	for left in [2, 3] {
		for right in [2, 3] {
			for recorded in [true, false] {
				let mut index = Reader::new(Mutation::None).index;
				index.add(&[listing(0)]);
				if recorded {
					index.skips.insert(1..2);
				}
				check_hole(&mut index, left, right, recorded).unwrap();
				assert_eq!(!index.lost.is_empty(), left == 3 && right == 3 && !recorded);
				index.reconcile(index.known, &[listing(1)]);
				assert!(index.lost.is_empty() && index.skips_due);
			}
		}
	}
}

#[test]
fn catches_unconfirmed_pruning_and_invented_skips() {
	for (mutation, rule) in [
		(Mutation::DropOnGetError, "PrunedConfirmedByList"),
		(Mutation::InventSkip, "NoInventedContent"),
	] {
		let Err(klaw::Error::Violation(v)) = klaw::checker(Reader::new(mutation)).check() else {
			panic!("missed {mutation:?}")
		};
		assert_eq!(v.rule, rule);
	}
}
