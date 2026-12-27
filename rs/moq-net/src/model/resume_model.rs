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
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestError, TestRunner};

mod history;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum Budget {
	/// Nothing in a case outlives it, so the reader takes every group from the oldest, as
	/// history.
	Hour,
	/// A live join reaching back past every group, taking only those within [`SHORT`].
	Short,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
	/// Key order through [`track::Ordered`] rather than arrival order.
	ordered: bool,
	budget: Budget,
	/// The subscription's one group range, or the default.
	#[serde(skip_serializing_if = "Option::is_none")]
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

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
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
		#[serde(skip_serializing_if = "Option::is_none")]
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
		#[serde(skip_serializing_if = "Option::is_none")]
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
		#[serde(skip_serializing_if = "Option::is_none")]
		range: Option<(u64, u64)>,
	},
	/// Replace the reader's local group bounds.
	Bounds {
		reader: usize,
		#[serde(skip_serializing_if = "Option::is_none")]
		range: Option<(u64, u64)>,
	},
	/// Poll the reader whether or not it was woken.
	Read {
		reader: usize,
	},
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
	ops: Vec<Op>,
	/// Every live route declares the end once it has caught up.
	finish: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	local: bool,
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
	(proptest::collection::vec(op(), 1..64), any::<bool>()).prop_map(|(ops, finish)| Case {
		ops,
		finish,
		local: false,
	})
}

/// One route's copy of the logical track, as its upstream publishes it.
struct Copy {
	track: track::Producer,
	/// Answers the front's requests for the route until the route goes.
	serving: kio::clock::sim::JoinHandle<()>,
	_broadcast: broadcast::Producer,
	/// Fetches of groups the copy lacks, which the route forwards to the publisher.
	fills: Option<track::Requests>,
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
	/// Every group handed out and every one reported dropped, in the order the reader saw them.
	seen: Vec<Seen>,
	/// Groups a route carried while it served this reader. It cannot know of any other.
	served: BTreeSet<u64>,
	/// The part of `served` an ordered read passed as it handed out one above, less what its
	/// ranges and bounds then kept out: owed as gaps, however they move since.
	passed_over: BTreeSet<u64>,
	/// Groups an ordered read passed as it reported a gap above them, since its ranges or bounds
	/// then kept them out: not owed once they take one in, as it never goes back.
	barred: BTreeSet<u64>,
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

/// What a reader saw of one group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
	Group(u64),
	Gap(u64),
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
		let range = range.start..range.end.min(GROUPS);
		if self.spec.ordered {
			let barred: Vec<u64> = (0..range.start).filter(|group| !self.covers(*group)).collect();
			self.barred.extend(barred);
		}
		self.seen.extend(range.clone().map(Seen::Gap));
		self.dropped.extend(range);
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
		(None, Budget::Short) => track::Range::from(track::Start::live(Some(SHORT))),
	};
	track::Subscription::default().with_ranges([range])
}

fn fail(reader: usize, what: impl std::fmt::Display) -> TestCaseError {
	TestCaseError::fail(format!("reader {reader}: {what}"))
}

struct Model {
	local: bool,
	origin: Producer,
	consumer: origin::Consumer,
	identities: [Publisher; IDENTITIES],
	readers: [Option<Reader>; READERS],
	/// Whether a route refused to fetch a group.
	refused: bool,
}

impl Model {
	fn new(local: bool) -> Self {
		let origin = origin::Config {
			node: Some(std::num::NonZeroU64::MIN),
			update_hold: Duration::ZERO,
			..Default::default()
		};
		let (origin, driver) = Producer::new(origin);
		kio::clock::sim::spawn(crate::clock::run(driver));
		Self {
			local,
			consumer: origin.consume(),
			origin,
			identities: Default::default(),
			readers: Default::default(),
			refused: false,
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
		// A local publisher waits for future groups. Registering a fill handler would
		// instead ask the model to restore them before they have been written.
		let fills = if self.local {
			None
		} else {
			track.received();
			Some(track.requests())
		};
		let upstream = broadcast.consume();
		let serving = kio::clock::sim::spawn(async move {
			while let Some(request) = kio::wait(|waiter| requests.poll_requested(waiter)).await {
				request.serve(&upstream);
			}
		});
		self.identities[identity].routes[slot] = Some(Copy {
			fills,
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
					.and_then(|copy| copy.fills.as_ref())
					.map(|fills| fills.poll_requested_fill(&kio::Waiter::noop()))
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
							self.refused = true;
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
			seen: Vec::new(),
			served: BTreeSet::new(),
			passed_over: BTreeSet::new(),
			barred: BTreeSet::new(),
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
		if let Some(copy) = identity.serving() {
			reader.served.extend(copy.groups.keys());
		}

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
					// Late arrivals can add gaps below an earlier gap, but never groups.
					if reader.spec.ordered
						&& let Some(last) = reader.handed.last().max(reader.dropped.last())
						&& key <= *last
					{
						return Err(fail(index, format!("group {key} out of order after {:?}", reader.seen)));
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
					if reader.spec.ordered {
						let from = (reader.handed.last().copied().max(reader.floor)).map_or(0, |last| last + 1);
						let passed: Vec<u64> = (reader.served.range(from..key.max(from)).copied())
							.filter(|group| reader.covers(*group) && !reader.barred.contains(group))
							.collect();
						reader.passed_over.extend(passed);
					}
					reader.handed.push(key);
					reader.seen.push(Seen::Group(key));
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
			owed.retain(|group| !reader.dropped.contains(group) && !reader.barred.contains(group));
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
		let silent: Vec<u64> = reader.passed_over.difference(&reader.dropped).copied().collect();
		if !silent.is_empty() {
			let _ = write!(problems, "passed groups {silent:?} silently; ");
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
		let mut model = Model::new(case.local);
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
	if let Err(error) = runner.run(&case(), |case| run(&case)) {
		if let TestError::Fail(_, case) = &error {
			let entry = serde_json::json!({"name": format!("proptest-{seed}"), "case": case});
			eprintln!("{entry}");
		}
		panic!("{error}");
	}
}

/// An Up or Down that leaves the winning route serving still delivers a group only a standby route has.
#[test]
fn unchanged_routes_keep_groups_owed() {
	kio::clock::sim::run(async {
		let mut model = Model::new(false);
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

/// A reader of every group in key order.
const HISTORY: Spec = Spec {
	ordered: true,
	budget: Budget::Hour,
	range: None,
	drops: false,
};

/// Let the front follow its routes while the reader is busy elsewhere, so nothing is read.
async fn unread() {
	for _ in 0..64 {
		kio::clock::sim::yield_now().await;
	}
}

/// What an ordered reader passes while its bounds keep a group out is no loss, even once they
/// widen to take that group in: it never returns to it.
#[test]
fn a_group_passed_outside_the_bounds_is_not_owed_once_they_widen() {
	kio::clock::sim::run(async {
		let mut model = Model::new(false);
		model.up(0, 0);
		unread().await;
		model.join(0, HISTORY).await.unwrap();
		model.write(0, 0, 0, usize::MAX);
		model.settle().await.unwrap();
		let bounds = |start, end| Op::Bounds {
			reader: 0,
			range: Some((start, end)),
		};
		model.apply(&bounds(2, 3)).await.unwrap();
		model.write(0, 0, 1, usize::MAX);
		model.write(0, 0, 2, usize::MAX);
		model.settle().await.unwrap();
		assert_eq!(model.readers[0].as_ref().unwrap().handed, [0, 2]);
		model.apply(&bounds(0, GROUPS)).await.unwrap();
		model.settle().await.unwrap();
		model.conclude(true).await.unwrap();
	});
}

/// A route dies with groups cut partway that an ordered reader had yet to read, and the route
/// replacing it delivers them while it still owes an answer about the empty keys between: each
/// one is handed out or reported as a gap before the reader passes it.
#[test]
fn a_lost_session_accounts_for_every_group_an_ordered_reader_was_owed() {
	const DYING: usize = 2;
	const STANDBY: usize = 0;
	kio::clock::sim::run(async {
		let mut model = Model::new(false);
		model.up(0, DYING);
		unread().await;
		model.join(0, HISTORY).await.unwrap();
		model.write(0, DYING, 0, usize::MAX);
		model.settle().await.unwrap();
		let handed = |model: &Model| model.readers[0].as_ref().unwrap().handed.clone();
		assert_eq!(handed(&model), [0]);

		model.up(0, STANDBY);
		model.settle().await.unwrap();
		let dying = model.identities[0].routes[DYING].as_ref().unwrap();
		dying.track.skip_groups(1..2);
		dying.track.skip_groups(3..4);
		for group in [2, 4, 5] {
			model.write(0, DYING, group, 1);
		}
		unread().await;
		model.down(0, DYING);
		unread().await;

		// Its feed starts at the group the reader resumes from, so the ones below are asked of it
		// as fills, which it answers only at the end.
		let standby = model.identities[0].routes[STANDBY].as_mut().unwrap();
		standby.track.start_resolved(5).unwrap();
		let fills = standby.fills.take();
		model.write(0, STANDBY, 5, usize::MAX);
		model.poll(0).unwrap();
		unread().await;
		for group in [2, 4] {
			model.write(0, STANDBY, group, usize::MAX);
			unread().await;
			model.poll(0).unwrap();
			let reader = model.readers[0].as_ref().unwrap();
			let lost: Vec<u64> = [2, 4]
				.into_iter()
				.filter(|key| reader.handed.last().is_some_and(|last| last > key))
				.filter(|key| !reader.handed.contains(key) && !reader.dropped.contains(key))
				.collect();
			assert!(lost.is_empty(), "passed {lost:?} silently: {:?}", reader.handed);
		}

		model.identities[0].routes[STANDBY].as_mut().unwrap().fills = fills;
		model.settle().await.unwrap();
		assert_eq!(handed(&model), [0, 2, 4, 5]);
	});
}

/// As above, but the standby answers what it was asked with fills, while it still owes one about
/// a key below them: they wait for it, however often the reader looks meanwhile.
#[test]
fn a_filled_group_waits_for_the_answer_below_it() {
	kio::clock::sim::run(async {
		let mut model = Model::new(false);
		model.up(0, 2);
		unread().await;
		model.join(0, HISTORY).await.unwrap();
		model.write(0, 2, 0, usize::MAX);
		model.settle().await.unwrap();
		model.up(0, 0);
		model.settle().await.unwrap();
		let dying = model.identities[0].routes[2].as_ref().unwrap();
		dying.track.skip_groups(3..4);
		model.write(0, 2, 5, 1);
		unread().await;
		model.down(0, 2);
		unread().await;

		let standby = model.identities[0].routes[0].as_mut().unwrap();
		standby.track.start_resolved(5).unwrap();
		let fills = standby.fills.take().unwrap();
		model.write(0, 0, 5, usize::MAX);
		model.poll(0).unwrap();
		unread().await;
		let mut asked = Vec::new();
		while let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&kio::Waiter::noop()) {
			for group in [2, 4] {
				if (fill.start().group..fill.end()).contains(&group) {
					let mut writer = fill.accept(group, None).unwrap().expect("a fresh group");
					for frame in 0..frames(group) {
						let at = Timestamp::from_millis(group).unwrap();
						writer.write_frame(Frame::new(at, payload(0, group, frame))).unwrap();
					}
					writer.finish().unwrap();
					let publisher = &mut model.identities[0];
					publisher.written.insert(group, frames(group));
					publisher.complete.insert(group);
				}
			}
			asked.push(fill);
		}
		assert!(!asked.is_empty(), "the lost groups are asked for");
		for _ in 0..3 {
			model.poll(0).unwrap();
			unread().await;
			let handed = &model.readers[0].as_ref().unwrap().handed;
			assert_eq!(*handed, [0], "passed a key still unanswered");
		}
		for fill in asked {
			for key in [1, 3] {
				fill.skip_groups(key..key + 1);
			}
		}
		model.settle().await.unwrap();
		assert_eq!(model.readers[0].as_ref().unwrap().handed, [0, 2, 4, 5]);
	});
}

/// A dead session leaves a whole group above ones it cut short or never sent, and the reader
/// looks before another route replaces it: the lower ones are the next route's to deliver, so
/// the whole one waits for them.
#[test]
fn a_dead_route_hands_out_nothing_above_what_it_lost() {
	for cut in [false, true] {
		kio::clock::sim::run(async move {
			let mut model = Model::new(false);
			model.up(0, 2);
			unread().await;
			model.join(0, HISTORY).await.unwrap();
			model.write(0, 2, 0, usize::MAX);
			model.settle().await.unwrap();
			model.up(0, 0);
			model.settle().await.unwrap();
			if cut {
				model.write(0, 2, 1, 1);
			}
			model.write(0, 2, 2, usize::MAX);
			model.down(0, 2);
			model.poll(0).unwrap();
			assert_eq!(model.readers[0].as_ref().unwrap().handed, [0], "cut {cut}");
			model.write(0, 0, 1, usize::MAX);
			model.write(0, 0, 2, usize::MAX);
			model.settle().await.unwrap();
			assert_eq!(model.readers[0].as_ref().unwrap().handed, [0, 1, 2], "cut {cut}");
		});
	}
}

/// A dead route left a whole group above ones it cut short, and the route replacing it said at
/// most where its feed starts, having sent no group: it has yet to say what became of the ones
/// below, so the whole one waits.
#[test]
fn a_route_yet_to_send_a_group_owes_what_the_dead_one_lost() {
	#[derive(Clone, Copy, Debug)]
	enum Said {
		Nothing,
		Asked,
		Start,
	}
	for said in [Said::Nothing, Said::Asked, Said::Start] {
		kio::clock::sim::run(async move {
			let mut model = Model::new(false);
			model.up(0, 2);
			unread().await;
			model.join(0, HISTORY).await.unwrap();
			model.write(0, 2, 0, usize::MAX);
			model.settle().await.unwrap();
			model.up(0, 0);
			model.settle().await.unwrap();
			model.write(0, 2, 1, 1);
			model.write(0, 2, 2, usize::MAX);
			model.down(0, 2);
			let standby = &mut model.identities[0].routes[0].as_mut().unwrap().track;
			match said {
				Said::Nothing => standby.set_idle(),
				Said::Asked => standby.request_start(Some(2)).unwrap(),
				Said::Start => standby.start_resolved(2).unwrap(),
			}
			unread().await;
			for _ in 0..3 {
				model.poll(0).unwrap();
				unread().await;
				let handed = &model.readers[0].as_ref().unwrap().handed;
				assert_eq!(*handed, [0], "{said:?}");
			}
			let standby = &mut model.identities[0].routes[0].as_mut().unwrap().track;
			standby.set_live_ahead(None, None, Some(2)).unwrap();
			standby.start_resolved(2).unwrap();
			model.write(0, 0, 1, usize::MAX);
			model.write(0, 0, 2, usize::MAX);
			model.settle().await.unwrap();
			assert_eq!(model.readers[0].as_ref().unwrap().handed, [0, 1, 2], "{said:?}");
		});
	}
}

/// The replacing route gives the lost group up, so the reader waits no more: it reports the gap
/// and hands out the whole one above, whether the group had arrived cut short or not at all,
/// whether or not the reader read between the routes, and whether the route says so itself or
/// refuses the backfill.
#[test]
fn a_group_the_next_route_gives_up_is_a_gap_below_what_it_held_back() {
	for case in 0..8 {
		let (arrived, between, refused) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
		kio::clock::sim::run(async move {
			let mut model = Model::new(false);
			model.up(0, 2);
			unread().await;
			model.join(0, HISTORY).await.unwrap();
			model.write(0, 2, 0, usize::MAX);
			model.settle().await.unwrap();
			model.up(0, 0);
			model.settle().await.unwrap();
			if arrived {
				model.write(0, 2, 1, 1);
			}
			model.write(0, 2, 2, usize::MAX);
			model.down(0, 2);
			if between {
				model.poll(0).unwrap();
			}
			let standby = model.identities[0].routes[0].as_mut().unwrap();
			standby.track.start_resolved(2).unwrap();
			if !refused {
				standby.track.give_up(1..2, track::Hole::Drop);
			}
			standby.given_up.insert(1);
			// It is asked for the group once its feed's first one places where the reader reads from.
			if refused {
				model.write(0, 0, 2, usize::MAX);
			}
			for _ in 0..3 {
				unread().await;
				model.fill();
				model.poll(0).unwrap();
			}
			let reader = model.readers[0].as_ref().unwrap();
			assert_eq!(
				reader.seen,
				[Seen::Group(0), Seen::Gap(1), Seen::Group(2)],
				"arrived {arrived}, between {between}, refused {refused}"
			);
		});
	}
}

/// The replacing route says its feed starts past the lost group and then sends nothing: the reader
/// asks for that group all the same, so the whole one above waits only for the answer.
#[test]
fn a_quiet_route_is_asked_for_what_the_dead_one_lost() {
	// How each wire places where the backfill starts with no group held, and says where its feed
	// does: moq-lite's publisher answers and resolves them, and moq-transport's starts at the key
	// itself, resolving a join and declaring an absolute start.
	for case in 0..6 {
		let (refused, answers, declared) = (case % 2 != 0, case / 2 == 0, case / 2 == 1);
		kio::clock::sim::run(async move {
			let mut model = Model::new(false);
			model.up(0, 2);
			unread().await;
			model.join(0, HISTORY).await.unwrap();
			model.write(0, 2, 0, usize::MAX);
			model.settle().await.unwrap();
			model.up(0, 0);
			model.settle().await.unwrap();
			model.write(0, 2, 1, 1);
			model.write(0, 2, 2, usize::MAX);
			model.down(0, 2);
			let standby = model.identities[0].routes[0].as_mut().unwrap();
			standby.track.anchored();
			match answers {
				true => standby.track.time_starts([(1, Some(1))]),
				false => standby.track.starts_at_keys(),
			}
			match declared {
				true => standby.track.start_at(3).unwrap(),
				false => standby.track.start_resolved(3).unwrap(),
			}
			let fills = standby.fills.take().unwrap();
			unread().await;
			model.poll(0).unwrap();
			assert_eq!(
				model.readers[0].as_ref().unwrap().handed,
				[0],
				"refused {refused}, answers {answers}, declared {declared}"
			);

			let mut asked = false;
			while let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&kio::Waiter::noop()) {
				if !(fill.start().group..fill.end()).contains(&1) {
					continue;
				}
				asked = true;
				if refused {
					fill.drop_groups(1..2);
					continue;
				}
				let mut writer = fill.accept(1, None).unwrap().expect("a fresh group");
				for frame in 0..frames(1) {
					let at = Timestamp::from_millis(1).unwrap();
					writer.write_frame(Frame::new(at, payload(0, 1, frame))).unwrap();
				}
				writer.finish().unwrap();
				let publisher = &mut model.identities[0];
				publisher.written.insert(1, frames(1));
				publisher.complete.insert(1);
			}
			assert!(
				asked,
				"refused {refused}, answers {answers}, declared {declared}: the lost group is asked for"
			);
			for _ in 0..3 {
				unread().await;
				model.poll(0).unwrap();
			}
			let lost = match refused {
				true => Seen::Gap(1),
				false => Seen::Group(1),
			};
			let reader = model.readers[0].as_ref().unwrap();
			assert_eq!(reader.seen, [Seen::Group(0), lost, Seen::Group(2)]);
		});
	}
}

/// The replacing route gives a lost group up while there is nothing to hand out yet, and
/// the reader polls: the gap still goes out before the next group does.
#[test]
fn a_gap_given_up_before_the_next_group_outlives_its_copy() {
	for case in 0..8 {
		let (arrived, refused, above) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
		kio::clock::sim::run(async move {
			let mut model = Model::new(false);
			model.up(0, 2);
			unread().await;
			model.join(0, HISTORY).await.unwrap();
			model.write(0, 2, 0, usize::MAX);
			model.settle().await.unwrap();
			model.up(0, 0);
			model.settle().await.unwrap();
			if arrived {
				model.write(0, 2, 1, 1);
			}
			if above {
				model.write(0, 2, 2, 1);
			}
			model.down(0, 2);
			let standby = model.identities[0].routes[0].as_mut().unwrap();
			standby.track.start_resolved(2).unwrap();
			if !refused {
				standby.track.give_up(1..2, track::Hole::Drop);
			}
			standby.given_up.insert(1);
			for _ in 0..3 {
				unread().await;
				model.fill();
				model.poll(0).unwrap();
			}
			model.write(0, 0, 2, usize::MAX);
			model.settle().await.unwrap();
			let reader = model.readers[0].as_ref().unwrap();
			assert_eq!(
				reader.seen,
				[Seen::Group(0), Seen::Gap(1), Seen::Group(2)],
				"arrived {arrived}, refused {refused}, above {above}"
			);
		});
	}
}

/// A group lands above the one a fill still owes, and the cache lets it go before the reader gets
/// there: once the fill answers, it is handed out or reported as a gap, whether or not the reader
/// looked while it was held.
#[test]
fn a_group_evicted_above_a_waiting_reader_is_accounted_for() {
	for case in 0..4 {
		let (looked, whole) = (case & 1 != 0, case & 2 != 0);
		kio::clock::sim::run(async move {
			let mut model = Model::new(false);
			model.up(0, 2);
			unread().await;
			model.join(0, HISTORY).await.unwrap();
			model.write(0, 2, 0, usize::MAX);
			model.settle().await.unwrap();
			model.up(0, 0);
			model.settle().await.unwrap();
			model.write(0, 2, 1, 1);
			model.write(0, 2, 2, 1);
			model.down(0, 2);
			let standby = model.identities[0].routes[0].as_mut().unwrap();
			standby.track.start_resolved(2).unwrap();
			let track = standby.track.clone();
			model.write(0, 0, 2, if whole { usize::MAX } else { 1 });
			model.write(0, 0, 3, usize::MAX);
			if looked {
				unread().await;
				model.poll(0).unwrap();
			}
			track.evict_expired_group(2);
			model.write(0, 0, 1, usize::MAX);
			model.settle().await.unwrap();
			let reader = model.readers[0].as_ref().unwrap();
			for key in 0..4 {
				assert!(
					reader.seen.contains(&Seen::Group(key)) || reader.seen.contains(&Seen::Gap(key)),
					"looked {looked}, whole {whole}: {key} passed silently: {:?}",
					reader.seen
				);
			}
		});
	}
}

/// With no route left to ask, what the last one held whole still goes out before its error.
#[test]
fn the_last_route_to_die_hands_out_what_it_holds() {
	kio::clock::sim::run(async {
		let mut model = Model::new(false);
		model.up(0, 0);
		unread().await;
		model.join(0, HISTORY).await.unwrap();
		model.write(0, 0, 0, usize::MAX);
		model.settle().await.unwrap();
		model.write(0, 0, 2, usize::MAX);
		model.down(0, 0);
		model.poll(0).unwrap();
		model.settle().await.unwrap();
		let reader = model.readers[0].as_ref().unwrap();
		assert_eq!(reader.seen, [Seen::Group(0), Seen::Gap(1), Seen::Group(2)]);
		assert!(matches!(reader.end, Some(Err(_))), "{:?}", reader.end);
	});
}

/// Polls one reader only when it is woken.
struct Woken {
	flag: Arc<Flag>,
	waiter: kio::Waiter,
}

impl Woken {
	/// A reader of `ranges` on `model`'s track.
	async fn join(model: &Model, ranges: Vec<track::Range>) -> (track::Subscriber, Self) {
		let reader = (model.consumer.request(PATH, None).await.unwrap())
			.track("video")
			.unwrap()
			.subscribe(track::Subscription::default().with_ranges(ranges))
			.await
			.unwrap();
		let flag = Arc::<Flag>::default();
		let waiter = kio::Waiter::new(flag.clone().into());
		(reader, Self { flag, waiter })
	}

	/// Poll `reader`, then again whenever it is woken until nothing wakes it, returning the
	/// groups it read in key order.
	async fn settle(&self, reader: &mut track::Subscriber) -> Vec<u64> {
		let (mut read, mut quiet) = (Vec::new(), 0);
		self.flag.0.store(true, Ordering::Relaxed);
		for _ in 0..1_000 {
			if self.flag.0.swap(false, Ordering::Relaxed) {
				quiet = 0;
				while let Poll::Ready(Some(group)) = reader.poll_recv_group(&self.waiter).map(Result::unwrap) {
					read.push(group.start);
				}
			}
			quiet += 1;
			if quiet == 16 {
				read.sort_unstable();
				return read;
			}
			kio::clock::sim::yield_now().await;
		}
		panic!("the reader never parked: something keeps waking it");
	}
}

/// A reader whose edited range starts under where the route now serving it resumed asks that
/// route for the range once, then parks until the route places its start, though every group it
/// names was read, landed or was skipped: beside a range still waiting for its first group
/// (`waits`) or alone. The group the reader lacks then arrives.
fn an_owed_backfill_is_asked_once(waits: bool) {
	kio::clock::sim::run(async {
		let mut model = Model::new(false);
		model.up(0, 0);
		model.write(0, 0, 6, usize::MAX);
		model.write(0, 0, 8, usize::MAX);
		let (mut reader, woken) = Woken::join(&model, vec![track::Range::groups(6..)]).await;
		assert_eq!(woken.settle(&mut reader).await, [6, 8]);

		// A cheaper route takes over, whose wire has yet to say where its feed and each range start.
		// It holds group 7, but lacks group 6, so it can't place a range from there itself.
		model.up(0, 1);
		for group in [7, 8] {
			model.write(0, 1, group, usize::MAX);
		}
		let route = &mut model.identities[0].routes[1].as_mut().unwrap().track;
		route.anchored();
		route.skip_groups(0..6);
		route.set_idle();
		assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
		model.down(0, 0);

		let beside = waits.then_some(track::Range::groups(20..));
		let ranges = std::iter::once(track::Range::groups(6..8)).chain(beside);
		reader
			.update(track::Subscription::default().with_ranges(ranges))
			.unwrap();
		assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());

		let route = &mut model.identities[0].routes[1].as_mut().unwrap().track;
		route.time_starts([(6, Some(6))]);
		let largest = track::Position { group: 8, frame: 2 };
		route.set_live(Some(largest), Some(true), Some(6)).unwrap();
		assert_eq!(woken.settle(&mut reader).await, [7]);
	});
}

#[test]
fn an_owed_backfill_beside_a_waiting_range_is_asked_once() {
	an_owed_backfill_is_asked_once(true);
}

#[test]
fn an_owed_backfill_alone_is_asked_once() {
	an_owed_backfill_is_asked_once(false);
}

/// A reader of groups 6 and 8, then of 6 to 7 alone (or `beside` another range too), switched to
/// a route resuming at 8: every group under that is read but 7, which the route has yet to account
/// for, so only its wire, yet to answer, says where the range starts. The track ended on the route when `finished`.
async fn owed_start(beside: Option<track::Range>, finished: bool) -> (Model, track::Subscriber, Woken) {
	let mut model = Model::new(false);
	model.up(0, 0);
	model.write(0, 0, 6, usize::MAX);
	model.write(0, 0, 8, usize::MAX);
	let (mut reader, woken) = Woken::join(&model, vec![track::Range::groups(6..)]).await;
	assert_eq!(woken.settle(&mut reader).await, [6, 8]);

	model.up(0, 1);
	model.write(0, 1, 8, usize::MAX);
	let route = &mut model.identities[0].routes[1].as_mut().unwrap().track;
	route.anchored();
	route.proven();
	route.skip_groups(0..6);
	if finished {
		route.finish_shared().unwrap();
	}
	assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
	model.down(0, 0);

	let ranges = std::iter::once(track::Range::groups(6..8)).chain(beside);
	let subscription = track::Subscription::default().with_ranges(ranges);
	reader.update(subscription).unwrap();
	assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
	assert_eq!(reader.resolved_range(0), None);
	(model, reader, woken)
}

/// As above, when the track ended on the route before its wire placed the range, with nothing in
/// it left to read: the reader parks until the answer, then reads to the end.
#[test]
fn an_owed_backfill_of_an_ended_route_is_asked_once() {
	for beside in [Some(track::Range::groups(20..)), None] {
		kio::clock::sim::run(async move {
			let (model, mut reader, woken) = owed_start(beside, true).await;
			let route = &model.identities[0].routes[1].as_ref().unwrap().track;
			route.time_starts([(6, Some(6)), (20, None)]);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			assert_eq!(reader.resolved_range(0).map(|resolved| resolved.start), Some(6));
			route.skip_groups(7..8);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			assert!(matches!(reader.poll_recv_group(&woken.waiter), Poll::Ready(Ok(None))));
		});
	}
}

/// As above, for a range starting in a gap declared skipped, whose record compacted the gap and
/// folded group 6 unread before it: every key was judged, but only the wire says that 6 holds it.
#[test]
fn an_owed_start_in_a_compacted_skip_waits_for_an_ended_route() {
	for beside in [Some(track::Range::groups(20..)), None] {
		kio::clock::sim::run(async move {
			let mut model = Model::new(false);
			model.up(0, 0);
			model.write(0, 0, 8, usize::MAX);
			let (mut reader, woken) = Woken::join(&model, vec![track::Range::groups(5..)]).await;
			assert_eq!(woken.settle(&mut reader).await, [8]);
			let delivered = &mut reader.record_mut().delivered;
			delivered.fold_below(7, Some(&super::subscription::Cover::new(std::iter::once(5..=u64::MAX))));
			delivered.compact_skip(7..8);

			model.up(0, 1);
			model.write(0, 1, 8, usize::MAX);
			let route = model.identities[0].routes[1].as_ref().unwrap().track.clone();
			route.anchored();
			route.proven();
			route.skip_groups(0..6);
			route.skip_groups(7..8);
			route.finish_shared().unwrap();
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			model.down(0, 0);
			let ranges = std::iter::once(track::Range::groups(7..8)).chain(beside);
			let subscription = track::Subscription::default().with_ranges(ranges);
			reader.update(subscription).unwrap();
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			assert_eq!(reader.resolved_range(0), None);

			route.time_starts([(7, Some(6)), (20, None)]);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			assert_eq!(reader.resolved_range(0).map(|resolved| resolved.start), Some(6));
			// Folded past, so it is not handed out: with it in, the range is read.
			model.write(0, 1, 6, usize::MAX);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			assert!(matches!(reader.poll_recv_group(&woken.waiter), Poll::Ready(Ok(None))));
		});
	}
}

/// The route answers that the range starts at or past where the reader resumed, as one no longer
/// holding group 6 would: the range is empty, so the read ends, though the track goes on.
#[test]
fn a_bounded_range_starting_past_the_resume_point_ends_the_read() {
	for start in [8, 9] {
		kio::clock::sim::run(async move {
			let (model, mut reader, woken) = owed_start(None, false).await;
			let route = &model.identities[0].routes[1].as_ref().unwrap().track;
			route.time_starts([(6, Some(start))]);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			let resolved = reader.resolved_range(0).expect("placed");
			assert_eq!((resolved.start, resolved.end), (start, Some(start)), "empty");
			assert!(matches!(reader.poll_recv_group(&woken.waiter), Poll::Ready(Ok(None))));
		});
	}
}

/// As above, beside a range from 20, open or bounded, which the backfill capped below it leaves
/// unplaced: no group between the two is handed out.
#[test]
fn a_bounded_range_starting_past_the_resume_point_is_empty_beside_another() {
	let beside = [track::Range::groups(20..), track::Range::groups(20..22)];
	for (start, beside) in [8, 9]
		.into_iter()
		.flat_map(|start| beside.map(|beside| (start, beside)))
	{
		kio::clock::sim::run(async move {
			let (mut model, mut reader, woken) = owed_start(Some(beside), false).await;
			let route = &model.identities[0].routes[1].as_ref().unwrap().track;
			route.time_starts([(6, Some(start))]);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			assert_eq!(reader.resolved_range(0).map(|resolved| resolved.start), Some(start));
			assert_eq!(reader.resolved_range(1), None);
			model.write(0, 1, 10, usize::MAX);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			let route = &model.identities[0].routes[1].as_ref().unwrap().track;
			route.time_starts([(6, Some(start)), (20, Some(20))]);
			model.write(0, 1, 20, usize::MAX);
			assert_eq!(woken.settle(&mut reader).await, [20]);
		});
	}
}

/// As above, for a range edited in while a backfill of the gap at 3 already covers it. With 7
/// `skipped`, group 6 holds every time under the resume point: the range starts there, whatever
/// the route answers.
#[test]
fn a_gap_backfill_places_a_range_starting_past_the_resume_point() {
	for (start, skipped) in [(8, false), (8, true), (9, false), (9, true)] {
		kio::clock::sim::run(async move {
			let mut model = Model::new(false);
			model.up(0, 0);
			for group in [2, 6, 8] {
				model.write(0, 0, group, usize::MAX);
			}
			let (mut reader, woken) = Woken::join(&model, vec![track::Range::groups(2..)]).await;
			assert_eq!(woken.settle(&mut reader).await, [2, 6, 8]);

			model.up(0, 1);
			model.write(0, 1, 8, usize::MAX);
			let route = model.identities[0].routes[1].as_ref().unwrap().track.clone();
			route.anchored();
			route.proven();
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			model.down(0, 0);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			if skipped {
				route.skip_groups(7..8);
			}
			reader
				.update(track::Subscription::default().with_ranges([track::Range::groups(6..8)]))
				.unwrap();
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			let placed = |reader: &mut track::Subscriber| reader.resolved_range(0).map(|resolved| resolved.start);
			let read = skipped.then_some(6);
			assert_eq!(placed(&mut reader), read, "answered {start}, skipped {skipped}");
			route.time_starts([(6, Some(start))]);
			assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
			assert_eq!(
				placed(&mut reader),
				read.or(Some(start)),
				"answered {start}, skipped {skipped}"
			);
			assert!(matches!(reader.poll_recv_group(&woken.waiter), Poll::Ready(Ok(None))));
		});
	}
}

/// A replaced route capped below a range says nothing of where it starts, whatever it answers:
/// the range waits for the route now serving, which places it.
#[test]
fn a_replaced_route_capped_below_a_range_leaves_it_unplaced() {
	kio::clock::sim::run(async {
		let mut model = Model::new(false);
		model.up(0, 0);
		model.write(0, 0, 4, usize::MAX);
		let (mut reader, woken) = Woken::join(&model, vec![track::Range::groups(4..)]).await;
		assert_eq!(woken.settle(&mut reader).await, [4]);
		// Still read from the replaced route, so it stays subscribed.
		model.write(0, 0, 5, 1);
		let Poll::Ready(Ok(Some(held))) = reader.poll_recv_group(&woken.waiter) else {
			panic!("group 5 started");
		};

		model.up(0, 1);
		model.write(0, 1, 5, 1);
		for slot in 0..2 {
			let route = &model.identities[0].routes[slot].as_ref().unwrap().track;
			route.anchored();
			route.proven();
		}
		assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
		reader
			.update(track::Subscription::default().with_ranges([track::Range::groups(10..12)]))
			.unwrap();
		assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
		let route = |slot: usize| &model.identities[0].routes[slot].as_ref().unwrap().track;
		route(0).time_starts([(10, Some(12))]);
		assert_eq!(woken.settle(&mut reader).await, Vec::<u64>::new());
		assert_eq!(reader.resolved_range(0), None);

		route(1).time_starts([(10, Some(11))]);
		model.write(0, 1, 11, usize::MAX);
		assert_eq!(woken.settle(&mut reader).await, [11]);
		assert_eq!(reader.resolved_range(0).map(|resolved| resolved.start), Some(11));
		assert!(matches!(reader.poll_recv_group(&woken.waiter), Poll::Ready(Ok(None))));
		drop(held);
	});
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Target {
	Rust,
	Js,
}

#[derive(serde::Deserialize)]
struct Skip {
	target: Target,
	quest: String,
}

#[derive(serde::Deserialize)]
struct Regression {
	name: String,
	case: Case,
	#[serde(default)]
	skip: Vec<Skip>,
}

/// Replay the histories minimized by both property tests.
#[test]
fn regressions() {
	let cases: Vec<Regression> =
		serde_json::from_str(include_str!("../../../../vectors/resume-model/regressions.json")).unwrap();
	assert!(!cases.is_empty());
	for Regression { name, case, skip } in cases {
		if let Some(skip) = skip.iter().find(|s| matches!(s.target, Target::Rust)) {
			let passed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&case)))
				.is_ok_and(|result| result.is_ok());
			assert!(!passed, "{name} passed, remove skip for {}", skip.quest);
		} else if let Err(err) = run(&case) {
			panic!("{name}: {err}");
		}
	}
}
