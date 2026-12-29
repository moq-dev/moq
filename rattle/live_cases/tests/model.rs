//! Random steps on a track and on a naive copy of it, which keeps everything and looks at all of it each time.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::Random;
use live_cases::{Cause, Cursor, End, Failure, Id, Next, Prev, Read, Reader, Refused, Tail, TrackEnd};

/// What a frame counts for beside its bytes.
const COST: u64 = 128;
/// And each piece of them after the first.
const PIECE_COST: u64 = 16;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fate {
	Open,
	Ended(End),
	Skipped,
}

struct Group {
	fate: Fate,
	first: u64,
	/// The size of each frame, and what it counts for in the window.
	frames: Vec<(u64, u64)>,
	arrived_at: u64,
}

#[derive(Default)]
struct Naive {
	groups: BTreeMap<u64, Group>,
	/// Each key that ever came, in the order in which they did. One that is taken back comes again.
	arrivals: Vec<u64>,
	low: u64,
	is_ended: bool,
}

impl Naive {
	const GROUPS: usize = 3;
	const WINDOW: u64 = 700;

	fn admit(&mut self, key: u64, group: Group) -> Result<(), Refused> {
		if self.is_ended {
			return Err(Refused::Ended);
		}
		if key < self.low {
			return Err(Refused::Late);
		}
		if self.groups.contains_key(&key) {
			return Err(Refused::Duplicate);
		}
		if self.groups.len() == Self::GROUPS {
			let oldest = *self.groups.keys().next().unwrap();
			if key < oldest {
				return Err(Refused::Late);
			}
			if group.fate == Fate::Skipped && self.live_key() == Some(oldest) {
				return Err(Refused::Full);
			}
			self.evict();
		}
		self.groups.insert(key, group);
		self.arrivals.push(key);
		if self.groups.len() == Self::GROUPS {
			// Nothing below the oldest comes any more.
			self.low = *self.groups.keys().next().unwrap();
		}
		Ok(())
	}

	fn evict(&mut self) {
		let (key, _) = self.groups.pop_first().unwrap();
		self.low = key + 1;
	}

	/// Those that nobody took back.
	fn real(&self, from: u64) -> impl DoubleEndedIterator<Item = (u64, &Group)> {
		self.groups.range(from..).filter(|it| it.1.fate != Fate::Skipped).map(|(&key, group)| (key, group))
	}

	fn live_key(&self) -> Option<u64> {
		Some(self.real(0).next_back()?.0)
	}

	/// When the first of the later groups came.
	fn later_at(&self, key: u64) -> Option<u64> {
		self.real(key + 1).map(|it| it.1.arrived_at).min()
	}

	/// Whether a later group came too long ago.
	fn is_stale(&self, key: u64, now: u64, max_delay: Option<u64>) -> bool {
		matches!((self.later_at(key), max_delay), (Some(at), Some(delay)) if now - at > delay)
	}

	fn read(&self, key: u64, frame: u64, now: u64, max_delay: Option<u64>) -> Read {
		let Some(group) = self.groups.get(&key) else {
			return if key < self.low || self.is_ended {
				Read::Evicted { first: None }
			} else {
				Read::Pending
			};
		};
		let next = group.first + group.frames.len() as u64;
		match group.fate {
			Fate::Skipped => Read::Skipped,
			Fate::Ended(end) if frame >= next => Read::End(end),
			_ if self.is_stale(key, now, max_delay) => Read::Stale,
			_ if frame >= next => Read::Pending,
			_ if frame < group.first => Read::Evicted {
				first: Some(group.first),
			},
			_ => Read::Frame {
				index: frame,
				ts: key + frame,
				inflated_size: None,
			},
		}
	}
}

fn content(key: u64, index: u64, size: u64) -> Vec<u8> {
	(0..size).map(|at| (key * 31 + index * 7 + at) as u8).collect()
}

/// A reader, and what it was told of each group that came.
struct Fan {
	reader: Reader,
	from: u64,
	max_delay: Option<u64>,
	/// Which of the arrivals it was told of, by their place in the list.
	told: BTreeSet<usize>,
	got: Vec<u64>,
	skipped: Vec<u64>,
}

impl Fan {
	fn new(from: u64, max_delay: Option<u64>) -> Self {
		Self {
			reader: Tail::reader(from, max_delay),
			from,
			max_delay,
			told: BTreeSet::new(),
			got: Vec::new(),
			skipped: Vec::new(),
		}
	}

	/// One more step.
	fn step(&mut self, tail: &Tail, naive: &Naive, now: u64) {
		// The first of those that are here to come. If one came twice, only the last time counts.
		let is_last = |at: usize, key: u64| !naive.arrivals[at + 1..].contains(&key);
		let next = naive.arrivals.iter().copied().enumerate().find(|&(at, key)| {
			naive.groups.contains_key(&key) && key >= self.from && !self.told.contains(&at) && is_last(at, key)
		});
		let wanted = next.map(|it| it.1);
		match tail.next_group(&mut self.reader, now) {
			Next::Group(id) => {
				assert_eq!(Some(id.key()), wanted);
				assert_ne!(naive.groups[&id.key()].fate, Fate::Skipped);
				assert!(!naive.is_stale(id.key(), now, self.max_delay));
				self.got.push(id.key());
				self.told.insert(next.unwrap().0);
			}
			Next::Skipped(id) => {
				assert_eq!(Some(id.key()), wanted);
				assert_eq!(naive.groups[&id.key()].fate, Fate::Skipped);
				self.skipped.push(id.key());
				self.told.insert(next.unwrap().0);
			}
			Next::Dropped { start, end } => {
				if naive.groups.contains_key(&start) {
					assert_eq!((Some(start), end), (wanted, start + 1));
					assert!(naive.is_stale(start, now, self.max_delay));
					self.told.insert(next.unwrap().0);
				} else {
					assert_eq!(end, naive.low, "all before the oldest that is here");
					let gone = naive.arrivals.iter().enumerate().filter(|it| (start..end).contains(it.1));
					self.told.extend(gone.map(|it| it.0));
				}
				assert!(naive.live_key().is_none_or(|live| end <= live), "never the newest group");
			}
			Next::Pending | Next::End(_) | Next::Closed => {
				// Each group that ever came was given or said to be gone.
				for (at, &key) in naive.arrivals.iter().enumerate() {
					let is_told = self.told.contains(&at) || !is_last(at, key);
					assert!(key < self.from || is_told, "nobody said what became of {key}");
				}
			}
		}
	}
}

fn run(seed: u64, steps: usize) {
	let mut random = Random::new(seed);
	let mut tail = Tail::new(false, Naive::GROUPS as u32, Naive::WINDOW as u32, 256, 32).unwrap();
	let mut naive = Naive::default();
	let mut fans = [Fan::new(0, None), Fan::new(0, Some(8)), Fan::new(6, None), Fan::new(0, Some(0))];
	let mut edge = 3;
	let mut now = 0;
	for _ in 0..steps {
		now += random.below(3);
		let key = edge - random.below(4).min(edge);
		match random.below(12) {
			0 | 1 => {
				edge += random.below(3);
				let first = random.below(8) / 7 * 3;
				let group = Group {
					fate: Fate::Open,
					first,
					frames: Vec::new(),
					arrived_at: now,
				};
				let id = Id::new(edge, Prev::Unknown).unwrap();
				assert_eq!(tail.open(id, first, now), naive.admit(edge, group));
			}
			2 => {
				let group = Group {
					fate: Fate::Open,
					first: 0,
					frames: Vec::new(),
					arrived_at: now,
				};
				let id = Id::new(key, Prev::Unknown).unwrap();
				assert_eq!(tail.open(id, 0, now), naive.admit(key, group));
			}
			3..=6 => {
				let size = random.below(300);
				let index = naive.groups.get(&key).map_or(0, |it| it.first + it.frames.len() as u64);
				let answer = tail.append(key, key + index, &content(key, index, size), None, None);
				match naive.groups.get_mut(&key) {
					None => assert_eq!(answer, Err(Failure::Refused(Refused::Missing))),
					Some(group) if group.fate != Fate::Open => {
						assert_eq!(answer, Err(Failure::Refused(Refused::Closed)));
					}
					Some(group) => {
						assert_eq!(answer, Ok(()));
						let pieces = (0..).map_while(|piece| tail.piece(key, index, piece)).count() as u64;
						assert_eq!(pieces == 0, size == 0);
						group.frames.push((size, size + COST + PIECE_COST * pieces.saturating_sub(1)));
						while group.frames.len() > 1 && group.frames.iter().map(|it| it.1).sum::<u64>() > Naive::WINDOW {
							group.frames.remove(0);
							group.first += 1;
						}
					}
				}
			}
			7 => {
				let ends = [
					End::Complete { end_ts: Some(now) },
					End::Incomplete(Cause::Declared),
					End::Incomplete(Cause::Closed),
					End::Incomplete(Cause::Truncated),
				];
				let end = ends[random.below(4) as usize];
				let expected = match naive.groups.get_mut(&key) {
					None => Err(Refused::Missing),
					Some(group) if group.fate != Fate::Open => Err(Refused::Closed),
					Some(group) => {
						group.fate = Fate::Ended(end);
						Ok(())
					}
				};
				assert_eq!(tail.end(key, end), expected);
			}
			8 if random.below(3) == 0 => {
				let id = Id::new(key, Prev::Unknown).unwrap();
				let expected = match naive.groups.get_mut(&key) {
					None => {
						let group = Group {
							fate: Fate::Skipped,
							first: 0,
							frames: Vec::new(),
							arrived_at: now,
						};
						naive.admit(key, group)
					}
					Some(group) if matches!(group.fate, Fate::Skipped | Fate::Ended(End::Complete { .. })) => {
						Err(Refused::Closed)
					}
					Some(group) => {
						group.first += group.frames.len() as u64;
						group.frames.clear();
						group.fate = Fate::Skipped;
						naive.arrivals.push(key);
						Ok(())
					}
				};
				assert_eq!(tail.skip(id, now), expected);
			}
			9 if random.below(8) == 0 => {
				tail.trim(now, 9);
				while naive.groups.keys().next().is_some_and(|&key| naive.is_stale(key, now, Some(9))) {
					naive.evict();
				}
			}
			_ => {
				let fan = &mut fans[random.below(4) as usize];
				for _ in 0..random.below(4) {
					fan.step(&tail, &naive, now);
				}
			}
		}
		// Any reader could be anywhere.
		for key in edge.saturating_sub(4)..edge + 2 {
			let group = naive.groups.get(&key);
			let expected = group.map(|it| (it.first, it.first + it.frames.len() as u64));
			assert_eq!(tail.frames(key), expected);
			let is_whole = group.is_some_and(|it| it.first == 0 && matches!(it.fate, Fate::Ended(_)));
			assert_eq!(tail.is_whole(key), is_whole);
			let stale_at = group.and_then(|_| naive.later_at(key)).map(|at| at + 6);
			assert_eq!(tail.stale_at(key, 5), stale_at);
			let frame = random.below(9);
			let max_delay = [None, Some(5)][random.below(2) as usize];
			let mut cursor = Cursor::new(key, frame);
			let (read, _) = tail.next_frame(&mut cursor, now, max_delay);
			assert_eq!(read, naive.read(key, frame, now, max_delay), "seed {seed}, group {key}, frame {frame}");
			assert_eq!(cursor.frame() - frame, u64::from(matches!(read, Read::Frame { .. })));
			if let (Read::Frame { index, .. }, Some(group)) = (read, group) {
				let size = group.frames[(index - group.first) as usize].0;
				let pieces = (0..).map_while(|piece| tail.piece(key, index, piece));
				assert_eq!(pieces.collect::<Vec<_>>().concat(), content(key, index, size));
			}
		}
		assert_eq!(tail.live_key(), naive.live_key());
	}
	if seed % 2 == 0 {
		tail.finish(TrackEnd { last_key: None, end_ts: None }).unwrap();
		naive.is_ended = true;
		assert_eq!(tail.open(Id::new(edge + 9, Prev::Unknown).unwrap(), 0, now), Err(Refused::Ended));
	}
	for fan in &mut fans {
		for _ in 0..8 {
			fan.step(&tail, &naive, now);
		}
		assert_eq!(matches!(tail.next_group(&mut fan.reader, now), Next::End(_)), naive.is_ended);
		for keys in [&fan.got, &fan.skipped] {
			assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), keys.len(), "one came twice");
		}
	}
	tail.close();
	assert_eq!(tail.in_use(), 0, "each byte is given back");
}

#[test]
fn it_does_what_a_naive_track_does() {
	let (seeds, steps) = if cfg!(miri) { (2, 40) } else { (1500, 150) };
	for seed in 0..seeds {
		run(seed, steps);
	}
}
