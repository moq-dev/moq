#![cfg(feature = "async")]

//! A publisher accounts for every group start, and a reader learns the same groups and gaps
//! whether it reads the publisher directly, through a cold relay copy, or through a copy a
//! latest-group reader warmed first.
//!
//! Each case runs a publisher script and reads the track from the oldest key with an ordered
//! and an arrival reader, at zero, one, and two relay hops, warmed or not, and every read must
//! match the case's expected items.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{Item, Order, Position, Subscription};
use moq_net::{Timescale, Timestamp, Version, cache, origin, track};

use crate::WithMax as _;
use crate::support::EveryRange as _;
use crate::support::harness::{peer, spawn};
use crate::support::keys;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Long enough for every reader to park on whatever it still waits for, past a relay's
/// arrival grace (one second), so a pending key is not merely still within it.
const SETTLE: Duration = Duration::from_secs(3);

/// How long an expiring pool keeps a group nobody touched: past every wait but [`Step::Expire`].
const EXPIRY: Duration = Duration::from_secs(60);

fn origin(hop: u64, pool: cache::Pool) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = pool;
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

fn at(key: u64) -> Timestamp {
	Timestamp::from_millis(key).unwrap()
}

/// What a publisher does: before any reader looks, then once the readers parked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
	/// Create a group through the publisher's held `Requests` handle, below the head or not.
	Create(u64),
	Append(u64),
	/// Drop these keys as not found through the publisher's held `Requests` handle.
	DropGroups(u64, u64),
	/// Drop the `Requests` handle `Create` holds, the last one in cases with no handler.
	Release,
	Finish,
	/// Declare the end at this key without finishing the producer, as a replay does.
	FinishAt(u64),
	/// Keep a `Requests` handle that names every fill's groups dropped.
	Drop,
	/// Keep a `Requests` handle that refuses every fill for now, recording nothing.
	Refuse,
	/// Keep a `Requests` handle that lets every fill go unanswered.
	Ignore,
	/// Keep a `Requests` handle that creates every fill's groups.
	Serve,
	/// Have a reader ask for these keys alone and learn that they are not found.
	Ask(u64, u64),
	/// Wait out the pool's expiry, which evicts every group but the live edge nobody touched.
	Expire,
	/// Have the publisher's pool pay what pressure owes now, as a resize to its own capacity
	/// does, rather than when a reader's first access settles a debt too small for writes to.
	Reclaim,
}

struct Case<'a> {
	name: &'static str,
	/// The publisher's pool, so a small one evicts.
	pool: fn() -> cache::Pool,
	/// The time both readers start from, or the oldest key.
	time: Option<u64>,
	/// The time both readers stop at, including its group, or none.
	until: Option<u64>,
	before: &'a [Step],
	after: &'a [Step],
	/// Everything the ordered reader reads before `after` runs.
	early: &'a [&'a str],
	/// Everything the ordered reader reads, ending with `end`.
	ordered: &'a [&'a str],
	/// A live join with its own budget instead of reading every group, widened before `after`.
	join: Option<Join>,
}

/// A live join from the oldest group whose readers widen its budget once `early` is read.
struct Join {
	max: Duration,
	widened: Duration,
	/// Everything the arrival reader reads: the groups the widened budget still reaches, which
	/// the ordered reader already passed as old.
	arrived: &'static [&'static str],
}

impl Join {
	fn subscription(max: Duration) -> Subscription {
		let start = track::Start::Live {
			min: None,
			max: Some(max),
		};
		Subscription::default()
			.with_ranges([track::Range::from(start)])
			.ordered(Order::Ascending)
	}
}

struct Publisher {
	producer: Option<track::Producer>,
	finished: Option<track::Finished>,
	writer: Option<track::Requests>,
	requests: Vec<kio::clock::sim::JoinHandle<()>>,
}

impl Publisher {
	fn writer(&mut self) -> moq_net::Result<&track::Requests> {
		if self.writer.is_none() {
			self.writer = Some(match (&self.producer, &self.finished) {
				(Some(producer), _) => producer.requests(),
				(None, Some(finished)) => finished.requests(),
				(None, None) => return Err(moq_net::Error::Closed),
			});
		}
		Ok(self.writer.as_ref().expect("just set"))
	}

	async fn run(&mut self, steps: &[Step]) {
		for step in steps {
			match step {
				// A pool polled on schedule keeps an idle group up to twice its window.
				Step::Expire => kio::clock::sleep(2 * EXPIRY + SETTLE).await,
				Step::Ask(start, end) => self.ask(*start, *end).await,
				step => self.apply(*step).unwrap_or_else(|err| panic!("{step:?}: {err}")),
			}
		}
	}

	async fn ask(&self, start: u64, end: u64) {
		let subscription = Subscription::default()
			.with_ranges([keys(start..end)])
			.with_max(Duration::from_secs(3600))
			.ordered(Order::Ascending);
		let mut reader = (self.producer.as_ref().expect("an open producer"))
			.subscribe(subscription)
			.ordered();
		let item = kio::clock::timeout(TIMEOUT, reader.next_item()).await;
		let item = item.expect("the fill is answered").unwrap().expect("a gap");
		assert_eq!(describe(&item), format!("gap {start}..{end} not found"));
	}

	/// Take one step, or the error the publisher refused it with. [`Step::Expire`] and
	/// [`Step::Ask`] wait nothing out here.
	fn apply(&mut self, step: Step) -> moq_net::Result<()> {
		match step {
			Step::Create(key) => {
				self.writer()?
					.create_group(Frame::new(at(key), vec![0u8; 64]))?
					.finish()?;
			}
			Step::DropGroups(start, end) => self.writer()?.drop_groups(start..end)?,
			Step::Append(key) => {
				let producer = self.producer.as_ref().ok_or(moq_net::Error::Closed)?;
				producer.append_group(Frame::new(at(key), vec![0u8; 64]))?.finish()?;
			}
			Step::Release => drop(self.writer.take()),
			Step::Finish => {
				let producer = self.producer.take().ok_or(moq_net::Error::Closed)?;
				self.finished = Some(producer.finish()?);
			}
			Step::FinishAt(key) => {
				let producer = self.producer.as_mut().ok_or(moq_net::Error::Closed)?;
				producer.finish_at(Position::group(key))?;
			}
			Step::Drop | Step::Refuse | Step::Ignore => {
				let requests = self.producer.as_ref().ok_or(moq_net::Error::Closed)?.requests();
				self.requests.push(kio::clock::sim::spawn(async move {
					while let Ok(Some(fill)) = requests.requested_fill().await {
						let groups = fill.start().group..fill.end();
						match step {
							Step::Drop => fill.drop_groups(groups),
							Step::Refuse => {
								fill.refuse_groups(groups, moq_net::Error::Stream(moq_net::StreamError::NotFound))
							}
							_ => drop(fill),
						}
					}
				}));
			}
			Step::Serve => {
				let requests = self.producer.as_ref().ok_or(moq_net::Error::Closed)?.requests();
				self.requests.push(kio::clock::sim::spawn(async move {
					while let Ok(Some(fill)) = requests.requested_fill().await {
						for key in fill.start().group..fill.end() {
							if let Ok(Some(mut group)) = fill.accept(key, None) {
								group.write_frame(Frame::new(at(key), vec![0u8; 64])).unwrap();
								group.finish().unwrap();
							}
						}
					}
				}));
			}
			Step::Reclaim => {
				let pool = &self.producer.as_ref().ok_or(moq_net::Error::Closed)?.broadcast().pool;
				pool.resize(pool.capacity());
			}
			Step::Expire | Step::Ask(..) => {}
		}
		Ok(())
	}
}

fn describe(item: &Item) -> String {
	match item {
		Item::Group(group) => format!("group {}", group.start),
		Item::Gap { range, error, .. } => format!("gap {}..{} {error}", range.start, range.end),
		_ => "another item".to_string(),
	}
}

/// Coalesce adjacent gaps of the same kind, which a relay may split differently.
fn coalesce(items: Vec<String>) -> Vec<String> {
	let mut out: Vec<String> = Vec::new();
	for item in items {
		if let (Some(last), Some(next)) = (out.last().and_then(|l| parse_gap(l)), parse_gap(&item))
			&& last.1 == next.0
			&& last.2 == next.2
		{
			*out.last_mut().unwrap() = format!("gap {}..{} {}", last.0, next.1, last.2);
			continue;
		}
		out.push(item);
	}
	out
}

fn parse_gap(item: &str) -> Option<(u64, u64, String)> {
	let rest = item.strip_prefix("gap ")?;
	let (range, kind) = rest.split_once(' ')?;
	let (start, end) = range.split_once("..")?;
	Some((start.parse().ok()?, end.parse().ok()?, kind.to_string()))
}

async fn remote(reader: &origin::Producer) -> moq_net::broadcast::Consumer {
	let remote = reader.consume().follow("agent", None).unwrap().available().await;
	remote.unwrap().expect("the broadcast resolves")
}

fn oldest(case: &Case) -> Subscription {
	if let Some(join) = &case.join {
		return Join::subscription(join.max);
	}
	let (time, until) = (case.time, case.until);
	let mut range = match time {
		Some(time) => track::Range::from(track::Start::Time(time)),
		None => keys(0..),
	};
	range.end = until;
	Subscription::default()
		.with_ranges([range])
		.with_max(Duration::from_secs(3600))
		.ordered(Order::Ascending)
}

/// The ordered reads before and after `after`, and the arrival reader's groups.
async fn read(
	case: &Case<'_>,
	links: u64,
	warm: bool,
	relay: fn() -> cache::Pool,
) -> (Vec<String>, Vec<String>, Vec<String>) {
	let version: Version = "moq-lite-07".parse().unwrap();
	let publisher = origin(1, (case.pool)());
	let mut hops = vec![publisher.clone()];
	let mut pairs = Vec::new();
	for hop in 1..=links {
		let next = origin(hop + 1, relay());
		pairs.push(peer(version, hops.last().unwrap(), &next).await);
		hops.push(next);
	}
	let reader = hops.last().unwrap().clone();

	let route = publisher.route("agent", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(Some(Duration::from_secs(3600)));
	let producer = route.broadcast().create_track("text", info).unwrap();
	route.announce().unwrap();
	let mut source = Publisher {
		producer: Some(producer),
		finished: None,
		writer: None,
		requests: Vec::new(),
	};
	source.run(case.before).await;

	let broadcast = kio::clock::timeout(TIMEOUT, remote(&reader)).await.expect("resolves");
	if warm {
		let mut latest = broadcast
			.track("text")
			.unwrap()
			.subscribe(Subscription::default())
			.await
			.unwrap()
			.ordered();
		let first = kio::clock::timeout(TIMEOUT, latest.next_item()).await;
		assert!(
			matches!(first, Ok(Ok(Some(Item::Group(_))))),
			"{}: warm read",
			case.name
		);
	}

	let items = Arc::new(Mutex::new(Vec::new()));
	let ordered = broadcast
		.track("text")
		.unwrap()
		.subscribe(oldest(case))
		.await
		.unwrap()
		.ordered();
	let mut controls = vec![ordered.control()];
	let ordered_task = {
		let items = items.clone();
		let mut ordered = ordered;
		kio::clock::sim::spawn(async move {
			loop {
				let item = match ordered.next_item().await {
					Ok(Some(item)) => describe(&item),
					Ok(None) => "end".to_string(),
					Err(err) => format!("error {err}"),
				};
				let done = !item.starts_with("group") && !item.starts_with("gap");
				items.lock().unwrap().push(item);
				if done {
					return;
				}
			}
		})
	};
	let arrivals = Arc::new(Mutex::new(Vec::new()));
	let mut arrival = broadcast.track("text").unwrap().subscribe(oldest(case)).await.unwrap();
	controls.push(arrival.control());
	let arrival_task = {
		let arrivals = arrivals.clone();
		kio::clock::sim::spawn(async move {
			loop {
				let item = match arrival.recv_group().await {
					Ok(Some(group)) => format!("group {}", group.start),
					Ok(None) => "end".to_string(),
					Err(err) => format!("error {err}"),
				};
				let done = !item.starts_with("group");
				arrivals.lock().unwrap().push(item);
				if done {
					return;
				}
			}
		})
	};

	kio::clock::sleep(SETTLE).await;
	let early = items.lock().unwrap().clone();
	if let Some(join) = &case.join {
		for control in &controls {
			control.update(Join::subscription(join.widened)).unwrap();
		}
		kio::clock::sleep(SETTLE).await;
	}
	source.run(case.after).await;
	let (ordered_done, arrival_done) = futures_util::future::join(
		kio::clock::timeout(TIMEOUT, async { ordered_task.await.unwrap() }),
		kio::clock::timeout(TIMEOUT, async { arrival_task.await.unwrap() }),
	)
	.await;
	let mut ordered = items.lock().unwrap().clone();
	let mut arrived = arrivals.lock().unwrap().clone();
	if ordered_done.is_err() {
		ordered.push("hang".to_string());
	}
	if arrival_done.is_err() {
		arrived.push("hang".to_string());
	}
	arrived.sort();
	drop(pairs);
	drop(source);
	(coalesce(early), coalesce(ordered), arrived)
}

async fn check(case: Case<'_>) {
	let mut wrong = Vec::new();
	let want_arrived: Vec<String> = {
		let read = case.join.as_ref().map_or(case.ordered, |join| join.arrived);
		let mut groups: Vec<String> = read
			.iter()
			.filter(|item| item.starts_with("group") || **item == "end" || **item == "hang")
			.map(|item| item.to_string())
			.collect();
		groups.sort();
		groups
	};
	// The warm reader reads the newest group, so it needs one.
	let grouped = (case.before.iter()).any(|step| matches!(step, Step::Append(_) | Step::Create(_)));
	for links in [0, 1, 2] {
		for warm in [false, true] {
			if warm && !grouped {
				continue;
			}
			let (early, ordered, arrived) = read(&case, links, warm, unbounded).await;
			if early != case.early || ordered != case.ordered || arrived != want_arrived {
				wrong.push(format!(
					"{links} links, warm {warm}: early {early:?}, ordered {ordered:?}, arrived {arrived:?}"
				));
			}
		}
	}
	assert!(
		wrong.is_empty(),
		"{}: want early {:?}, ordered {:?}; differing: {wrong:#?}",
		case.name,
		case.early,
		case.ordered
	);
}

fn unbounded() -> cache::Pool {
	cache::Pool::unbounded()
}

/// A finished track whose only group was created far above 0, once no `Requests` handle could
/// create the keys below it: they are skipped, so no reader waits on or reports them.
#[kio::test]
async fn a_created_first_group() {
	check(Case {
		name: "created first",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Create(1000), Step::Release, Step::Finish],
		after: &[],
		early: &["group 1000", "end"],
		ordered: &["group 1000", "end"],
		join: None,
	})
	.await;
}

/// An append after a created group says the producer will not go back, from 0: skipped keys
/// are no gap.
#[kio::test]
async fn an_append_after_a_created_group_skips_from_zero() {
	check(Case {
		name: "created then appended",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Create(5), Step::Append(7)],
		after: &[Step::Finish],
		early: &["group 5", "group 7"],
		ordered: &["group 5", "group 7", "end"],
		join: None,
	})
	.await;
}

/// Groups created out of order leave the keys between them owed while the `Requests` handle
/// that may still create them lives; dropping it skips them.
#[kio::test]
async fn out_of_order_creates_stay_owed_until_the_handle_drops() {
	check(Case {
		name: "out of order",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Create(2), Step::Create(5)],
		after: &[Step::Create(4), Step::Release, Step::Finish],
		early: &[],
		ordered: &["group 2", "group 4", "group 5", "end"],
		join: None,
	})
	.await;
}

/// A track that finished while its keys below a created group were still owed: the handle
/// dropping skips them, as it would before the finish, since no writer is left to create them.
#[kio::test]
async fn a_handle_dropped_after_the_finish_skips_its_keys() {
	check(Case {
		name: "released after finish",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Create(2), Step::Create(5)],
		after: &[Step::Create(4), Step::Finish, Step::Release],
		early: &[],
		ordered: &["group 2", "group 4", "group 5", "end"],
		join: None,
	})
	.await;
}

/// A gap forgotten when the last `Requests` handle closes stays not found after a later append.
#[kio::test]
async fn forgotten_gap_stays_not_found_after_append() {
	check(Case {
		name: "forgotten gap after append",
		pool: expiring,
		time: None,
		until: None,
		before: &[Step::Create(0), Step::Create(2), Step::Release, Step::Expire],
		after: &[Step::Append(3), Step::Finish],
		early: &["gap 0..1 not found", "group 2"],
		ordered: &["gap 0..1 not found", "group 2", "group 3", "end"],
		join: None,
	})
	.await;
}

/// A publisher dropping what it no longer has below its first append, as a stats track re-held
/// under a name an earlier hold used does: the drop is a not-found gap on every path, and the
/// append skips only from its end.
#[kio::test]
async fn a_drop_before_the_first_append() {
	check(Case {
		name: "drop before first append",
		pool: unbounded,
		time: None,
		until: None,
		before: &[
			Step::DropGroups(0, 10),
			Step::Release,
			Step::Append(12),
			Step::Append(13),
		],
		after: &[Step::Finish],
		early: &["gap 0..10 not found", "group 12", "group 13"],
		ordered: &["gap 0..10 not found", "group 12", "group 13", "end"],
		join: None,
	})
	.await;
}

/// A drop at the head between appends: the next append skips only past it.
#[kio::test]
async fn a_drop_between_appends() {
	check(Case {
		name: "drop between appends",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Append(1), Step::DropGroups(2, 5), Step::Release, Step::Append(7)],
		after: &[Step::Finish],
		early: &["group 1", "gap 2..5 not found", "group 7"],
		ordered: &["group 1", "gap 2..5 not found", "group 7", "end"],
		join: None,
	})
	.await;
}

/// A finish ends past the publisher's own drop above its newest group, skipping the keys
/// between them it never produced, so the drop is a gap before the end on every path while the
/// `Requests` handle that gave it is still held.
#[kio::test]
async fn a_finish_ends_past_its_own_drop() {
	check(Case {
		name: "finish past own drop",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Append(1), Step::DropGroups(4, 6)],
		after: &[Step::Finish],
		early: &["group 1"],
		ordered: &["group 1", "gap 4..6 not found", "end"],
		join: None,
	})
	.await;
}

/// A finish on a track that only dropped groups ends past them, skipping the keys below them.
#[kio::test]
async fn a_finish_ends_past_drops_alone() {
	check(Case {
		name: "finish past drops alone",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::DropGroups(1, 3)],
		after: &[Step::Finish],
		early: &[],
		ordered: &["gap 1..3 not found", "end"],
		join: None,
	})
	.await;
}

/// A finish after dropping only key 0 ends at 1. The drop comes once the readers parked: one
/// before them reaches a relay's reader only at the end (moq-dev/moq#10214).
#[kio::test]
async fn a_finish_ends_past_a_dropped_first_key() {
	check(Case {
		name: "finish past dropped key 0",
		pool: unbounded,
		time: None,
		until: None,
		before: &[],
		after: &[Step::DropGroups(0, 1), Step::Finish],
		early: &[],
		ordered: &["gap 0..1 not found", "end"],
		join: None,
	})
	.await;
}

/// A finished track whose only group its publisher dropped, as a replay whose newest stored group
/// was pruned, settles past it and serves the history below from fills, on every path.
#[kio::test]
async fn a_finish_past_a_dropped_newest_group_serves_its_history() {
	check(Case {
		name: "finish past a dropped newest group",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Serve, Step::DropGroups(2, 3), Step::FinishAt(3)],
		after: &[],
		early: &["group 0", "group 1", "gap 2..3 not found", "end"],
		ordered: &["group 0", "group 1", "gap 2..3 not found", "end"],
		join: None,
	})
	.await;
}

/// An append keeps a drop its `Requests` handle gave below it, rather than skipping over it.
#[kio::test]
async fn an_append_keeps_a_drop_below_it() {
	check(Case {
		name: "append keeps a drop",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::DropGroups(2, 4), Step::Append(6)],
		after: &[Step::Release, Step::Finish],
		early: &["gap 2..4 not found", "group 6"],
		ordered: &["gap 2..4 not found", "group 6", "end"],
		join: None,
	})
	.await;
}

/// A fill handler dropping every key is what a reader learns of each missed key.
#[kio::test]
async fn a_dropping_handler_reports_not_found() {
	check(Case {
		name: "dropping handler",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Drop, Step::Create(3), Step::Create(5)],
		after: &[Step::Finish],
		early: &["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5"],
		ordered: &["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5", "end"],
		join: None,
	})
	.await;
}

/// A fill handler drops the history below an open track's first drop: the reader learns the gap
/// below it before any group or end.
#[kio::test]
async fn a_dropping_handler_fills_below_an_open_drop() {
	check(Case {
		name: "drop above dropped history",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::DropGroups(1, 2), Step::Drop],
		after: &[Step::Finish],
		early: &["gap 0..2 not found"],
		ordered: &["gap 0..2 not found", "end"],
		join: None,
	})
	.await;
}

/// The same drop made once the reader already waits, with no finish: the gap still reaches it.
#[kio::test]
async fn a_later_open_drop_fills_below_it() {
	check(Case {
		name: "later drop above dropped history",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Drop],
		after: &[Step::DropGroups(1, 2)],
		early: &[],
		ordered: &["gap 0..2 not found", "hang"],
		join: None,
	})
	.await;
}

/// A fill handler refusing every key for now is a gap for the reader that asked, and never
/// holds its read.
#[kio::test]
async fn a_refusing_handler_reports_not_found() {
	check(Case {
		name: "refusing handler",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Refuse, Step::Create(3), Step::Create(5)],
		after: &[Step::Finish],
		early: &["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5"],
		ordered: &["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5", "end"],
		join: None,
	})
	.await;
}

/// A fill handler letting every fill go unanswered names its keys dropped.
#[kio::test]
async fn an_unanswering_handler_reports_not_found() {
	check(Case {
		name: "unanswering handler",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Ignore, Step::Create(3), Step::Create(5)],
		after: &[Step::Finish],
		early: &["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5"],
		ordered: &["gap 0..3 not found", "group 3", "gap 4..5 not found", "group 5", "end"],
		join: None,
	})
	.await;
}

/// A range from before the first group of a finished track.
#[kio::test]
async fn a_range_before_every_group() {
	check(Case {
		name: "before every group",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Append(10), Step::Append(11), Step::Finish],
		after: &[],
		early: &["group 10", "group 11", "end"],
		ordered: &["group 10", "group 11", "end"],
		join: None,
	})
	.await;
}

/// A pool that holds only the newest of these groups.
fn small() -> cache::Pool {
	cache::Pool::new(cache::Config::default().with_capacity(3 * 64))
}

/// A group the publisher's pool expired, with no fill handler to bring it back, is a gap on
/// every path, before and after a finish, cold or through warmed copies.
#[kio::test]
async fn expired_groups_read_as_the_source() {
	check(Case {
		name: "expired",
		pool: expiring,
		time: None,
		until: None,
		before: &[Step::Append(1), Step::Append(3), Step::Expire],
		after: &[Step::Finish],
		early: &["gap 1..2 not found", "group 3"],
		ordered: &["gap 1..2 not found", "group 3", "end"],
		join: None,
	})
	.await;
}

/// Groups the publisher's cache evicted, with no fill handler to bring them back, are gaps at
/// once rather than waited for.
#[kio::test]
async fn evicted_groups_without_a_handler_are_not_found() {
	check(Case {
		name: "evicted",
		pool: small,
		time: None,
		until: None,
		before: &[
			Step::Append(0),
			Step::Append(1),
			Step::Append(2),
			Step::Append(3),
			Step::Append(4),
			Step::Reclaim,
		],
		after: &[Step::Finish],
		early: &["gap 0..4 not found", "group 4"],
		ordered: &["gap 0..4 not found", "group 4", "end"],
		join: None,
	})
	.await;
}

/// Groups created in order on an open track, keyed by time, leave the keys between them owed
/// while the `Requests` handle lives; dropping it skips them.
#[kio::test]
async fn in_order_creates_on_an_open_track() {
	check(Case {
		name: "in order",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Create(0), Step::Create(1000), Step::Create(2000)],
		after: &[Step::Release, Step::Finish],
		early: &["group 0"],
		ordered: &["group 0", "group 1000", "group 2000", "end"],
		join: None,
	})
	.await;
}

/// Groups appended on an open track, keyed by time, skip the keys between them at once.
#[kio::test]
async fn in_order_appends_on_an_open_track() {
	check(Case {
		name: "appended in order",
		pool: unbounded,
		time: None,
		until: None,
		before: &[Step::Append(0), Step::Append(1000), Step::Append(2000)],
		after: &[Step::Finish],
		early: &["group 0", "group 1000", "group 2000"],
		ordered: &["group 0", "group 1000", "group 2000", "end"],
		join: None,
	})
	.await;
}

/// A time start between groups created through a held handle waits for the keys below it,
/// and starts in the group below once the handle drops.
#[kio::test]
async fn a_time_start_between_created_groups() {
	check(Case {
		name: "time between created",
		pool: unbounded,
		time: Some(1000),
		until: None,
		before: &[Step::Create(0), Step::Create(2000)],
		after: &[Step::Release, Step::Finish],
		early: &[],
		ordered: &["group 0", "group 2000", "end"],
		join: None,
	})
	.await;
}

/// A time start between appended groups starts in the group below it.
#[kio::test]
async fn a_time_start_between_appended_groups() {
	check(Case {
		name: "time between appended",
		pool: unbounded,
		time: Some(1000),
		until: None,
		before: &[Step::Append(0), Step::Append(2000)],
		after: &[Step::Finish],
		early: &["group 0", "group 2000"],
		ordered: &["group 0", "group 2000", "end"],
		join: None,
	})
	.await;
}

/// A pool that holds only the newest two of these groups, with room to spare so a small change
/// to what the cache bills for each still leaves two.
fn two() -> cache::Pool {
	cache::Pool::new(cache::Config::default().with_capacity(5400))
}

/// A time start past a group the publisher's cache evicted, with no fill handler to bring
/// anything back: the skips its appends declared outlast the evicted groups, so every path
/// places the time across the skip and delivers both groups still in the cache.
#[kio::test]
async fn a_time_start_in_an_evicted_group() {
	check(Case {
		name: "time in evicted",
		pool: two,
		time: Some(2500),
		until: None,
		before: &[
			Step::Append(0),
			Step::Append(1000),
			Step::Append(2000),
			Step::Append(3000),
			Step::Append(4000),
		],
		after: &[Step::Finish],
		early: &["group 3000", "group 4000"],
		ordered: &["group 3000", "group 4000", "end"],
		join: None,
	})
	.await;
}

/// [`a_time_start_in_an_evicted_group`] once the pool's expiry let go of every group but the
/// live edge: the time falls in a skip the expiry keeps, so only the expired group at 3000 is
/// missing.
#[kio::test]
async fn a_time_start_in_expired_groups() {
	check(Case {
		name: "time in expired",
		pool: expiring,
		time: Some(2500),
		until: None,
		before: &[
			Step::Append(0),
			Step::Append(1000),
			Step::Append(2000),
			Step::Append(3000),
			Step::Append(4000),
			Step::Expire,
		],
		after: &[Step::Finish],
		early: &["gap 3000..3001 not found", "group 4000"],
		ordered: &["gap 3000..3001 not found", "group 4000", "end"],
		join: None,
	})
	.await;
}

/// Groups created through a released `Requests` handle that the pool expired are gaps too: the
/// publisher produced them, so no reader waits on them.
#[kio::test]
async fn created_groups_the_pool_expired_are_not_found() {
	check(Case {
		name: "created then expired",
		pool: expiring,
		time: None,
		until: None,
		before: &[Step::Create(0), Step::Create(1), Step::Release, Step::Expire],
		after: &[Step::Finish],
		early: &["gap 0..1 not found", "group 1"],
		ordered: &["gap 0..1 not found", "group 1", "end"],
		join: None,
	})
	.await;
}

/// A track that finished after the pool expired its older groups, before any reader looked: the
/// finish settles the history, which the readers still learn is gone, past the skip the expiry
/// keeps.
#[kio::test]
async fn a_track_finished_after_expiry() {
	check(Case {
		name: "finished after expiry",
		pool: expiring,
		time: None,
		until: None,
		before: &[Step::Append(0), Step::Append(1000), Step::Expire, Step::Finish],
		after: &[],
		early: &["gap 0..1 not found", "group 1000", "end"],
		ordered: &["gap 0..1 not found", "group 1000", "end"],
		join: None,
	})
	.await;
}

/// A bounded read of a track that finished after the pool expired the group it names: the
/// readers still learn it is gone before the end.
#[kio::test]
async fn a_bounded_read_finished_after_expiry() {
	check(Case {
		name: "bounded read finished after expiry",
		pool: expiring,
		time: None,
		until: Some(0),
		before: &[Step::Append(0), Step::Append(1), Step::Expire, Step::Finish],
		after: &[],
		early: &["gap 0..1 not found", "end"],
		ordered: &["gap 0..1 not found", "end"],
		join: None,
	})
	.await;
}

/// Groups created apart through a released `Requests` handle, the lower one expired: the skip
/// the release declared between them outlives it, so only the expired group is gone.
#[kio::test]
async fn sparse_created_groups_the_pool_expired_are_not_found() {
	check(Case {
		name: "sparse created then expired",
		pool: expiring,
		time: None,
		until: None,
		before: &[Step::Create(0), Step::Create(2), Step::Release, Step::Expire],
		after: &[Step::Finish],
		early: &["gap 0..1 not found", "group 2"],
		ordered: &["gap 0..1 not found", "group 2", "end"],
		join: None,
	})
	.await;
}

/// A time start before every group starts at the first group.
#[kio::test]
async fn a_time_start_before_every_group() {
	check(Case {
		name: "time before every group",
		pool: unbounded,
		time: Some(5),
		until: None,
		before: &[Step::Append(10), Step::Append(11)],
		after: &[Step::Finish],
		early: &["group 10", "group 11"],
		ordered: &["group 10", "group 11", "end"],
		join: None,
	})
	.await;
}

/// A time range ending before the first group the publisher holds: empty on every path, never
/// started below its time.
#[kio::test]
async fn a_bounded_time_range_before_every_group() {
	check(Case {
		name: "bounded time before every group",
		pool: unbounded,
		time: Some(5),
		until: Some(8),
		before: &[Step::Append(10), Step::Append(11)],
		after: &[Step::Finish],
		early: &["end"],
		ordered: &["end"],
		join: None,
	})
	.await;
}

/// A time start inside a recorded drop names only the portion at and beyond the time.
#[kio::test]
async fn a_time_start_in_a_recorded_drop() {
	check(Case {
		name: "time in a recorded drop",
		pool: unbounded,
		time: Some(2500),
		until: None,
		before: &[
			Step::DropGroups(0, 3000),
			Step::Release,
			Step::Append(4000),
			Step::Append(5000),
		],
		after: &[Step::Finish],
		early: &["gap 2500..3000 not found", "group 4000", "group 5000"],
		ordered: &["gap 2500..3000 not found", "group 4000", "group 5000", "end"],
		join: None,
	})
	.await;
}

/// A time start before the first group held names the drops recorded between them.
#[kio::test]
async fn a_time_start_before_a_recorded_drop() {
	check(Case {
		name: "time before a recorded drop",
		pool: unbounded,
		time: Some(2500),
		until: None,
		before: &[
			Step::DropGroups(3000, 3500),
			Step::Release,
			Step::Append(4000),
			Step::Append(5000),
		],
		after: &[Step::Finish],
		early: &["gap 3000..3500 not found", "group 4000", "group 5000"],
		ordered: &["gap 3000..3500 not found", "group 4000", "group 5000", "end"],
		join: None,
	})
	.await;
}

/// A time start inside a held group starts at that group, past a drop recorded above it.
#[kio::test]
async fn a_time_start_in_a_group_below_a_recorded_drop() {
	check(Case {
		name: "time in a group below a recorded drop",
		pool: unbounded,
		time: Some(2500),
		until: None,
		before: &[
			Step::DropGroups(0, 3000),
			Step::Release,
			Step::Append(2000),
			Step::Append(4000),
		],
		after: &[Step::Finish],
		early: &["group 2000", "gap 2001..3000 not found", "group 4000"],
		ordered: &["group 2000", "gap 2001..3000 not found", "group 4000", "end"],
		join: None,
	})
	.await;
}

/// A bounded range can be answered wholly by drops, with no group reaching the copy.
#[kio::test]
async fn a_bounded_time_range_in_evicted_groups() {
	// The range lies inside a skip the publisher's appends declared, which outlasts the evicted
	// groups, so every path finds nothing to deliver, a warmed copy of the finished track too.
	check(Case {
		name: "bounded time in evicted groups",
		pool: two,
		time: Some(2500),
		until: Some(2900),
		before: &[
			Step::Append(0),
			Step::Append(1000),
			Step::Append(2000),
			Step::Append(3000),
			Step::Append(4000),
			Step::Finish,
		],
		after: &[],
		early: &["end"],
		ordered: &["end"],
		join: None,
	})
	.await;
}

/// A live join reaching back past every group skips none: the groups its max already expired
/// are old gaps on every path, and once the readers widen the max, the arrival reader gets
/// those the wider budget reaches.
#[kio::test]
async fn a_live_join_reports_the_groups_its_max_expired() {
	check(Case {
		name: "join past expired groups",
		pool: unbounded,
		time: None,
		until: None,
		before: &[
			Step::Append(0),
			Step::Append(1000),
			Step::Append(2000),
			Step::Append(3000),
			Step::Append(4000),
		],
		after: &[Step::Finish],
		early: &[
			"gap 0..1 old",
			"gap 1000..1001 old",
			"group 2000",
			"group 3000",
			"group 4000",
		],
		ordered: &[
			"gap 0..1 old",
			"gap 1000..1001 old",
			"group 2000",
			"group 3000",
			"group 4000",
			"end",
		],
		join: Some(Join {
			max: Duration::from_millis(1500),
			widened: Duration::from_millis(3500),
			arrived: &["group 0", "group 1000", "group 2000", "group 3000", "group 4000", "end"],
		}),
	})
	.await;
}

/// A group evicted before a live join is older than its max and must not become an old gap.
#[kio::test]
async fn a_live_join_ignores_stale_expired_groups() {
	check(Case {
		name: "stale expired",
		pool: expiring,
		time: None,
		until: None,
		before: &[Step::Append(0), Step::Append(1000), Step::Expire],
		after: &[Step::Finish],
		early: &["group 1000"],
		ordered: &["group 1000", "end"],
		join: Some(Join {
			max: Duration::from_millis(500),
			widened: Duration::from_millis(500),
			arrived: &["group 1000", "end"],
		}),
	})
	.await;
}

/// A group evicted before a live join is still fresh under its max and must not become a gap.
#[kio::test]
async fn a_live_join_ignores_fresh_expired_groups() {
	check(Case {
		name: "fresh expired",
		pool: expiring,
		time: None,
		until: None,
		before: &[Step::Append(0), Step::Append(1000), Step::Expire],
		after: &[Step::Finish],
		early: &["group 1000"],
		ordered: &["group 1000", "end"],
		join: Some(Join {
			max: Duration::from_secs(3600),
			widened: Duration::from_secs(3600),
			arrived: &["group 1000", "end"],
		}),
	})
	.await;
}

/// Separate fill drops the pool forgot stay not found once an append passes them, while the keys
/// between them, which no reader asked for, are skipped. A track keeps 64 such drops: one more
/// joins them all into a single span, whose keys are all not found.
#[kio::test]
async fn an_append_skips_between_fill_drops_the_pool_forgot() {
	for (drops, joined) in [(2, false), (64, false), (65, true)] {
		let mut before = vec![Step::Create(1000), Step::Drop];
		before.extend((1..=drops).map(|n| Step::Ask(3 * n, 3 * n + 1)));
		before.extend([Step::Expire, Step::Append(2000)]);
		let mut early: Vec<_> = match joined {
			true => vec![format!("gap 3..{} not found", 3 * drops + 1)],
			false => (1..=drops)
				.map(|n| format!("gap {}..{} not found", 3 * n, 3 * n + 1))
				.collect(),
		};
		early.extend(["group 1000".to_string(), "group 2000".to_string()]);
		let early: Vec<_> = early.iter().map(String::as_str).collect();
		check(Case {
			name: "separate fill drops",
			pool: expiring,
			time: None,
			until: None,
			before: &before,
			after: &[Step::Finish],
			early: &early,
			ordered: &[&early[..], &["end"]].concat(),
			join: None,
		})
		.await;
	}
}

/// A pool whose groups expire once nobody touched them for [`EXPIRY`].
fn expiring() -> cache::Pool {
	cache::Pool::new(cache::Config::default().with_expiry(EXPIRY))
}

/// Every publisher history over a few keys, read directly and through relay copies cold,
/// warmed, and evicting, checked with [`klaw`]: each copy reads what the publisher does.
///
/// A history is publisher steps with the readers subscribing somewhere among them. Each is
/// read from the publisher's own track, then through one hop with an unbounded pool and two
/// hops whose pools hold two groups, so a copy evicts what its readers have yet to take. A
/// relay pool with no room for one held group beside the live edges is left out: these relays
/// serve no flights, so it gives up what it cannot hold for a reader rather than fetch it
/// forever (`miss.rs`).
mod parity {
	use std::num::NonZeroUsize;

	use klaw::{Disabled, History};

	use super::*;

	/// What happens next: a publisher step, or the readers subscribing.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	enum Event {
		Step(Step),
		Read,
	}

	/// The publisher's pool. One evicting under byte pressure is left out: the source has no
	/// upstream to ask again, so which groups it loses depends on who read what when, which a
	/// relay changes by design. Expiry evicts only at [`Step::Expire`], whoever reads.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	enum Source {
		Unbounded,
		Expiring,
	}

	impl Source {
		fn pool(self) -> fn() -> cache::Pool {
			match self {
				Self::Unbounded => unbounded,
				Self::Expiring => expiring,
			}
		}
	}

	#[derive(Clone, Copy)]
	struct Copies {
		source: Source,
		alphabet: &'static [Step],
		/// Whether copies are read warmed by a latest-group reader first, or cold.
		warm: bool,
	}

	impl Copies {
		/// The steps before and after the readers subscribe, once they have.
		fn split(events: &[Event]) -> Option<(Vec<Step>, Vec<Step>)> {
			let read = events.iter().position(|event| *event == Event::Read)?;
			let steps = |events: &[Event]| {
				(events.iter())
					.filter_map(|event| match event {
						Event::Step(step) => Some(*step),
						Event::Read => None,
					})
					.collect()
			};
			Some((steps(&events[..read]), steps(&events[read + 1..])))
		}

		/// Whether the history may have dropped `key` already, by a drop or a fill handler: a group
		/// created after its drop reaches only the readers the drop has not settled yet, which on
		/// the publisher's own track may include one a relay's drop already settled, as
		/// `Requests::drop_groups` documents (moq-dev/moq#10454).
		fn recreates(events: &[Event], key: u64) -> bool {
			let below = (events.iter())
				.any(|event| matches!(event, Event::Step(Step::Append(held) | Step::Create(held)) if *held > key));
			(events.iter()).any(|event| match event {
				Event::Step(Step::DropGroups(start, end)) => (*start..*end).contains(&key),
				// A handler drops whatever a fill asks below the newest group.
				Event::Step(Step::Drop | Step::Refuse | Step::Ignore) => below,
				_ => false,
			})
		}

		/// Whether the publisher accepts every step, applied to a bare track.
		fn accepted(events: &[Event]) -> bool {
			let steps: Vec<Step> = (events.iter())
				.filter_map(|event| match event {
					Event::Step(step) => Some(*step),
					Event::Read => None,
				})
				.collect();
			kio::clock::sim::run_seeded(0, async move {
				let broadcast = moq_net::broadcast::Info::new().produce();
				let info = track::Info::default()
					.with_timescale(Timescale::MILLI)
					.with_max_age(Some(Duration::from_secs(3600)));
				let producer = broadcast.create_track("text", info).unwrap();
				let mut source = Publisher {
					producer: Some(producer),
					finished: None,
					writer: None,
					requests: Vec::new(),
				};
				steps.into_iter().all(|step| source.apply(step).is_ok())
			})
		}

		/// Obligations independent of what any reader observed. Appends and the last writer's
		/// release skip unproduced keys below the head. A dropping handler answers them as gaps.
		fn progress(&self, events: &[Event], ordered: &[String], arrived: &[String]) -> Result<(), String> {
			use std::collections::BTreeSet;

			let mut groups = BTreeSet::new();
			let mut gaps = BTreeSet::new();
			let mut skipped_to = 0;
			let mut dropping = false;
			let mut reading = false;
			for event in events {
				match *event {
					Event::Read => reading = true,
					Event::Step(Step::Append(key)) => {
						skipped_to = key;
						groups.insert(key);
					}
					Event::Step(Step::Create(key)) => {
						groups.insert(key);
					}
					Event::Step(Step::DropGroups(start, end)) => {
						gaps.extend(start.max(skipped_to)..end);
					}
					Event::Step(Step::Release) if !dropping => skipped_to = groups.last().copied().unwrap_or(0),
					Event::Step(Step::Drop) => dropping = true,
					// Readers already subscribed can take a group before the expiry wait.
					Event::Step(Step::Expire) if !reading && self.source == Source::Expiring => {
						while groups.len() > 1 {
							gaps.insert(groups.pop_first().unwrap());
						}
					}
					_ => {}
				}
			}

			// Finish skips the tail between the newest group and any higher drop.
			let finished = events.contains(&Event::Step(Step::Finish));
			let end = if finished {
				groups.last().copied().unwrap_or(0)
			} else {
				groups.last().max(gaps.last()).map_or(0, |key| key + 1)
			};
			let owed = (skipped_to..end).find(|k| !dropping && !groups.contains(k) && !gaps.contains(k));
			if finished {
				let blocked = events
					.iter()
					.any(|e| matches!(e, Event::Step(Step::Refuse | Step::Ignore)));
				if !blocked && owed.is_none() && ordered.iter().chain(arrived).any(|item| item == "hang") {
					return Err("finished track hung".into());
				}
				return Ok(());
			}

			for key in &groups {
				if !arrived.contains(&format!("group {key}")) {
					return Err(format!("arrival missed group {key}"));
				}
			}
			for key in 0..owed.unwrap_or(end) {
				if groups.contains(&key) {
					if !ordered.contains(&format!("group {key}")) {
						return Err(format!("ordered missed group {key}"));
					}
				} else if (gaps.contains(&key) || (dropping && key >= skipped_to))
					&& !ordered
						.iter()
						.filter_map(|item| parse_gap(item))
						.any(|(start, end, kind)| (start..end).contains(&key) && kind == "not found")
				{
					return Err(format!("ordered missed gap at {key}"));
				}
			}
			Ok(())
		}

		/// Every stalled read or divergence from the publisher's own read.
		fn differing(&self, events: &[Event]) -> Vec<String> {
			let Some((before, after)) = Self::split(events) else {
				return Vec::new();
			};
			let case = Case {
				name: "parity",
				pool: self.source.pool(),
				time: None,
				until: None,
				before: &before,
				after: &after,
				early: &[],
				ordered: &[],
				join: None,
			};
			let grouped = (before.iter()).any(|step| matches!(step, Step::Append(_) | Step::Create(_)));
			let warm = self.warm;
			// The warm reader reads the newest group, so it needs one.
			if warm && !grouped {
				return Vec::new();
			}
			kio::clock::sim::run_seeded(0, async move {
				let mut wrong = Vec::new();
				// Warming the publisher's own track is a read there too, which its pool
				// charges, so a warmed copy reads as a warmed publisher does.
				let mut direct = None;
				for (links, relay) in [(0, unbounded as fn() -> cache::Pool), (1, unbounded), (2, two)] {
					let observed = read(&case, links, warm, relay).await;
					if let Err(reason) = self.progress(events, &observed.1, &observed.2) {
						wrong.push(format!("{links} links, warm {warm}: {reason}: {observed:?}"));
					}
					if let Some(source) = &direct {
						if &observed != source {
							wrong.push(format!(
								"{links} links, warm {warm}, relay pool {:?}: {observed:?}, direct {source:?}",
								relay().capacity()
							));
						}
					} else {
						direct = Some(observed);
					}
				}
				wrong
			})
		}
	}

	impl History for Copies {
		type Event = Event;
		type Observation = Vec<String>;

		fn events(&self, _: &[Event], _: &Self::Observation, out: &mut Vec<Event>) {
			out.push(Event::Read);
			out.extend(self.alphabet.iter().map(|step| Event::Step(*step)));
		}

		fn replay(&self, events: &[Event], _: &mut klaw::ReplayCx) -> Result<Self::Observation, Disabled> {
			if let Some((&event, prior)) = events.split_last() {
				match event {
					Event::Read if prior.contains(&Event::Read) => return Err(Disabled),
					// Exclude the documented divergence for a group created after its drop.
					Event::Step(Step::Append(key) | Step::Create(key)) if Self::recreates(prior, key) => {
						return Err(Disabled);
					}
					Event::Step(_) if !Self::accepted(events) => return Err(Disabled),
					_ => {}
				}
			}
			Ok(self.differing(events))
		}

		fn invariant(&self, wrong: &Self::Observation) -> Result<(), &'static str> {
			if wrong.is_empty() {
				Ok(())
			} else {
				Err("CopiesReadAsTheSource")
			}
		}
	}

	/// Check every history, printing the shortest one any copy reads differently.
	fn explore(source: Source, depth: usize, alphabet: &'static [Step], warm: bool) -> klaw::Stats {
		let model = Copies { source, alphabet, warm };
		// `.config/nextest.toml` reserves as many threads.
		let threads = NonZeroUsize::new(4).unwrap();
		match klaw::history(model).up_to(depth).threads(threads).check() {
			Ok(report) => report.stats,
			Err(klaw::Error::Violation(violation)) => {
				panic!("{violation}: {:#?}", model.differing(violation.trace()));
			}
			Err(err) => panic!("{err:?}"),
		}
	}

	/// Every publisher step over keys 0 to 3, with a dropping fill handler and expiry.
	const STEPS: &[Step] = &[
		Step::Append(1),
		Step::Append(3),
		Step::Create(0),
		Step::Create(2),
		Step::DropGroups(1, 2),
		Step::Release,
		Step::Finish,
		Step::Drop,
		Step::Expire,
	];

	/// Appends, expiry, and a finish over two groups, deep enough that a read can follow or precede
	/// the expiry of a superseded group.
	const EXPIRING: &[Step] = &[Step::Append(1), Step::Append(3), Step::Expire, Step::Finish];

	/// Every history of up to five [`EXPIRING`] steps, read through cold relays from a publisher
	/// whose superseded groups expire: [`STEPS`] at depth 3 has no room for two appends, an
	/// expiry, and a read.
	#[test]
	fn cold_copies_read_as_the_source_after_expiry() {
		let stats = explore(Source::Expiring, 5, EXPIRING, false);
		assert!(stats.distinct > 50, "{stats:?}");
	}

	/// [`cold_copies_read_as_the_source_after_expiry`] through warmed copies, a test of its own so
	/// the two run in parallel.
	#[test]
	fn warm_copies_read_as_the_source_after_expiry() {
		let stats = explore(Source::Expiring, 5, EXPIRING, true);
		assert!(stats.distinct > 50, "{stats:?}");
	}

	/// Creates around a finish, deep enough for a group created below a finished end after a
	/// reader subscribed: [`STEPS`] at depth 3 has no room for two creates, a finish, and a read.
	const CREATING: &[Step] = &[Step::Create(0), Step::Create(2), Step::Release, Step::Finish];

	/// Every history of up to four [`CREATING`] steps, read through cold relays as from the
	/// publisher.
	#[test]
	fn cold_copies_read_as_the_source_around_a_finish() {
		let stats = explore(Source::Unbounded, 4, CREATING, false);
		assert!(stats.distinct > 50, "{stats:?}");
	}

	/// [`cold_copies_read_as_the_source_around_a_finish`] through warmed copies.
	#[test]
	fn warm_copies_read_as_the_source_around_a_finish() {
		let stats = explore(Source::Unbounded, 4, CREATING, true);
		assert!(stats.distinct > 50, "{stats:?}");
	}

	/// Every history of up to three steps, read through cold relays as from the publisher.
	#[test]
	fn cold_copies_read_as_the_source() {
		let stats = explore(Source::Unbounded, 3, STEPS, false);
		assert!(stats.distinct > 500, "{stats:?}");
	}

	/// [`cold_copies_read_as_the_source`] through copies a latest-group reader warmed first.
	#[test]
	fn warm_copies_read_as_the_source() {
		let stats = explore(Source::Unbounded, 3, STEPS, true);
		assert!(stats.distinct > 500, "{stats:?}");
	}

	/// [`cold_copies_read_as_the_source`] from a publisher whose groups expire.
	#[test]
	fn cold_copies_read_as_an_expiring_source() {
		let stats = explore(Source::Expiring, 3, STEPS, false);
		assert!(stats.distinct > 500, "{stats:?}");
	}

	/// [`warm_copies_read_as_the_source`] from a publisher whose groups expire.
	#[test]
	fn warm_copies_read_as_an_expiring_source() {
		let stats = explore(Source::Expiring, 3, STEPS, true);
		assert!(stats.distinct > 500, "{stats:?}");
	}
}
