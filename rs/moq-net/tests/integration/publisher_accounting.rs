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
use moq_net::track::{Item, Order, Subscription};
use moq_net::{Timescale, Timestamp, Version, cache, origin, track};

use crate::WithMax as _;
use crate::support::EveryRange as _;
use crate::support::harness::{peer, spawn};
use crate::support::keys;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Long enough for every reader to park on whatever it still waits for, past a relay's
/// arrival grace (one second), so a pending key is not merely still within it.
const SETTLE: Duration = Duration::from_secs(3);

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
#[derive(Clone, Copy)]
enum Step {
	/// Create a group through the publisher's held `Requests` handle, below the head or not.
	Create(u64),
	Append(u64),
	/// Drop these keys as not found through the publisher's held `Requests` handle.
	DropGroups(u64, u64),
	/// Drop the `Requests` handle `Create` holds, the last one in cases with no handler.
	Release,
	Finish,
	/// Keep a `Requests` handle that names every fill's groups dropped.
	Drop,
	/// Keep a `Requests` handle that refuses every fill for now, recording nothing.
	Refuse,
	/// Keep a `Requests` handle that lets every fill go unanswered.
	Ignore,
}

struct Case {
	name: &'static str,
	/// The publisher's pool, so a small one evicts.
	pool: fn() -> cache::Pool,
	/// The time both readers start from, or the oldest key.
	time: Option<u64>,
	/// The time both readers stop at, including its group, or none.
	until: Option<u64>,
	before: &'static [Step],
	after: &'static [Step],
	/// Everything the ordered reader reads before `after` runs.
	early: &'static [&'static str],
	/// Everything the ordered reader reads, ending with `end`.
	ordered: &'static [&'static str],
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
	fn writer(&mut self) -> &track::Requests {
		self.writer
			.get_or_insert_with(|| match (&self.producer, &self.finished) {
				(Some(producer), _) => producer.requests(),
				(None, Some(finished)) => finished.requests(),
				(None, None) => unreachable!(),
			})
	}

	fn run(&mut self, steps: &[Step]) {
		for step in steps {
			match *step {
				Step::Create(key) => {
					let group = self.writer().create_group(Frame::new(at(key), vec![0u8; 64]));
					group.unwrap().finish().unwrap();
				}
				Step::DropGroups(start, end) => self.writer().drop_groups(start..end),
				Step::Append(key) => {
					let producer = self.producer.as_ref().unwrap();
					producer
						.append_group(Frame::new(at(key), vec![0u8; 64]))
						.unwrap()
						.finish()
						.unwrap();
				}
				Step::Release => drop(self.writer.take()),
				Step::Finish => self.finished = Some(self.producer.take().unwrap().finish().unwrap()),
				Step::Drop | Step::Refuse | Step::Ignore => {
					let step = *step;
					let requests = self.producer.as_ref().unwrap().requests();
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
			}
		}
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
async fn read(case: &Case, links: u64, warm: bool) -> (Vec<String>, Vec<String>, Vec<String>) {
	let version: Version = "moq-lite-07-wip".parse().unwrap();
	let publisher = origin(1, (case.pool)());
	let mut hops = vec![publisher.clone()];
	let mut pairs = Vec::new();
	for hop in 1..=links {
		let next = origin(hop + 1, cache::Pool::unbounded());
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
	source.run(case.before);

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
	source.run(case.after);
	let finished = kio::clock::timeout(TIMEOUT, async {
		ordered_task.await.unwrap();
		arrival_task.await.unwrap();
	})
	.await;
	let mut ordered = items.lock().unwrap().clone();
	let mut arrived = arrivals.lock().unwrap().clone();
	if finished.is_err() {
		ordered.push("hang".to_string());
		arrived.push("hang".to_string());
	}
	arrived.sort();
	drop(pairs);
	drop(source);
	(coalesce(early), coalesce(ordered), arrived)
}

async fn check(case: Case) {
	let mut wrong = Vec::new();
	let want_arrived: Vec<String> = {
		let read = case.join.as_ref().map_or(case.ordered, |join| join.arrived);
		let mut groups: Vec<String> = read
			.iter()
			.filter(|item| item.starts_with("group") || **item == "end")
			.map(|item| item.to_string())
			.collect();
		groups.sort();
		groups
	};
	for links in [0, 1, 2] {
		for warm in [false, true] {
			let (early, ordered, arrived) = read(&case, links, warm).await;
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

/// A pool that holds only the newest two of these groups.
fn two() -> cache::Pool {
	cache::Pool::new(cache::Config::default().with_capacity(5000))
}

/// A time start inside a group the publisher's cache evicted, with no fill handler to bring it
/// back: every path names the keys from the time to the next group held not found, and a relay
/// starts the range there rather than at that group, which would pass over them.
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
		early: &["gap 2500..3000 not found", "group 3000", "group 4000"],
		ordered: &["gap 2500..3000 not found", "group 3000", "group 4000", "end"],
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
	// A warmed copy of a finished track still has to ask upstream to place the time.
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
		early: &["gap 2500..2901 not found", "end"],
		ordered: &["gap 2500..2901 not found", "end"],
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
