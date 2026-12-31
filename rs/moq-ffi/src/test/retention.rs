//! A finished media producer lives exactly as long as its catalog history entry.

use super::*;

fn audio(broadcast: &MoqBroadcastProducer, name: &str) -> Result<Arc<MoqMediaTrackProducer>, MoqError> {
	MoqMediaTrackProducer::audio(
		broadcast,
		MoqMediaTarget::Named {
			name: Some(name.into()),
		},
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
}

fn finish(broadcast: &MoqBroadcastProducer, name: &str) -> Arc<crate::demand::MoqTrackDemand> {
	let media = audio(broadcast, name).unwrap();
	let demand = media.demand().unwrap();
	// One 20 ms Opus packet gives the catalog an exact end.
	media.write_frame(frame(us(0), &[8, 0, 0])).unwrap();
	media.finish(Some(us(20_000))).unwrap();
	demand
}

#[tokio::test(start_paused = true)]
async fn eviction_releases_the_name_and_demand_but_readers_drain() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let listed = || {
		broadcast
			.with_state(|state| Ok(state.catalog.snapshot().audio.renditions.contains_key("first")))
			.unwrap()
	};
	let demand = finish(&broadcast, "first");
	assert!(listed());
	assert!(matches!(audio(&broadcast, "first"), Err(MoqError::Duplicate)));
	let late = subscribe(&broadcast, "first").await;
	let reading = subscribe(&broadcast, "first").await;
	let first = late.read_frame().await.unwrap().unwrap();
	assert!(late.read_frame().await.unwrap().is_none());
	assert!(demand.wanted());
	for index in 0..64 {
		finish(&broadcast, &format!("next-{index}"));
	}
	assert!(!listed());
	assert!(matches!(demand.wanted_changed().await, Err(MoqError::Closed)));
	// A lookup by name can still drain cached groups held by an existing reader.
	let cached = subscribe(&broadcast, "first").await;
	for reader in [reading, cached] {
		assert_eq!(reader.read_frame().await.unwrap().unwrap().payload, first.payload);
		assert!(reader.read_frame().await.unwrap().is_none());
	}
	// The same identity can be replayed, with the same content and end.
	finish(&broadcast, "first");
	broadcast.close().unwrap();
}

#[tokio::test(start_paused = true)]
async fn finished_producers_are_bounded_by_catalog_history() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let demands: Vec<_> = (0..2_000).map(|index| finish(&broadcast, &index.to_string())).collect();
	let mut live = 0;
	for demand in demands {
		if demand.wanted_changed().await.is_ok() {
			live += 1;
		}
	}
	assert_eq!(live, 64);
	assert_eq!(broadcast.owner.parked(), 0);
	broadcast.close().unwrap();
}

#[tokio::test(start_paused = true)]
async fn age_eviction_routes_live_joins_but_keeps_unknown_ends() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let unknown = audio(&broadcast, "unknown").unwrap();
	let parked = unknown.demand().unwrap();
	unknown.finish(None).unwrap();
	let old = finish(&broadcast, "old");
	let next = audio(&broadcast, "next").unwrap();
	next.write_frame(frame(us(31_000_000), &[8, 0, 0])).unwrap();
	next.finish(Some(us(31_020_000))).unwrap();
	assert!(matches!(old.wanted_changed().await, Err(MoqError::Closed)));
	assert_eq!(broadcast.owner.parked(), 1);
	let requests = broadcast.requests().unwrap();
	let viewer = broadcast.consume().unwrap();
	let join = viewer.subscribe_track_ordered("old".into(), None);
	let request = tokio::select! {
		request = requests.requested_track() => request.unwrap().unwrap(),
		_ = join => panic!("the evicted producer answered a live join"),
	};
	assert_eq!(request.name().unwrap(), "old");
	assert!(
		subscribe(&broadcast, "unknown")
			.await
			.read_frame()
			.await
			.unwrap()
			.is_none()
	);
	assert!(parked.wanted_changed().await.is_ok());
	broadcast.close().unwrap();
	assert!(matches!(parked.wanted_changed().await, Err(MoqError::Closed)));
}

fn ms(value: u64) -> MoqTimestamp {
	MoqTimestamp {
		value,
		scale: Some(1_000),
	}
}

/// An encoded H.264 track, whose frames state no duration.
fn encoded(broadcast: &MoqBroadcastProducer, name: &str) -> Result<Arc<MoqMediaTrackProducer>, MoqError> {
	MoqMediaTrackProducer::video(
		broadcast,
		MoqMediaTarget::Named {
			name: Some(name.into()),
		},
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
}

/// Write an H.264 keyframe at `at`.
fn picture(media: &MoqMediaTrackProducer, at: MoqTimestamp) -> Result<(), MoqError> {
	let mut payload = h264_init();
	payload.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
	media.write_frame(frame(at, &payload))
}

/// A raw 320x240 track on the software encoder.
async fn raw(
	broadcast: &Arc<MoqBroadcastProducer>,
	name: &str,
) -> Result<Arc<crate::video::MoqVideoProducer>, MoqError> {
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	crate::video::MoqVideoProducer::open(&catalog, on_demand::camera(Some(name.into()))).await
}

/// A raw frame at `at`.
fn gray(at: MoqTimestamp) -> crate::video::MoqVideoFrame {
	crate::video::MoqVideoFrame {
		timestamp: at,
		data: vec![0x80; 320 * 240 * 4],
	}
}

/// The rendition `name` is listed with, if it is.
fn rendition(broadcast: &MoqBroadcastProducer, name: &str) -> Option<hang::catalog::VideoConfig> {
	broadcast
		.with_state(|state| Ok(state.catalog.snapshot().video.renditions.get(name).cloned()))
		.unwrap()
}

/// The window `name` is listed with, in its own timescale.
fn window(broadcast: &MoqBroadcastProducer, name: &str) -> (Option<u64>, Option<u64>) {
	let config = rendition(broadcast, name).expect("listed");
	(config.start, config.end)
}

/// Both standalone video producers, behind the calls these tests make.
enum Video {
	Encoded(Arc<MoqMediaTrackProducer>),
	Raw(Arc<crate::video::MoqVideoProducer>),
}

impl Video {
	/// Each kind, publishing `name` on a broadcast of its own.
	async fn each(name: &str) -> [(Arc<MoqBroadcastProducer>, Self); 2] {
		let (first, second) = (
			MoqBroadcastProducer::new().unwrap(),
			MoqBroadcastProducer::new().unwrap(),
		);
		let media = Self::Encoded(encoded(&first, name).unwrap());
		let native = Self::Raw(raw(&second, name).await.unwrap());
		[(first, media), (second, native)]
	}

	fn demand(&self) -> Arc<crate::demand::MoqTrackDemand> {
		match self {
			Self::Encoded(media) => media.demand().unwrap(),
			Self::Raw(video) => video.demand().unwrap(),
		}
	}

	async fn write(&self, at: MoqTimestamp) -> Result<(), MoqError> {
		match self {
			Self::Encoded(media) => picture(media, at),
			Self::Raw(video) => video.write(gray(at)).await,
		}
	}

	async fn finish(&self, end: Option<MoqTimestamp>) -> Result<(), MoqError> {
		match self {
			Self::Encoded(media) => media.finish(end),
			Self::Raw(video) => video.finish(end).await,
		}
	}

	fn close(&self) {
		match self {
			Self::Encoded(media) => media.close(),
			Self::Raw(video) => video.close(),
		}
	}
}

/// Subscribe to all of `name`, however far behind its live edge the reads fall.
async fn subscribe_all(broadcast: &MoqBroadcastProducer, name: &str) -> Arc<MoqOrderedTrackConsumer> {
	let everything = MoqSubscription {
		delay: MoqDelay { min: None, max: None },
		ranges: None,
	};
	let consumer = broadcast.consume().unwrap();
	consumer
		.subscribe_track_ordered(name.into(), Some(everything))
		.await
		.unwrap()
}

/// Every frame `reader` has left, until its track ends cleanly.
async fn drain(reader: &MoqOrderedTrackConsumer) -> usize {
	let mut frames = 0;
	while let Some(group) = reader.next_group().await.unwrap() {
		while group.read_frame().await.unwrap().is_some() {
			frames += 1;
		}
	}
	frames
}

/// Whether `demand`'s track is gone, rather than waiting on readers.
async fn released(demand: &crate::demand::MoqTrackDemand) -> bool {
	matches!(demand.wanted_changed().await, Err(MoqError::Closed))
}

/// Video finished at an explicit end closes its window and belongs to catalog history: late media
/// or 64 later tracks evict it, which frees its name and demand while its readers still drain.
#[tokio::test]
async fn video_with_an_end_leaves_with_catalog_history() {
	for by_age in [true, false] {
		for (broadcast, video) in Video::each("first").await {
			let reading = subscribe_all(&broadcast, "first").await;
			video.write(ms(0)).await.unwrap();
			video.write(ms(40)).await.unwrap();
			let demand = video.demand();
			video.finish(Some(ms(80))).await.unwrap();
			assert_eq!(window(&broadcast, "first"), (Some(0), Some(80)));
			assert_eq!(broadcast.owner.parked(), 0);
			assert!(matches!(encoded(&broadcast, "first"), Err(MoqError::Duplicate)));

			let count = if by_age { 1 } else { 64 };
			for index in 0..count {
				let next = encoded(&broadcast, &format!("next-{index}")).unwrap();
				let at = if by_age { 31_000 } else { 100 + index * 40 };
				picture(&next, ms(at)).unwrap();
				assert!(rendition(&broadcast, "first").is_some(), "evicted before {index}");
				next.finish(Some(ms(at + 40))).unwrap();
			}
			assert!(rendition(&broadcast, "first").is_none());
			assert!(released(&demand).await);
			assert_eq!(broadcast.owner.parked(), 0);
			assert_eq!(drain(&reading).await, 2);
			encoded(&broadcast, "first").expect("eviction frees the name");
			broadcast.close().unwrap();
		}
	}
}

/// Video finished without an end never gets one guessed from its framerate or cadence, so it stays
/// parked, past the history's age cutoff, until the broadcast closes.
#[tokio::test]
async fn video_without_an_end_stays_parked() {
	for (broadcast, video) in Video::each("unknown").await {
		let _reading = subscribe(&broadcast, "unknown").await;
		for index in 0..3 {
			video.write(ms(index * 40)).await.unwrap();
		}
		let demand = video.demand();
		video.finish(None).await.unwrap();
		assert_eq!(broadcast.owner.parked(), 1);
		assert_eq!(window(&broadcast, "unknown").1, None);

		let later = encoded(&broadcast, "later").unwrap();
		picture(&later, ms(31_000)).unwrap();
		later.finish(Some(ms(31_040))).unwrap();
		assert_eq!(broadcast.owner.parked(), 1);
		assert_eq!(window(&broadcast, "unknown").1, None);
		assert!(matches!(encoded(&broadcast, "unknown"), Err(MoqError::Duplicate)));
		broadcast.close().unwrap();
		assert!(released(&demand).await);
	}
}

/// Raw video nobody watched published nothing. With an end it leaves the catalog at once and its
/// name is free; without one it stays parked.
#[tokio::test]
async fn unwatched_video_with_an_end_leaves_at_once() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let unwatched = || async {
		let video = raw(&broadcast, "camera").await.unwrap();
		for index in 0..3 {
			video.write(gray(ms(index * 40))).await.unwrap();
		}
		assert!(rendition(&broadcast, "camera").is_some());
		video
	};
	let video = unwatched().await;
	let demand = video.demand().unwrap();
	video.finish(Some(ms(120))).await.unwrap();
	assert_eq!(broadcast.owner.parked(), 0);
	assert!(rendition(&broadcast, "camera").is_none());
	assert!(released(&demand).await);

	// The name is taken again at once, and this time parked.
	unwatched().await.finish(None).await.unwrap();
	assert_eq!(broadcast.owner.parked(), 1);
	assert_eq!(window(&broadcast, "camera"), (None, None));
	assert!(matches!(encoded(&broadcast, "camera"), Err(MoqError::Duplicate)));
	broadcast.close().unwrap();
}

/// A cut past the last frame already names the end, which the finish may repeat or omit. A cut
/// right at that frame closes its group without saying how long it lasts, so the end stays unknown.
#[tokio::test(start_paused = true)]
async fn a_cut_decides_whether_the_end_is_known() {
	// The frames start at 0 and 40 ms.
	let cases = [
		(ms(80), None, Some(Some(80))),
		(ms(80), Some(ms(80)), Some(Some(80))),
		(ms(80), Some(ms(100)), Some(Some(100))),
		(ms(80), Some(ms(79)), None),
		(ms(40), None, Some(None)),
		(ms(40), Some(ms(40)), None),
		(ms(40), Some(ms(80)), Some(Some(80))),
	];
	for (cut, end, listed) in cases {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let media = encoded(&broadcast, "v").unwrap();
		picture(&media, ms(0)).unwrap();
		picture(&media, ms(40)).unwrap();
		media.cut(Some(cut)).unwrap();
		let finished = media.finish(end);
		let Some(known) = listed else {
			assert!(matches!(finished, Err(MoqError::Invalid { .. })), "{cut:?} {end:?}");
			assert!(rendition(&broadcast, "v").is_none(), "{cut:?} {end:?}");
			assert_eq!(broadcast.owner.parked(), 0, "{cut:?} {end:?}");
			continue;
		};
		finished.unwrap();
		assert_eq!(window(&broadcast, "v").1, known, "{cut:?} {end:?}");
		assert_eq!(
			broadcast.owner.parked(),
			usize::from(known.is_none()),
			"{cut:?} {end:?}"
		);
		broadcast.close().unwrap();
	}
}

/// An end no later than the last frame drops the track unfinished, so its reader sees a failure
/// rather than a complete track with a frame outside its window. Nothing stays parked or listed.
#[tokio::test]
async fn an_end_video_reaches_past_drops_the_track() {
	for end in [ms(0), ms(39), us(39_999), ms(40)] {
		for (broadcast, video) in Video::each("v").await {
			let reader = subscribe(&broadcast, "v").await;
			video.write(ms(0)).await.unwrap();
			video.write(ms(40)).await.unwrap();
			let refused = video.finish(Some(end)).await;
			assert!(matches!(refused, Err(MoqError::Invalid { .. })), "{end:?}: {refused:?}");
			assert!(rendition(&broadcast, "v").is_none(), "{end:?}");
			assert_eq!(broadcast.owner.parked(), 0, "{end:?}");
			ended(&reader, "v").await;
			assert!(matches!(video.finish(None).await, Err(MoqError::Closed)), "{end:?}");
			encoded(&broadcast, "v").expect("the name is free");
			broadcast.close().unwrap();
		}
	}
}

/// The end is checked with no group open too, where nothing else would refuse it.
#[tokio::test(start_paused = true)]
async fn an_end_is_checked_after_the_last_group_closed() {
	type Close = fn(&MoqMediaTrackProducer) -> Result<(), MoqError>;
	let closes: [Close; 2] = [|media| media.cut(None), |media| media.discontinuity()];
	for close in closes {
		for (end, accepted) in [(ms(39), false), (ms(40), false), (ms(41), true)] {
			let broadcast = MoqBroadcastProducer::new().unwrap();
			let media = encoded(&broadcast, "v").unwrap();
			picture(&media, ms(0)).unwrap();
			picture(&media, ms(40)).unwrap();
			close(&media).unwrap();
			let finished = media.finish(Some(end));
			assert_eq!(broadcast.owner.parked(), 0, "{end:?}");
			match accepted {
				true => {
					finished.unwrap();
					assert_eq!(window(&broadcast, "v"), (Some(0), Some(41)));
				}
				false => {
					assert!(matches!(finished, Err(MoqError::Invalid { .. })), "{end:?}");
					assert!(rendition(&broadcast, "v").is_none(), "{end:?}");
				}
			}
			broadcast.close().unwrap();
		}
	}
}

/// An end without a scale has no time. It is refused before anything changes, so the caller can
/// finish again; a cut below a frame leaves the track open too.
#[tokio::test]
async fn an_unusable_end_leaves_the_track_open() {
	for (broadcast, video) in Video::each("v").await {
		let _reading = subscribe(&broadcast, "v").await;
		video.write(ms(0)).await.unwrap();
		video.write(ms(40)).await.unwrap();
		if let Video::Encoded(media) = &video {
			for end in [MoqTimestamp::unscaled(80), ms(39)] {
				assert!(matches!(media.cut(Some(end)), Err(MoqError::Invalid { .. })), "{end:?}");
			}
		}
		let refused = video.finish(Some(MoqTimestamp::unscaled(80))).await;
		assert!(matches!(refused, Err(MoqError::Invalid { .. })), "{refused:?}");
		video.write(ms(80)).await.unwrap();
		video.finish(Some(ms(120))).await.unwrap();
		assert_eq!(window(&broadcast, "v"), (Some(0), Some(120)));
		broadcast.close().unwrap();
	}
}

/// A finished or closed producer is done: nothing more is written, cut, or finished, even with an
/// end that would be refused.
#[tokio::test]
async fn finished_video_is_closed() {
	for finish in [true, false] {
		for (broadcast, video) in Video::each("v").await {
			let _reading = subscribe(&broadcast, "v").await;
			video.write(ms(0)).await.unwrap();
			match finish {
				true => video.finish(Some(ms(40))).await.unwrap(),
				false => video.close(),
			}
			assert!(matches!(video.write(ms(40)).await, Err(MoqError::Closed)));
			for end in [None, Some(ms(80)), Some(MoqTimestamp::unscaled(80))] {
				let again = video.finish(end).await;
				assert!(matches!(again, Err(MoqError::Closed)), "{end:?}: {again:?}");
				if let Video::Encoded(media) = &video {
					let cut = media.cut(end);
					assert!(matches!(cut, Err(MoqError::Closed)), "{end:?}: {cut:?}");
				}
			}
			if finish {
				assert_eq!(window(&broadcast, "v"), (Some(0), Some(40)));
			}
			broadcast.close().unwrap();
		}
	}
}

/// An Opus packet states its duration, so its own end is accepted and an earlier one is not.
#[tokio::test(start_paused = true)]
async fn opus_ends_at_its_last_packet() {
	let listed = |broadcast: &MoqBroadcastProducer| {
		broadcast
			.with_state(|state| Ok(state.catalog.snapshot().audio.renditions.get("a").cloned()))
			.unwrap()
	};
	for (end, accepted) in [
		(None, true),
		(Some(us(20_000)), true),
		(Some(us(19_999)), false),
		(Some(us(0)), false),
	] {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let media = audio(&broadcast, "a").unwrap();
		media.write_frame(frame(us(0), &[8, 0, 0])).unwrap();
		let finished = media.finish(end);
		assert_eq!(broadcast.owner.parked(), 0, "{end:?}");
		match accepted {
			true => {
				finished.unwrap();
				let config = listed(&broadcast).unwrap();
				assert_eq!((config.start, config.end), (Some(0), Some(20)), "{end:?}");
			}
			false => {
				assert!(matches!(finished, Err(MoqError::Invalid { .. })), "{end:?}");
				assert!(listed(&broadcast).is_none(), "{end:?}");
			}
		}
		broadcast.close().unwrap();
	}
}

/// A raw byte stream carries no timestamps, so nothing says where it ends: it stays parked past the
/// history's cutoff, until the broadcast closes.
#[tokio::test(start_paused = true)]
async fn an_untimed_stream_stays_parked_until_close() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let stream = MoqMediaTrackStreamProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("stream".into()),
		},
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let demand = stream.demand().unwrap();
	for _ in 0..3 {
		let mut payload = h264_init();
		payload.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
		stream.write(payload).unwrap();
	}
	stream.finish().unwrap();
	assert_eq!(broadcast.owner.parked(), 1);
	assert_eq!(window(&broadcast, "stream").1, None);

	// Far past the stream's wall-clock timestamps.
	let later = encoded(&broadcast, "later").unwrap();
	picture(&later, ms(1 << 50)).unwrap();
	later.finish(Some(ms((1 << 50) + 40))).unwrap();
	assert_eq!(broadcast.owner.parked(), 1);
	assert_eq!(window(&broadcast, "stream").1, None);
	broadcast.close().unwrap();
	assert!(released(&demand).await);
}
