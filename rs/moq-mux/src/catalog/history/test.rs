use super::*;
pub(crate) use crate::test_support::history::*;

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
