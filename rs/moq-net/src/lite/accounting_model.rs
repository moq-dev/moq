//! Lite-07 subscription accounting across a real session, checked exhaustively with [`klaw`].
//!
//! The publisher side's wire is checked against the draft in `publisher/accounting_model.rs`.
//! This one checks what the subscriber makes of it: a history replays on a fresh origin
//! publishing a timed track, a lite-07 session over the in-memory transport, and a reader
//! subscribed through the session's origin, with the subscriber's own SUBSCRIBE_UPDATEs and
//! the transport's latency between them. Once quiet, the reader, which hands out each start
//! as a group or a gap in key order, hands out every start the publisher wrote from the first
//! it hands out through the newest: a start the session never accounts for (no stream, no
//! GROUP_END, no SUBSCRIBE_DROP, SUBSCRIBE_SKIP, or SUBSCRIBE_OLD) holds it there for good.
//! It hands out nothing only when nothing was written, or when every group written was
//! aborted and the reader moved ranges: a live join placed after the aborts waits for the
//! next group. The quiet run stays well inside the Max Age that would expire a held start.

use std::num::NonZeroUsize;
use std::time::Duration;

use klaw::{Disabled, History};

use crate::frame::Frame;
use crate::model::ProduceTest;
use crate::track::{Item, Order, Range, Start, Subscription};
use crate::{Timestamp, group, origin};

/// How far apart whole groups start, in milliseconds.
const STEP: u64 = 1000;
/// How far a jump starts past the latest group, leaving the groups before it stale.
const JUMP: u64 = 3000;
/// How long each stream message and finish takes to cross the transport.
const LATENCY: Duration = Duration::from_millis(5);

/// The subscriptions an update moves the reader between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ranges {
	/// A live join reaching back past every group, expiring them 1.5 s behind the edge.
	Back,
	/// [`Self::Back`] narrowed to 0.5 s.
	Narrow,
	/// [`Self::Back`] beside a range from 1 s at a higher priority, in ascending order.
	Both,
	/// [`Self::Back`] with its priority and order flipped.
	Flip,
}

impl Ranges {
	const ALL: [Self; 4] = [Self::Back, Self::Narrow, Self::Both, Self::Flip];

	fn subscription(self) -> Subscription {
		let back = |max| Range {
			start: Start::Live { min: None, max },
			..Default::default()
		};
		let ranges = match self {
			Self::Back => vec![back(Some(Duration::from_millis(1500)))],
			Self::Narrow => vec![back(Some(Duration::from_millis(500)))],
			Self::Both => vec![
				back(Some(Duration::from_millis(1500))),
				Range {
					start: Start::Time(STEP),
					priority: 1,
					order: Order::Ascending,
					..Default::default()
				},
			],
			Self::Flip => vec![Range {
				priority: 1,
				order: Order::Ascending,
				..back(Some(Duration::from_millis(1500)))
			}],
		};
		Subscription::default().with_ranges(ranges)
	}
}

/// One thing the publisher, the subscriber, or the transport does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
	/// The publisher writes a whole group [`STEP`] past the latest.
	Write,
	/// The publisher writes a whole group [`JUMP`] past the latest.
	Jump,
	/// The publisher opens a group [`STEP`] past the latest, leaving it open.
	Open,
	/// The publisher finishes the open group.
	Finish,
	/// The publisher retracts the open group.
	Skip,
	/// The publisher aborts the open group.
	Abort,
	/// The reader moves to these ranges, a SUBSCRIBE_UPDATE on the wire.
	Update(Ranges),
	/// What is in flight crosses the transport.
	Deliver,
}

/// Replay on a fresh session, or refuse the history if a step fails.
async fn replay(ops: &[Op]) -> Option<Observation> {
	let version = crate::Version::lite(super::Version::Lite07);
	let origin = |hop: u64| {
		let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
		config.proxy = true;
		config.produce()
	};
	let publisher = origin(1);
	let broadcast = publisher.route("bcast", origin::RouteOptions::hidden()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	broadcast.announce().unwrap();
	let subscriber = origin(2);
	let (client, server) = crate::transport::memory::pair({
		let mut config = crate::transport::memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		config.latency = LATENCY;
		config
	});
	let dial = crate::Client::new()
		.with_versions(version.into())
		.with_publisher(publisher.consume());
	let serve = crate::Server::new()
		.with_versions(version.into())
		.with_subscriber(subscriber.clone());
	let _sessions = futures_util::future::join(
		async {
			let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
		async {
			let (session, driver) = serve.accept(kio::clock::now(), server).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
	)
	.await;
	let remote = subscriber
		.consume()
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut reader = remote
		.track("video")
		.unwrap()
		.subscribe(Ranges::Back.subscription())
		.await
		.unwrap()
		.ordered();

	let mut written = Vec::new();
	let mut aborted = Vec::new();
	// Whether the reader moved to new ranges: a live join the publisher places after every
	// group was aborted starts at the next group, so it reads nothing until one comes. An
	// update to the ranges it already has moves nothing.
	let mut ranges = Ranges::Back;
	let mut updated = false;
	let mut narrowed_after_abort = false;
	let mut open: Option<group::Producer> = None;
	let mut latest: Option<u64> = None;
	let next = |latest: Option<u64>, gap: u64| latest.map_or(0, |latest| latest + gap);
	let start = |time: u64| {
		track
			.append_group(Frame::new(Timestamp::from_millis(time).unwrap(), b"x".as_slice()))
			.unwrap()
	};
	for op in ops {
		match *op {
			Op::Write | Op::Jump => {
				let time = next(latest, if *op == Op::Jump { JUMP } else { STEP });
				start(time).finish().ok()?;
				latest = Some(time);
				written.push(time);
			}
			Op::Open => {
				if open.is_some() {
					return None;
				}
				let time = next(latest, STEP);
				open = Some(start(time));
				latest = Some(time);
				written.push(time);
			}
			Op::Finish => {
				open.take()?.finish().ok()?;
			}
			// Never produced: no start, so nothing a reader is owed.
			Op::Skip => {
				let open = open.take()?;
				let key = open.start;
				open.skip();
				written.retain(|&written| written != key);
			}
			Op::Abort => {
				let open = open.take()?;
				aborted.push(open.start);
				open.abort();
			}
			Op::Update(next) => {
				reader.update(next.subscription()).ok()?;
				narrowed_after_abort |= !aborted.is_empty() && next == Ranges::Narrow;
				updated |= next != ranges;
				ranges = next;
			}
			Op::Deliver => kio::clock::sim::advance(LATENCY).await,
		}
		kio::clock::sim::yield_now().await;
	}

	if let Some(open) = open.take() {
		open.finish().ok()?;
	}
	// Quiet: well within the tail's grace, which a lite-07 tail never waits on.
	for _ in 0..40 {
		kio::clock::sim::advance(LATENCY).await;
	}

	let observed = |settled| {
		Some(Observation {
			settled,
			narrowed_after_abort,
		})
	};
	let mut read = Vec::new();
	loop {
		// Long enough for a read to ask upstream again, a round trip.
		match kio::clock::timeout(LATENCY * 20, reader.next_item()).await {
			Ok(Ok(Some(Item::Group(group)))) => read.push(group.start..group.start + 1),
			Ok(Ok(Some(Item::Gap { range, .. }))) => read.push(range),
			Ok(Ok(None)) | Err(_) => break,
			Ok(Err(_)) => return observed(Err("ReadContinues")),
		}
	}
	let Some(first) = read.first().map(|range| range.start) else {
		let waits = (written.is_empty() || updated) && written.iter().all(|key| aborted.contains(key));
		return observed(match waits {
			true => Ok(()),
			false => Err("Settled"),
		});
	};
	let settled = (written.iter())
		.filter(|&&key| key >= first)
		.all(|key| read.iter().any(|range| range.contains(key)));
	observed(match settled {
		true => Ok(()),
		false => Err("Settled"),
	})
}

struct Session;

struct Observation {
	settled: Result<(), &'static str>,
	narrowed_after_abort: bool,
}

impl History for Session {
	type Event = Op;
	type Observation = Observation;

	fn replay(&self, ops: &[Op], _: &mut klaw::ReplayCx) -> Result<Observation, Disabled> {
		kio::clock::sim::run_seeded(0, replay(ops)).ok_or(Disabled)
	}

	fn invariant(&self, observation: &Observation) -> Result<(), &'static str> {
		observation.settled
	}

	fn events(&self, _: &[Op], _: &Observation, out: &mut Vec<Op>) {
		out.extend([
			Op::Write,
			Op::Jump,
			Op::Open,
			Op::Finish,
			Op::Skip,
			Op::Abort,
			Op::Deliver,
		]);
		out.extend(Ranges::ALL.map(Op::Update));
	}
}

/// Every history of three events leaves the reader with every start it is owed, including where
/// a live join moves past the only written group after it was aborted.
#[test]
#[cfg_attr(miri, ignore = "replays thousands of sessions")]
fn the_reader_gets_every_start() {
	let stats = klaw::history(Session)
		.up_to(3)
		// `.config/nextest.toml` reserves as many threads.
		.threads(NonZeroUsize::new(4).unwrap())
		.check()
		.unwrap()
		.stats;
	assert!(stats.distinct > 500, "{stats:?}");
	// Several threads take no `cover` goal, so replay the history that search must include.
	let witness = [Op::Open, Op::Abort, Op::Update(Ranges::Narrow)];
	let observation = kio::clock::sim::run_seeded(0, replay(&witness)).unwrap();
	assert!(observation.narrowed_after_abort);
}
