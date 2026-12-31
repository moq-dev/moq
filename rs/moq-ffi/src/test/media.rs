//! Container framed media tracks and the catalog that lists them.

use super::*;

/// The `audio` rendition, an Opus track in `container`.
fn audio_rendition(container: MoqContainer) -> MoqRendition {
	let mut config = sibling_audio("audio");
	config.broadcast = None;
	config.container = container;
	MoqRendition::Audio {
		id: "audio".into(),
		config,
	}
}

#[tokio::test(start_paused = true)]
async fn data_writes_preserve_the_callers_timestamp() {
	// A 90 kHz tick, which no microsecond count holds exactly.
	let timestamp = MoqTimestamp {
		value: 123_457,
		scale: Some(90_000),
	};
	for kind in ["json snapshot", "json stream"] {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let track = broadcast
			.publish_track(
				"data".into(),
				Some(MoqTrackInfo {
					priority: 0,
					max_age: Some(Duration::ZERO),
					refresh: Default::default(),
					timescale: timestamp.scale,
					compression: None,
				}),
			)
			.unwrap();
		let consumer = subscribe(&broadcast, "data").await;
		let payload = b"{\"n\":1}";
		match kind {
			"json snapshot" => {
				let producer =
					MoqJsonSnapshotProducer::new(&broadcast, &track, MoqJsonSnapshotConfig { deltas: false }).unwrap();
				producer
					.update(String::from_utf8(payload.to_vec()).unwrap(), timestamp)
					.unwrap();
				producer.finish().unwrap();
			}
			"json stream" => {
				let producer = MoqJsonStreamProducer::new(&broadcast, &track).unwrap();
				producer
					.append(String::from_utf8(payload.to_vec()).unwrap(), timestamp)
					.unwrap();
				producer.finish().unwrap();
			}
			_ => unreachable!(),
		}
		let frame = consumer.read_frame().await.unwrap().unwrap();
		assert_eq!(frame.payload, payload, "{kind}");
		assert_eq!(frame.timestamp, timestamp, "{kind}");
		assert_eq!(consumer.info().timescale, timestamp.scale);
		broadcast.close().unwrap();
	}
}

#[tokio::test(start_paused = true)]
async fn whole_media_frames_require_the_callers_timestamp() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	assert!(matches!(
		media.write_frame(MoqFrame {
			payload: b"opus frame".to_vec(),
			timestamp: MoqTimestamp::unscaled(0)
		}),
		Err(MoqError::Invalid { .. })
	));
	media
		.write_frame(MoqFrame {
			payload: b"opus frame".to_vec(),
			timestamp: us(0),
		})
		.unwrap();
	media.finish(None).unwrap();
	broadcast.close().unwrap();
}

/// Every binding's whole-frame audio closes a group on the frame that brings it to 100 ms without
/// calling `cut`, and an explicit `cut` still closes one early.
#[tokio::test(start_paused = true)]
async fn audio_groups_close_at_one_hundred_milliseconds() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("mic".into()),
		},
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	// No lateness limit: the default skips a finished newest group once the FFI runtime's real
	// clock passes its 100 ms span, which a reader slowed by load can reach before it reads.
	let track = broadcast
		.consume()
		.unwrap()
		.subscribe_track_ordered(
			"mic".into(),
			Some(MoqSubscription {
				delay: MoqDelay { min: None, max: None },
				ranges: None,
			}),
		)
		.await
		.unwrap();

	// TOC config 1, code 0: one 20 ms SILK frame.
	let packet = vec![1 << 3, 0, 0];
	let mut next = 0;
	for (frames, cut) in [(5, false), (3, true), (5, false)] {
		for _ in 0..frames {
			media
				.write_frame(MoqFrame {
					payload: packet.clone(),
					timestamp: us(next * 20_000),
				})
				.unwrap();
			next += 1;
		}
		if cut {
			media.cut(None).unwrap();
		}
		let group = kio::clock::timeout(TIMEOUT, track.next_group())
			.await
			.expect("timed out waiting for a group")
			.unwrap()
			.expect("expected a group");
		let mut read = 0;
		while kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("the group closes without another write")
			.unwrap()
			.is_some()
		{
			read += 1;
		}
		assert_eq!(read, frames);
	}
	media.finish(None).unwrap();
	broadcast.close().unwrap();
}

#[tokio::test]
async fn catalog_separates_standard_sections_from_application_json() {
	use hang::catalog::{BinaryConfig, Echo, Include, Mode, Stats, TextConfig, TextFormat, ThumbnailConfig};
	use moq_net::path::Relative;

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let _status = MoqJsonSnapshotProducer::new(&broadcast, &track, MoqJsonSnapshotConfig { deltas: false }).unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let _events = MoqJsonStreamProducer::new(&broadcast, &track).unwrap();
	let producer = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	producer.set_section("app".into(), r#"{"id":42}"#.into()).unwrap();
	broadcast
		.with_state(|state| {
			let mut catalog = state.catalog.modify(None)?;
			catalog.text.insert("cc", TextConfig::new(TextFormat::Vtt))?;
			catalog
				.thumbnail
				.insert("poster", ThumbnailConfig::new("image/png", 320, 180))?;
			catalog.binary.insert("data", BinaryConfig::new(Mode::Stream))?;
			catalog.stats = Some(Stats::new("metrics"));
			catalog.echo = Some(Echo::new(Relative::new("feedback").unwrap()));
			catalog
				.include
				.insert("alt".into(), Include::new(Relative::new("alternate").unwrap()));
			catalog.commit()?;
			Ok(())
		})
		.unwrap();

	let reader = MoqMediaCatalogConsumer::subscribe(&broadcast.consume().unwrap(), Duration::ZERO)
		.await
		.unwrap();
	let catalog = reader.next().await.unwrap().unwrap();
	assert_eq!(catalog.sections, [("app".into(), r#"{"id":42}"#.into())].into());
	let standard = catalog.standard_sections;
	let wire = serde_json::to_value(published_catalog(&broadcast)).unwrap();
	let keys = [
		"text",
		"thumbnail",
		"sync",
		"json",
		"binary",
		"stats",
		"echo",
		"include",
	];
	assert_eq!(standard.len(), keys.len());
	for key in keys {
		assert_eq!(standard[key], wire[key].to_string(), "{key}");
	}
	let json: serde_json::Value = serde_json::from_str(&standard["json"]).unwrap();
	assert_eq!(json["tracks"]["status"]["mode"], "snapshot");
	assert_eq!(json["tracks"]["events"]["mode"], "stream");
}

#[tokio::test]
async fn republishing_audio_catalog_sections_leaves_the_clock_to_the_muxer() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let _audio = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let producer = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	producer.set_section("app".into(), "42".into()).unwrap();
	let reader = MoqMediaCatalogConsumer::subscribe(&broadcast.consume().unwrap(), Duration::ZERO)
		.await
		.unwrap();
	let catalog = reader.next().await.unwrap().unwrap();
	assert_eq!(catalog.audio.len(), 1);
	let sync: hang::catalog::Timeline = serde_json::from_str(&catalog.standard_sections["sync"]).unwrap();
	assert!(sync.clock.is_some());
	assert_eq!(catalog.standard_sections.len(), 1);

	let copy = MoqBroadcastProducer::new().unwrap();
	let writer = MoqMediaCatalogProducer::new(copy.clone()).unwrap();
	for (key, value) in catalog.sections {
		writer.set_section(key, value).unwrap();
	}
	assert_eq!(published_catalog(&copy).ext.get("app"), Some(&serde_json::json!(42)));
}

#[tokio::test]
async fn catalog_now_fixes_the_clock_for_later_media() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let clock = broadcast
		.with_state(|state| Ok(state.catalog.snapshot().sync.clock))
		.unwrap();
	// Withhold publication so only the explicit clock read can fix it before the first frame.
	let reserved = broadcast.with_state(|state| Ok(state.catalog.reserve())).unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let now = catalog.now().unwrap();
	assert!(now.value > 0);
	media
		.write_frame(MoqFrame {
			payload: b"opus frame".to_vec(),
			timestamp: us(1_000_000),
		})
		.unwrap();
	assert_eq!(
		broadcast
			.with_state(|state| Ok(state.catalog.snapshot().sync.clock))
			.unwrap(),
		clock
	);
	drop(reserved);
	media.finish(None).unwrap();
	broadcast.close().unwrap();
	assert!(matches!(catalog.now(), Err(MoqError::Closed)));
}

/// A group of `track` starting at `transport_us`, whose first frame is [`legacy`].
fn open_legacy(
	track: &moq_net::track::Producer,
	transport_us: u64,
	media_us: u64,
	payload: &'static [u8],
) -> moq_net::group::Producer {
	let at = moq_net::Timestamp::from_micros(transport_us).unwrap();
	track.append_group(Frame::new(at, legacy(media_us, payload))).unwrap()
}

fn write_legacy(group: &mut moq_net::group::Producer, transport_us: u64, media_us: u64, payload: &'static [u8]) {
	group
		.write_frame(Frame::new(
			moq_net::Timestamp::from_micros(transport_us).unwrap(),
			legacy(media_us, payload),
		))
		.unwrap();
}

/// A broadcast with one legacy-container track, and a raw consumer subscribed to it.
async fn legacy_track() -> (
	moq_net::broadcast::Producer,
	moq_net::track::Producer,
	Arc<MoqOrderedTrackConsumer>,
) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast.create_track("audio", hang::container::track_info(0)).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume())
		.subscribe_track_ordered("audio".into(), None)
		.await
		.unwrap();
	(broadcast, track, consumer)
}

async fn recv_raw_group(track: &MoqOrderedTrackConsumer) -> Arc<MoqGroupConsumer> {
	kio::clock::timeout(TIMEOUT, track.next_group())
		.await
		.expect("timed out waiting for a group")
		.unwrap()
		.expect("expected a group")
}

async fn recv_media_group(track: &MoqOrderedTrackConsumer) -> Arc<MoqMediaGroupConsumer> {
	let group = recv_raw_group(track).await;
	MoqMediaGroupConsumer::new(&group, audio_rendition(MoqContainer::Legacy)).unwrap()
}

async fn next_media(group: &MoqMediaGroupConsumer) -> Result<Option<MoqMediaFrame>, MoqError> {
	kio::clock::timeout(TIMEOUT, group.next())
		.await
		.expect("timed out reading a media frame")
}

/// Raw groups received in arrival order decode as their frames land: a stalled group is
/// neither skipped nor blocks a newer one, and each timestamp is the container's media time,
/// not the transport's.
#[tokio::test]
async fn media_group_decodes_arrival_order_groups() {
	let (_broadcast, track, consumer) = legacy_track().await;

	let mut first = open_legacy(&track, 1, 1_000_000, b"a");
	let first_media = recv_media_group(&consumer).await;
	assert_eq!(first_media.start(), 1);
	let frame = next_media(&first_media).await.unwrap().expect("expected a frame");
	assert_eq!(frame.payload, b"a");
	assert_eq!(micros(frame.timestamp), 1_000_000);
	assert!(frame.keyframe);

	// A newer group lands while the first is stalled mid-way.
	let second = open_legacy(&track, 3, 1_040_000, b"c");
	let second_media = recv_media_group(&consumer).await;
	assert_eq!(second_media.start(), 3);
	let frame = next_media(&second_media).await.unwrap().expect("expected a frame");
	assert_eq!(frame.payload, b"c");
	assert_eq!(micros(frame.timestamp), 1_040_000);

	// The stalled group resumes and is still delivered.
	write_legacy(&mut first, 2, 1_020_000, b"b");
	let frame = next_media(&first_media)
		.await
		.unwrap()
		.expect("expected the stalled group's frame");
	assert_eq!(frame.payload, b"b");
	assert_eq!(micros(frame.timestamp), 1_020_000);
	assert!(!frame.keyframe);

	first.finish().unwrap();
	second.finish().unwrap();
	assert!(next_media(&first_media).await.unwrap().is_none());
	assert!(next_media(&second_media).await.unwrap().is_none());
}

/// Decoding takes over the raw group, and refuses one that already read a frame, since the
/// decoder would start mid-group. A refusal leaves the raw handle readable.
#[tokio::test]
async fn media_group_takes_over_an_unread_group() {
	let (_broadcast, track, consumer) = legacy_track().await;
	let mut group = open_legacy(&track, 1, 1_000_000, b"a");
	write_legacy(&mut group, 2, 1_020_000, b"b");
	group.finish().unwrap();

	let raw = recv_raw_group(&consumer).await;
	assert!(raw.read_frame().await.unwrap().is_some());
	assert!(matches!(
		MoqMediaGroupConsumer::new(&raw, audio_rendition(MoqContainer::Legacy)),
		Err(MoqError::AlreadyCommitted)
	));
	assert!(
		raw.read_frame().await.unwrap().is_some(),
		"the refusal kept the raw handle"
	);

	let _group = open_legacy(&track, 3, 1_040_000, b"c");
	let raw = recv_raw_group(&consumer).await;
	let media = MoqMediaGroupConsumer::new(&raw, audio_rendition(MoqContainer::Legacy)).unwrap();
	assert!(matches!(raw.read_frame().await, Err(MoqError::Cancelled)));
	assert_eq!(
		next_media(&media).await.unwrap().expect("expected a frame").payload,
		b"c"
	);
}

/// A container that can't be configured fails before taking the group, and a frame the
/// container can't decode fails the read rather than being passed through.
#[tokio::test]
async fn media_group_fails_loudly_on_bad_containers() {
	let (_broadcast, track, consumer) = legacy_track().await;
	// A truncated varint timestamp: the 2-byte form with only its first byte.
	let _group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_micros(1).unwrap(),
			bytes::Bytes::from_static(&[0x40]),
		))
		.unwrap();

	let raw = recv_raw_group(&consumer).await;
	assert!(matches!(
		MoqMediaGroupConsumer::new(&raw, audio_rendition(MoqContainer::Cmaf { init: Vec::new() })),
		Err(MoqError::Codec { .. })
	));
	let media = MoqMediaGroupConsumer::new(&raw, audio_rendition(MoqContainer::Legacy)).unwrap();
	assert!(next_media(&media).await.is_err());
}

/// A group decodes with its rendition's media role, whether wrapped or fetched, so a CTS video
/// group's offset-only endpoint object ends the group rather than reading as an empty frame.
#[tokio::test]
async fn media_group_decodes_endpoints_by_role() {
	let (broadcast, track, consumer) = legacy_track().await;
	// A zero CTS before the payload, then an endpoint object carrying only its CTS.
	let mut group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_micros(0).unwrap(),
			bytes::Bytes::from_static(&[0x00, b'a']),
		))
		.unwrap();
	group
		.write_frame(Frame::new(
			moq_net::Timestamp::from_micros(20_000).unwrap(),
			bytes::Bytes::from_static(&[0x00]),
		))
		.unwrap();
	group.finish().unwrap();

	// A video rendition of the track `legacy_track` names `audio`.
	let video = rendition("audio", MoqContainer::Cts);
	let raw = recv_raw_group(&consumer).await;
	let wrapped = MoqMediaGroupConsumer::new(&raw, video.clone()).unwrap();
	let fetched = MoqMediaGroupConsumer::fetch(
		&MoqBroadcastConsumer::new(broadcast.consume()),
		MoqMediaGroupConfig {
			rendition: video,
			start: 0,
			options: None,
		},
	)
	.await
	.unwrap();
	for media in [wrapped, fetched] {
		let frame = next_media(&media).await.unwrap().expect("expected a frame");
		assert_eq!(frame.payload, b"a");
		assert!(
			next_media(&media).await.unwrap().is_none(),
			"the endpoint is not a frame"
		);
	}
}

#[tokio::test]
async fn media_track_activity_and_name() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let init = opus_head();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();
	let track_name = media.demand().unwrap().name();
	assert_eq!(track_name, "0.opus");

	let broadcast_consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");
	assert!(catalog.audio.contains_key(&track_name));

	let track_consumer = broadcast_consumer
		.subscribe_track_ordered(track_name, None)
		.await
		.unwrap();
	kio::clock::timeout(TIMEOUT, media.demand().unwrap().until_wanted())
		.await
		.expect("timed out waiting for media track to become used")
		.unwrap();

	drop(track_consumer);
	kio::clock::timeout(TIMEOUT, media.demand().unwrap().until_unwanted())
		.await
		.expect("timed out waiting for media track to become unused")
		.unwrap();
}

#[tokio::test]
async fn publish_media_aac_populates_description() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = moq_mux::codec::aac::Config::new(2, 44_100, 2);
	let init = config.encode().unwrap();
	let _media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::aac(), init.to_vec()),
	)
	.unwrap();

	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");

	assert_eq!(catalog.audio.len(), 1);
	let audio = catalog.audio.values().next().unwrap();
	assert_eq!(audio.codec, "mp4a.40.2");
	assert_eq!(audio.sample_rate, config.sample_rate);
	assert_eq!(audio.channel_count, config.channel_count);
	assert_eq!(audio.description.as_deref(), Some(init.as_ref()));
}

/// Audio resolves its rendition from the init bytes, so bad ones fail here rather than surfacing
/// as a decode error on the first frame. (An unrecognized *format* can no longer be expressed: it
/// is an enum, and moq-mux owns the string boundary where that check still means something.)
#[test]
fn audio_rejects_bad_init_bytes() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let err = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), vec![]),
	)
	.err()
	.expect("an OpusHead-less opus track should fail");
	assert!(
		matches!(err, crate::error::MoqError::Codec { .. }),
		"expected Codec error, got {err}"
	);
}

#[tokio::test]
async fn multiple_frames_ordering() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "ordering-test");
	let init = opus_head();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();

	let (track_name, audio) = catalog.audio.iter().next().unwrap();
	let media_consumer = MoqMediaTrackConsumer::subscribe(
		&broadcast_consumer,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Audio {
				id: track_name.clone(),
				config: audio.clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();

	let timestamps: [u64; 5] = [0, 20_000, 40_000, 60_000, 80_000];
	for (i, &ts) in timestamps.iter().enumerate() {
		let payload = format!("frame-{i}");
		media
			.write_frame(MoqFrame {
				payload: payload.into_bytes(),
				timestamp: us(ts),
			})
			.unwrap();
	}

	for (i, &expected_ts) in timestamps.iter().enumerate() {
		let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
			.await
			.unwrap_or_else(|_| panic!("timed out waiting for frame {i}"))
			.unwrap()
			.unwrap_or_else(|| panic!("expected frame {i}"));

		assert_eq!(micros(frame.timestamp), expected_ts, "frame {i} has wrong timestamp");
		let expected = format!("frame-{i}");
		assert_eq!(frame.payload, expected.as_bytes(), "frame {i} has wrong payload");
	}

	broadcast.close().unwrap();
}

#[tokio::test]
async fn catalog_update_on_new_track() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "catalog-update");
	let init = opus_head();
	let mut first = audio_init(MoqAudioFormat::opus(), init.clone());
	first.label = Some("English".to_string());
	let _media1 = MoqMediaTrackProducer::audio(&broadcast, MoqMediaTarget::Named { name: None }, first).unwrap();

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();

	let catalog1 = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(catalog1.audio.len(), 1);
	assert_eq!(catalog1.audio["0.opus"].label.as_deref(), Some("English"));

	let _media2 = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();

	let catalog2 = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(catalog2.audio.len(), 2);
	assert_eq!(catalog2.audio["0.opus"].label.as_deref(), Some("English"));
	assert_eq!(catalog2.audio["1.opus"].label, None);

	broadcast.close().unwrap();
}
