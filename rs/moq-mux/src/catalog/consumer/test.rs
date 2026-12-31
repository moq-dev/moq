use super::*;

#[tokio::test(start_paused = true)]
async fn eof_releases_each_catalog_subscription() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let name = match format {
			CatalogFormat::Hang => hang::Catalog::DEFAULT_NAME,
			CatalogFormat::Msf => moq_msf::DEFAULT_NAME,
		};
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(name, hang::Catalog::default_track_info())
			.unwrap();
		let mut consumer = Consumer::<()>::new(&broadcast.consume(), format).await.unwrap();
		assert!(track.subscription().is_some(), "{format:?}: subscribed");
		drop(track.clone().finish().unwrap());
		assert!(consumer.next().await.unwrap().is_none());
		assert!(
			track.subscription().is_none(),
			"{format:?}: EOF must release its subscriber"
		);
		assert_eq!(consumer.format(), format);
		assert!(consumer.next().await.unwrap().is_none());
	}
}

/// Either encoding yields a snapshot at the timestamp the producer stamped it with.
#[tokio::test(start_paused = true)]
async fn each_format_yields_the_publish_timestamp() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut producer = super::super::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
		let mut consumer = Consumer::<()>::new(&broadcast.consume(), format).await.unwrap();

		let at = moq_net::Timestamp::from_millis(60_000).unwrap();
		producer
			.mutate(
				|catalog| {
					let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
					catalog.audio.renditions.insert("a".to_string(), config);
				},
				at,
			)
			.unwrap();

		let next = consumer.next().await.unwrap().expect("a snapshot");
		assert_eq!(next.at, at, "{format:?}");
		assert!(next.value.audio.renditions.contains_key("a"), "{format:?}");
	}
}

fn at(ms: u64) -> moq_net::Timestamp {
	moq_net::Timestamp::from_millis(ms).unwrap()
}

/// A catalog producer whose tracks a reader finds through the second handle.
fn published() -> (super::super::Producer, moq_net::broadcast::Producer) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let producer = super::super::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	(producer, broadcast)
}

fn list(producer: &mut super::super::Producer, name: &str, ms: u64) {
	let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	producer
		.mutate(
			|catalog| {
				catalog.audio.renditions.insert(name.to_string(), config);
			},
			at(ms),
		)
		.unwrap();
}

fn caught_up(consumer: &mut Consumer) -> bool {
	consumer.poll_caught_up(&kio::Waiter::noop()).is_ready()
}

/// History yields every snapshot in order, and catches up at the newest one on a live track.
#[tokio::test(start_paused = true)]
async fn history_yields_every_snapshot_and_catches_up() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let (mut producer, broadcast) = published();
		for (name, ms) in [("a", 1_000), ("b", 2_000), ("c", 3_000)] {
			list(&mut producer, name, ms);
		}

		let mut consumer = Consumer::<()>::history(&broadcast.consume(), format).await.unwrap();
		for (count, ms) in [(1, 1_000), (2, 2_000), (3, 3_000)] {
			assert!(!caught_up(&mut consumer), "{format:?}: {ms} is still to be read");
			let next = consumer.next().await.unwrap().expect("a snapshot");
			assert_eq!(next.at, at(ms), "{format:?}");
			assert_eq!(next.value.audio.renditions.len(), count, "{format:?}");
		}
		assert!(caught_up(&mut consumer), "{format:?}: nothing newer is published");

		list(&mut producer, "d", 4_000);
		assert!(!caught_up(&mut consumer), "{format:?}: a new snapshot is unread");
		assert_eq!(consumer.next().await.unwrap().unwrap().at, at(4_000), "{format:?}");
		assert!(caught_up(&mut consumer), "{format:?}");

		// The other constructors still read the newest alone.
		let mut newest = Consumer::<()>::new(&broadcast.consume(), format).await.unwrap();
		assert_eq!(newest.next().await.unwrap().unwrap().at, at(4_000), "{format:?}");
		assert!(newest.poll_next(&kio::Waiter::noop()).is_pending(), "{format:?}");
		assert!(caught_up(&mut newest), "{format:?}: the newest was read");

		producer.finish().unwrap();
		assert!(consumer.next().await.unwrap().is_none(), "{format:?}");
		assert!(caught_up(&mut consumer), "{format:?}: an ended track");
	}
}

/// A newest snapshot that is malformed, lost, or skipped still counts as read.
#[tokio::test(start_paused = true)]
async fn history_catches_up_past_a_newest_snapshot_it_cannot_read() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		for fault in ["malformed", "aborted", "skipped"] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast
				.create_track(format.track(), hang::Catalog::default_track_info())
				.unwrap();
			let snapshot = match format {
				CatalogFormat::Hang => hang::Catalog::<()>::default().to_json().unwrap(),
				CatalogFormat::Msf => r#"{"version":1,"tracks":[]}"#.to_string(),
			};
			let first = moq_net::frame::Frame::new(at(1), snapshot);
			track.append_group(first).unwrap().finish().unwrap();
			let group = track.append_group(moq_net::frame::Frame::new(at(2), "{")).unwrap();
			match fault {
				"malformed" => drop(group.finish().unwrap()),
				"aborted" => group.abort(),
				_ => group.skip(),
			}

			let mut consumer = Consumer::<()>::history(&broadcast.consume(), format).await.unwrap();
			assert_eq!(consumer.next().await.unwrap().unwrap().at, at(1), "{format:?} {fault}");
			assert!(
				consumer.poll_next(&kio::Waiter::noop()).is_pending(),
				"{format:?} {fault}"
			);
			assert!(caught_up(&mut consumer), "{format:?} {fault}: nothing more to read");
		}
	}
}

/// Newest-only readers drain a finished snapshot before surfacing a track abort for both catalog
/// encodings. The second assertion is the negative control for the drain order.
#[tokio::test(start_paused = true)]
async fn newest_only_yields_held_snapshot_before_track_abort() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(format.track(), hang::Catalog::default_track_info())
			.unwrap();
		let mut consumer = Consumer::<()>::new(&broadcast.consume(), format).await.unwrap();
		let payload = match format {
			CatalogFormat::Hang => hang::Catalog::<()>::default().to_json().unwrap(),
			CatalogFormat::Msf => r#"{"version":1,"tracks":[]}"#.to_string(),
		};
		track
			.append_group(moq_net::frame::Frame::new(at(1), payload))
			.unwrap()
			.finish()
			.unwrap();
		drop(track);

		assert_eq!(consumer.next().await.unwrap().unwrap().at, at(1), "{format:?}");
		assert!(
			matches!(consumer.next().await, Err(crate::Error::Moq(moq_net::Error::Dropped))),
			"{format:?}"
		);
	}
}

/// On a scale-less catalog track, `history` skips unproven gaps between sparse group keys without
/// waiting for `max_age` or `Ledger::GRACE`, and catches up immediately for both catalog formats.
#[tokio::test(start_paused = true)]
async fn scaleless_history_skips_unproven_gaps_for_both_formats() {
	let info = moq_net::track::Info::default().with_max_age(std::time::Duration::from_secs(30));
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track(format.track(), info.clone()).unwrap();
		let requests = track.requests();
		let payload = |name: &str| match format {
			CatalogFormat::Hang => {
				let mut catalog = hang::Catalog::<()>::default();
				let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
				catalog.audio.renditions.insert(name.to_string(), config);
				catalog.to_json().unwrap()
			}
			CatalogFormat::Msf => format!(
				r#"{{"version":1,"tracks":[{{"name":"{name}","packaging":"loc","role":"audio","codec":"opus","samplerate":48000,"channelConfig":"2","isLive":true}}]}}"#
			),
		};
		let write = |key, name| {
			requests
				.create_group(moq_net::frame::Frame::new(
					moq_net::Timestamp::unscaled(key),
					payload(name),
				))
				.unwrap()
				.finish()
				.unwrap();
		};
		write(0, "a");
		write(1, "b");

		let mut consumer = Consumer::<()>::history(&broadcast.consume(), format).await.unwrap();
		let first = match consumer.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(update))) => update,
			other => panic!("{format:?}: expected immediate snapshot, got {other:?}"),
		};
		assert_eq!(first.at, moq_net::Timestamp::unscaled(1), "{format:?}");
		assert!(first.value.audio.renditions.contains_key("b"), "{format:?}");
		assert!(caught_up(&mut consumer), "{format:?}: caught up at 1");

		// Sparse updates open an unproven gap 2..750 while `requests` is held.
		write(750, "c");
		write(751, "d");
		assert!(!caught_up(&mut consumer), "{format:?}: 751 is unread");
		let next = match consumer.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(update))) => update,
			other => panic!("{format:?}: sparse update stalled, got {other:?}"),
		};
		assert_eq!(next.at, moq_net::Timestamp::unscaled(751), "{format:?}");
		assert!(next.value.audio.renditions.contains_key("d"), "{format:?}");
		assert!(caught_up(&mut consumer), "{format:?}: caught up at 751");

		// A malformed newest snapshot across another unproven gap still counts as passed.
		requests
			.create_group(moq_net::frame::Frame::new(moq_net::Timestamp::unscaled(1750), "{"))
			.unwrap()
			.finish()
			.unwrap();
		assert!(consumer.poll_next(&kio::Waiter::noop()).is_pending(), "{format:?}");
		assert!(caught_up(&mut consumer), "{format:?}: caught up past malformed 1750");
	}
}
