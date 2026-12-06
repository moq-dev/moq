//! Resume checked against a model of one logical track.
//!
//! Random keys of route flips, route failures, give-ups, short closes, ranges, cache expiry,
//! and reader joins and leaves drive an origin's fronts on the simulated clock. Every reader's
//! groups, frames, drops, and end are checked against what one plain cursor on the logical
//! track would see: every group its range and staleness budget allow, in its order, and once
//! while its range holds it. A second identity, priced below the first, wins the path while
//! older readers stay on theirs until it has no route left, then end with an error.
//!
//! `MOQ_RESUME_SEED` and `MOQ_RESUME_CASES` pick the cases; nightly sweeps a fresh seed.

use crate::frame::Frame;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestRunner};

use super::origin::{Producer, RouteInfo};
use crate::{Error, Hop, Hops, Identity, SessionError, StreamError, Timestamp, broadcast, group, origin, track};

/// Groups in the logical track; group `g` has `1 + g % 3` frames.
const GROUPS: u64 = 12;
/// Routes per identity, cheaper the higher the slot.
const SLOTS: usize = 3;
/// The first identity, then one whose routes all undercut it.
const IDENTITIES: usize = 2;
const READERS: usize = 4;
const PATH: &str = "room/alice";
/// A budget spanning about three groups.
const SHORT: Duration = Duration::from_millis(3);

fn frames(group: u64) -> usize {
	1 + (group % 3) as usize
}

/// Frame `frame` of `group` as identity number `identity` publishes it: every route of one identity carries it.
fn payload(identity: usize, group: u64, frame: usize) -> Vec<u8> {
	format!("i{identity}:{group}.{frame}").into_bytes()
}

fn identity(index: usize) -> Identity {
	["first", "second"][index].parse().unwrap()
}

/// How a route fails: its session closes on the far side.
fn route_failure() -> Error {
	Error::Stream(StreamError::Session(SessionError::Internal))
}

/// A verdict on content, not a route failing: another route may still deliver it.
const GIVE_UP: StreamError = StreamError::DeliveryTimeout;

/// The staleness budget of a reader with no range. Only a live join has one: a reader with a
/// range asks for history and reads all of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Budget {
	/// Nothing in a case outlives it, so the reader takes every group from the oldest, as
	/// history.
	Hour,
	/// A live join reaching back past every group, taking only those within [`SHORT`].
	Short,
}

#[derive(Clone, Copy, Debug)]
struct Spec {
	/// Key order through [`track::Ordered`] rather than arrival order.
	ordered: bool,
	budget: Budget,
	/// The subscription's one group range, or the default.
	range: Option<(u64, u64)>,
	/// Polls drops from the start, as a publisher forwarding them does.
	drops: bool,
}

impl Spec {
	/// Whether `range` reads a live join whose groups expire within a case.
	fn expires(&self, range: Option<(u64, u64)>) -> bool {
		self.budget == Budget::Short && range.is_none()
	}
}

#[derive(Clone, Debug)]
enum Op {
	/// The route announces itself to the origin.
	Up {
		identity: usize,
		slot: usize,
	},
	/// The route's session fails, failing its copy.
	Down {
		identity: usize,
		slot: usize,
	},
	/// The route's copy gets up to `frames` more frames of `group`, or of the lowest group
	/// it lacks, finishing the group once complete.
	Write {
		identity: usize,
		slot: usize,
		group: Option<u64>,
		frames: usize,
	},
	/// The route's live feed closes `group`, or the lowest group it still writes, where it got
	/// to, without saying it is whole, as a relay whose upstream closed the group does; with
	/// `down`, the route then fails before any reader looks, so the front replaces the copy
	/// that closed it.
	Close {
		identity: usize,
		slot: usize,
		group: Option<u64>,
		down: bool,
	},
	/// The route gives up `group` with a verdict on its content.
	GiveUp {
		identity: usize,
		slot: usize,
		group: u64,
	},
	/// The route's copy declares the track's end, once it holds the last group.
	End {
		identity: usize,
		slot: usize,
	},
	Advance {
		ms: u64,
	},
	/// Long enough for idle cached groups to expire.
	Expire,
	Join {
		reader: usize,
		spec: Spec,
	},
	Leave {
		reader: usize,
	},
	/// Replace the subscription's group range.
	Ranges {
		reader: usize,
		range: Option<(u64, u64)>,
	},
	/// Replace the reader's local group bounds.
	Bounds {
		reader: usize,
		range: Option<(u64, u64)>,
	},
	/// Poll the reader whether or not it was woken.
	Read {
		reader: usize,
	},
}

#[derive(Clone, Debug)]
struct Case {
	ops: Vec<Op>,
	/// Every live route declares the end once it has caught up.
	finish: bool,
}

fn range() -> impl Strategy<Value = Option<(u64, u64)>> {
	proptest::option::of((0..GROUPS, 1..=GROUPS).prop_map(|(start, len)| (start, (start + len).min(GROUPS))))
}

fn op() -> impl Strategy<Value = Op> {
	let route = (0..IDENTITIES, 0..SLOTS);
	let spec = (
		any::<bool>(),
		prop_oneof![3 => Just(Budget::Hour), 1 => Just(Budget::Short)],
		range(),
		any::<bool>(),
	)
		.prop_map(|(ordered, budget, range, drops)| Spec {
			ordered,
			budget,
			range,
			drops,
		});
	prop_oneof![
		30 => (route.clone(), proptest::option::weighted(0.3, 0..GROUPS), 1..=3usize)
			.prop_map(|((identity, slot), group, frames)| Op::Write { identity, slot, group, frames }),
		8 => route.clone().prop_map(|(identity, slot)| Op::Up { identity, slot }),
		6 => route.clone().prop_map(|(identity, slot)| Op::Down { identity, slot }),
		4 => (route.clone(), 0..GROUPS - 1).prop_map(|((identity, slot), group)| Op::GiveUp { identity, slot, group }),
		4 => (route.clone(), proptest::option::weighted(0.3, 0..GROUPS), any::<bool>())
			.prop_map(|((identity, slot), group, down)| Op::Close { identity, slot, group, down }),
		2 => route.prop_map(|(identity, slot)| Op::End { identity, slot }),
		6 => (1..=200u64).prop_map(|ms| Op::Advance { ms }),
		1 => Just(Op::Expire),
		10 => (0..READERS, spec).prop_map(|(reader, spec)| Op::Join { reader, spec }),
		3 => (0..READERS).prop_map(|reader| Op::Leave { reader }),
		3 => (0..READERS, range()).prop_map(|(reader, range)| Op::Ranges { reader, range }),
		2 => (0..READERS, range()).prop_map(|(reader, range)| Op::Bounds { reader, range }),
		8 => (0..READERS).prop_map(|reader| Op::Read { reader }),
	]
}

fn case() -> impl Strategy<Value = Case> {
	(proptest::collection::vec(op(), 1..64), any::<bool>()).prop_map(|(ops, finish)| Case { ops, finish })
}

/// One route's copy of the logical track, as its upstream publishes it.
struct Copy {
	track: track::Producer,
	/// Answers the front's requests for the route until the route goes.
	serving: kio::clock::sim::JoinHandle<()>,
	_broadcast: broadcast::Producer,
	/// Fetches of groups the copy lacks, which the route forwards to the publisher.
	fills: track::Requests,
	/// The cached copies of each group: the live feed's, and any a fetch for its tail filled.
	groups: BTreeMap<u64, Vec<Part>>,
	given_up: BTreeSet<u64>,
}

/// One cached copy of a group, from frame `from`.
struct Part {
	from: usize,
	/// One past the last frame written.
	written: usize,
	/// While the copy is open.
	writer: Option<group::Producer>,
}

impl Copy {
	/// Whether the route holds every frame of `group`.
	fn complete(&self, group: u64) -> bool {
		self.groups
			.get(&group)
			.is_some_and(|parts| parts.iter().any(|part| part.from == 0 && part.written == frames(group)))
	}

	/// Whether the route's live feed closed `group` short of its last frame.
	fn closed(&self, group: u64) -> bool {
		self.groups.get(&group).is_some_and(|parts| {
			parts
				.iter()
				.any(|part| part.from == 0 && part.writer.is_none() && part.written < frames(group))
		})
	}

	/// Whether the route's live feed closed `group` at `frames`, short of its last frame.
	fn closed_at(&self, group: u64, frames: usize) -> bool {
		self.closed(group)
			&& self
				.groups
				.get(&group)
				.is_some_and(|parts| parts.iter().any(|part| part.from == 0 && part.written == frames))
	}
}

/// One publisher identity: its routes, and what any of them ever carried.
#[derive(Default)]
struct Publisher {
	routes: [Option<Copy>; SLOTS],
	/// Most frames of each group any route carried.
	written: BTreeMap<u64, usize>,
	/// Groups some route finished.
	complete: BTreeSet<u64>,
	/// Groups some route gave up.
	given_up: BTreeSet<u64>,
	/// Each group some route closed short, and how many frames it closed it at.
	short: BTreeSet<(u64, usize)>,
	/// Some route declared the track's end.
	ended: bool,
	/// The newest group when idle cached groups last expired: any route may have let go of those.
	expired: Option<u64>,
}

impl Publisher {
	fn live(&self) -> impl Iterator<Item = &Copy> {
		self.routes.iter().flatten()
	}

	/// The route the front serves: the cheapest live one.
	fn serving(&self) -> Option<&Copy> {
		self.routes.iter().rev().flatten().next()
	}

	fn newest(&self) -> Option<u64> {
		self.written.last_key_value().map(|(group, _)| *group)
	}
}

#[derive(Default)]
struct Flag(AtomicBool);

impl std::task::Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

enum Cursor {
	Arrival(track::Subscriber),
	Ordered(track::Ordered),
}

/// A group a reader was handed, and how far it read it.
struct Reading {
	consumer: Option<group::Consumer>,
	frames: usize,
	end: Option<Result<(), Error>>,
}

struct Reader {
	identity: usize,
	spec: Spec,
	cursor: Option<Cursor>,
	control: track::Control,
	_broadcast: broadcast::Consumer,
	flag: Arc<Flag>,
	waiter: kio::Waiter,
	ranges: Option<(u64, u64)>,
	bounds: Option<(u64, u64)>,
	/// Every group handed out, in order.
	handed: Vec<u64>,
	reading: BTreeMap<u64, Reading>,
	/// Groups handed out that a range edit since left outside the ranges: ranges holding one
	/// again may hand it out again, as a new subscription would.
	released: BTreeSet<u64>,
	/// The earlier readings of groups handed out again, each still checked to its end.
	superseded: Vec<(u64, Reading)>,
	/// Groups reported dropped.
	dropped: BTreeSet<u64>,
	/// Only groups past this one are owed: older ones were cached history at join, or
	/// may have expired.
	floor: Option<u64>,
	/// Its identity lost its last route while it read.
	doomed: bool,
	/// It once read a live join whose groups expire within a case, so any group it was handed
	/// may have ended short, and only the last is owed.
	expires: bool,
	end: Option<Result<(), Error>>,
	/// What every live route carried in full, in range, when the track ended cleanly.
	carried: BTreeSet<u64>,
	/// Where an ordered read that ran out of its bounded range passed every key below for good:
	/// a range edit reads on only above it, so below it the read owes what it owed then.
	passed: Option<u64>,
	/// The group holding the range's start time when an arrival read first placed the range,
	/// as the routes wrote groups then: what it owes starts there. See [`Model::place`].
	holding: Option<u64>,
}

impl Reader {
	/// Whether `group` lies below the end the reader's ordered read passed for good.
	fn passed_below(&self, group: u64) -> bool {
		self.passed.is_some_and(|passed| group < passed)
	}

	fn covers(&self, group: u64) -> bool {
		let within = |range: Option<(u64, u64)>| range.is_none_or(|(start, end)| (start..end).contains(&group));
		within(self.owes()) && within(self.bounds)
	}

	/// The subscription's group range as a plain reader of the route places it: from the
	/// group holding its start time.
	fn owes(&self) -> Option<(u64, u64)> {
		self.ranges
			.map(|(start, end)| (self.holding.map_or(start, |holding| holding.min(start)), end))
	}

	/// Once an arrival read first placed the range, record the group holding its start time:
	/// the newest group at or before it the identity wrote, when every live route holds it and
	/// none between was written or given up anywhere, so whichever route places the range starts
	/// it there. Otherwise its start time stands, owing only from there.
	fn place(&mut self, publisher: &Publisher) {
		let (Some((start, _)), None, Some(Cursor::Arrival(sub))) = (self.ranges, self.holding, &mut self.cursor) else {
			return;
		};
		if sub.resolved_range(0).is_none() {
			return;
		}
		let exists = |group: &u64| publisher.written.contains_key(group) || publisher.given_up.contains(group);
		let held = |group: u64| {
			publisher.live().all(|copy| {
				!copy.given_up.contains(&group)
					&& copy
						.groups
						.get(&group)
						.is_some_and(|parts| parts.iter().any(|part| part.from == 0))
			})
		};
		self.holding = Some(match (0..=start).rev().find(exists) {
			Some(holding) if held(holding) => holding,
			_ => start,
		});
	}

	/// Whether the reader may be handed `group`: inside its bounds and before its range's
	/// end. The range starts at the group containing its start time among those the copy
	/// that resolved it held, which may be a lower one, so a group below the start may be
	/// read too, though only one at or past where the range resolved (`resolved`).
	fn admits(&self, group: u64, resolved: Option<u64>) -> bool {
		let ranges = self.ranges.is_none_or(|(start, end)| {
			group < end && (group >= start || resolved.is_none_or(|resolved| resolved <= group))
		});
		ranges && self.bounds.is_none_or(|(start, end)| (start..end).contains(&group))
	}

	/// Record a run this reader gave up, failing if it handed one of its groups out.
	fn report_drop(&mut self, index: usize, range: std::ops::Range<u64>, why: &str) -> Result<(), TestCaseError> {
		for group in range.clone() {
			if self.reading.contains_key(&group) {
				return Err(fail(
					index,
					format!("dropped {range:?} ({why}) after handing out {group}"),
				));
			}
		}
		self.dropped.extend(range.start..range.end.min(GROUPS));
		Ok(())
	}

	/// Everything observed, to tell whether a poll found anything new.
	fn observed(&self) -> (usize, usize, bool, usize) {
		let frames = (self.reading.values())
			.chain(self.superseded.iter().map(|(_, read)| read))
			.map(|read| read.frames + usize::from(read.end.is_some()))
			.sum();
		(self.handed.len(), frames, self.end.is_some(), self.dropped.len())
	}
}

fn subscription(budget: Budget, range: Option<(u64, u64)>) -> track::Subscription {
	let range = match (range, budget) {
		(Some((start, end)), _) => track::Range::groups(start..end),
		(None, Budget::Hour) => track::Range::ALL,
		(None, Budget::Short) => track::Range::from(track::Start::within(SHORT)),
	};
	track::Subscription::default().with_ranges([range])
}

fn fail(reader: usize, what: impl std::fmt::Display) -> TestCaseError {
	TestCaseError::fail(format!("reader {reader}: {what}"))
}

struct Model {
	origin: Producer,
	consumer: origin::Consumer,
	identities: [Publisher; IDENTITIES],
	readers: [Option<Reader>; READERS],
}

impl Model {
	fn new() -> Self {
		let origin = origin::Config {
			node: Some(std::num::NonZeroU64::MIN),
			update_hold: Duration::ZERO,
			..Default::default()
		};
		let (origin, driver) = Producer::new(origin);
		kio::clock::sim::spawn(crate::clock::run(driver));
		Self {
			consumer: origin.consume(),
			origin,
			identities: Default::default(),
			readers: Default::default(),
		}
	}

	async fn apply(&mut self, op: &Op) -> Result<(), TestCaseError> {
		match *op {
			Op::Up { identity, slot } => self.up(identity, slot),
			Op::Down { identity, slot } => self.down(identity, slot),
			Op::Write {
				identity,
				slot,
				group,
				frames,
			} => {
				let Some(copy) = &self.identities[identity].routes[slot] else {
					return Ok(());
				};
				let group = group.or_else(|| {
					(0..GROUPS)
						.find(|group| !copy.complete(*group) && !copy.closed(*group) && !copy.given_up.contains(group))
				});
				if let Some(group) = group {
					self.write(identity, slot, group, frames);
				}
			}
			Op::GiveUp { identity, slot, group } => {
				let publisher = &mut self.identities[identity];
				let Some(copy) = &mut publisher.routes[slot] else {
					return Ok(());
				};
				if copy.complete(group) || !copy.given_up.insert(group) {
					return Ok(());
				}
				let parts = copy.groups.get_mut(&group).map(Vec::as_mut_slice).unwrap_or_default();
				for writer in parts.iter_mut().filter_map(|part| part.writer.take()) {
					let _ = writer.handle().abort(Error::Stream(GIVE_UP));
				}
				// A fetched tail is not the live feed's: the feed reports the group dropped.
				if !parts.iter().any(|part| part.from == 0) {
					copy.track.drop_groups(group..group + 1);
				}
				publisher.given_up.insert(group);
			}
			Op::Close {
				identity,
				slot,
				group,
				down,
			} => {
				let publisher = &mut self.identities[identity];
				let Some(copy) = &mut publisher.routes[slot] else {
					return Ok(());
				};
				let open = |part: &Part| part.from == 0 && part.writer.is_some();
				let group = group.or_else(|| {
					(copy.groups.iter())
						.find(|(_, parts)| parts.iter().any(open))
						.map(|(group, _)| *group)
				});
				let parts = group
					.and_then(|group| copy.groups.get_mut(&group))
					.map(Vec::as_mut_slice)
					.unwrap_or_default();
				if let (Some(group), Some(part)) = (group, parts.iter_mut().find(|part| open(part))) {
					part.writer.take().unwrap().finish().unwrap();
					publisher.short.insert((group, part.written));
				}
				if down {
					self.down(identity, slot);
				}
			}
			Op::End { identity, slot } => self.end(identity, slot),
			Op::Advance { ms } => kio::clock::sim::advance(Duration::from_millis(ms)).await,
			Op::Expire => {
				kio::clock::sim::advance(Duration::from_secs(60)).await;
				for identity in &mut self.identities {
					identity.expired = identity.newest();
				}
				for reader in self.readers.iter_mut().flatten() {
					reader.floor = self.identities[reader.identity].newest();
				}
			}
			Op::Join { reader, spec } => self.join(reader, spec).await?,
			Op::Leave { reader } => self.readers[reader] = None,
			Op::Ranges { reader: index, range } => {
				let Some(reader) = &mut self.readers[index] else {
					return Ok(());
				};
				// A live join places behind the newest group, so it holds none written before.
				let newest = self.identities[reader.identity].newest();
				let holds = |group: u64| match (range, reader.spec.budget) {
					(Some((start, end)), _) => (start..end).contains(&group),
					(None, Budget::Hour) => true,
					(None, Budget::Short) => newest.is_none_or(|newest| group >= newest),
				};
				let left: Vec<u64> = reader.reading.keys().copied().filter(|group| !holds(*group)).collect();
				reader.released.extend(left);
				reader.ranges = range;
				reader.holding = None;
				reader.expires |= reader.spec.expires(range);
				let _ = reader.control.update(subscription(reader.spec.budget, range));
				// A read that ended at its range's end reads on once the range widens.
				if matches!(reader.end, Some(Ok(()))) && !self.identities[reader.identity].ended {
					reader.end = None;
					let passed = reader.passed;
					reader
						.carried
						.retain(|group| passed.is_some_and(|passed| *group < passed));
				}
				self.poll(index)?;
			}
			Op::Bounds { reader: index, range } => {
				let Some(reader) = &mut self.readers[index] else {
					return Ok(());
				};
				reader.bounds = range;
				let (start, end) = range.unwrap_or((0, u64::MAX));
				reader.cursor = reader.cursor.take().map(|cursor| match cursor {
					Cursor::Arrival(sub) => Cursor::Arrival(sub.with_range(start..end)),
					Cursor::Ordered(sub) => Cursor::Ordered(sub.with_range(start..end)),
				});
				self.poll(index)?;
			}
			Op::Read { reader } => {
				if self.readers[reader].is_some() {
					self.poll(reader)?;
				}
			}
		}
		Ok(())
	}

	/// The route's session fails, failing its copy.
	fn down(&mut self, identity: usize, slot: usize) {
		let publisher = &mut self.identities[identity];
		let Some(copy) = publisher.routes[slot].take() else {
			return;
		};
		copy.serving.abort();
		for part in copy.groups.into_values().flatten() {
			if let Some(writer) = part.writer {
				let _ = writer.handle().abort(route_failure());
			}
		}
		let _ = copy.track.abort(route_failure());
		if publisher.live().next().is_none() {
			for reader in self.readers.iter_mut().flatten() {
				if reader.identity == identity {
					reader.doomed = true;
				}
			}
		}
	}

	fn up(&mut self, identity: usize, slot: usize) {
		if self.identities[identity].routes[slot].is_some() {
			return;
		}
		let mut hops = Hops::new();
		hops.push(Hop::new(10 * (identity as u64 + 1) + slot as u64).unwrap())
			.unwrap();
		let route = RouteInfo::new()
			.with_identity(self::identity(identity), 0)
			.with_hops(hops)
			// The second identity's routes all undercut the first's.
			.with_cost(((IDENTITIES - identity) * SLOTS - slot) as u64);
		let requests = self.origin.forward(PATH, route).unwrap();
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track("video", track::Info::timed()).unwrap();
		// The route's live feed, received from its publisher: its groups land in any order.
		track.received();
		let upstream = broadcast.consume();
		let serving = kio::clock::sim::spawn(async move {
			while let Some(request) = kio::wait(|waiter| requests.poll_requested(waiter)).await {
				request.serve(&upstream);
			}
		});
		self.identities[identity].routes[slot] = Some(Copy {
			fills: track.requests(),
			track,
			serving,
			_broadcast: broadcast,
			groups: BTreeMap::new(),
			given_up: BTreeSet::new(),
		});
	}

	/// The route's live feed brings up to `more` frames of `group` past what it holds.
	fn write(&mut self, identity: usize, slot: usize, group: u64, more: usize) {
		let Some(copy) = &mut self.identities[identity].routes[slot] else {
			return;
		};
		if copy.given_up.contains(&group) {
			return;
		}
		let parts = copy.groups.entry(group).or_default();
		if !parts.iter().any(|part| part.from == 0)
			&& let Ok(writer) = copy.track.create_empty(group::Info { start: group })
		{
			parts.push(Part {
				from: 0,
				written: 0,
				writer: Some(writer),
			});
		}
		let held = parts.iter().map(|part| part.written).max().unwrap_or(0);
		self.catch_up(identity, slot, group, held.saturating_add(more));
	}

	/// Write every open copy of `group` on the route up to frame `until`.
	fn catch_up(&mut self, identity: usize, slot: usize, group: u64, until: usize) {
		let publisher = &mut self.identities[identity];
		let Some(parts) = publisher.routes[slot]
			.as_mut()
			.and_then(|copy| copy.groups.get_mut(&group))
		else {
			return;
		};
		let until = until.min(frames(group));
		for part in parts.iter_mut() {
			let Some(writer) = &mut part.writer else { continue };
			while part.written < until {
				let at = Timestamp::from_millis(group).unwrap();
				writer
					.write_frame(Frame::new(at, payload(identity, group, part.written)))
					.unwrap();
				part.written += 1;
			}
			if part.written == frames(group) {
				part.writer.take().unwrap().finish().unwrap();
				publisher.complete.insert(group);
			}
			let most = publisher.written.entry(group).or_default();
			*most = (*most).max(part.written);
		}
	}

	/// Answer each route's fetches as its publisher would: with what the identity carries
	/// so far, which later writes continue, or not found when no route has it yet.
	fn fill(&mut self) -> bool {
		let mut filled = false;
		for identity in 0..IDENTITIES {
			for slot in 0..SLOTS {
				while let Some(Poll::Ready(Ok(Some(fill)))) = self.identities[identity].routes[slot]
					.as_ref()
					.map(|copy| copy.fills.poll_requested_fill(&kio::Waiter::noop()))
				{
					filled = true;
					let (start, end) = (fill.start().group, fill.end());
					for group in start..end.min(GROUPS) {
						let publisher = &mut self.identities[identity];
						let copy = publisher.routes[slot].as_mut().expect("polled above");
						let from = fill.frame_start(group) as usize;
						let written = publisher.written.get(&group).copied().unwrap_or(0);
						let held = copy.groups.get(&group).into_iter().flatten();
						if copy.given_up.contains(&group) {
							fill.refuse_groups(group..group + 1, Error::Stream(GIVE_UP));
						} else if written == 0 || written < from || held.into_iter().any(|part| part.from <= from) {
							fill.refuse_groups(group..group + 1, Error::Stream(StreamError::NotFound));
						} else if let Ok(Some(writer)) = fill.accept(group, None) {
							// The fill starts at the frame its readers want, which may not exist yet.
							copy.groups.entry(group).or_default().push(Part {
								from,
								written: from,
								writer: Some(writer),
							});
							self.catch_up(identity, slot, group, written);
						}
					}
					if end > GROUPS {
						fill.refuse_groups(GROUPS.max(start)..end, Error::Stream(StreamError::NotFound));
					}
				}
			}
		}
		filled
	}

	fn end(&mut self, identity: usize, slot: usize) {
		let publisher = &mut self.identities[identity];
		let Some(copy) = &publisher.routes[slot] else {
			return;
		};
		if copy.groups.contains_key(&(GROUPS - 1)) && copy.track.finish_shared().is_ok() {
			publisher.ended = true;
		}
	}

	async fn join(&mut self, index: usize, spec: Spec) -> Result<(), TestCaseError> {
		if self.readers[index].is_some() {
			return Ok(());
		}
		// The newest identity with a route wins the path.
		let Some(expected) = (0..IDENTITIES)
			.rev()
			.find(|identity| self.identities[*identity].live().next().is_some())
		else {
			return Ok(());
		};
		let broadcast = self
			.consumer
			.request(PATH, None)
			.await
			.map_err(|err| fail(index, format!("request failed: {err}")))?;
		let identity = (0..IDENTITIES)
			.find(|identity| broadcast.info().identity.as_ref() == Some(&self::identity(*identity)))
			.ok_or_else(|| fail(index, "resolved no known identity"))?;
		if identity != expected {
			return Err(fail(
				index,
				format!("joined identity {identity}, not the newest {expected}"),
			));
		}
		let subscriber = broadcast
			.track("video")
			.map_err(|err| fail(index, format!("track: {err}")))?
			.subscribe(subscription(spec.budget, spec.range))
			.await
			.map_err(|err| fail(index, format!("subscribe failed: {err}")))?;
		let flag = Arc::<Flag>::default();
		let reader = Reader {
			identity,
			spec,
			control: subscriber.control(),
			cursor: Some(match spec.ordered {
				true => Cursor::Ordered(subscriber.ordered()),
				false => Cursor::Arrival(subscriber),
			}),
			_broadcast: broadcast,
			waiter: kio::Waiter::new(flag.clone().into()),
			flag,
			ranges: spec.range,
			bounds: None,
			handed: Vec::new(),
			reading: BTreeMap::new(),
			dropped: BTreeSet::new(),
			floor: self.identities[identity].newest(),
			doomed: false,
			expires: spec.expires(spec.range),
			end: None,
			carried: BTreeSet::new(),
			passed: None,
			holding: None,
			released: BTreeSet::new(),
			superseded: Vec::new(),
		};
		self.readers[index] = Some(reader);
		self.poll(index)
	}

	/// Read everything `index` has ready, checking each step against the model.
	fn poll(&mut self, index: usize) -> Result<(), TestCaseError> {
		let Some(reader) = &mut self.readers[index] else {
			return Ok(());
		};
		let identity = &self.identities[reader.identity];
		reader.flag.0.store(false, Ordering::Relaxed);
		let waiter = reader.waiter.clone();

		while reader.end.is_none() {
			let polled = match reader.cursor.as_mut().unwrap() {
				Cursor::Arrival(sub) => sub.poll_recv_group(&waiter),
				Cursor::Ordered(sub) => match sub.poll_next_item(&waiter) {
					// An ordered read reports its drops in turn.
					Poll::Ready(Ok(Some(track::Item::Gap { range, error, .. }))) => {
						reader.report_drop(index, range, &format!("{error:?}"))?;
						continue;
					}
					Poll::Ready(Ok(Some(track::Item::Group(group)))) => Poll::Ready(Ok(Some(group))),
					Poll::Ready(Ok(None)) => Poll::Ready(Ok(None)),
					Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
					Poll::Pending => Poll::Pending,
				},
			};
			match polled {
				Poll::Pending => break,
				Poll::Ready(Ok(Some(group))) => {
					let key = group.start;
					if reader.reading.contains_key(&key) && !reader.released.remove(&key) {
						return Err(fail(
							index,
							format!("group {key} handed out twice: {:?}", reader.handed),
						));
					}
					if reader.spec.ordered && reader.handed.last().is_some_and(|last| *last >= key) {
						return Err(fail(
							index,
							format!("group {key} out of order after {:?}", reader.handed),
						));
					}
					// A gap is a group the reader will not return.
					if matches!(reader.cursor, Some(Cursor::Ordered(_))) && reader.dropped.contains(&key) {
						return Err(fail(index, format!("group {key} handed out after its gap")));
					}
					// Only an arrival cursor says where its range resolved.
					let resolved = match reader.cursor.as_mut().unwrap() {
						Cursor::Arrival(sub) => sub.resolved_range(0).map(|resolved| resolved.start),
						Cursor::Ordered(_) => None,
					};
					if !reader.admits(key, resolved) {
						return Err(fail(
							index,
							format!(
								"group {key} outside ranges {:?} (resolved from {resolved:?}) and bounds {:?}",
								reader.ranges, reader.bounds
							),
						));
					}
					if !identity.written.contains_key(&key) {
						return Err(fail(index, format!("group {key} handed out before any route had it")));
					}
					reader.handed.push(key);
					let earlier = reader.reading.insert(
						key,
						Reading {
							consumer: Some(group),
							frames: 0,
							end: None,
						},
					);
					reader.superseded.extend(earlier.map(|earlier| (key, earlier)));
				}
				Poll::Ready(Ok(None)) => {
					// A bounded read ends once its range is read, a local cap holding nothing
					// back: what lands in it afterwards is not owed.
					if !identity.ended && reader.ranges.is_none() {
						return Err(fail(index, "the track ended cleanly though no route declared an end"));
					}
					// Where the range placed decides what it owes, so record it before the snapshot.
					reader.place(identity);
					// An ordered read passes what its floor keeps out, as `owed` judges a read that ended.
					let covers = |group: u64| match identity.ended {
						true => reader.covers(group),
						false => {
							reader.owes().is_some_and(|(start, end)| (start..end).contains(&group))
								&& (!reader.spec.ordered || reader.bounds.is_none_or(|(start, _)| group >= start))
						}
					};
					// A group landing below the end afterwards is not owed: a reader stops at it. Below
					// an end an ordered read passed, it still owes what it owed when it passed it.
					let carried: Vec<u64> = (0..GROUPS)
						.filter(|group| !reader.passed_below(*group))
						.filter(|group| covers(*group) && identity.live().all(|copy| copy.complete(*group)))
						.collect();
					let passed = reader.passed;
					reader
						.carried
						.retain(|group| passed.is_some_and(|passed| *group < passed));
					reader.carried.extend(carried);
					reader.end = Some(Ok(()));
					// An ordered read passes every key below its bounded range's end, or its cap when lower.
					if let (true, Some((_, end))) = (reader.spec.ordered, reader.ranges) {
						let end = end.min(reader.bounds.map_or(GROUPS, |(_, end)| end));
						reader.passed = Some(reader.passed.map_or(end, |passed| passed.max(end)));
					}
				}
				Poll::Ready(Err(err)) => {
					if !reader.doomed {
						return Err(fail(
							index,
							format!("the track failed while its identity had a route: {err}"),
						));
					}
					reader.end = Some(Err(err));
				}
			}
		}

		if reader.spec.drops && matches!(reader.cursor, Some(Cursor::Arrival(_))) {
			loop {
				let Some(Cursor::Arrival(sub)) = &mut reader.cursor else {
					unreachable!("matched above")
				};
				let Poll::Ready((range, err)) = sub.poll_drop(&waiter) else {
					break;
				};
				reader.report_drop(index, range, &format!("{err:?}"))?;
			}
		}

		let superseded = reader.superseded.iter_mut().map(|(key, read)| (&*key, read));
		for (key, read) in reader.reading.iter_mut().chain(superseded) {
			let Some(consumer) = &mut read.consumer else {
				continue;
			};
			loop {
				match consumer.poll_read_frame(&waiter) {
					Poll::Pending => break,
					Poll::Ready(Ok(Some(frame))) => {
						let expected = payload(reader.identity, *key, read.frames);
						if frame.payload[..] != expected[..] || read.frames >= frames(*key) {
							return Err(fail(
								index,
								format!(
									"group {key} frame {} read {:?}, expected {:?}",
									read.frames,
									String::from_utf8_lossy(&frame.payload),
									String::from_utf8_lossy(&expected)
								),
							));
						}
						read.frames += 1;
					}
					Poll::Ready(Ok(None)) => {
						// Short of whole only where a route closed it, and, unless the budget gave up or
						// the group may have expired, only while a route that closed it lives: one whose
						// route failed reads on from the route replacing it, unless that route gave the
						// group up, so nothing continues it.
						let whole = read.frames == frames(*key) && identity.complete.contains(key);
						if !whole && !identity.short.contains(&(*key, read.frames)) {
							return Err(fail(
								index,
								format!("group {key} ended cleanly after {} frames", read.frames),
							));
						}
						if !whole
							&& !reader.expires && !reader.doomed
							&& identity.expired.is_none_or(|expired| *key > expired)
							&& !identity.live().any(|copy| copy.closed_at(*key, read.frames))
							&& !identity.serving().is_some_and(|copy| copy.given_up.contains(key))
						{
							return Err(fail(
								index,
								format!(
									"group {key} ended after {} frames where a failed route closed it",
									read.frames
								),
							));
						}
						read.end = Some(Ok(()));
						read.consumer = None;
						break;
					}
					Poll::Ready(Err(err)) => {
						read.end = Some(Err(err));
						read.consumer = None;
						break;
					}
				}
			}
		}
		Ok(())
	}

	/// Let the driver and the routes run without time passing, polling each reader woken.
	async fn settle(&mut self) -> Result<(), TestCaseError> {
		let mut quiet = 0;
		for _ in 0..10_000 {
			kio::clock::sim::yield_now().await;
			let mut woken = self.fill();
			for index in 0..READERS {
				if self.readers[index]
					.as_ref()
					.is_some_and(|reader| reader.flag.0.load(Ordering::Relaxed))
				{
					woken = true;
					self.poll(index)?;
				}
			}
			quiet = if woken { 0 } else { quiet + 1 };
			if quiet == 16 {
				self.place();
				return Ok(());
			}
		}
		Err(TestCaseError::fail(
			"readers never settled: something keeps waking them",
		))
	}

	/// Record, for each arrival reader whose range just placed, the group holding its start
	/// time. See [`Reader::place`].
	fn place(&mut self) {
		for reader in self.readers.iter_mut().flatten() {
			reader.place(&self.identities[reader.identity]);
		}
	}

	/// Every live route catches up on every group and, for `finish`, declares the end; then
	/// each reader must have read what it is owed.
	async fn conclude(&mut self, finish: bool) -> Result<(), TestCaseError> {
		let before: Vec<Option<u64>> = self
			.readers
			.iter()
			.map(|reader| reader.as_ref().and_then(|reader| reader.handed.iter().max().copied()))
			.collect();
		for identity in 0..IDENTITIES {
			for slot in 0..SLOTS {
				for group in 0..GROUPS {
					self.write(identity, slot, group, usize::MAX);
				}
				if finish {
					self.end(identity, slot);
				}
			}
		}
		self.settle().await?;

		let observed: Vec<_> = self
			.readers
			.iter()
			.map(|reader| reader.as_ref().map(Reader::observed))
			.collect();
		for index in 0..READERS {
			if self.readers[index].is_some() {
				self.poll(index)?;
			}
		}
		for (index, reader) in self.readers.iter().enumerate() {
			let Some(reader) = reader else { continue };
			if Some(reader.observed()) != observed[index] {
				return Err(fail(
					index,
					format!(
						"a poll found progress that never woke it: {:?} -> {:?}, handed {:?}, dropped {:?}, end {:?}",
						observed[index],
						reader.observed(),
						reader.handed,
						reader.dropped,
						reader.end
					),
				));
			}
			self.owed(index, reader, before[index], finish)?;
		}
		Ok(())
	}

	fn owed(&self, index: usize, reader: &Reader, before: Option<u64>, finish: bool) -> Result<(), TestCaseError> {
		let identity = &self.identities[reader.identity];
		if reader.doomed {
			return match &reader.end {
				Some(Err(_)) => Ok(()),
				Some(Ok(())) if identity.ended || reader.ranges.is_some() => Ok(()),
				end => Err(fail(index, format!("outlived its identity's routes: {end:?}"))),
			};
		}
		// What every live route carries in full.
		let carried = |group: u64| identity.live().all(|copy| copy.complete(group));
		// A read that ended its range owed every group in it, whatever its cap, but an
		// ordered one passes what its floor keeps out once it reads past it.
		let read_range = matches!(reader.end, Some(Ok(()))) && !identity.ended;
		let covers = |group: u64| match read_range {
			true => {
				reader.owes().is_some_and(|(start, end)| (start..end).contains(&group))
					&& (!reader.spec.ordered || reader.bounds.is_none_or(|(start, _)| group >= start))
			}
			false => reader.covers(group),
		};
		let mut owed: Vec<u64> = (0..GROUPS)
			.filter(|group| reader.floor.is_none_or(|floor| *group > floor))
			.filter(|group| covers(*group) && carried(*group))
			.collect();
		if reader.spec.ordered {
			owed.retain(|group| before.is_none_or(|before| *group > before));
			// What it returned as a gap it never returns, even once a later route carries it.
			owed.retain(|group| !reader.dropped.contains(group));
		}
		match reader.end {
			Some(Ok(())) => owed.retain(|group| reader.carried.contains(group)),
			_ => owed.retain(|group| !reader.passed_below(*group) || reader.carried.contains(group)),
		}
		if reader.expires {
			owed.retain(|group| *group == GROUPS - 1);
		}
		let missing: Vec<u64> = owed
			.iter()
			.copied()
			.filter(|group| !reader.reading.contains_key(group))
			.collect();
		let mut problems = String::new();
		if !missing.is_empty() {
			let _ = write!(problems, "missing groups {missing:?}; ");
		}
		if !reader.expires {
			let superseded = reader.superseded.iter().map(|(key, read)| (key, read));
			for (key, read) in reader.reading.iter().chain(superseded) {
				if carried(*key) && !identity.given_up.contains(key) && !matches!(read.end, Some(Ok(()))) {
					let _ = write!(
						problems,
						"group {key} stopped at frame {} ({:?}); ",
						read.frames, read.end
					);
				}
			}
		}
		match (&reader.end, finish && identity.live().next().is_some()) {
			(None, false) | (Some(Ok(())), true) => {}
			(Some(Ok(())), false) if identity.ended || reader.ranges.is_some() => {}
			(end, _) => {
				let _ = write!(problems, "track end {end:?}; ");
			}
		}
		if problems.is_empty() {
			return Ok(());
		}
		Err(fail(
			index,
			format!(
				"{problems}handed out {:?}, dropped {:?}, floor {:?}, spec {:?}",
				reader.handed, reader.dropped, reader.floor, reader.spec
			),
		))
	}
}

fn run(case: &Case) -> Result<(), TestCaseError> {
	kio::clock::sim::run(async {
		let mut model = Model::new();
		model.up(0, 0);
		for op in &case.ops {
			model.apply(op).await?;
			model.settle().await?;
		}
		model.conclude(case.finish).await
	})
}

/// Runs the cases `MOQ_RESUME_SEED` and `MOQ_RESUME_CASES` pick.
#[test]
fn readers_match_the_logical_track() {
	let setting = |name: &str, fallback: u64| std::env::var(name).map_or(fallback, |value| value.parse().expect(name));
	let seed = setting("MOQ_RESUME_SEED", 0x6d6f71);
	let count = setting("MOQ_RESUME_CASES", 64) as u32;
	eprintln!("MOQ_RESUME_SEED={seed} MOQ_RESUME_CASES={count}");
	let mut runner = TestRunner::new(Config {
		cases: count,
		rng_seed: RngSeed::Fixed(seed),
		failure_persistence: None,
		..Default::default()
	});
	runner.run(&case(), |case| run(&case)).unwrap();
}

/// An Up or Down that leaves the winning route serving still delivers a group only a standby route has.
#[test]
fn unchanged_routes_keep_groups_owed() {
	kio::clock::sim::run(async {
		let mut model = Model::new();
		model.up(0, 0);
		let ops = [
			Op::Up { identity: 0, slot: 2 },
			Op::Join {
				reader: 0,
				spec: Spec {
					ordered: false,
					budget: Budget::Hour,
					range: None,
					drops: false,
				},
			},
			Op::Write {
				identity: 0,
				slot: 2,
				group: Some(8),
				frames: 1,
			},
			// Repeated, absent, and standby routes.
			Op::Up { identity: 0, slot: 2 },
			Op::Down { identity: 0, slot: 1 },
			Op::Up { identity: 0, slot: 1 },
			Op::Down { identity: 0, slot: 1 },
			Op::Down { identity: 0, slot: 0 },
		];
		for op in &ops {
			model.apply(op).await.unwrap();
			model.settle().await.unwrap();
		}
		let reader = model.readers[0].as_ref().unwrap();
		assert!(reader.handed.contains(&8), "handed out {:?}", reader.handed);
	});
}

/// Failures the sweep found, as it shrank them.
#[test]
fn regressions() {
	let spec = |ordered, budget, range, drops| Spec {
		ordered,
		budget,
		range,
		drops,
	};
	let cases = [
		// An ordered read that returned group 0 as a gap, once its only route gave it up,
		// never returns it, though a route that comes up later carries it.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(true, Budget::Hour, None, false),
				},
				Op::GiveUp {
					identity: 0,
					slot: 0,
					group: 0,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 1,
					group: None,
					frames: 1,
				},
				Op::Down { identity: 0, slot: 0 },
			],
			finish: false,
		},
		// Draining the replaced copies once the track finishes leaves the serving copy's
		// budget alone, so a short-budget read ends after its route flaps back.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Short, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(8),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Down { identity: 0, slot: 1 },
				Op::Advance { ms: 30 },
			],
			finish: true,
		},
		// A backfill already asked of the route covers a gap only up to its own end, so one
		// capped below the gap's end leaves the rest to ask for.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(1),
					frames: 2,
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(3),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 2 },
				Op::Down { identity: 0, slot: 2 },
			],
			finish: false,
		},
		// A range moved under the serving copy's resume point starts at the group holding its
		// start time, which only a backfill from below that point places, not at a key equal
		// to the time.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, Some((8, 12)), false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(8),
					frames: 3,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(6),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(6),
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(8),
					frames: 3,
				},
				Op::Down { identity: 0, slot: 0 },
				Op::Ranges {
					reader: 0,
					range: Some((7, 12)),
				},
			],
			finish: false,
		},
		// A group the serving route closes short as it fails reads on from the route that
		// replaces it, which holds the rest.
		Case {
			ops: vec![
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(7),
					frames: 1,
				},
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Close {
					identity: 0,
					slot: 1,
					group: Some(7),
					down: true,
				},
			],
			finish: false,
		},
		// After a failover, a range moved back resolves from the first copy to answer it,
		// even a replaced one under a failover cap, so the groups below that cap stay owed.
		Case {
			ops: vec![
				Op::Up { identity: 0, slot: 1 },
				Op::Join {
					reader: 2,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(7),
					frames: 2,
				},
				Op::Up { identity: 0, slot: 0 },
				Op::Down { identity: 0, slot: 1 },
				Op::Ranges {
					reader: 2,
					range: Some((1, 8)),
				},
			],
			finish: false,
		},
		// A time start on a received copy that never reports its live edge waits for a group
		// rather than reading everything, so it stops at its end.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(true, Budget::Hour, Some((2, 3)), false),
				},
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(11),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::End { identity: 0, slot: 0 },
			],
			finish: false,
		},
		// An ordered reader whose range a finished track already passed ends.
		Case {
			ops: vec![Op::Join {
				reader: 0,
				spec: spec(true, Budget::Hour, Some((0, 1)), false),
			}],
			finish: true,
		},
		// An ordered reader ends once the rest of its range was given up.
		Case {
			ops: vec![
				Op::Up { identity: 1, slot: 2 },
				Op::Join {
					reader: 0,
					spec: spec(true, Budget::Hour, Some((0, 8)), false),
				},
				Op::GiveUp {
					identity: 1,
					slot: 2,
					group: 7,
				},
			],
			finish: true,
		},
		// A copy replaced before its first group, whose cap empties the range it was asked,
		// says nothing of where a later reader's time start resolves: the serving copy does.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Up { identity: 0, slot: 2 },
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, Some((1, 2)), false),
				},
				Op::Write {
					identity: 0,
					slot: 2,
					group: None,
					frames: 1,
				},
			],
			finish: false,
		},
		// Local bounds below the subscription's range leave no drops to report.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, Some((11, 12)), true),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Bounds {
					reader: 0,
					range: Some((0, 1)),
				},
			],
			finish: false,
		},
		// A drop held for a replaced copy is reported once that copy only backs a read.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Short, None, true),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Up { identity: 0, slot: 2 },
				Op::Write {
					identity: 0,
					slot: 2,
					group: Some(6),
					frames: 1,
				},
			],
			finish: false,
		},
		// A group below the resume point lands late once the route flapped back.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(1),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Down { identity: 0, slot: 1 },
			],
			finish: false,
		},
		// Ranges widened past a route change owe what they newly cover below the resume point.
		Case {
			ops: vec![
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, Some((4, 10)), false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(4),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Ranges { reader: 1, range: None },
				Op::Down { identity: 0, slot: 0 },
			],
			finish: false,
		},
		// An ordered reader whose ranges narrowed to groups only a standby route's head
		// fill can complete reads them and ends with the track.
		Case {
			ops: vec![
				Op::Up { identity: 0, slot: 1 },
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Up { identity: 0, slot: 2 },
				Op::Join {
					reader: 0,
					spec: spec(true, Budget::Hour, None, false),
				},
				Op::Ranges {
					reader: 0,
					range: Some((8, 11)),
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(8),
					frames: 1,
				},
			],
			finish: true,
		},
		// Groups in range under the resume point that the local floor keeps out stay owed,
		// so the read does not end once the copies read everything above them.
		Case {
			ops: vec![
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(6),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Ranges {
					reader: 1,
					range: Some((0, 8)),
				},
				Op::Bounds {
					reader: 1,
					range: Some((3, 8)),
				},
			],
			finish: false,
		},
		// A read parked on a fill wakes once it answers, though the drop poll resolved after
		// it parked: the track's end with groups the fill gave up ends the read, so groups
		// landing below the end afterwards are not owed.
		Case {
			ops: vec![
				Op::Up { identity: 1, slot: 0 },
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, true),
				},
				Op::Write {
					identity: 1,
					slot: 0,
					group: Some(11),
					frames: 1,
				},
				Op::End { identity: 1, slot: 0 },
			],
			finish: false,
		},
		// The same, once the serving route's fill of a group the reader already holds gives
		// it up: the read ends with the track.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, true),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(8),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::GiveUp {
					identity: 0,
					slot: 1,
					group: 8,
				},
			],
			finish: true,
		},
		Case {
			ops: vec![
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, true),
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::GiveUp {
					identity: 0,
					slot: 1,
					group: 1,
				},
			],
			finish: true,
		},
		// A switch's backfill of a group the finished route never had lets the track end.
		Case {
			ops: vec![
				Op::Up { identity: 1, slot: 1 },
				Op::Up { identity: 1, slot: 2 },
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 1,
					slot: 1,
					group: Some(11),
					frames: 1,
				},
				Op::Write {
					identity: 1,
					slot: 2,
					group: Some(1),
					frames: 1,
				},
				Op::Down { identity: 1, slot: 2 },
				Op::End { identity: 1, slot: 1 },
			],
			finish: false,
		},
		// A replaced copy that ran out stays out once the track's end bounds it, so local
		// bounds below the range end the read with the track.
		Case {
			ops: vec![
				Op::Up { identity: 1, slot: 0 },
				Op::Join {
					reader: 3,
					spec: spec(false, Budget::Hour, Some((3, 4)), false),
				},
				Op::Up { identity: 1, slot: 1 },
				Op::Bounds {
					reader: 3,
					range: Some((0, 1)),
				},
			],
			finish: true,
		},
		// A backfill's cap cuts short where it resolves a time range's end, which then says
		// nothing of where the reader's range ends.
		Case {
			ops: vec![
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(7),
					frames: 2,
				},
				Op::Join {
					reader: 2,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Down { identity: 0, slot: 0 },
				Op::Ranges {
					reader: 2,
					range: Some((6, 9)),
				},
			],
			finish: false,
		},
		// A route giving up a group it held only a fetched tail of drops it from its live
		// feed, so an ordered read on that route moves past it.
		Case {
			ops: vec![
				Op::Up { identity: 1, slot: 0 },
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 1,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Up { identity: 1, slot: 1 },
				Op::Join {
					reader: 0,
					spec: spec(true, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 1,
					slot: 0,
					group: Some(5),
					frames: 1,
				},
				Op::Write {
					identity: 1,
					slot: 1,
					group: None,
					frames: 1,
				},
				Op::GiveUp {
					identity: 1,
					slot: 1,
					group: 5,
				},
			],
			finish: false,
		},
		// The serving route ends while a replaced copy holds the read open for a group under
		// its bound: groups in range still in flight on the ended route land, and are read.
		Case {
			ops: vec![
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, Some((6, 8)), false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(11),
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(2),
					frames: 1,
				},
				Op::End { identity: 0, slot: 1 },
			],
			finish: false,
		},
		// The same for a reader without a range, once the serving copy's first group bounds
		// the replaced one below the groups still in flight.
		Case {
			ops: vec![
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(2),
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(11),
					frames: 1,
				},
				Op::End { identity: 0, slot: 1 },
			],
			finish: false,
		},
		// A time start under the serving copy's resume point is placed where it names, not at
		// the floor that raised it, so the read waits on a group the local floor keeps out.
		Case {
			ops: vec![
				Op::Join {
					reader: 2,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(8),
					frames: 3,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Down { identity: 0, slot: 0 },
				Op::Bounds {
					reader: 2,
					range: Some((8, 9)),
				},
				Op::Ranges {
					reader: 2,
					range: Some((7, 9)),
				},
				Op::Read { reader: 0 },
			],
			finish: false,
		},
		// Ranges widened under the resume point of a copy whose failover cap cut their end short
		// start where they name, and keep their own end.
		Case {
			ops: vec![
				Op::Up { identity: 1, slot: 0 },
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, Some((3, 7)), false),
				},
				Op::Up { identity: 1, slot: 1 },
				Op::Write {
					identity: 1,
					slot: 1,
					group: Some(3),
					frames: 1,
				},
				Op::Write {
					identity: 1,
					slot: 1,
					group: Some(5),
					frames: 3,
				},
				Op::Down { identity: 1, slot: 1 },
				Op::Ranges {
					reader: 1,
					range: Some((1, 7)),
				},
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
			],
			finish: false,
		},
		// An ordered read of a received route waits for key 0 below group 1, which landed past its
		// range, rather than passing it: `an_ordered_read_of_a_received_copy_waits_below_a_later_group`
		// in `track.rs` pins the wait.
		Case {
			ops: vec![
				Op::Join {
					reader: 3,
					spec: spec(true, Budget::Hour, Some((0, 1)), false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(1),
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Ranges {
					reader: 3,
					range: Some((0, 1)),
				},
				Op::Advance { ms: 1 },
			],
			finish: false,
		},
		// The same once the route fails, with the key below landing on the next route.
		Case {
			ops: vec![
				Op::Up { identity: 0, slot: 2 },
				Op::Join {
					reader: 3,
					spec: spec(true, Budget::Hour, Some((0, 1)), false),
				},
				Op::Write {
					identity: 0,
					slot: 2,
					group: Some(1),
					frames: 1,
				},
				Op::Down { identity: 0, slot: 2 },
				Op::Ranges { reader: 3, range: None },
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(0),
					frames: 1,
				},
			],
			finish: false,
		},
		// A route given up on under an ordered reader's range, its range then dropped, never
		// panics its drop cursor.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(9),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 2 },
				Op::Join {
					reader: 1,
					spec: spec(true, Budget::Hour, Some((7, 12)), false),
				},
				Op::Write {
					identity: 0,
					slot: 2,
					group: None,
					frames: 1,
				},
				Op::GiveUp {
					identity: 0,
					slot: 2,
					group: 1,
				},
				Op::Ranges { reader: 1, range: None },
			],
			finish: false,
		},
		// A group the local floor keeps out of where an earlier copy placed a range, below where
		// the serving copy places it: the read runs without a stall, and stays open for that
		// group, which every live route held when the range placed, so the oracle owes it.
		Case {
			ops: vec![
				Op::Join {
					reader: 2,
					spec: spec(false, Budget::Hour, Some((8, 9)), false),
				},
				Op::Bounds {
					reader: 2,
					range: Some((1, 9)),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
			],
			finish: false,
		},
		// A group read past where the serving copy then closes it short cannot end cleanly
		// there: no route said it ends at the frames read.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(5),
					frames: 2,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(5),
					frames: 1,
				},
				Op::Down { identity: 0, slot: 0 },
				Op::Close {
					identity: 0,
					slot: 1,
					group: None,
					down: false,
				},
			],
			finish: false,
		},
		// A short close from a route that failed stands once the route replacing it gave the
		// group up, so nothing continues it.
		Case {
			ops: vec![
				Op::Up { identity: 0, slot: 2 },
				Op::Up { identity: 0, slot: 1 },
				Op::GiveUp {
					identity: 0,
					slot: 1,
					group: 5,
				},
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 2,
					group: Some(5),
					frames: 1,
				},
				Op::Close {
					identity: 0,
					slot: 2,
					group: None,
					down: true,
				},
			],
			finish: false,
		},
		// A serving copy whose floor lies above every group the reader's range now names was
		// asked for nothing, so its own resolution is empty: the copy replacing it, from a lower
		// boundary, is asked from where the reader placed the range instead.
		Case {
			ops: vec![
				Op::Join {
					reader: 3,
					spec: spec(false, Budget::Hour, Some((0, 1)), false),
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(1),
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(8),
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: None,
					frames: 1,
				},
				Op::Ranges {
					reader: 3,
					range: Some((0, 6)),
				},
				Op::Up { identity: 0, slot: 2 },
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(2),
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 2,
					group: None,
					frames: 1,
				},
			],
			finish: false,
		},
		// The same once a failover moves the boundary below a time start the replaced copy
		// placed at a lower group.
		Case {
			ops: vec![
				Op::Up { identity: 1, slot: 2 },
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, Some((6, 7)), false),
				},
				Op::Up { identity: 1, slot: 0 },
				Op::Write {
					identity: 1,
					slot: 2,
					group: Some(7),
					frames: 1,
				},
				Op::Down { identity: 1, slot: 2 },
				Op::Up { identity: 1, slot: 2 },
				Op::Write {
					identity: 1,
					slot: 0,
					group: Some(1),
					frames: 1,
				},
				Op::Write {
					identity: 1,
					slot: 2,
					group: Some(1),
					frames: 1,
				},
			],
			finish: false,
		},
		// A backfill passed a group outside the reader's range, which a widening then owes: the
		// serving route is asked for it, since the backfill will not hand it out again.
		Case {
			ops: vec![
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, Some((3, 4)), false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(1),
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(4),
					frames: 1,
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 1,
					group: None,
					frames: 1,
				},
				Op::Down { identity: 0, slot: 0 },
				Op::Ranges { reader: 0, range: None },
			],
			finish: false,
		},
		// A group a history read holds stays owed once its ranges move off it.
		Case {
			ops: vec![
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 2,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(3),
					frames: 1,
				},
				Op::Ranges {
					reader: 1,
					range: Some((3, 4)),
				},
			],
			finish: false,
		},
		// A copy capped at a switch, whose reader reported the drops past the group it handed out,
		// retires the gap between them: returning to its route still reads the group landing
		// there. `a_returning_route_hands_out_a_group_its_capped_copy_retired` in `resume.rs`
		// pins it.
		Case {
			ops: vec![
				Op::GiveUp {
					identity: 0,
					slot: 0,
					group: 6,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::GiveUp {
					identity: 0,
					slot: 0,
					group: 2,
				},
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Up { identity: 0, slot: 1 },
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, true),
				},
				Op::Write {
					identity: 0,
					slot: 1,
					group: None,
					frames: 1,
				},
				Op::Down { identity: 0, slot: 1 },
			],
			finish: false,
		},
		// Ranges moved off groups 0 and 2 forget them, so ranges holding them again may hand
		// group 2 out a second time: only a range holding a group throughout keeps it once.
		Case {
			ops: vec![
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(2),
					frames: 1,
				},
				Op::Join {
					reader: 1,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Up { identity: 0, slot: 2 },
				Op::Up { identity: 0, slot: 0 },
				Op::Write {
					identity: 0,
					slot: 0,
					group: None,
					frames: 1,
				},
				Op::Write {
					identity: 0,
					slot: 2,
					group: Some(4),
					frames: 1,
				},
				Op::Ranges {
					reader: 1,
					range: Some((4, 5)),
				},
				Op::Ranges { reader: 1, range: None },
			],
			finish: false,
		},
		// The serving copy finished the track at its last group while that group was open, then
		// closed it short and failed: the reader's group reads on from the route replacing it.
		Case {
			ops: vec![
				Op::Up { identity: 0, slot: 1 },
				Op::Write {
					identity: 0,
					slot: 1,
					group: Some(11),
					frames: 1,
				},
				Op::End { identity: 0, slot: 1 },
				Op::Join {
					reader: 0,
					spec: spec(false, Budget::Hour, None, false),
				},
				Op::Close {
					identity: 0,
					slot: 1,
					group: None,
					down: true,
				},
				Op::Write {
					identity: 0,
					slot: 0,
					group: Some(0),
					frames: 1,
				},
			],
			finish: false,
		},
	];
	for case in cases {
		if let Err(err) = run(&case) {
			panic!("{case:?}: {err}");
		}
	}
}
