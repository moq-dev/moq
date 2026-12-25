use super::*;
use crate::catalog::{Config, Producer};

fn ms(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

/// A broadcast whose catalog adds the audio rendition named after each of `at`, in milliseconds.
fn published(at: &[u64]) -> (moq_net::broadcast::Producer, Producer) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut producer = Producer::<()>::new(&mut broadcast, Config::default()).unwrap();
	for at in at {
		update(&mut producer, *at);
	}
	(broadcast, producer)
}

fn update(producer: &mut Producer, at: u64) {
	let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	producer
		.mutate(
			|catalog| {
				catalog.audio.renditions.clear();
				catalog.audio.renditions.insert(at.to_string(), config);
			},
			ms(at),
		)
		.unwrap();
}

/// Every update read over `span`, by its timestamp in milliseconds.
async fn read(broadcast: &moq_net::broadcast::Producer, format: CatalogFormat, span: Range<Option<u64>>) -> Vec<u64> {
	let span = span.start.map(ms)..span.end.map(ms);
	let mut history = History::<()>::new(&broadcast.consume(), format, span);
	let mut read = Vec::new();
	while let Some(update) = history.next().await.unwrap() {
		let at = update.at.as_millis().unwrap() as u64;
		assert!(
			update.value.audio.renditions.is_empty() || update.value.audio.renditions.contains_key(&at.to_string()),
			"each update keeps its own timestamp"
		);
		read.push(at);
	}
	read
}

/// It starts at the update in force at the span's start and ends with the one in force at its
/// end, or the newest published, whether or not the catalog may still change.
#[tokio::test(start_paused = true)]
async fn a_span_reads_each_update_in_force() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let (broadcast, producer) = published(&[1_000, 2_000, 3_000, 4_000]);
		for finished in [false, true] {
			if finished {
				producer.clone().finish().unwrap();
			}
			let all = read(&broadcast, format, None..None).await;
			assert!(all.ends_with(&[1_000, 2_000, 3_000, 4_000]), "{format:?}: {all:?}");
			assert_eq!(read(&broadcast, format, Some(2_500)..Some(3_500)).await, [2_000, 3_000]);
			assert_eq!(read(&broadcast, format, Some(3_000)..Some(3_000)).await, [3_000]);
			assert_eq!(read(&broadcast, format, Some(2_500)..None).await, [2_000, 3_000, 4_000]);
			assert_eq!(read(&broadcast, format, Some(9_000)..None).await, [4_000]);
		}
	}
}

/// An update published while it reads is a later one, which it leaves out.
#[tokio::test(start_paused = true)]
async fn an_update_after_subscribing_is_left_out() {
	let (broadcast, mut producer) = published(&[1_000]);
	let mut history = History::<()>::new(&broadcast.consume(), CatalogFormat::Hang, Some(ms(1_000))..None);
	assert_eq!(history.next().await.unwrap().unwrap().at, ms(1_000));
	assert!(history.next().await.unwrap().is_none());
	update(&mut producer, 2_000);
	assert!(history.next().await.unwrap().is_none());

	// One published before it reached the newest it subscribed to is as late.
	let mut history = History::<()>::new(&broadcast.consume(), CatalogFormat::Hang, Some(ms(1_000))..None);
	assert_eq!(history.next().await.unwrap().unwrap().at, ms(1_000));
	update(&mut producer, 3_000);
	assert_eq!(history.next().await.unwrap().unwrap().at, ms(2_000));
	assert!(history.next().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn an_unparsable_update_is_skipped() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(format.track(), hang::Catalog::default_track_info())
			.unwrap();
		let valid = match format {
			CatalogFormat::Hang => serde_json::to_string(&hang::Catalog::<()>::default()).unwrap(),
			CatalogFormat::Msf => r#"{"version":1,"tracks":[]}"#.to_string(),
		};
		for (at, payload) in [(0, valid.clone()), (1_000, "{".to_string()), (2_000, valid)] {
			let group = track.append_group(moq_net::frame::Frame::new(ms(at), payload)).unwrap();
			drop(group.finish_at(at + 1).unwrap());
		}
		assert_eq!(read(&broadcast, format, None..None).await, [0, 2_000], "{format:?}");
	}
}

/// When the update in force at the span's start can't be read, the one before it answers, however
/// far back.
#[tokio::test(start_paused = true)]
async fn a_span_starts_before_an_unreadable_update() {
	for finished in [false, true] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let format = CatalogFormat::Hang;
		let track = broadcast
			.create_track(format.track(), hang::Catalog::default_track_info().with_max_age(None))
			.unwrap();
		let valid = serde_json::to_string(&hang::Catalog::<()>::default()).unwrap();
		for (at, payload) in [
			(5_000, valid.clone()),
			(100_000, "{".to_string()),
			(130_000, valid),
			(150_000, "{".to_string()),
		] {
			let group = track.append_group(moq_net::frame::Frame::new(ms(at), payload)).unwrap();
			drop(group.finish().unwrap());
		}
		let _finished = finished.then(|| track.clone().finish().unwrap());
		assert_eq!(read(&broadcast, format, Some(120_000)..None).await, [5_000, 130_000]);
		assert_eq!(read(&broadcast, format, Some(120_000)..Some(125_000)).await, [5_000]);
		assert_eq!(read(&broadcast, format, Some(160_000)..None).await, [130_000]);
		// Nothing was in force yet.
		assert_eq!(read(&broadcast, format, Some(1_000)..Some(6_000)).await, [5_000]);
	}
}

#[tokio::test(start_paused = true)]
async fn a_missing_catalog_fails() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut history = History::<()>::new(&broadcast.consume(), CatalogFormat::Hang, None..None);
	assert!(history.next().await.is_err());
}
