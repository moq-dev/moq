//! Stale-copy recovery: when a copy's too-old (`OLD`) verdict may end a reader's group.
//!
//! One reader takes group 0 off route 0 and follows it onto route 1. Every step replays its
//! history on the real tracks, fills, route table and group reader; the model only plays the
//! publishers and says what a direct request upstream would have answered.
//!
//! Every order of these is searched: a route's superseding group and its age (each route keeps
//! its own clock), the switch, the live feed delivering the group whole, partway or twice,
//! another viewer's fill of the group or of only its head, a lost stream, a reset or `OLD` drop
//! judged under any budget the route asked, the publisher's own max age, and each answer to a
//! request of the reader's. The reader polls after every event, but a switch, or a live copy
//! lacking its head, may reach it together with the next one.
//!
//! Two budgets cover a verdict no wider than the reader and one narrower.
//!
//! Nothing reads the budgets a route asked before it judges a group, so a verdict carries them:
//! the budget it was judged under and at most one other. The code keeps only the narrowest, so
//! a third budget repeats one of those pairs.
//!
//! Left out: ranges and caps (see `track::settles`), legacy drops, evictions, fetches without a
//! reader, more than two routes, and a route returning.

use super::*;
use crate::model::cache;
use klaw::{Disabled, Explore, Machine};
use std::cell::RefCell;
use std::collections::HashMap;
use std::result::Result;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A reader's, or a live join's, budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Budget {
	Narrow,
	Wide,
}

const BUDGETS: [Budget; 2] = [Budget::Narrow, Budget::Wide];

impl Budget {
	fn duration(self) -> Duration {
		match self {
			Self::Narrow => Duration::ZERO,
			Self::Wide => Duration::from_millis(100),
		}
	}
}

/// The publisher's own max age, wider than any reader.
const MAX_AGE: Duration = HOUR;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
	/// The reader polls until it parks or ends, as it does after every event but one that
	/// [races](Self::races).
	Read,
	/// A newer group lands on the route, and this long passes since.
	Age(usize, Budget),
	/// Route 1 serves.
	Switch,
	/// The route's live feed delivers the group, or its frames from the reader's on.
	Land { route: usize, whole: bool },
	/// Another viewer of route 1 fills the group, or the head its live copy lacks, under no budget
	/// or, as a lite-07 session recovers one, under its own.
	Fill(Option<Budget>),
	/// The stream being read is lost: preempted, or its session's credit ran out.
	Lose,
	/// The route's live feed gives the group up as too old under `by`, having asked `other` too:
	/// with a reset alone, or named in a drop.
	Old {
		route: usize,
		by: Budget,
		other: Option<Budget>,
		drop: bool,
	},
	/// The recovery being read is reset as too old under its own budget.
	Spend,
	/// The publisher's max age ends a filled copy.
	Expire(usize),
	/// The route answers the reader's request.
	Answer(usize, Answer),
	/// The copy being read ends whole.
	Finish,
}

impl Op {
	/// Whether the next event may reach the reader along with this one: a new route, or a live
	/// copy lacking the head a viewer then fills.
	fn races(self) -> bool {
		matches!(self, Self::Switch | Self::Land { whole: false, .. })
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Answer {
	/// With the group from the frame asked.
	Group,
	/// With a stream that ran out of delivery time before the reader took it, worth asking again.
	Lost,
	/// With the publisher's max age.
	Old,
}

/// A rule broken on purpose, by recording what the broken code would have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Fault {
	None,
	/// Every verdict settles every reader.
	Stand,
	/// No verdict settles any but the narrowest reader.
	Ask,
	/// A reset is judged under the budget asked last, not the narrowest.
	Current,
	/// A live delivery passes for a fill's.
	LiveAsFill,
	/// A fill's delivery passes for a live one.
	FillAsLive,
}

/// What delivers a copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Source {
	Live,
	/// A fill under no budget.
	Fill,
	/// A fill on a subscription of its own, under this budget.
	Recovery(Budget),
}

/// How a copy stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum End {
	Open,
	Lost,
	/// Too old for a reader no wider than this.
	Old(Budget),
	/// Past the publisher's max age.
	Expired,
}

/// How the reader's group ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Ended {
	Whole,
	Old,
	Failed,
}

/// What the publishers did and the reader saw, which decides everything after it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Seen {
	/// The reader has not polled since the last event.
	due: bool,
	/// Since each route's newer group landed: `None` until one does.
	age: [Option<Budget>; 2],
	/// Each route's publisher aged the group out for everyone.
	expired: [bool; 2],
	/// The narrowest budget each route recorded, and the one its live drop named.
	recorded: [Option<Budget>; 2],
	named: [Option<Budget>; 2],
	/// How often each route's live feed delivered, or gave up unseen, the group.
	landed: [u8; 2],
	filled: bool,
	/// How many frames the head a reader lent route 1, which no copy there took yet, falls short
	/// of the one it takes next.
	lent: Option<u64>,
	/// The route serving, and whether the reader has followed it.
	serving: usize,
	synced: usize,
	/// Each copy: its route, what delivers it, whether it lacks its head, whether it
	/// holds a frame the reader has not read, and how it stopped.
	copies: Vec<(usize, Source, bool, bool, End)>,
	/// The copy the reader reads, and whether that one starts past the frame it takes next.
	reading: usize,
	headless: bool,
	/// The reader's requests of each route, and whether one is unanswered.
	asked: [u8; 2],
	pending: [bool; 2],
	ended: Option<Ended>,
	saw: Saw,
}

/// Witnesses of the last event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Saw {
	/// Read the group whole after asking for it.
	recovered: bool,
	/// Failed once the serving route lost both answers.
	spent: bool,
	/// Asked past a reset, or a drop, on the route the group was handed out from.
	past_reset: bool,
	past_drop: bool,
	/// Asked past route 1's own verdict on the live copy the reader moved to.
	past_replacement: bool,
	/// Asked past a verdict on the live rest of a group whose head a fill supplied.
	past_filled_head: bool,
	/// Asked route 1 past its live drop after reading a fill from route 0.
	past_next_route: bool,
	/// Asked past a verdict on a live copy delivered again.
	past_redelivery: bool,
	/// Asked past the verdict on another viewer's narrower recovery.
	past_recovery: bool,
	/// Ended by the publisher's verdict on a filled copy, unasked.
	expired_fill: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Stale {
	reader: Budget,
	/// The first frame route 0's live copy holds: past 0, the reader asks for the head at once.
	first: u64,
	fault: Fault,
	events: Vec<Op>,
	seen: Seen,
	broken: Option<&'static str>,
}

/// How many threads replay a wide reader's search. klaw's own want 128 states a level each
/// (kixel-ai/klaw#88), which suits steps far cheaper than these. `.config/nextest.toml` reserves
/// as many.
const THREADS: usize = 4;

type Replayed = Result<(Seen, Option<&'static str>), Disabled>;

thread_local! {
	/// The states the search has queued, whose steps are yet to be replayed: a level of it at most.
	static QUEUED: RefCell<Vec<Stale>> = const { RefCell::new(Vec::new()) };
	/// The histories one step past those, replayed before the search takes them.
	static AHEAD: RefCell<HashMap<Vec<Op>, Replayed>> = RefCell::default();
}

fn replay(reader: Budget, first: u64, fault: Fault, events: &[Op]) -> Replayed {
	kio::clock::sim::run_seeded(0, async { World::new(reader, first, fault).run(events) })
}

impl Stale {
	fn new(reader: Budget, first: u64, fault: Fault) -> Self {
		let mut stale = Self {
			reader,
			first,
			fault,
			events: Vec::new(),
			seen: Seen::default(),
			broken: None,
		};
		stale.replay().unwrap();
		stale
	}

	fn replay(&mut self) -> Result<(), Disabled> {
		let ahead = AHEAD.with_borrow_mut(|ahead| ahead.remove(&self.events));
		let (seen, broken) = match ahead {
			Some(replayed) => replayed?,
			None => replay(self.reader, self.first, self.fault, &self.events)?,
		};
		(self.seen, self.broken) = (seen, broken);
		Ok(())
	}

	/// The other searches are short.
	fn threaded(&self) -> bool {
		self.reader == Budget::Wide && self.fault == Fault::None
	}

	/// Replay every step out of the states queued on [`THREADS`], for [`replay`](Self::replay) to
	/// take.
	fn replay_queued() {
		let mut histories = Vec::new();
		let mut steps = Vec::new();
		for state in QUEUED.take() {
			state.enabled(&mut steps);
			histories.extend(steps.drain(..).map(|step| {
				let mut next = state.clone();
				next.events.push(step);
				next
			}));
		}
		let next = AtomicUsize::new(0);
		let work = || {
			std::iter::from_fn(|| histories.get(next.fetch_add(1, Ordering::Relaxed)))
				.map(|state| {
					let replayed = replay(state.reader, state.first, state.fault, &state.events);
					(state.events.clone(), replayed)
				})
				.collect::<Vec<_>>()
		};
		std::thread::scope(|scope| {
			let others: Vec<_> = (1..THREADS).map(|_| scope.spawn(work)).collect();
			AHEAD.with_borrow_mut(|ahead| {
				ahead.extend(work());
				for other in others {
					ahead.extend(other.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
				}
			});
		});
	}
}

/// One route's copy of the track, on a clock of its own.
struct Route {
	track: track::Producer,
	pool: cache::Pool,
	requests: track::Requests,
	pending: Option<track::GroupFill>,
}

impl Route {
	fn new() -> Self {
		let broadcast = Arc::new(broadcast::Info::default());
		let pool = broadcast.pool.clone();
		let track = track::Producer::new(broadcast, "video", crate::track::Info::timed());
		track.received();
		// As a lite-07 session does, whose drops name the budget they were judged under.
		track.proven();
		Self {
			requests: track.requests(),
			track,
			pool,
			pending: None,
		}
	}

	/// The request a reader has of this route, if any.
	fn request(&self) -> Option<track::GroupFill> {
		match self.requests.poll_requested_fill_group(&kio::Waiter::noop()) {
			Poll::Ready(request) => Some(request.unwrap()),
			Poll::Pending => None,
		}
	}
}

struct Copy {
	route: usize,
	source: Source,
	/// The first frame it holds, and one past its last.
	start: u64,
	next: u64,
	handle: group::Handle,
	/// Until it finished.
	group: Option<group::Producer>,
	end: End,
}

impl Copy {
	fn write_to(&mut self, index: u64) {
		while self.next <= index {
			let payload = vec![self.next as u8];
			self.group
				.as_mut()
				.unwrap()
				.write_frame(Frame::new(ts(self.next), payload))
				.unwrap();
			self.next += 1;
		}
	}

	fn abort(&mut self, err: StreamError, end: End) {
		self.handle.abort(Error::Stream(err)).unwrap();
		self.end = end;
	}
}

struct World {
	budget: Budget,
	fault: Fault,
	routes: Producer,
	route: [Route; 2],
	copies: Vec<Copy>,
	// The subscription and the other viewer's fetch, held as their owners would.
	_sub: track::Subscriber,
	_viewers: Vec<kio::Pending<track::Fetching>>,
	_newer: Vec<group::Producer>,
	reading: group::Consumer,
	/// The next frame the reader takes.
	index: u64,
	seen: Seen,
	broken: Option<&'static str>,
}

impl World {
	/// Route 0's live feed delivered the frame at `first`, which the reader took if it was the head.
	fn new(budget: Budget, first: u64, fault: Fault) -> Self {
		let routes = Producer::new();
		let logical = logical(&routes);
		let route = [Route::new(), Route::new()];
		routes.serve(route[0].track.consume());
		let mut sub = subscribe(&logical, budget.duration());
		let mut world = {
			let info = group::Info { start: 0 };
			let track::Received::Group(group) = route[0].track.create_group_at(info, first, 0..0).unwrap() else {
				unreachable!("nothing else holds the group");
			};
			let mut copy = Copy {
				route: 0,
				source: Source::Live,
				start: first,
				next: first,
				handle: group.handle(),
				group: Some(group),
				end: End::Open,
			};
			copy.write_to(first);
			Self {
				budget,
				fault,
				routes,
				route,
				copies: vec![copy],
				reading: recv(&mut sub),
				_sub: sub,
				_viewers: Vec::new(),
				_newer: Vec::new(),
				index: 0,
				seen: Seen {
					landed: [1, 0],
					..Seen::default()
				},
				broken: None,
			}
		};
		world.read();
		world
	}

	fn run(mut self, events: &[Op]) -> Replayed {
		for &event in events {
			self.seen.saw = Saw::default();
			self.apply(event)?;
			self.seen.due = event.races();
			if !self.seen.due {
				self.read();
			}
			if event == Op::Finish && self.seen.ended != Some(Ended::Whole) {
				self.broken = Some("WholeGroupIsRead");
			}
		}
		self.observe();
		Ok((self.seen, self.broken))
	}

	fn observe(&mut self) {
		let index = self.index;
		self.seen.copies = (self.copies.iter())
			.map(|copy| (copy.route, copy.source, copy.start > 0, copy.next > index, copy.end))
			.collect();
		self.seen.headless = self.copies[self.seen.reading].start > index;
		self.seen.lent = (self.route[1].track.consume().lent_frames(0)).map(|frames| index.saturating_sub(frames));
		self.seen.pending = self.route.each_ref().map(|route| route.pending.is_some());
	}

	/// Whether a direct request of `route` under `budget` is answered too old.
	fn stale(&self, route: usize, budget: Budget) -> bool {
		self.seen.age[route].is_some_and(|age| age >= budget)
	}

	fn apply(&mut self, event: Op) -> Result<(), Disabled> {
		match event {
			// Every event ends in a poll.
			Op::Read => {}
			Op::Age(at, age) => self.outlive(at, age),
			Op::Switch => {
				self.routes.serve(self.route[1].track.consume());
				self.seen.serving = 1;
			}
			Op::Land { route, whole } => {
				let start = if whole { 0 } else { self.index };
				let info = group::Info { start: 0 };
				let track::Received::Group(group) = self.route[route].track.create_group_at(info, start, 0..0).unwrap()
				else {
					return Err(Disabled);
				};
				if self.fault == Fault::LiveAsFill {
					group.mark_filled(Duration::MAX);
				}
				self.push(route, Source::Live, start, group);
				self.seen.landed[route] += 1;
				self.seen.named[route] = None;
			}
			Op::Fill(budget) => {
				let mut fetch = self.route[1].track.consume().fetch_group(0, None);
				let whole = kio::Task::poll(&mut *fetch, &kio::Waiter::noop()).is_ready();
				assert!(!whole, "a copy the model takes for headless is whole");
				self._viewers.push(fetch);
				let request = self.route[1].request().ok_or(Disabled)?;
				let source = budget.map_or(Source::Fill, Source::Recovery);
				let (group, _held) = self.answer(1, request, source)?;
				self.push(1, source, 0, group);
				self.seen.filled = true;
			}
			Op::Lose => {
				self.copies[self.seen.reading].abort(StreamError::DeliveryTimeout, End::Lost);
			}
			Op::Old { route, by, other, drop } => self.give_up(route, by, other, drop),
			Op::Spend => {
				let copy = &self.copies[self.seen.reading];
				let Source::Recovery(by) = copy.source else {
					return Err(Disabled);
				};
				self.outlive(copy.route, by);
				self.copies[self.seen.reading].abort(StreamError::Old, End::Old(by));
			}
			Op::Expire(at) => {
				self.outlive(self.copies[at].route, Budget::Narrow);
				self.copies[at].abort(StreamError::Old, End::Expired);
				self.seen.expired[self.copies[at].route] = true;
			}
			Op::Answer(at, answer) => {
				let request = self.route[at].pending.take().ok_or(Disabled)?;
				if answer == Answer::Old {
					self.outlive(at, Budget::Narrow);
					self.seen.expired[at] = true;
					request.reject_old(MAX_AGE);
					return Ok(());
				}
				let start = request.frame_start();
				// Route 1 recovers a group as a lite-07 session does, under the reader's budget.
				let source = match at {
					0 => Source::Fill,
					_ => Source::Recovery(self.budget),
				};
				let (group, _held) = self.answer(at, request, source)?;
				self.push(at, source, start, group);
				let copy = self.copies.last_mut().unwrap();
				match answer {
					Answer::Lost => copy.abort(StreamError::DeliveryTimeout, End::Lost),
					Answer::Group | Answer::Old => {}
				}
			}
			Op::Finish => {
				let copy = &mut self.copies[self.seen.reading];
				copy.write_to(self.index);
				copy.group.take().unwrap().finish_at(copy.next).unwrap();
			}
		}
		Ok(())
	}

	/// The group that answers `request` from `source`, and the request a session holds until a
	/// recovery's frames land.
	fn answer(
		&self,
		at: usize,
		request: track::GroupFill,
		source: Source,
	) -> Result<(group::Producer, Option<track::GroupFill>), Disabled> {
		let start = request.frame_start();
		let info = group::Info { start: 0 };
		let received = match (self.fault, source) {
			(Fault::FillAsLive, _) => self.route[at].track.create_group_at(info, start, 0..0),
			(_, Source::Recovery(budget)) => self.route[at].track.fill_group_at(info, start, budget.duration()),
			_ => return Ok((request.accept(None).unwrap().ok_or(Disabled)?, None)),
		};
		match received.unwrap() {
			track::Received::Group(group) => Ok((group, Some(request))),
			track::Received::Held(_) => Err(Disabled),
		}
	}

	/// A copy holding every frame through the one the reader takes next.
	fn push(&mut self, route: usize, source: Source, start: u64, group: group::Producer) {
		let mut copy = Copy {
			route,
			source,
			// It may take the head the reader lent the route as it subscribed.
			start: group.consume().first_frame(),
			next: start,
			handle: group.handle(),
			group: Some(group),
			end: End::Open,
		};
		copy.write_to(self.index);
		self.copies.push(copy);
	}

	/// The group is this long past a newer one, if it was not already.
	fn outlive(&mut self, at: usize, age: Budget) {
		if self.seen.age[at].is_none() {
			let newer = self.route[at].track.create_empty(group::Info { start: 100 });
			self._newer.push(newer.unwrap());
			self.seen.age[at] = Some(Budget::Narrow);
		}
		if self.seen.age[at] < Some(age) {
			self.route[at].pool.step(age.duration());
			self.seen.age[at] = Some(age);
		}
	}

	/// The live feed judges the group under `by`.
	fn give_up(&mut self, at: usize, by: Budget, other: Option<Budget>, drop: bool) {
		self.outlive(at, by);
		let track = &self.route[at].track;
		let narrowest = other.map_or(by, |other| other.min(by));
		let narrowest = self.seen.recorded[at].map_or(narrowest, |recorded| recorded.min(narrowest));
		self.seen.recorded[at] = Some(narrowest);
		let named = match self.fault {
			Fault::Stand => {
				track.judge_under(Duration::MAX);
				Duration::MAX
			}
			Fault::Ask => {
				track.judge_under(Duration::ZERO);
				Duration::ZERO
			}
			Fault::Current => {
				track.judge_under(other.unwrap_or(by).duration());
				by.duration()
			}
			_ => {
				track.judge_under(by.duration());
				if let Some(other) = other {
					track.judge_under(other.duration());
				}
				by.duration()
			}
		};
		let settles = if drop { by } else { narrowest };
		match self.live(at) {
			Some(copy) => self.copies[copy].abort(StreamError::Old, End::Old(settles)),
			None => self.seen.landed[at] += 1,
		}
		if drop {
			self.route[at].track.give_up(0..1, track::Hole::stale(named));
			self.seen.named[at] = Some(by);
		}
	}

	/// The route's live copy still being delivered.
	fn live(&self, route: usize) -> Option<usize> {
		(self.copies.iter())
			.position(|copy| copy.route == route && copy.source == Source::Live && copy.end == End::Open)
	}

	fn read(&mut self) {
		let serving = self.seen.serving;
		let result = loop {
			// Nothing drives these pools, so only a fresh task looks at the clock again.
			match self.reading.poll_read_frame(&fresh()) {
				Poll::Ready(Ok(Some(frame))) => {
					assert_eq!(frame.payload.as_ref(), [self.index as u8], "a frame out of order");
					self.index += 1;
				}
				Poll::Ready(Ok(None)) => break Some(Ended::Whole),
				Poll::Ready(Err(Error::Stream(StreamError::Old))) => break Some(Ended::Old),
				Poll::Ready(Err(_)) => break Some(Ended::Failed),
				Poll::Pending => break None,
			}
		};
		self.seen.synced = serving;
		if let Some(at) = (self.copies.iter()).position(|copy| copy.handle.is_read_by(&self.reading)) {
			// A copy not judged lends its head to the one that goes on.
			let left = std::mem::replace(&mut self.seen.reading, at);
			if left != at && matches!(self.copies[left].end, End::Open | End::Lost) && self.copies[left].start == 0 {
				self.copies[at].start = 0;
			}
		}
		self.seen.ended = result;
		// The route the reader left is gone, so its copies never take it back.
		if self.copies[self.seen.reading].route == 1 {
			for copy in &mut self.copies {
				if copy.route == 0 && copy.end == End::Open {
					copy.abort(StreamError::Cancel, End::Lost);
				}
			}
		}
		let copy = &self.copies[self.seen.reading];
		let (route, source, end) = (copy.route, copy.source, copy.end);
		let live = source == Source::Live;

		for at in 0..2 {
			let Some(request) = self.route[at].request() else {
				continue;
			};
			assert_eq!(
				(request.key(), request.frame_start()),
				(0, self.index),
				"asked for other frames"
			);
			self.route[at].pending = Some(request);
			self.seen.asked[at] += 1;
			if at != serving || self.seen.asked[at] > 2 {
				self.broken = Some("BoundedRequests");
			}
			// A verdict on the copy read, or the one the route's drop names, that covers the
			// reader is also the answer to its request.
			let own = match end {
				End::Old(budget) if route == at => Some(budget),
				// The publisher's own, though a reset does not tell it from a recovery's budget.
				End::Expired if route == at => Some(match source {
					Source::Recovery(budget) => budget,
					_ => Budget::Wide,
				}),
				_ => None,
			};
			if [own, self.seen.named[at]]
				.into_iter()
				.flatten()
				.any(|budget| self.budget <= budget)
			{
				self.broken = Some("AsksOnlyWhenWider");
			}
			let old = own.is_some() && live;
			let filled_head =
				copy.start > 0 && (self.copies.iter()).any(|other| other.route == at && other.source != Source::Live);
			let saw = &mut self.seen.saw;
			saw.past_reset |= old && at == 0 && self.seen.named[at].is_none();
			saw.past_drop |= old && at == 0 && self.seen.named[at].is_some();
			saw.past_replacement |= old && at == 1;
			saw.past_filled_head |= old && filled_head;
			saw.past_next_route |= at == 1 && route == 0 && !live && self.seen.named[1].is_some();
			saw.past_recovery |= own.is_some() && !live;
			saw.past_redelivery |= old && self.seen.landed[at] == 2;
		}

		self.seen.saw.recovered = result == Some(Ended::Whole) && self.seen.asked[serving] > 0;
		self.seen.saw.spent = result == Some(Ended::Failed) && self.seen.asked[serving] == 2;

		// A group ends too old only where the reader's own request would: past its budget, or the
		// publisher's max age, on the route it read or the one serving. A route that failed the
		// reader's requests twice is not asked again, so its last verdict stands.
		if result == Some(Ended::Old) {
			let answered = [route, serving]
				.into_iter()
				.any(|at| self.stale(at, self.budget) || self.seen.expired[at]);
			if !answered && self.seen.asked[serving] < 2 {
				self.broken = Some("AnswersAsUpstream");
			}
			self.seen.saw.expired_fill |= !live && end == End::Expired;
		}
		// A read whose copy will deliver no more waits only on a request, or on the serving
		// feed's word on a group it has yet to deliver or drop.
		let owed = self.route[serving].pending.is_some() || self.seen.landed[serving] == 0;
		if result.is_none() && end != End::Open && !owed {
			self.broken = Some("NoStrandedRead");
		}
	}
}

impl Machine for Stale {
	type Event = Op;
	type Output = ();

	fn step(&mut self, event: Op, _: &mut Vec<()>) -> Result<(), Disabled> {
		let mut next = self.clone();
		next.events.push(event);
		next.replay()?;
		*self = next;
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		// The search checks each new state once, as it queues it.
		if self.threaded() {
			QUEUED.with_borrow_mut(|queued| queued.push(self.clone()));
		}
		self.broken.map_or(Ok(()), Err)
	}
}

impl Stale {
	fn enabled(&self, out: &mut Vec<Op>) {
		let seen = &self.seen;
		if seen.ended.is_some() {
			return;
		}
		if seen.due {
			out.push(Op::Read);
			// Only a reader that began with the head races a switch: without it, how the race went
			// changes which head it lends on, which the key does not hold.
			if self.first > 0 && self.events.last() == Some(&Op::Switch) {
				return;
			}
		}
		if seen.serving == 0 {
			out.push(Op::Switch);
		}
		let at = seen.copies[seen.reading].0;
		// The reader sees nothing of route 1 before it serves, so what happens there first is no
		// different after the switch, nor anything of route 0 once it reads from route 1.
		for route in at..=seen.serving {
			// A replaced route is asked nothing more: only the copy read off it matters.
			if route != seen.serving && seen.copies[seen.reading].4 != End::Open {
				continue;
			}
			let replaced = route != seen.serving;
			// Age alone ends only a reader it outlasts; a verdict brings its own.
			if seen.age[route] < Some(self.reader) {
				out.push(Op::Age(route, self.reader));
			}
			// Delivered again only while the reader's request is out, as a feed asked again does.
			let live = (seen.copies.iter()).any(|copy| (copy.0, copy.1, copy.4) == (route, Source::Live, End::Open));
			let owed = seen.landed[route] == 0 || (seen.landed[route] == 1 && seen.pending[route]);
			if !live && owed && !replaced && !seen.expired[route] {
				out.push(Op::Land { route, whole: true });
				if route == 1 {
					out.push(Op::Land { route, whole: false });
				}
			}
			// A drop may name a group the feed never delivered.
			for drop in [false, true] {
				if !live && (!drop || replaced || seen.named[route].is_some()) {
					continue;
				}
				for by in BUDGETS {
					let others = BUDGETS.into_iter().filter(|other| !drop && *other != by);
					let others = std::iter::once(None).chain(others.map(Some));
					out.extend(others.map(|other| Op::Old { route, by, other, drop }));
				}
			}
			if seen.pending[route] && !replaced {
				if !seen.expired[route] {
					out.extend([Answer::Group, Answer::Lost].map(|answer| Op::Answer(route, answer)));
				}
				out.push(Op::Answer(route, Answer::Old));
			}
		}
		// Route 1 holds nothing of the group, or lacks its head.
		let whole = (seen.copies.iter()).any(|copy| copy.0 == 1 && !copy.2 && copy.4 == End::Open);
		if seen.serving == 1 && !seen.filled && !whole && !seen.pending[1] && !seen.expired[1] {
			out.extend([Op::Fill(None), Op::Fill(Some(Budget::Narrow))]);
		}
		let (_, source, _, _, end) = seen.copies[seen.reading];
		if end == End::Open {
			out.push(Op::Lose);
			if let Source::Recovery(_) = source {
				out.push(Op::Spend);
			}
			if source != Source::Live {
				out.push(Op::Expire(seen.reading));
			}
			if !seen.due && !seen.headless {
				out.push(Op::Finish);
			}
		}
	}
}

impl Explore for Stale {
	fn events(&self, out: &mut Vec<Op>) {
		self.enabled(out);
		// Nothing is left ahead once the search reaches its next level.
		if self.threaded() && !out.is_empty() && AHEAD.with_borrow(HashMap::is_empty) {
			Self::replay_queued();
		}
	}

	/// A read may wait for good on a publisher that says nothing more.
	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

/// What still decides a history's future: histories sharing it go on alike.
fn key(stale: &Stale) -> (Seen, Option<&'static str>) {
	let mut seen = stale.seen.clone();
	let read = seen.copies[seen.reading];
	if seen.ended.is_some() {
		let end = Seen {
			ended: seen.ended,
			saw: seen.saw,
			..Seen::default()
		};
		return (end, stale.broken);
	}
	// A stopped copy matters only to the reader on it.
	let reading = seen.reading;
	let mut at = 0..;
	seen.copies
		.retain(|copy| at.next() == Some(reading) || copy.4 == End::Open);
	seen.copies.sort();
	seen.reading = seen.copies.iter().position(|copy| *copy == read).unwrap();
	// Nor does route 0 once the reader left it.
	if read.0 == 1 {
		seen.age[0] = None;
		seen.expired[0] = false;
		seen.recorded[0] = None;
		seen.named[0] = None;
		seen.landed[0] = 0;
		seen.asked[0] = 0;
		seen.pending[0] = false;
	}
	// A verdict under the widest budget leaves the narrowest as it was.
	for recorded in &mut seen.recorded {
		recorded.take_if(|budget| *budget == Budget::Wide);
	}
	if seen.serving == 1 {
		seen.landed[0] = 0;
		seen.asked[0] = 0;
	}
	(seen, stale.broken)
}

/// Something a search must reach, and whether a state has.
type Goal = (&'static str, fn(&Stale) -> bool);

/// Ticks each goal off as states are keyed: klaw's `cover` replays most histories a second time
/// for traces nothing here reads.
fn search(reader: Budget, first: u64) {
	let mut goals: Vec<Goal> = vec![
		("recovered whole", |m| m.seen.saw.recovered),
		("lost both answers", |m| m.seen.saw.spent),
		("the publisher's verdict on a fill stands", |m| m.seen.saw.expired_fill),
	];
	match reader {
		// No budget is narrower, so no verdict is ever asked past.
		Budget::Narrow => goals.push(("its own budget ran out", |m| m.seen.ended == Some(Ended::Old))),
		Budget::Wide => goals.extend::<[Goal; 7]>([
			("asked past a reset", |m| m.seen.saw.past_reset),
			("asked past a drop", |m| m.seen.saw.past_drop),
			("asked past a live replacement's verdict", |m| {
				m.seen.saw.past_replacement
			}),
			("a filled head", |m| m.seen.saw.past_filled_head),
			// The search whose reader races the switch reaches it.
			("a fill from the route before", |m| {
				m.first > 0 || m.seen.saw.past_next_route
			}),
			("asked past a narrower recovery", |m| m.seen.saw.past_recovery),
			("a live redelivery", |m| m.seen.saw.past_redelivery),
		]),
	}
	let unmet = RefCell::new(goals);
	let stats = klaw::checker(Stale::new(reader, first, Fault::None))
		.canonical(|stale: &Stale| {
			unmet.borrow_mut().retain(|(_, met)| !met(stale));
			key(stale)
		})
		.check()
		.unwrap_or_else(|err| panic!("{err}"));
	eprintln!("{stats:?}");
	let unmet: Vec<_> = unmet.into_inner().into_iter().map(|(name, _)| name).collect();
	assert!(unmet.is_empty(), "never reached {unmet:?}");
}

#[test]
#[cfg_attr(miri, ignore = "replays recovery histories")]
fn a_narrow_reader_ends_as_its_upstream_would() {
	search(Budget::Narrow, 0);
}

#[test]
#[cfg_attr(miri, ignore = "replays recovery histories")]
fn a_wide_reader_ends_as_its_upstream_would() {
	search(Budget::Wide, 0);
}

/// Its route's live feed joined mid-group, so a fill brings the head and the feed the rest.
#[test]
#[cfg_attr(miri, ignore = "replays recovery histories")]
fn a_wide_reader_missing_the_head_ends_as_its_upstream_would() {
	search(Budget::Wide, 1);
}

/// Each rule catches the fault it is there for.
#[test]
#[cfg_attr(miri, ignore = "replays recovery histories")]
fn every_fault_breaks_its_rule() {
	for (fault, reader, rule) in [
		(Fault::Stand, Budget::Wide, "AnswersAsUpstream"),
		(Fault::Ask, Budget::Wide, "AsksOnlyWhenWider"),
		(Fault::Current, Budget::Wide, "AnswersAsUpstream"),
		(Fault::LiveAsFill, Budget::Wide, "AnswersAsUpstream"),
		(Fault::FillAsLive, Budget::Wide, "AnswersAsUpstream"),
	] {
		let broken = klaw::checker(Stale::new(reader, 0, fault)).canonical(key).check();
		assert_eq!(broken.unwrap_err().rule(), Some(rule), "{fault:?}");
	}
}
