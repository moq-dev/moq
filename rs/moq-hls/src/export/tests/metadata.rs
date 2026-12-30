use super::avc::avc1;
use super::*;
use hang::catalog::Container;
use moq_mux::container::loc;

const IDR: &[u8] = &[0, 0, 0, 2, 0x65, 0x88];

fn probes(rendition: &Rendition) -> u64 {
	rendition.probes.load(std::sync::atomic::Ordering::Relaxed)
}

fn sent(registry: &moq_net::stats::Registry) -> u64 {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.map(|(_, _, traffic)| traffic.bytes)
		.sum()
}

// Drive the real media watchers with a catalog supplied directly, so even one payload byte on
// either hop is attributable to a media track. A viewer then asks for only the first rung.
#[tokio::test(start_paused = true)]
async fn unwatched_renditions_cross_two_hops_without_payload() {
	let origin = produce_origin();
	let mut config = moq_net::origin::Config::default();
	config.proxy = true;
	let (middle, driver) = moq_net::origin::Producer::new(config);
	tokio::spawn(moq_net::clock::run(driver));
	let edge = produce_origin();
	let upstream = relay_publisher(&origin, &middle, "moq-lite-07").await;
	let downstream = relay_publisher(&middle, &edge, "moq-lite-07").await;
	let bill = || [sent(&upstream.2), sent(&downstream.2)];
	let broadcast = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
	let mut catalog = moq_mux::catalog::hang::Catalog::default();
	let tracks = ["low", "high"].map(|name| {
		catalog.video.renditions.insert(name.to_string(), avc1());
		broadcast.broadcast().create_track(name, timed()).unwrap()
	});
	broadcast.announce().unwrap();
	let source = crate::resolved(&edge, "live").await;
	let set = renditions::Producer::spawned(Config::default().window);
	set.sync(&source, &catalog);
	for track in &tracks {
		let mut demand = track.demand();
		while !demand.wanted() {
			demand.wanted_changed().await.unwrap();
		}
		create_with(
			track,
			hang::container::Frame {
				timestamp: moq_net::Timestamp::ZERO,
				payload: bytes::Bytes::from_static(IDR),
			},
		)
		.finish_at(2_000)
		.unwrap();
	}
	catalog.sync.interval = Some(INTERVAL);
	set.sync(&source, &catalog);
	let [low, high] = ["low", "high"].map(|name| set.get(Kind::Video, name).unwrap());
	for rendition in [&low, &high] {
		rendition.playable().await;
		assert!(rendition.media_playlist(None).unwrap().unwrap().contains("#EXTINF"));
	}
	assert_eq!(bill(), [0, 0]);
	let fragment = low.listed_segment(0).await.unwrap().unwrap();
	assert_eq!(&fragment[4..8], b"moof");
	assert_eq!(bill(), [(IDR.len() + 1) as u64; 2]);
	assert_eq!([probes(&low), probes(&high)], [0, 0]);
}

#[tokio::test(start_paused = true)]
async fn a_lone_frame_with_no_later_end_is_a_pause() {
	for container in [Container::Legacy, Container::Raw, Container::Loc] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = joined();
		let mut config = avc1();
		config.container = container.clone();
		catalog.video.renditions.insert("video".into(), config);
		let set = Groups::export(&broadcast, &catalog);
		let rendition = set.get(Kind::Video, "video").unwrap();
		let track = broadcast.create_track("video", timed()).unwrap();
		let frame = |ms, payload: &'static [u8]| {
			let timestamp = moq_net::Timestamp::from_millis(ms).unwrap();
			let payload = bytes::Bytes::from_static(payload);
			let data = match container {
				Container::Legacy => {
					let mut buf = bytes::BytesMut::new();
					hang::container::Frame { timestamp, payload }.encode(&mut buf).unwrap();
					buf.freeze()
				}
				Container::Raw => payload,
				Container::Loc => {
					let mut frame = loc::Frame::new(ms, payload);
					frame.timescale = Some(moq_net::Timescale::MILLI);
					loc::encode(&frame).unwrap()
				}
				_ => unreachable!(),
			};
			Frame::new(timestamp, data)
		};
		// A trailing stop, or an end past the only frame, says the group holds media.
		let mut first = track.append_group(frame(0, &[1])).unwrap();
		first.write_frame(frame(1_500, &[])).unwrap();
		first.finish().unwrap();
		track
			.append_group(frame(2_000, &[1]))
			.unwrap()
			.finish_at(4_000)
			.unwrap();
		// Timing alone tells, whatever the frame weighs.
		track.append_group(frame(4_000, IDR)).unwrap().finish().unwrap();
		track.append_group(frame(6_000, IDR)).unwrap().finish_at(8_000).unwrap();
		// The same pause can declare an end at its timestamp.
		track.append_group(frame(8_000, &[])).unwrap().finish_at(8_000).unwrap();
		track
			.append_group(frame(10_000, IDR))
			.unwrap()
			.finish_at(12_000)
			.unwrap();
		let _ended = track.finish().unwrap();
		until_finished(&rendition).await;
		assert_eq!(gaps(&rendition.snapshot()), [2, 4], "{container:?}");
		assert_eq!(probes(&rendition), 0, "{container:?}");
	}
}

#[tokio::test(start_paused = true)]
async fn final_group_without_a_declared_end_recovers_reordering_and_opus_duration() {
	let mut test = Groups::with(&[], &["audio"]);
	test.catalog.video.renditions.insert("video".into(), avc1());
	test.sync();
	let mut video = test.publish("video");
	let mut audio = test.publish("audio");
	let mut group = create_with(
		&video.track,
		hang::container::Frame {
			timestamp: moq_net::Timestamp::ZERO,
			payload: bytes::Bytes::from_static(IDR),
		},
	);
	for ms in [80, 40] {
		hang::container::Frame {
			timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
			payload: bytes::Bytes::from_static(&[1]),
		}
		.write_to(&mut group)
		.unwrap();
	}
	group.finish().unwrap();
	let mut group = create_with(&audio.track, opus_frame(0));
	opus_frame(20).write_to(&mut group).unwrap();
	group.finish().unwrap();
	video.finish();
	audio.finish();
	for (name, end) in [("video", 120), ("audio", 40)] {
		let rendition = test.rendition(name);
		until_finished(&rendition).await;
		assert_eq!(rendition.rows()[0].content, Some(Duration::from_millis(end)), "{name}");
		assert_eq!(probes(&rendition), 1, "{name}");
	}
}

#[tokio::test(start_paused = true)]
async fn a_group_aborted_at_its_first_frame_only_loses_its_segment() {
	let test = Groups::with(&[], &["audio"]);
	let mut audio = test.publish("audio");
	let rendition = test.rendition("audio");
	let mut cursor = rendition.segments();
	let candidate = create_with(
		&audio.track,
		hang::container::Frame {
			timestamp: moq_net::Timestamp::ZERO,
			payload: bytes::Bytes::new(),
		},
	);
	settle().await;
	candidate.abort();
	create_with(
		&audio.track,
		hang::container::Frame {
			timestamp: moq_net::Timestamp::from_millis(2_000).unwrap(),
			payload: bytes::Bytes::from_static(&[0xf8, 0xff, 0xfe]),
		},
	)
	.finish_at(4_000)
	.unwrap();
	audio.finish();
	until_finished(&rendition).await;
	assert_eq!(numbers(&rendition.snapshot()), [0, 1]);
	assert!(rendition.listed_segment(0).await.unwrap().is_none());
	assert!(rendition.listed_segment(1).await.unwrap().is_some());
	assert!(matches!(
		cursor.next().await,
		Err(crate::Error::SegmentUnavailable { segment: 0 })
	));
}

fn opus_frame(ms: u64) -> hang::container::Frame {
	hang::container::Frame {
		timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
		payload: bytes::Bytes::from_static(&[0xf8, 0xff, 0xfe]),
	}
}

#[tokio::test(start_paused = true)]
async fn final_headers_place_the_group_before_its_declared_end() {
	for (last, segments) in [(1_900, vec![0]), (2_100, vec![0, 1])] {
		let test = Groups::with(&[], &["audio"]);
		let mut audio = test.publish("audio");
		create_with(&audio.track, opus_frame(0)).finish_at(1_500).unwrap();
		let mut group = create_with(&audio.track, opus_frame(1_500));
		opus_frame(last).write_to(&mut group).unwrap();
		group.finish_at(2_200).unwrap();
		audio.finish();
		let rendition = test.rendition("audio");
		until_finished(&rendition).await;
		let rows = rendition.rows();
		assert_eq!(rows.iter().map(|row| row.segment).collect::<Vec<_>>(), segments);
		assert_eq!(rows.last().unwrap().content, Some(Duration::from_millis(2_200)));
		assert_eq!(probes(&rendition), 0);
	}
}

#[tokio::test(start_paused = true)]
async fn only_a_skip_with_a_declared_end_stops_the_pending_group() {
	for declared in [true, false] {
		let test = Groups::with(&[], &["audio"]);
		let mut audio = test.publish("audio");
		create_with(&audio.track, opus_frame(0)).finish_at(1_000).unwrap();
		let mut group = create_with(&audio.track, opus_frame(1_000));
		opus_frame(1_020).write_to(&mut group).unwrap();
		if declared {
			group.finish_at(1_500).unwrap();
		} else {
			group.finish().unwrap();
		}
		// Appending declares the intervening starts skipped, including 1_500..6_000.
		create_with(&audio.track, opus_frame(6_000)).finish_at(8_000).unwrap();
		audio.finish();
		let rendition = test.rendition("audio");
		until_finished(&rendition).await;
		if declared {
			assert_eq!(gaps(&rendition.snapshot()), [1, 2]);
			let rows = rendition.rows();
			assert_eq!(rows[0].groups.prefix(usize::MAX), [0, 1_000]);
			assert_eq!(rows[0].content, Some(Duration::from_millis(1_500)));
		} else {
			// Even ordinary contiguous media skips every key between appends.
			assert_eq!(gaps(&rendition.snapshot()), [2]);
			assert_eq!(rendition.rows()[1].content, Some(Duration::from_millis(6_000)));
		}
		assert_eq!(probes(&rendition), 0);
	}
}

/// A finish only declares the window, so the rendition goes on. A live one replacing it takes its
/// place in the master, while its own playlist stays up.
#[tokio::test(start_paused = true)]
async fn a_finished_rendition_keeps_its_playlist_until_replaced() {
	let mut groups = Groups::with(&["old"], &["audio"]);
	let source = Groups::source(&groups.broadcast);
	let old = groups.renditions.get(Kind::Video, "old").unwrap();
	let audio = groups.renditions.get(Kind::Audio, "audio").unwrap();
	let window = (Some(0), Some(90_000), 90_000);
	let config = groups.catalog.video.renditions.get_mut("old").unwrap();
	(config.start, config.end, config.timescale) = window;
	let config = groups.catalog.audio.renditions.get_mut("audio").unwrap();
	(config.start, config.end, config.timescale) = window;
	groups.renditions.sync(&source, &groups.catalog);
	assert!(Arc::ptr_eq(&old, &groups.renditions.get(Kind::Video, "old").unwrap()));
	assert!(Arc::ptr_eq(
		&audio,
		&groups.renditions.get(Kind::Audio, "audio").unwrap()
	));
	assert!(old.is_enabled());

	groups.catalog.video.renditions.insert("new".into(), video_config());
	groups.renditions.sync(&source, &groups.catalog);
	assert!(Arc::ptr_eq(&old, &groups.renditions.get(Kind::Video, "old").unwrap()));
	assert!(!old.is_enabled(), "a live rendition replaced it");
	assert!(groups.renditions.get(Kind::Video, "new").unwrap().is_enabled());
	assert!(audio.is_enabled(), "no live audio replaced it");
}
