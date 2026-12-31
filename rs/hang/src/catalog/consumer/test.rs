use super::*;
use moq_net::frame::Frame;
use std::str::FromStr;

#[test]
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
fn echo_prefix_cannot_escape_the_catalog_root() {
	let base = moq_net::Path::from_static("room/live");
	let mut catalog = Catalog::<()>::from_str(include_str!("../../../fixtures/catalog-stats-echo.json")).unwrap();
	assert!(check_resolvable(&base, &catalog).is_ok());
	let echo = catalog.echo.as_mut().unwrap();
	echo.path = moq_net::path::Relative::new("../viewers").unwrap();
	assert!(check_resolvable(&base, &catalog).is_ok());
	catalog.echo.as_mut().unwrap().path = moq_net::path::Relative::new("../../viewers").unwrap();
	assert!(matches!(
		check_resolvable(&base, &catalog),
		Err(crate::Error::EscapingBroadcast(_))
	));
}

#[test]
fn includes_cannot_escape_the_root() {
	let base = moq_net::Path::from_static("room/main.hang");
	for (reference, accepted) in [("./alice.hang", true), ("../alice.hang", true), ("../../escape", false)] {
		let json = serde_json::json!({ "include": { "alice": { "broadcast": reference } } }).to_string();
		let catalog = Catalog::<()>::from_str(&json).unwrap();
		match check_resolvable(&base, &catalog) {
			Ok(()) => assert!(accepted, "{reference} must be refused"),
			Err(crate::Error::EscapingBroadcast(_)) => assert!(!accepted, "{reference} must be accepted"),
			Err(err) => panic!("unexpected error: {err}"),
		}
	}
}

#[tokio::test]
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
async fn subscribe_validates_echo_prefix_before_yielding() {
	for (reference, accepted) in [("viewers", true), ("../../viewers", false)] {
		let mut info = moq_net::broadcast::Info::new();
		info.path = moq_net::Path::from_static("room/live");
		let broadcast = info.produce();
		let track = broadcast
			.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
			.unwrap();
		let mut consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
		let published = serde_json::json!({ "echo": { "path": reference } }).to_string();
		let group = track
			.append_group(Frame::new(moq_net::Timestamp::ZERO, published))
			.unwrap();
		group.finish().unwrap();
		let result = consumer.next().await;
		if accepted {
			assert!(result.unwrap().unwrap().value.echo.is_some());
		} else {
			assert!(matches!(result, Err(crate::Error::EscapingBroadcast(_))));
		}
	}
}

#[tokio::test]
async fn subscribe_reads_each_root_with_its_timestamp() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
		.unwrap();
	let mut consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
	for (channels, ms) in [(1, 1_500), (2, 3_000)] {
		let mut published = Catalog::default();
		published.audio.renditions.insert(
			"audio".into(),
			crate::catalog::AudioConfig::new(crate::catalog::AudioCodec::Opus, 48_000, channels),
		);
		let at = moq_net::Timestamp::from_millis(ms).unwrap();
		let group = track
			.append_group(Frame::new(at, published.to_json().unwrap()))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(
			consumer.next().await.unwrap(),
			Some(moq_json::Timed::new(published, at)),
			"the update applies at its frame's timestamp"
		);
	}
}

/// Updates that arrive together all reach a holding reader in order, however short its delay, since
/// reading what is here waits on nothing; an arrival reader takes only the newest.
#[tokio::test]
async fn a_holding_reader_reads_every_update_that_landed_since_it_joined() {
	// A reader `delay` behind the live edge (3s) plays from `3000 - delay`, so it needs the update
	// in effect there and every later one.
	for (delay, expected) in [
		(0, vec![3_000]),
		(999, vec![1_000, 2_000, 3_000]),
		(1_001, vec![1_000, 2_000, 3_000]),
	] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
			.unwrap();
		let mut consumer = Consumer::<()>::new(
			broadcast.consume().track(Catalog::DEFAULT_NAME).unwrap(),
			std::time::Duration::from_millis(delay),
		);
		for ms in [1_000, 2_000, 3_000] {
			let mut catalog = Catalog::<()>::default();
			catalog.sync.interval = Some(std::time::Duration::from_millis(ms));
			let group = track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(ms).unwrap(),
					catalog.to_json().unwrap(),
				))
				.unwrap();
			group.finish().unwrap();
		}
		drop(track.finish().unwrap());

		let mut read = Vec::new();
		while let Some(update) = consumer.next().await.unwrap() {
			read.push(update.at.as_millis().unwrap());
		}
		assert_eq!(read, expected, "a {delay}ms delay");
	}
}

#[tokio::test]
async fn a_refused_catalog_fails_the_subscribe() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let request = broadcast.reserve_track(Catalog::DEFAULT_NAME).unwrap();
	let consumer = broadcast.consume();
	let subscribing = Catalog::<()>::subscribe(&consumer);
	request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	assert!(matches!(
		subscribing.await,
		Err(crate::Error::Moq(moq_net::Error::Stream(
			moq_net::StreamError::NotFound
		)))
	));
}

#[tokio::test]
async fn a_dropped_track_fails_the_consumer() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
		.unwrap();
	let mut consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
	drop(track);
	assert!(matches!(
		consumer.next().await,
		Err(crate::Error::Moq(moq_net::Error::Dropped))
	));
}

/// A newest-only reader drains a finished snapshot before surfacing an abort discovered while
/// looking for a newer group. The second assertion is the negative control for the drain order.
#[tokio::test]
async fn newest_only_yields_held_snapshot_before_track_abort() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
		.unwrap();
	let mut consumer = Consumer::<()>::new(
		broadcast.consume().track(Catalog::DEFAULT_NAME).unwrap(),
		std::time::Duration::ZERO,
	);
	track
		.append_group(frame(0, r#"{"sync":{"interval":1000}}"#))
		.unwrap()
		.finish()
		.unwrap();
	drop(track);

	assert_eq!(
		consumer.next().await.unwrap().unwrap().value.sync.interval,
		Some(std::time::Duration::from_secs(1))
	);
	assert!(matches!(
		consumer.next().await,
		Err(crate::Error::Moq(moq_net::Error::Dropped))
	));
}

#[tokio::test]
async fn a_newer_version_is_a_typed_refusal() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
		.unwrap();
	let mut consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
	let group = track
		.append_group(Frame::new(moq_net::Timestamp::ZERO, r#"{"version":5,"video":[]}"#))
		.unwrap();
	group.finish().unwrap();
	assert!(matches!(
		consumer.next().await,
		Err(crate::Error::UnsupportedVersion(5))
	));
}

/// A hang catalog track, and a reader of it.
async fn track() -> (moq_net::track::Producer, Consumer) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
		.unwrap();
	let consumer = Catalog::<()>::subscribe(&broadcast.consume()).await.unwrap();
	(track, consumer)
}

fn frame(ms: u64, json: impl moq_net::IntoBytes) -> Frame {
	Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), json)
}

#[tokio::test]
async fn an_oversized_catalog_fails_the_reader() {
	let (track, mut consumer) = track().await;
	let sized = crate::catalog::limits_test::sized;
	track.append_group(frame(0, sized(1048576))).unwrap().finish().unwrap();
	consumer.next().await.unwrap().unwrap();
	track.append_group(frame(1, sized(1048577))).unwrap().finish().unwrap();
	assert!(matches!(consumer.next().await, Err(crate::Error::TooLarge(1048576))));
}

#[tokio::test]
async fn too_many_renditions_fail_the_reader() {
	let (track, mut consumer) = track().await;
	let json = |count| serde_json::to_vec(&crate::catalog::limits_test::renditions(count)).unwrap();
	track.append_group(frame(0, json(256))).unwrap().finish().unwrap();
	assert_eq!(consumer.next().await.unwrap().unwrap().value.audio.renditions.len(), 64);
	track.append_group(frame(1, json(257))).unwrap().finish().unwrap();
	assert!(matches!(
		consumer.next().await,
		Err(crate::Error::TooManyRenditions(256))
	));
}

/// A catalog group is one snapshot: a reader takes it at once and never reads past it.
#[tokio::test]
async fn a_group_is_read_no_further_than_its_snapshot() {
	for delay in [0, 10_000] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
			.unwrap();
		let mut consumer = Consumer::<()>::new(
			broadcast.consume().track(Catalog::DEFAULT_NAME).unwrap(),
			std::time::Duration::from_millis(delay),
		);
		let mut group = track.append_group(frame(0, r#"{"sync":{"interval":1000}}"#)).unwrap();
		group.write_frame(frame(1, r#"{"sync":{"interval":2000}}"#)).unwrap();
		let first = consumer.next().await.unwrap().unwrap().value;
		assert_eq!(first.sync.interval, Some(std::time::Duration::from_secs(1)));
		group.write_frame(frame(2, r#"{"sync":{"interval":3000}}"#)).unwrap();
		assert!(
			consumer.poll_next(&kio::Waiter::noop()).is_pending(),
			"a {delay}ms delay"
		);

		let next = track.append_group(frame(3, r#"{"sync":{"interval":4000}}"#)).unwrap();
		next.finish().unwrap();
		let second = consumer.next().await.unwrap().unwrap().value;
		assert_eq!(second.sync.interval, Some(std::time::Duration::from_secs(4)));
	}
}

/// History yields every snapshot in order, and catches up past one it can't read.
#[tokio::test]
async fn history_reads_every_snapshot_and_catches_up() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
		.unwrap();
	let write = |ms, json: &'static str| track.append_group(frame(ms, json)).unwrap().finish().unwrap();
	for ms in 1..4u64 {
		write(ms, "{}");
	}

	let mut consumer = Consumer::<()>::history(broadcast.consume().track(Catalog::DEFAULT_NAME).unwrap());
	let caught_up = |consumer: &mut Consumer| consumer.poll_caught_up(&kio::Waiter::noop()).is_ready();
	for ms in 1..4u64 {
		assert!(!caught_up(&mut consumer), "{ms} is still to be read");
		let next = consumer.next().await.unwrap().unwrap();
		assert_eq!(next.at.as_millis().unwrap(), u128::from(ms));
	}
	assert!(caught_up(&mut consumer));

	write(4, "{");
	assert!(!caught_up(&mut consumer), "the newest group is unread");
	assert!(consumer.poll_next(&kio::Waiter::noop()).is_pending());
	assert!(caught_up(&mut consumer), "it held no snapshot");

	drop(track.finish().unwrap());
	assert!(consumer.next().await.unwrap().is_none());
	assert!(caught_up(&mut consumer), "the track ended");
}

/// A scale-less catalog track has no media timeline, so both `history` and a non-zero delay apply
/// snapshots on arrival and never stall on unproven gaps between sparse group keys.
#[tokio::test(start_paused = true)]
async fn scaleless_history_skips_unproven_gaps_and_catches_up() {
	let unscaled = |key, ms: u64| {
		Frame::new(
			moq_net::Timestamp::unscaled(key),
			format!(r#"{{"sync":{{"interval":{ms}}}}}"#),
		)
	};
	let info = moq_net::track::Info::default().with_max_age(std::time::Duration::from_secs(30));

	for lazy in [false, true] {
		for delay in [None, Some(std::time::Duration::from_secs(5))] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let pending = lazy.then(|| broadcast.reserve_track(Catalog::DEFAULT_NAME).unwrap());
			let track = (!lazy).then(|| broadcast.create_track(Catalog::DEFAULT_NAME, info.clone()).unwrap());

			let handle = broadcast.consume().track(Catalog::DEFAULT_NAME).unwrap();
			let mut consumer = match delay {
				None => Consumer::<()>::history(handle),
				Some(delay) => Consumer::<()>::new(handle, delay),
			};
			let track = match pending {
				Some(request) => request.accept(info.clone()),
				None => track.unwrap(),
			};
			let requests = track.requests();

			requests.create_group(unscaled(0, 1_000)).unwrap().finish().unwrap();
			requests.create_group(unscaled(1, 2_000)).unwrap().finish().unwrap();

			let caught_up = |consumer: &mut Consumer| consumer.poll_caught_up(&kio::Waiter::noop()).is_ready();
			let first = match consumer.poll_next(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(update))) => update,
				other => panic!("lazy={lazy} delay={delay:?}: expected immediate snapshot, got {other:?}"),
			};
			assert_eq!(first.at, moq_net::Timestamp::unscaled(1));
			assert_eq!(first.value.sync.interval, Some(std::time::Duration::from_secs(2)));
			assert!(caught_up(&mut consumer), "lazy={lazy} delay={delay:?}: caught up at 1");

			// Sparse updates leave an unproven gap 2..750 while `requests` is held.
			requests.create_group(unscaled(750, 3_000)).unwrap().finish().unwrap();
			requests.create_group(unscaled(751, 4_000)).unwrap().finish().unwrap();
			assert!(!caught_up(&mut consumer), "lazy={lazy} delay={delay:?}: 751 is unread");
			let next = match consumer.poll_next(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(update))) => update,
				other => panic!("lazy={lazy} delay={delay:?}: sparse update stalled, got {other:?}"),
			};
			assert_eq!(next.at, moq_net::Timestamp::unscaled(751));
			assert_eq!(next.value.sync.interval, Some(std::time::Duration::from_secs(4)));
			assert!(
				caught_up(&mut consumer),
				"lazy={lazy} delay={delay:?}: caught up at 751"
			);
		}
	}
}
