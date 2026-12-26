use super::*;

#[test]
fn replayed_groups_cannot_refresh_status() {
	let mut reader = Reader::default();
	let mut newest = None;
	assert_eq!(reader.arrive(&mut newest, 4, 90, 100), None);
	for sequence in [4, 3] {
		assert_eq!(reader.arrive(&mut newest, sequence, 110, 120), None);
		assert_eq!(
			(reader.groups, reader.last, reader.last_produced),
			(1, Some(100), Some(90))
		);
	}
	// A newer cached group advances the sequence but carries its original production time.
	assert_eq!(reader.arrive(&mut newest, 6, 95, 130), Some((100, Some(1))));
	assert_eq!(reader.last_produced, Some(95));
	// A new identity starts its own sequence, preserving the cross-identity gap.
	assert_eq!(reader.arrive(&mut None, 0, 140, 150), Some((130, None)));
	assert_eq!(
		(reader.groups, reader.last, reader.last_produced),
		(3, Some(150), Some(140))
	);
}

/// Groups carry cadence timestamps, so a stall or a fractional interval must not leave them behind.
#[tokio::test]
async fn produce_keeps_to_its_cadence() {
	tokio::time::pause();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = broadcast.create_track("test", info).unwrap();
	let mut consumer = broadcast.consume().track("test").unwrap();
	let base = millis();
	let task = tokio::spawn(produce(track, Duration::from_micros(2_500)));
	tokio::task::yield_now().await;
	// One jump, so the producer misses every tick inside it.
	tokio::time::advance(Duration::from_secs(2)).await;
	kio::clock::sleep(Duration::from_millis(1)).await;
	assert_eq!(consumer.largest().await.unwrap().group, base + 2_000);
	task.abort();
}
