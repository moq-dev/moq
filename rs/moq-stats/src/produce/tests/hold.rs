//! [`Publisher::hold`]: nothing announced until the hold drops, and the registry drained meanwhile.

use super::*;

/// The paths the registry still holds a row for, once the publisher has drained.
fn rows(registry: &Registry) -> Vec<String> {
	let mut report = Report::default();
	registry.report(&mut report, Instant::now());
	report.traffic.iter().map(|entry| entry.path.to_string()).collect()
}

fn scoped(registry: &Registry, root: &str) -> moq_net::stats::Session {
	let root = Path::new(root).unwrap();
	registry
		.tier(Tier::default())
		.session(moq_net::stats::SessionInfo::new(root.clone()).with_root(root))
}

/// Rows that end while held leave the registry on the next drain, and the totals announced
/// at the release still carry them. Every level's view waits, and
/// a root whose session leaves and returns meanwhile keeps its counters.
#[tokio::test(start_paused = true)]
async fn a_held_publisher_drains_but_announces_nothing() {
	let origin = produce_origin();
	let mut events = origin.consume().with_hidden(true).routes();
	let config = Config::new(origin.clone());
	let (producer, mut publisher) = Producer::new(config).unwrap();
	hold_whole(producer.registry());
	let hold = publisher.hold();
	tokio::spawn(publisher.run());
	let registry = producer.registry();

	for path in ["acme/one", "acme/two"] {
		let session = scoped(registry, "acme");
		drive_tick().await;
		drop(feed(registry, Tier::default(), path, true, 1, 100).await);
		drive_tick().await;
		assert_eq!(rows(registry), [""; 0], "a finished row outlived the drain");
		drop(session);
		// The closing row, then a drain with no row for the root at all.
		drive_tick().await;
		drive_tick().await;
	}
	let _session = scoped(registry, "acme");
	drive_tick().await;
	assert_eq!(take_identities(&mut events), [], "announced while held");
	assert!(origin.consume().request(".stats/node", None).await.is_err());

	drop(hold);
	drive_tick().await;
	let announced = take_identities(&mut events);
	let mut paths: Vec<_> = announced
		.iter()
		.map(|(path, active, _)| (path.as_str(), *active))
		.collect();
	paths.sort_unstable();
	assert_eq!(paths, [(".stats/node", true), ("acme/.stats/node", true)]);
	for path in paths.iter().map(|(path, _)| *path) {
		let stats = origin.consume().request(path, None).await.expect("resolve");
		let mut totals: Reader<TotalsFrame> = Reader::new(stats.track(crate::TOTALS_TRACK).unwrap());
		drive_tick().await;
		let totals = &totals.try_last().expect("a frame")[""];
		assert_eq!(totals.publisher.bytes, 200, "{path}: lost what ended while held");
	}
}

/// A producer that finishes, or loses its last clone, while held ends its publisher without
/// ever announcing, whatever the hold does next.
#[tokio::test(start_paused = true)]
async fn ending_while_held_announces_nothing() {
	for finish in [true, false] {
		let origin = produce_origin();
		let mut events = origin.consume().with_hidden(true).routes();
		let (producer, mut publisher) = Producer::new(Config::new(origin.clone())).unwrap();
		hold_whole(producer.registry());
		let hold = publisher.hold();
		let publisher = tokio::spawn(publisher.run());
		drive_tick().await;
		if finish {
			producer.finish();
		} else {
			drop(producer);
		}
		drive_tick().await;
		assert!(publisher.is_finished(), "finish {finish}: the hold kept the publisher");
		drop(hold);
		drive_tick().await;
		assert_eq!(take_identities(&mut events), [], "finish {finish}");
	}
}
