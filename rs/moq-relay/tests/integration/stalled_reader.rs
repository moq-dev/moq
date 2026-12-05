//! A reader stalled before its first read, behind a relay [`Connection`](moq_relay::Connection)
//! that may open it only one group stream at a time: the groups its budget covers wait at the
//! relay for stream credit rather than being reset `Old`, and arrive in order once it resumes.

use std::task::Poll;
use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{Item, Range, Start, Subscription};
use moq_net::{Timescale, Timestamp, Version};
use moq_relay::sim;

use crate::memory;

/// Long enough that only a hang reaches it; simulated time skips straight there.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Groups published one per second while the reader is stalled, which resumes a second after
/// the last: group N is then `GROUPS - N` seconds old.
const GROUPS: u64 = 5;

/// A driver that does nothing while its gate is closed, like a starved process: its transport
/// stops accepting streams, so the stream credit it grants runs out.
struct Gated {
	driver: moq_net::Driver,
	gate: kio::Consumer<bool>,
}

impl moq_net::clock::Driver for Gated {
	fn poll(
		&mut self,
		now: moq_net::clock::Instant,
		waiter: &kio::Waiter,
	) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
		let open = self
			.gate
			.poll(waiter, |open| if **open { Poll::Ready(()) } else { Poll::Pending });
		match open {
			Poll::Pending => Ok(None),
			Poll::Ready(_) => self.driver.poll(now, waiter),
		}
	}
}

/// What an ordered reader read next.
#[derive(Debug)]
enum Read {
	/// A group read whole, by key.
	Group(u64),
	/// Keys given up on, and why.
	Gap(std::ops::Range<u64>, moq_net::Error),
}

/// Everything a reader subscribed with `budget` reads, in order, once it resumes from a
/// stall spanning every group.
async fn stalled_read(version: Version, budget: Duration) -> Vec<Read> {
	let auth = memory::public(&[""], &[], &[]);
	let cluster = memory::cluster();

	let publisher = sim::origin();
	let broadcast = publisher
		.route("live", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let info = moq_net::track::Info::default()
		.with_timescale(Timescale::SECOND)
		.with_max_age(None);
	let mut source = broadcast.broadcast().create_track("audio", info).unwrap();
	broadcast.announce().unwrap();
	let _publisher = memory::connect(
		moq_net::Client::new().with_publisher(publisher.consume()),
		version,
		&cluster,
		&auth,
	)
	.await
	.unwrap();

	let gate = kio::Producer::new(true);
	let mut link = moq_net::transport::memory::Config::default();
	// One for groups, past the control stream lite-07 and moq-transport keep open.
	let held = usize::from(!version.is_lite() || version.to_string() == "moq-lite-07");
	link.max_concurrent_uni_streams = Some(1 + held);
	let viewer = sim::origin();
	let (_subscriber, driver) = memory::connect_over(
		moq_net::Client::new().with_subscriber(viewer.clone()),
		version,
		link,
		&cluster,
		&auth,
	)
	.await
	.unwrap();
	let gate_consumer = gate.consume();
	drop(kio::clock::sim::spawn(moq_net::clock::run(Gated {
		driver,
		gate: gate_consumer,
	})));

	let remote = kio::clock::timeout(TIMEOUT, viewer.consume().follow("live", None).unwrap().available())
		.await
		.expect("the broadcast never resolved")
		.unwrap()
		.unwrap();
	let range = Range::from(Start::Live {
		min: None,
		max: Some(budget),
	});
	let subscription = Subscription::default().with_ranges([range]);
	let mut reader = remote
		.track("audio")
		.unwrap()
		.subscribe(subscription)
		.await
		.unwrap()
		.ordered();
	kio::clock::timeout(TIMEOUT, async {
		while source.subscription_changed().await.unwrap().is_none() {}
	})
	.await
	.expect("the relay never subscribed upstream");

	*gate.write().ok().unwrap() = false;
	for key in 0..GROUPS {
		let group = source
			.append_group(Frame::new(Timestamp::new(key, Timescale::SECOND).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
	}
	let _source = source.finish().unwrap();
	*gate.write().ok().unwrap() = true;

	// Read until the track ends, so a skipped group can't be one that merely arrived late.
	let mut items = Vec::new();
	while let Some(item) = kio::clock::timeout(TIMEOUT, reader.next_item())
		.await
		.unwrap_or_else(|_| panic!("{version}: the track never finished, after {items:?}"))
		.unwrap()
	{
		match item {
			Item::Group(mut group) => {
				let key = group.start;
				let frame = group.read_frame().await;
				assert!(
					frame.is_ok_and(|frame| frame.is_some()),
					"{version}: group {key} was cut short"
				);
				items.push(Read::Group(key));
			}
			Item::Gap { range, error, .. } => items.push(Read::Gap(range, error)),
			_ => panic!("{version}: an item that is neither a group nor a gap"),
		}
	}
	items
}

/// Every group the stall left within the budget arrives, in order, with no gap.
#[kio::test]
async fn a_stalled_reader_within_budget_gets_every_group_in_order() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22", "moq-transport-23"] {
		let version: Version = version.parse().unwrap();
		let items = stalled_read(version, Duration::from_secs(10)).await;
		let keys: Vec<_> = items
			.iter()
			.map(|read| match read {
				Read::Group(key) => *key,
				Read::Gap(..) => panic!("{version}: a group within the budget was skipped: {items:?}"),
			})
			.collect();
		assert_eq!(keys, (0..GROUPS).collect::<Vec<_>>(), "{version}");
	}
}

/// With a budget shorter than the stall, the groups that waited for credit past it are
/// reported as one `Old` gap, and the rest still arrive. Group 0 took the one free credit as
/// the stall began. moq-transport carries no subscriber budget, so it is not run.
#[kio::test]
async fn a_stalled_reader_past_budget_skips_what_aged_out_as_old() {
	for version in ["moq-lite-06", "moq-lite-07"] {
		let version: Version = version.parse().unwrap();
		let items = stalled_read(version, Duration::from_millis(1500)).await;
		let [Read::Group(0), Read::Gap(gap, error), Read::Group(3), Read::Group(4)] = items.as_slice() else {
			panic!("{version}: expected group 0, a gap over 1..3, then 3 and 4: {items:?}");
		};
		assert_eq!(*gap, 1..3, "{version}: {items:?}");
		assert!(
			matches!(error, moq_net::Error::Stream(moq_net::StreamError::Old)),
			"{version}: the gap is not Old: {items:?}"
		);
	}
}
