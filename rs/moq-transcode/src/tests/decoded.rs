use std::sync::Arc;

use super::*;

fn config() -> Config {
	Config {
		ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
		encoder: Encoder {
			backend: moq_video::encode::Backend::Software,
			..Default::default()
		},
		decoder: Decoder {
			backend: moq_video::decode::Backend::Software,
			..Default::default()
		},
		source: None,
		..Default::default()
	}
}

/// Pull pictures until the one shown at frame `index`, which the source must still send.
pub(super) async fn pull_until(decoded: &mut crate::decoded::Consumer, index: u64) -> Arc<moq_video::Frame> {
	loop {
		let frame = decoded.next().await.expect("the pull handle ended");
		let at = frame.timestamp.as_micros().unwrap();
		assert!(at <= u128::from(index * FRAME), "pulled past frame {index}");
		if at == u128::from(index * FRAME) {
			return frame;
		}
	}
}

/// A pull handle is demand on its own: with no rung asked for, it subscribes the source and
/// decodes, encodes nothing, and lets the source go when dropped.
#[tokio::test(start_paused = true)]
async fn a_pull_handle_alone_drives_the_decode() {
	let source = source_catalog(320, 240);
	let wanted = source._track.demand();
	let output = moq_net::broadcast::Info::default().produce();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut decoded = transcoder.decoded();
	let mut active = transcoder.active();
	let counters = active.decoded();
	let task = tokio::spawn(transcoder.run());

	rung::until_wanted(&wanted, true).await.unwrap();
	let rendition = active.next().await.unwrap().rendition;
	media_group(&source._track, Open::Append, frames(0, 5))
		.finish()
		.unwrap();
	assert_eq!(pull_until(&mut decoded, 4).await.size(), moq_video::Size::new(320, 240));
	media_group(&source._track, Open::Append, frames(5, 5))
		.finish()
		.unwrap();
	pull_until(&mut decoded, 9).await;
	assert_eq!(counters.frames(), 10);
	assert_eq!(counters.pixels(), 10 * 320 * 240);

	// The meter counts every frame any pipeline encoded, not only the edges a cursor saw.
	assert_eq!(rendition.frames(), 0, "a rung encoded for the pull handle");
	drop(decoded);
	rung::until_wanted(&wanted, false).await.unwrap();
	task.abort();
}

/// Beside an encoding rung the pull handle reads the same decode, which outlives the rung's
/// demand while the handle holds it, and the handle ends with the transcoder.
#[tokio::test(start_paused = true)]
async fn a_pull_handle_shares_the_rungs_decode() {
	let source = source_catalog(320, 240);
	let wanted = source._track.demand();
	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut decoded = transcoder.decoded();
	let task = tokio::spawn(transcoder.run());

	let mut viewer = subscribe(&consumer, "video/120p").await.ordered();
	media_group(&source._track, Open::Append, frames(0, 5))
		.finish()
		.unwrap();
	let mut group = viewer.next_group().await.unwrap().unwrap();
	while group.read_frame().await.unwrap().is_some() {}
	assert_eq!(group.frame_count(), 5);
	pull_until(&mut decoded, 4).await;

	drop(group);
	drop(viewer);
	media_group(&source._track, Open::Append, frames(5, 5))
		.finish()
		.unwrap();
	pull_until(&mut decoded, 9).await;
	assert!(wanted.wanted(), "the source went unsubscribed under the pull handle");

	drop(source);
	assert!(
		decoded.next().await.is_none(),
		"the pull handle outlived the transcoder"
	);
	task.await.unwrap().unwrap();
}

/// A source moving onto another track rebuilds the shared decode; the pull handle moves with it
/// and releases the track it left.
#[tokio::test(start_paused = true)]
async fn a_pull_handle_follows_a_source_switch() {
	let mut source = source_catalog(320, 240);
	let old = source._track.demand();
	let next = source
		.broadcast
		.create_track("next", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let moved = next.demand();
	let output = moq_net::broadcast::Info::default().produce();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut decoded = transcoder.decoded();
	let task = tokio::spawn(transcoder.run());

	rung::until_wanted(&old, true).await.unwrap();
	media_group(&source._track, Open::Append, frames(0, 5))
		.finish()
		.unwrap();
	pull_until(&mut decoded, 4).await;

	// The same picture on another track, as a publisher reconnecting under a new name would.
	let video = source.catalog.snapshot().video.renditions["video"].clone();
	{
		let mut guard = source.catalog.modify(None).unwrap();
		guard.video = hang::catalog::Video::default();
		guard.video.insert("next", video).unwrap();
	}
	rung::until_wanted(&moved, true).await.unwrap();
	rung::until_wanted(&old, false).await.unwrap();
	media_group(&next, Open::Append, frames(100, 5)).finish().unwrap();
	pull_until(&mut decoded, 104).await;
	task.abort();
}

/// With audio targets and no video rung there is no ladder to encode, but a pull handle still
/// selects and decodes the source video.
#[tokio::test(start_paused = true)]
async fn a_pull_handle_decodes_beside_audio_alone() {
	let source = source_catalog(320, 240);
	let mut config = config();
	config.ladder = Ladder::new([]).unwrap();
	config.audio.push(AudioRung::new(moq_audio::encode::Codec::Opus));
	let output = moq_net::broadcast::Info::default().produce();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config).unwrap();
	let mut decoded = transcoder.decoded();
	let task = tokio::spawn(transcoder.run());

	rung::until_wanted(&source._track.demand(), true).await.unwrap();
	media_group(&source._track, Open::Append, frames(0, 5))
		.finish()
		.unwrap();
	pull_until(&mut decoded, 4).await;
	task.abort();
}

/// A source that finishes its track and then names a replacement, in that order, leaves the
/// pull handle waiting rather than ended, and it picks up the replacement's pictures.
#[tokio::test(start_paused = true)]
async fn a_pull_handle_waits_out_a_finished_track_for_its_replacement() {
	let source = source_catalog(320, 240);
	let old = source._track.demand();
	let next = source
		.broadcast
		.create_track("next", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let moved = next.demand();
	let output = moq_net::broadcast::Info::default().produce();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut decoded = transcoder.decoded();
	let task = tokio::spawn(transcoder.run());

	rung::until_wanted(&old, true).await.unwrap();
	media_group(&source._track, Open::Append, frames(0, 5))
		.finish()
		.unwrap();
	pull_until(&mut decoded, 4).await;
	let Source {
		broadcast: _broadcast,
		mut catalog,
		_track: track,
		..
	} = source;
	let _finished = track.finish().unwrap();
	rung::until_wanted(&old, false).await.unwrap();
	assert!(!decoded.is_closed(), "a finished track ended the pull handle");

	let video = catalog.snapshot().video.renditions["video"].clone();
	{
		let mut guard = catalog.modify(None).unwrap();
		guard.video = hang::catalog::Video::default();
		guard.video.insert("next", video).unwrap();
	}
	rung::until_wanted(&moved, true).await.unwrap();
	media_group(&next, Open::Append, frames(100, 5)).finish().unwrap();
	pull_until(&mut decoded, 104).await;
	task.abort();
}

/// Cancelling the transcoder ends every pull handle and lets the source go, even with the source
/// still live and the handles still held.
#[tokio::test(start_paused = true)]
async fn cancelling_the_transcoder_ends_the_pull_handles() {
	let source = source_catalog(320, 240);
	let wanted = source._track.demand();
	let output = moq_net::broadcast::Info::default().produce();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut decoded = transcoder.decoded();
	let task = tokio::spawn(transcoder.run());

	rung::until_wanted(&wanted, true).await.unwrap();
	media_group(&source._track, Open::Append, frames(0, 5))
		.finish()
		.unwrap();
	pull_until(&mut decoded, 4).await;
	task.abort();
	assert!(decoded.next().await.is_none(), "a pull handle outlived its transcoder");
	rung::until_wanted(&wanted, false).await.unwrap();
}

/// Handles taken before the transcoder runs read the one decode independently, each at its own
/// pace, and the decode outlives the first to go.
#[tokio::test(start_paused = true)]
async fn handles_taken_before_run_read_independently() {
	let source = source_catalog(320, 240);
	let wanted = source._track.demand();
	let output = moq_net::broadcast::Info::default().produce();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut first = transcoder.decoded();
	let mut second = transcoder.decoded();
	let task = tokio::spawn(transcoder.run());

	rung::until_wanted(&wanted, true).await.unwrap();
	media_group(&source._track, Open::Append, frames(0, 5))
		.finish()
		.unwrap();
	let shared = pull_until(&mut first, 4).await;
	assert!(Arc::ptr_eq(&shared, &pull_until(&mut second, 4).await), "two decodes");

	drop(first);
	media_group(&source._track, Open::Append, frames(5, 5))
		.finish()
		.unwrap();
	pull_until(&mut second, 9).await;
	assert!(wanted.wanted());
	task.abort();
}

#[tokio::test(start_paused = true)]
async fn thumbnail_joins_and_releases_the_shared_decode() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	source.catalog.modify(None).unwrap().video.rotation = Some(90.0);
	let wanted = source._track.demand();
	let output = moq_net::broadcast::Info::default().produce();
	let viewer = output.consume();
	let mut config = config();
	config.thumbnail = true;
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config).unwrap();
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(viewer.track(hang::Catalog::DEFAULT_NAME).unwrap());
	let task = tokio::spawn(transcoder.run());
	let catalog = await_catalog(&mut catalogs, |root| !root.thumbnail.is_empty()).await;
	let (name, entry) = catalog.thumbnail.renditions.iter().next().unwrap();
	assert_eq!(entry, &hang::catalog::ThumbnailConfig::new("image/jpeg", 240, 320));
	assert!(!wanted.wanted());
	let mut last = None;
	for index in [108_000, 108_005] {
		let mut reader = subscribe(&viewer, name).await;
		rung::until_wanted(&wanted, true).await.unwrap();
		media_group(&source._track, Open::Append, frames(index, 5))
			.finish()
			.unwrap();
		// A rejoin may deliver the previous image before the requested refresh.
		let refresh = reader.refresh();
		clock.advance(reader.info().refresh.interval.unwrap()).unwrap();
		refresh.await.unwrap();
		let mut group = reader.recv_group().await.unwrap().unwrap();
		if Some(group.start) == last {
			group = reader.recv_group().await.unwrap().unwrap();
		}
		assert!(Some(group.start) > last);
		last = Some(group.start);
		assert!((108_000 * FRAME..(index + 5) * FRAME).contains(&group.start));
		assert!(
			group
				.read_frame()
				.await
				.unwrap()
				.unwrap()
				.payload
				.starts_with(&[0xff, 0xd8])
		);
		drop(group);
		drop(reader);
		rung::until_wanted(&wanted, false).await.unwrap();
	}
	source.resize(640, 360);
	let resized = await_catalog(&mut catalogs, |root| {
		root.thumbnail.renditions.values().any(|entry| entry.height == 180)
	})
	.await;
	assert_eq!(resized.thumbnail.renditions.len(), 1);
	assert!(!resized.thumbnail.renditions.contains_key(name));
	assert!(!wanted.wanted());
	task.abort();
}
