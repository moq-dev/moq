use std::sync::Arc;

use super::*;

/// A transcoder of `source` with a pull handle taken before it runs.
fn pull(source: &Source, config: Config) -> (Running, crate::decoded::Consumer) {
	Running::start_with(source.broadcast.consume(), config, Transcoder::decoded)
}

/// Send the source five more pictures from index `first`.
fn send(track: &moq_net::track::Producer, first: u64) {
	media_group(track, Open::Append, frames(first, 5)).finish().unwrap();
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
/// decodes, and encodes nothing. Handles read the one decode independently, each at its own pace, and
/// it outlives the first to go, letting the source go with the last.
#[tokio::test(start_paused = true)]
async fn pull_handles_alone_drive_one_decode() {
	let source = source_catalog(320, 240);
	let wanted = source._track.demand();
	let (mut run, (mut first, mut second)) =
		Running::start_with(source.broadcast.consume(), software(&[120]), |transcoder| {
			(transcoder.decoded(), transcoder.decoded())
		});
	let counters = run.active.decoded();

	rung::until_wanted(&wanted, true).await.unwrap();
	let rendition = run.active.next().await.unwrap().rendition;
	send(&source._track, 0);
	let shared = pull_until(&mut first, 4).await;
	assert_eq!(shared.size(), moq_video::Size::new(320, 240));
	assert!(Arc::ptr_eq(&shared, &pull_until(&mut second, 4).await), "two decodes");
	drop(first);
	send(&source._track, 5);
	pull_until(&mut second, 9).await;
	assert_eq!(counters.frames(), 10);
	assert_eq!(counters.pixels(), 10 * 320 * 240);

	// The meter counts every frame any pipeline encoded, not only the edges a cursor saw.
	assert_eq!(rendition.frames(), 0, "a rung encoded for the pull handle");
	assert!(wanted.wanted());
	drop(second);
	rung::until_wanted(&wanted, false).await.unwrap();
}

/// Beside an encoding rung the pull handle reads the same decode, which outlives the rung's
/// demand while the handle holds it, and the handle ends with the transcoder.
#[tokio::test(start_paused = true)]
async fn a_pull_handle_shares_the_rungs_decode() {
	let source = source_catalog(320, 240);
	let wanted = source._track.demand();
	let (mut run, mut decoded) = pull(&source, software(&[120]));

	let mut viewer = subscribe(&run.output, "video/120p").await.ordered();
	send(&source._track, 0);
	let mut group = viewer.next_group().await.unwrap().unwrap();
	while group.read_frame().await.unwrap().is_some() {}
	assert_eq!(group.frame_count(), 5);
	pull_until(&mut decoded, 4).await;

	drop(group);
	drop(viewer);
	send(&source._track, 5);
	pull_until(&mut decoded, 9).await;
	assert!(wanted.wanted(), "the source went unsubscribed under the pull handle");

	drop(source);
	assert!(
		decoded.next().await.is_none(),
		"the pull handle outlived the transcoder"
	);
	run.ended().await.unwrap();
}

/// A source moving onto another track rebuilds the shared decode; the pull handle moves with it and
/// releases the track it left. A track that finishes before the catalog names its replacement leaves
/// the handle waiting rather than ended.
#[tokio::test(start_paused = true)]
async fn a_pull_handle_follows_a_source_switch() {
	for finished in [false, true] {
		let mut source = source_catalog(320, 240);
		let old = source._track.demand();
		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		let next = source.broadcast.create_track("next", info).unwrap();
		let (_run, mut decoded) = pull(&source, software(&[120]));

		rung::until_wanted(&old, true).await.unwrap();
		send(&source._track, 0);
		pull_until(&mut decoded, 4).await;
		if finished {
			let _finished = source._track.clone().finish().unwrap();
			rung::until_wanted(&old, false).await.unwrap();
			assert!(!decoded.is_closed(), "a finished track ended the pull handle");
		}

		// The same picture on another track, as a publisher reconnecting under a new name would.
		let video = source.video();
		source.publish("next", video);
		rung::until_wanted(&next.demand(), true).await.unwrap();
		rung::until_wanted(&old, false).await.unwrap();
		send(&next, 100);
		pull_until(&mut decoded, 104).await;
	}
}

/// With audio targets and no video rung there is no ladder to encode, but a pull handle still
/// selects and decodes the source video.
#[tokio::test(start_paused = true)]
async fn a_pull_handle_decodes_beside_audio_alone() {
	let source = source_catalog(320, 240);
	let mut config = software(&[]);
	config.audio.push(AudioRung::new(moq_audio::encode::Codec::Opus));
	let (_run, mut decoded) = pull(&source, config);

	rung::until_wanted(&source._track.demand(), true).await.unwrap();
	send(&source._track, 0);
	pull_until(&mut decoded, 4).await;
}

/// Cancelling the transcoder ends every pull handle and lets the source go, even with the source
/// still live and the handles still held.
#[tokio::test(start_paused = true)]
async fn cancelling_the_transcoder_ends_the_pull_handles() {
	let source = source_catalog(320, 240);
	let wanted = source._track.demand();
	let (run, mut decoded) = pull(&source, software(&[120]));

	rung::until_wanted(&wanted, true).await.unwrap();
	send(&source._track, 0);
	pull_until(&mut decoded, 4).await;
	run.task.abort();
	assert!(decoded.next().await.is_none(), "a pull handle outlived its transcoder");
	rung::until_wanted(&wanted, false).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn thumbnail_joins_and_releases_the_shared_decode() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	source.catalog.modify(None).unwrap().video.rotation = Some(90.0);
	let wanted = source._track.demand();
	let mut config = software(&[120]);
	config.thumbnail = true;
	let mut run = Running::start(&source.broadcast, config);
	let catalog = run.until(|root| !root.thumbnail.is_empty()).await;
	let (name, entry) = catalog.thumbnail.renditions.iter().next().unwrap();
	assert_eq!(entry, &hang::catalog::ThumbnailConfig::new("image/jpeg", 240, 320));
	assert!(!wanted.wanted());
	let mut last = None;
	for index in [108_000, 108_005] {
		let mut reader = subscribe(&run.output, name).await;
		rung::until_wanted(&wanted, true).await.unwrap();
		send(&source._track, index);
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
	let resized = run
		.until(|root| root.thumbnail.renditions.values().any(|entry| entry.height == 180))
		.await;
	assert_eq!(resized.thumbnail.renditions.len(), 1);
	assert!(!resized.thumbnail.renditions.contains_key(name));
	assert!(!wanted.wanted());
}
