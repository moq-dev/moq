use super::*;
use moq_net::{Timestamp, frame::Frame};

#[tokio::test]
async fn reads_the_latest_still_then_each_newer_one() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut track = broadcast
		.create_track("thumbnail", moq_net::track::Info::default())
		.unwrap();
	track.write_frame(Frame::new(Timestamp::unscaled(0), "old")).unwrap();
	track.write_frame(Frame::new(Timestamp::unscaled(1), "new")).unwrap();

	let mut consumer = Consumer::new(broadcast.consume().track("thumbnail").unwrap());
	let still = consumer.next().await.unwrap().unwrap();
	assert_eq!(still.payload, "new");
	assert_eq!(still.timestamp, Timestamp::unscaled(1));
	assert!(consumer.poll_next(&kio::Waiter::noop()).is_pending());

	track.write_frame(Frame::new(Timestamp::unscaled(2), "newer")).unwrap();
	assert_eq!(consumer.next().await.unwrap().unwrap().payload, "newer");

	let _finished = track.finish().unwrap();
	assert!(consumer.next().await.unwrap().is_none());
}

/// `latest` passes over the stills that landed since the last read, which `next` returns in turn.
#[tokio::test]
#[expect(deprecated, reason = "tests the deprecated read")]
async fn latest_drains_to_the_newest_still() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = moq_net::track::Info::default().with_max_age(None);
	let mut track = broadcast.create_track("thumbnail", info).unwrap();
	let mut latest = Consumer::new(broadcast.consume().track("thumbnail").unwrap());
	let mut next = Consumer::new(broadcast.consume().track("thumbnail").unwrap());
	for at in 0..3 {
		let still = Frame::new(Timestamp::unscaled(at), at.to_string());
		track.write_frame(still).unwrap();
	}
	assert_eq!(latest.latest().await.unwrap().unwrap().payload, "2");
	assert!(latest.poll_latest(&kio::Waiter::noop()).is_pending());
	for at in ["0", "1", "2"] {
		assert_eq!(next.next().await.unwrap().unwrap().payload, at);
	}
}

#[tokio::test]
async fn waits_for_the_first_still() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut track = broadcast
		.create_track("thumbnail", moq_net::track::Info::default())
		.unwrap();
	let mut consumer = Consumer::new(broadcast.consume().track("thumbnail").unwrap());
	assert!(consumer.poll_next(&kio::Waiter::noop()).is_pending());
	track.write_frame(Frame::new(Timestamp::unscaled(0), "first")).unwrap();
	assert_eq!(consumer.next().await.unwrap().unwrap().payload, "first");
}

#[tokio::test]
async fn a_failed_still_is_skipped_for_the_next() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut track = broadcast
		.create_track("thumbnail", moq_net::track::Info::default())
		.unwrap();
	let mut consumer = Consumer::new(broadcast.consume().track("thumbnail").unwrap());

	// A still still arriving when it is given up, as one a newer sample supersedes mid-transfer.
	let mut partial = track
		.append_frame(moq_net::frame::Info {
			size: 8,
			timestamp: Timestamp::unscaled(0),
		})
		.unwrap();
	partial.write("half").unwrap();
	assert!(consumer.poll_next(&kio::Waiter::noop()).is_pending());
	partial.abort();

	track.write_frame(Frame::new(Timestamp::unscaled(1), "whole")).unwrap();
	assert_eq!(consumer.next().await.unwrap().unwrap().payload, "whole");
}

/// What one read of a track returns, as `js/hang` also checks it.
#[derive(serde::Deserialize)]
struct Case {
	name: String,
	timescale: Option<u64>,
	/// Whether the publisher keeps every still, or only the newest.
	history: bool,
	/// Each still's timestamp in the track's timescale, or its key without one.
	stills: Vec<u64>,
	finished: bool,
	/// The range to read in milliseconds, or null to join live.
	range: Option<Span>,
	/// The timestamps read, or null for an error.
	read: Option<Vec<u64>>,
	/// Whether the read then ends, rather than waiting for more.
	ends: bool,
}

#[derive(serde::Deserialize)]
struct Span {
	start: u64,
	end: Option<u64>,
}

// The corpus js/hang also loads, so both languages read the same stills.
#[test]
fn reads_match_the_shared_fixture() {
	let cases: Vec<Case> = serde_json::from_str(include_str!("../../fixtures/thumbnail-read.json")).unwrap();
	assert!(!cases.is_empty());
	for case in cases {
		let name = &case.name;
		let mut info = moq_net::track::Info::default();
		info.timescale = case.timescale.map(|scale| moq_net::Timescale::new(scale).unwrap());
		info.max_age = (!case.history).then_some(std::time::Duration::ZERO);
		let broadcast = moq_net::broadcast::Info::new().produce();
		let mut track = broadcast.create_track("thumbnail", info).unwrap();
		for at in &case.stills {
			let timestamp = match case.timescale {
				Some(scale) => Timestamp::from_scale(*at, scale).unwrap(),
				None => Timestamp::unscaled(*at),
			};
			track.write_frame(Frame::new(timestamp, at.to_string())).unwrap();
		}
		// Either way the track stays published until the read is checked.
		let _track = match case.finished {
			true => (None, Some(track.finish().unwrap())),
			false => (Some(track), None),
		};

		let consumer = broadcast.consume().track("thumbnail").unwrap();
		let mut consumer = match case.range {
			Some(Span { start, end }) => Consumer::range(
				consumer,
				Timestamp::from_millis(start).unwrap(),
				end.map(|end| Timestamp::from_millis(end).unwrap()),
			),
			None => Consumer::new(consumer),
		};
		let waiter = kio::Waiter::noop();
		let Some(expected) = case.read else {
			assert!(matches!(consumer.poll_next(&waiter), Poll::Ready(Err(_))), "{name}");
			continue;
		};
		for at in expected {
			let Poll::Ready(Ok(Some(still))) = consumer.poll_next(&waiter) else {
				panic!("{name}: no still at {at}");
			};
			assert_eq!(still.payload, at.to_string(), "{name}");
			assert_eq!(still.timestamp.value(), at, "{name}");
		}
		match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(None)) => assert!(case.ends, "{name}: ended"),
			Poll::Pending => assert!(!case.ends, "{name}: never ended"),
			other => panic!("{name}: {other:?}"),
		}
	}
}
