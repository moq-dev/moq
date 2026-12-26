//! Untimed copies, whose sparse group keys look the same as lost groups.

use super::*;

/// The subscriptions the publisher served, across every track.
fn subscriptions(registry: &moq_net::stats::Registry) -> u64 {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.map(|(_, _, traffic)| traffic.subscriptions_started)
		.sum()
}

// Each group's key is its start in milliseconds, so most keys never hold one. Asking the publisher
// for those costs a round trip per group, which audio can't keep up with: neither watching the
// track nor reading a listed segment of many groups may.
#[tokio::test(start_paused = true)]
async fn sparse_keys_cost_no_recovery_subscriptions() {
	for (version, late) in [
		("moq-lite-05", false),
		("moq-lite-06", false),
		("moq-lite-05", true),
		("moq-lite-06", true),
	] {
		let context = format!("{version}, late {late}");
		let origin = produce_origin();
		let relay = produce_origin();
		let (_publisher, _subscriber, registry) = relay_publisher(&origin, &relay, version).await;
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = hls_catalog(&mut broadcast.broadcast().clone());
		catalog
			.mutate(
				|catalog| {
					catalog.video.renditions.insert("video0".into(), video_config());
				},
				None,
			)
			.unwrap();
		let video = broadcast.broadcast().create_track("video0", timed()).unwrap();
		// Four groups of two frames a segment.
		let publish = |start: u64| {
			let mut group = video.append_group(legacy_frame(start, true)).unwrap();
			group.write_frame(legacy_frame(start + 250, false)).unwrap();
			group.finish().unwrap();
		};
		let joined = if late { 5_000 } else { 0 };
		(0..joined).step_by(500).for_each(publish);

		let source = crate::resolved(&relay, "live").await;
		let broadcaster = Broadcaster::spawned(source, Config::default());
		let Some(renditions::Event::Added(rendition)) = broadcaster.renditions().next().await.unwrap() else {
			panic!("the catalog did not list the rendition");
		};
		let mut demand = video.demand();
		while !demand.wanted_changed().await.unwrap() {}
		kio::clock::sleep(Duration::from_secs(1)).await;
		let watching = subscriptions(&registry);
		for start in (joined..=12_000).step_by(500) {
			publish(start);
			kio::clock::sleep(Duration::from_millis(500)).await;
		}
		let rows = rendition.snapshot().segments;
		assert_eq!(rows.last().expect("listed").segment, 5, "{context}");
		assert!(rows.iter().all(|row| !row.gap), "{context}");
		assert_eq!(subscriptions(&registry), watching, "{context}: watching");

		let mut cursor = rendition.segments();
		for row in rows {
			let media = rendition.listed_segment(row.segment).await.unwrap().expect("media");
			let samples = sample_durations(&media).len();
			assert_eq!(samples, 8, "{context}: segment {}", row.segment);
			let recorded = cursor.next().await.unwrap().expect("a recorded segment");
			assert_eq!(recorded.segment, row.segment, "{context}");
			assert_eq!(recorded.media, Some(media), "{context}: segment {}", row.segment);
		}
		assert_eq!(subscriptions(&registry), watching, "{context}: reading");
	}
}
