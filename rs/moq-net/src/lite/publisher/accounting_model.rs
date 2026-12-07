//! Lite-07 subscription accounting checked exhaustively with [`kla`].
//!
//! A state is the history of what a publisher's track, its subscriber, and the transport did
//! to one lite-07 subscription. Each step replays that history on a fresh track through the
//! real [`TrackRun`], resolving each SUBSCRIBE_UPDATE as the Subscribe Stream does, over a
//! session that withholds stream credit until granted, and adds one more event. A step whose
//! update the publisher refuses is disabled. The rules then read the wire the run wrote: the
//! Subscribe Stream's responses and every Group Stream's bytes, FIN, and reset.
//!
//! The draft's promise is that every group start in an asked range settles exactly once: a
//! Group Stream whose header the subscriber may read, or a SUBSCRIBE_DROP, SUBSCRIBE_SKIP, or
//! SUBSCRIBE_OLD naming it. A reset may lose the header (a plain RESET_STREAM, or one cut
//! before it), so the group must be named; a RESET_STREAM_AT keeping the header delivers it,
//! and naming it then is allowed, since the publisher cannot tell what the reset hid. Each
//! verdict is final, so no group is named while a stream of it may still be read, and none
//! gets a second stream. A SUBSCRIBE_OLD names a max age one of the live ranges had when the
//! step judged it. Once quiet, with credit granted and the open group finished, every
//! start each answered range owes is accounted for, every Group Stream has ended, and no
//! group still waits for credit: nothing is owed with no stream or verdict coming.
//!
//! Whole groups start a second apart, a jump starts three seconds on, and one group at a
//! time may stay open to be finished, skipped, or abandoned (aborted or dropped). Ranges reach back past every group
//! with a 1.5 s max age, join at the live edge with a 0.5 s max age, or start at 1 s, and an
//! update adds, retires, or retunes one: narrowing or widening a join's max age, or flipping
//! a range's priority and order.

use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};

use kla::{Disabled, Explore, Machine};

use super::*;
use crate::frame::Frame;
use crate::lite::test_transport::{Log, Sent, SinkSend, SinkSession};
use crate::{Timestamp, broadcast};

/// How far apart whole groups start, in milliseconds.
const STEP: u64 = 1000;
/// How far a jump starts past the latest group, leaving the groups before it stale.
const JUMP: u64 = 3000;
/// The most ranges live at once.
const RANGES: usize = 2;

/// The ranges an update adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Preset {
	/// A live join reaching back past every group, expiring them 1.5 s behind the edge.
	Back,
	/// A live join at the edge, expiring groups 0.5 s behind it, at a higher priority.
	Edge,
	/// From the group containing 1 s, with no max age.
	Time,
}

impl Preset {
	const ALL: [Self; 3] = [Self::Back, Self::Edge, Self::Time];

	fn range(self) -> lite::Range {
		match self {
			Self::Back => lite::Range {
				start: Some(lite::Anchor::Live {
					min: None,
					max: Some(Duration::from_millis(1500)),
				}),
				..lite::Range::OPEN
			},
			Self::Edge => lite::Range {
				start: Some(lite::Anchor::Live {
					min: Some(Duration::ZERO),
					max: Some(Duration::from_millis(500)),
				}),
				priority: 1,
				order: Order::Ascending,
				..lite::Range::OPEN
			},
			Self::Time => lite::Range {
				start: Some(lite::Anchor::Time(STEP)),
				order: Order::Ascending,
				..lite::Range::OPEN
			},
		}
	}
}

/// A retune of one live range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Tune {
	/// A join's max age down to 0.5 s.
	Narrow,
	/// A join's max age lifted.
	Widen,
	/// The range's priority and order flipped.
	Flip,
}

/// One thing the publisher, the subscriber, or the transport does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
	/// The publisher writes a whole group [`STEP`] past the latest.
	Write,
	/// The publisher writes a whole group [`JUMP`] past the latest.
	Jump,
	/// The publisher opens a group [`STEP`] past the latest, leaving it open.
	Open,
	/// The publisher finishes the open group.
	Finish,
	/// The publisher retracts the open group (`group::Producer::skip`).
	Skip,
	/// The publisher abandons the open group (`group::Producer::abort`).
	Abort,
	/// The open group's stream from upstream resets (`recv::Group::abort`), as a relay's copy's does.
	Reset,
	/// The publisher drops the open group's producer, which abandons it too.
	Drop,
	/// A SUBSCRIBE_UPDATE adding a range.
	Add(Preset),
	/// A SUBSCRIBE_UPDATE retiring the range with this Range ID.
	Retire(u64),
	/// A SUBSCRIBE_UPDATE retuning the range with this Range ID.
	Retune(u64, Tune),
	/// The peer grants stream credit for every stream waiting to open.
	Grant,
}

/// How the transport treats the subscription's streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Peer {
	/// Resets are plain RESET_STREAMs, which may lose what the stream already carried.
	plain: bool,
	/// The peer never acknowledges a FIN, so a finished group's stream waits on it.
	unacked: bool,
}

/// One Group Stream, as the trail recorded it.
#[derive(Clone, Debug, Default)]
struct GroupStream {
	bytes: Vec<u8>,
	finished: bool,
	/// The reset, with the offset whose prefix it still delivers.
	reset: Option<Option<u64>>,
	/// The reset's error.
	error: Option<StreamError>,
}

impl GroupStream {
	/// The group its header names, and the header's length, once written whole.
	fn header(&self) -> Option<(u64, u64)> {
		let mut buf = self.bytes.as_slice();
		let group = crate::coding::decode_buf(&mut buf, Version::Lite07, |r, v| {
			lite::DataType::decode(r, v)?;
			lite::Group::decode(r, v)
		})
		.ok()?;
		Some((group.key, (self.bytes.len() - buf.len()) as u64))
	}

	/// Whether the subscriber reads the header whatever the reset does.
	fn delivers(&self, header: u64) -> bool {
		match self.reset {
			None => true,
			Some(None) => false,
			Some(Some(offset)) => offset >= header,
		}
	}
}

/// What a replayed history wrote, and what the run still held.
#[derive(Clone, Debug, Default)]
struct Wire {
	/// The Subscribe Stream's responses, in order.
	responses: Vec<lite::SubscribeResponse>,
	/// How many of `responses` each step left, and the max ages the ranges live before or
	/// after it had.
	steps: Vec<(usize, BTreeSet<Duration>)>,
	/// Every Group Stream, in the order it opened.
	streams: Vec<GroupStream>,
	/// The group starts the publisher wrote.
	written: Vec<u64>,
	/// The live ranges, by Range ID.
	live: BTreeMap<u64, lite::Range>,
	/// A group still waits for stream credit.
	opening: bool,
	/// The run failed, ending the subscription.
	failed: bool,
	/// The run never parked.
	busy: bool,
}

/// The max ages `live`'s joins have.
fn max_ages(live: &BTreeMap<u64, lite::Range>) -> impl Iterator<Item = Duration> + '_ {
	live.values().filter_map(|range| match range.start {
		Some(lite::Anchor::Live { max, .. } | lite::Anchor::Joined { max, .. }) => max,
		_ => None,
	})
}

/// What one history left: the wire as its last step did, and once quiet after it.
struct Replayed {
	history: Wire,
	quiet: Wire,
}

/// Replay `ops` on a fresh track and subscription, or `None` if the publisher refuses an
/// update. Then the peer grants every stream credit and the open group finishes, quiet.
fn replay(ops: &[Op], peer: Peer) -> Option<Replayed> {
	kio::clock::sim::run_seeded(0, replay_in(ops, peer))
}

/// Serve until the run parks, yielding between steps as a session task does.
async fn settle(run: &mut TrackRun, writer: &mut Writer<crate::transport::boxed::SendStream, Version>, out: &mut Wire) {
	for _ in 0..10_000 {
		match run.poll_step(writer, &kio::Waiter::noop()) {
			Poll::Ready(Ok(ControlFlow::Continue(()))) => kio::clock::sim::yield_now().await,
			Poll::Ready(Ok(ControlFlow::Break(()))) | Poll::Pending => {
				let _ = writer.poll_flush(&kio::Waiter::noop());
				return;
			}
			Poll::Ready(Err(_)) => {
				out.failed = true;
				return;
			}
		}
	}
	out.busy = true;
}

async fn replay_in(ops: &[Op], peer: Peer) -> Option<Replayed> {
	let version = Version::Lite07;
	let track = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);

	let log = Log::default();
	let credit = kio::Producer::new(false);
	let mut session = SinkSession::new(log.clone()).with_open_uni_gate(credit.consume());
	if peer.plain {
		session = session.with_plain_reset();
	}
	if peer.unacked {
		session = session.with_unacked_fin();
	}
	let answers = Log::default();
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(answers.clone())),
		version,
	);

	let mut live: BTreeMap<u64, lite::Range> = BTreeMap::from([(0, Preset::Back.range())]);
	let asked: Vec<lite::Range> = live.values().copied().collect();
	let mut ranges = lite::LiveRanges::new(version, &asked);
	let bounds = Bounds::new(&asked, None);
	// As the Subscribe Stream starts a lite-07 subscription: each range steers by its own
	// policy, and the subscription as a whole by the top one.
	let whole = lite::Policy::top(asked.iter().map(lite::Range::policy));
	let steer = Steer {
		priority: whole.priority,
		order: whole.order,
		ranges: Arc::new((0..).zip(asked.iter().map(Steering::of)).collect()),
		inflight: Default::default(),
	};
	let steer_tx = kio::Producer::new(steer.clone());
	let ctx = Subscription {
		session: crate::driver::Transport::new(session),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer_tx.consume(),
		steer_seen: steer,
		version,
		stamp: Stamp::new(version, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};
	let mut run = TrackRun::new(ctx, track.subscribe(bounds.groups()), bounds, 0, steer_tx);

	let mut out = Wire::default();
	let mut latest: Option<u64> = None;
	let mut open: Option<group::Producer> = None;
	let next = |latest: Option<u64>, gap: u64| latest.map_or(0, |latest| latest + gap);
	let start = |time: u64| {
		track
			.append_group(Frame::new(Timestamp::from_millis(time).unwrap(), b"x".as_slice()))
			.unwrap()
	};
	let grant = |granted: bool| {
		let _ = credit.write().map(|mut credit| *credit = granted);
	};

	settle(&mut run, &mut writer, &mut out).await;
	for op in ops {
		let mut ages: BTreeSet<Duration> = max_ages(&live).collect();
		match *op {
			Op::Write | Op::Jump => {
				let time = next(latest, if *op == Op::Jump { JUMP } else { STEP });
				start(time).finish().ok()?;
				latest = Some(time);
				out.written.push(time);
			}
			Op::Open => {
				if open.is_some() {
					return None;
				}
				let time = next(latest, STEP);
				open = Some(start(time));
				latest = Some(time);
				out.written.push(time);
			}
			Op::Finish => {
				open.take()?.finish().ok()?;
			}
			Op::Skip => open.take()?.skip(),
			Op::Abort => open.take()?.abort(),
			Op::Reset => crate::recv::Group::new(open.take()?)
				.abort(Error::Stream(StreamError::Cancel))
				.ok()?,
			Op::Drop => drop(open.take()?),
			Op::Add(preset) => {
				if live.len() >= RANGES {
					return None;
				}
				live.insert(ranges.next(), preset.range());
				run.update(resolve(&mut ranges, vec![preset.range()], Vec::new(), Vec::new())?);
			}
			Op::Retire(id) => {
				live.remove(&id)?;
				run.update(resolve(&mut ranges, Vec::new(), vec![id], Vec::new())?);
			}
			Op::Retune(id, tune) => {
				let range = live.get_mut(&id)?;
				let retune = tune.apply(range)?;
				run.update(resolve(&mut ranges, Vec::new(), Vec::new(), vec![(id, retune)])?);
			}
			Op::Grant => {
				grant(true);
				settle(&mut run, &mut writer, &mut out).await;
				grant(false);
			}
		}
		settle(&mut run, &mut writer, &mut out).await;
		ages.extend(max_ages(&live));
		out.responses = responses(&answers);
		out.steps.push((out.responses.len(), ages));
	}
	let history = observe(&log, out.clone(), &live, &run);

	grant(true);
	if let Some(open) = open.take() {
		open.finish().ok()?;
	}
	settle(&mut run, &mut writer, &mut out).await;
	out.responses = responses(&answers);
	let quiet = observe(&log, out, &live, &run);
	Some(Replayed { history, quiet })
}

/// A SUBSCRIBE_UPDATE adding, retiring, and retuning ranges, resolved as the Subscribe
/// Stream resolves it against the live ranges.
fn resolve(
	ranges: &mut lite::LiveRanges,
	add: Vec<lite::Range>,
	remove: Vec<u64>,
	retune: Vec<(u64, lite::Retune)>,
) -> Option<LiveUpdate> {
	let update = lite::SubscribeUpdate {
		wanted_group: None,
		priority: 0,
		max_delay: None,
		ranges: lite::RangeEdit::Edit { remove, add, retune },
		order: Order::Descending,
	};
	<lite::SubscribeUpdate as Resolve<lite::Subscribe<'static>>>::resolve(update, ranges).ok()
}

impl Tune {
	/// Retune `range`, or `None` where this retune does not apply.
	fn apply(self, range: &mut lite::Range) -> Option<lite::Retune> {
		let max = match &mut range.start {
			Some(lite::Anchor::Live { max, .. }) => Some(max),
			_ => None,
		};
		match (self, max) {
			(Self::Narrow, Some(max)) => *max = Some(Duration::from_millis(500)),
			(Self::Widen, Some(max)) => *max = None,
			(Self::Flip, _) => {
				range.priority = 1 - range.priority;
				range.order = match range.order {
					Order::Ascending => Order::Descending,
					Order::Descending => Order::Ascending,
				};
			}
			_ => return None,
		}
		Some(lite::Retune {
			policy: range.policy(),
			max: max_ages(&BTreeMap::from([(0, *range)])).next(),
		})
	}
}

/// `out` with every Group Stream `log` recorded, the live ranges, and whether a group
/// still waits for stream credit.
fn observe(log: &Log, mut out: Wire, live: &BTreeMap<u64, lite::Range>, run: &TrackRun) -> Wire {
	let mut streams = BTreeMap::<usize, GroupStream>::new();
	for (id, sent) in log.trail() {
		let stream = streams.entry(id).or_default();
		match sent {
			Sent::Write(bytes) => stream.bytes.extend(bytes),
			Sent::Finish => stream.finished = true,
			Sent::Reset(code) => {
				stream.reset = Some(None);
				stream.error = Some(StreamError::from_code(code));
			}
			Sent::ResetAt { offset, code } => {
				stream.reset = Some(Some(offset));
				stream.error = Some(StreamError::from_code(code));
			}
		}
	}
	out.streams = streams.into_values().collect();
	out.live = live.clone();
	out.opening = run.opening.is_some();
	out
}

/// The Subscribe Stream's responses `answers` recorded.
fn responses(answers: &Log) -> Vec<lite::SubscribeResponse> {
	let writes = answers.writes.lock().unwrap().clone();
	let mut buf = writes.as_slice();
	let mut responses = Vec::new();
	while !buf.is_empty() {
		let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
		buf = &buf[size..];
		responses.push(msg);
	}
	responses
}

/// The groups a verdict names, with the max age a SUBSCRIBE_OLD names.
fn verdict(msg: &lite::SubscribeResponse) -> Option<(Range<u64>, Option<Duration>)> {
	match msg {
		lite::SubscribeResponse::Drop(drop) => Some((drop.groups.clone(), None)),
		lite::SubscribeResponse::Skip(skip) => Some((skip.groups.clone(), None)),
		lite::SubscribeResponse::Old(old) => Some((old.groups.clone(), Some(old.max_age))),
		_ => None,
	}
}

impl Wire {
	/// Whether a verdict names `key`.
	fn named(&self, key: u64) -> bool {
		self.responses
			.iter()
			.filter_map(verdict)
			.any(|(groups, _)| groups.contains(&key))
	}

	/// The rules every reachable state keeps.
	fn check(&self) -> Result<(), &'static str> {
		if self.failed {
			return Err("RunContinues");
		}
		if self.busy {
			return Err("RunParks");
		}
		let mut keys = BTreeSet::new();
		for stream in &self.streams {
			let Some((key, _)) = stream.header() else { continue };
			if !keys.insert(key) {
				return Err("OneStream");
			}
			if self.named(key) && stream.reset.is_none() {
				return Err("VerdictFinal");
			}
		}
		let mut from = 0;
		for (to, ages) in &self.steps {
			for msg in &self.responses[from..*to] {
				if let Some((_, Some(age))) = verdict(msg)
					&& !ages.contains(&age)
				{
					return Err("OldNamesItsAge");
				}
			}
			from = *to;
		}
		Ok(())
	}

	/// The rules a quiet state keeps, once credit is granted and the open group finished.
	fn check_quiet(&self) -> Result<(), &'static str> {
		self.check()?;
		if self.opening {
			return Err("CreditGranted");
		}
		if self
			.streams
			.iter()
			.any(|stream| !stream.finished && stream.reset.is_none())
		{
			return Err("StreamsEnd");
		}
		let mut started = BTreeMap::new();
		for msg in &self.responses {
			if let lite::SubscribeResponse::Start(start) = msg {
				started.insert(start.id, start.start);
			}
		}
		let delivered: BTreeSet<u64> = (self.streams.iter())
			.filter_map(|stream| stream.header().filter(|&(_, header)| stream.delivers(header)))
			.map(|(key, _)| key)
			.collect();
		let settled = |key: &u64| delivered.contains(key) || self.named(*key);
		for id in self.live.keys() {
			let from = match started.get(id) {
				Some(start) => *start,
				// A range still waiting for its start owes nothing yet, but a group left
				// unsettled would place it.
				None if self.written.iter().all(settled) => continue,
				None => return Err("RangeStarts"),
			};
			let Some(from) = from else { continue };
			if !self.written.iter().filter(|&&key| key >= from).all(settled) {
				return Err("Settled");
			}
		}
		Ok(())
	}
}

/// The history accepted so far, the deepest explored, the peer, and what its replay broke.
#[derive(Clone, Debug)]
struct Accounting {
	ops: Vec<Op>,
	depth: usize,
	peer: Peer,
	broken: Result<(), &'static str>,
}

impl PartialEq for Accounting {
	fn eq(&self, other: &Self) -> bool {
		(&self.ops, self.depth, self.peer) == (&other.ops, other.depth, other.peer)
	}
}

impl Eq for Accounting {}

impl std::hash::Hash for Accounting {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		(&self.ops, self.depth, self.peer).hash(state);
	}
}

impl Accounting {
	fn new(depth: usize, peer: Peer) -> Self {
		Self {
			ops: Vec::new(),
			depth,
			peer,
			broken: Self::judge(&[], peer).expect("the empty history replays"),
		}
	}

	/// Replay `ops`, returning the first rule its history or its quiet state breaks, or `None`
	/// if the publisher refuses it.
	fn judge(ops: &[Op], peer: Peer) -> Option<Result<(), &'static str>> {
		let replayed = replay(ops, peer)?;
		Some(replayed.history.check().and_then(|()| replayed.quiet.check_quiet()))
	}
}

impl Machine for Accounting {
	type Event = Op;
	type Output = ();

	fn step(&mut self, op: Op, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.ops.push(op);
		match Self::judge(&self.ops, self.peer) {
			Some(broken) => {
				self.broken = broken;
				Ok(())
			}
			None => {
				self.ops.pop();
				Err(Disabled)
			}
		}
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.broken
	}
}

impl Explore for Accounting {
	/// Only the depth bound ends a history: every shorter one has an event left to take.
	fn quiet(&self) -> Result<(), &'static str> {
		if self.ops.len() >= self.depth {
			Ok(())
		} else {
			Err("Deadlock")
		}
	}

	fn events(&self, out: &mut Vec<Op>) {
		if self.ops.len() >= self.depth {
			return;
		}
		out.extend([
			Op::Write,
			Op::Jump,
			Op::Open,
			Op::Finish,
			Op::Skip,
			Op::Abort,
			Op::Reset,
			Op::Grant,
		]);
		out.extend(Preset::ALL.map(Op::Add));
		let mut next = 1;
		let mut live = vec![0];
		for op in &self.ops {
			match *op {
				Op::Add(_) => {
					live.push(next);
					next += 1;
				}
				Op::Retire(id) => live.retain(|&live| live != id),
				_ => {}
			}
		}
		for id in live {
			out.push(Op::Retire(id));
			out.extend([Tune::Narrow, Tune::Widen, Tune::Flip].map(|tune| Op::Retune(id, tune)));
		}
	}
}

/// Every history of three events settles each start its ranges owe exactly once.
fn check(peer: Peer) {
	match kla::checker(Accounting::new(3, peer)).check() {
		Ok(stats) => assert!(stats.distinct > 1_000, "{peer:?}: {stats:?}"),
		Err(kla::Error::Violation(violation)) => {
			let ops: Vec<Op> = violation.trace.steps.iter().map(|step| step.event).collect();
			panic!("{peer:?}: {} after {ops:?}", violation.rule);
		}
		Err(err) => panic!("{err:?}"),
	}
}

#[test]
#[cfg_attr(miri, ignore = "replays thousands of histories")]
fn every_start_settles_once() {
	check(Peer {
		plain: false,
		unacked: false,
	});
}

#[test]
#[cfg_attr(miri, ignore = "replays thousands of histories")]
fn every_start_settles_once_over_plain_resets() {
	check(Peer {
		plain: true,
		unacked: false,
	});
}

#[test]
#[cfg_attr(miri, ignore = "replays thousands of histories")]
fn every_start_settles_once_behind_unacknowledged_fins() {
	check(Peer {
		plain: false,
		unacked: true,
	});
	check(Peer {
		plain: true,
		unacked: true,
	});
}

/// The quiet wire `ops` leaves, checked.
fn quiet(ops: &[Op], peer: Peer) -> Wire {
	let replayed = replay(ops, peer).expect("replays");
	assert_eq!(replayed.history.check(), Ok(()), "{ops:?}");
	assert_eq!(replayed.quiet.check_quiet(), Ok(()), "{ops:?}");
	replayed.quiet
}

/// The search above reaches every verdict and every way a Group Stream ends, so it judges
/// each rule somewhere.
#[test]
#[cfg_attr(miri, ignore = "replays a run loop")]
fn the_histories_reach_every_outcome() {
	let peer = Peer {
		plain: false,
		unacked: true,
	};
	let named = |wire: &Wire, kind: fn(&lite::SubscribeResponse) -> bool| wire.responses.iter().any(kind);
	let old = quiet(&[Op::Write, Op::Write, Op::Jump], peer);
	assert!(
		named(&old, |msg| matches!(msg, lite::SubscribeResponse::Old(_))),
		"{old:?}"
	);
	let drop = quiet(&[Op::Open, Op::Abort], peer);
	assert!(
		named(&drop, |msg| matches!(msg, lite::SubscribeResponse::Drop(_))),
		"{drop:?}"
	);
	let skip = quiet(&[Op::Open, Op::Skip], peer);
	assert!(
		named(&skip, |msg| matches!(msg, lite::SubscribeResponse::Skip(_))),
		"{skip:?}"
	);

	// A served group a newer one outranks resets TOO_FAR_BEHIND, keeping its header.
	let preempted = quiet(&[Op::Open, Op::Grant, Op::Write], peer);
	assert!(
		(preempted.streams.iter())
			.any(|stream| stream.error == Some(StreamError::TooFarBehind) && matches!(stream.reset, Some(Some(_)))),
		"{preempted:?}"
	);
	// A FIN still unacknowledged when its group goes stale resets OLD.
	let stale = quiet(&[Op::Write, Op::Write, Op::Grant, Op::Jump], peer);
	assert!(
		(stale.streams.iter()).any(|stream| stream.finished && stream.error == Some(StreamError::Old)),
		"{stale:?}"
	);
	// A plain reset may lose the header, so the group is named.
	let plain = Peer { plain: true, ..peer };
	let lost = quiet(&[Op::Open, Op::Grant, Op::Write], plain);
	assert!(lost.streams.iter().any(|stream| stream.reset == Some(None)), "{lost:?}");
}

/// A group the subscription owes but has not handed out yet, aborted by its producer or reset
/// upstream, is named in SUBSCRIBE_DROP rather than passed over: before, the run never named it, so the
/// subscriber waited on it for good. Whether it waited for credit and gave way to a newer
/// group, or arrived behind one waiting in the subscription's order.
#[test]
#[cfg_attr(miri, ignore = "replays a run loop")]
fn an_owed_group_aborted_unread_is_dropped() {
	let peer = Peer {
		plain: false,
		unacked: false,
	};
	let gave_way = quiet(&[Op::Open, Op::Write, Op::Abort], peer);
	assert_eq!(dropped(&gave_way), [(0, 1)]);
	let reset = quiet(&[Op::Open, Op::Write, Op::Reset], peer);
	assert_eq!(dropped(&reset), [(0, 1)]);
	let behind = quiet(
		&[
			Op::Add(Preset::Time),
			Op::Retire(0),
			Op::Write,
			Op::Write,
			Op::Open,
			Op::Abort,
		],
		peer,
	);
	assert_eq!(dropped(&behind), [(2000, 2001)]);
}

/// The SUBSCRIBE_DROP ranges `wire` carried.
fn dropped(wire: &Wire) -> Vec<(u64, u64)> {
	(wire.responses.iter())
		.filter_map(|msg| match msg {
			lite::SubscribeResponse::Drop(drop) => Some((drop.groups.start, drop.groups.end)),
			_ => None,
		})
		.collect()
}

/// Dropping an unfinished group's producer abandons it too, but tells the track nothing, so
/// a subscription that owes it unread names it only once the track next changes: quiet, it
/// waits on it for good. The search leaves [`Op::Drop`] out; this pins the shortest
/// counterexample until <https://github.com/moq-dev/moq/issues/10459> fixes it.
#[test]
#[cfg_attr(miri, ignore = "replays a run loop")]
fn a_dropped_group_owed_unread_waits_for_the_next_change() {
	let peer = Peer {
		plain: false,
		unacked: false,
	};
	let replayed = replay(&[Op::Open, Op::Write, Op::Drop], peer).expect("replays");
	assert_eq!(replayed.quiet.check_quiet(), Err("Settled"));
	let changed = quiet(&[Op::Open, Op::Write, Op::Drop, Op::Write], peer);
	assert_eq!(dropped(&changed), [(0, 1)]);
}
