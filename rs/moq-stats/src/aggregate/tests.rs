use std::time::Duration;

use super::*;

#[tokio::test(start_paused = true)]
async fn consumer_reads_a_published_totals_frame() {
	let (origin, driver) = moq_net::origin::Producer::new(Default::default());
	tokio::spawn(moq_net::clock::run(driver));
	let route = origin
		.route(".stats/node/a", moq_net::origin::RouteOptions::default())
		.unwrap();
	let track = route
		.broadcast()
		.create_track(
			TOTALS_TRACK,
			moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	let mut writer = moq_json::snapshot::Producer::new(track, Default::default());
	let mut frame = TotalsFrame::new();
	let mut traffic = Traffic::default();
	traffic.bytes = 7;
	frame.insert(
		String::new(),
		Totals {
			publisher: traffic,
			..Totals::default()
		},
	);
	writer
		.update(&frame, moq_net::Timestamp::from_millis(1).unwrap())
		.unwrap();

	let aggregate = Consumer::new(origin.consume(), Config::new()).unwrap();
	let mut totals = aggregate.totals();
	let received = totals.next().await.unwrap().unwrap();
	assert_eq!(received, frame);
}

#[test]
fn aggregate_rejects_zero_grace() {
	let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
	let origin = origin.consume();
	let result = Consumer::new(origin, Config::new().with_grace(Duration::ZERO));
	assert!(matches!(result, Err(crate::Error::ZeroGrace)));
}

#[test]
fn cumulative_traffic_merges_and_closes_open_pairs() {
	let mut total = Traffic::default();
	total.announces_started = 3;
	total.bytes = 10;
	let mut next = Traffic::default();
	next.announces_started = 2;
	next.bytes = 4;
	assert!(next.regressed(&total));
	Mergeable::merge(&mut total, next);
	assert_eq!(total.bytes, 14);
	assert_eq!(total.announces_started, 5);
	let retired = Mergeable::retire(total);
	assert_eq!(retired.announces_ended, retired.announces_started);
}
