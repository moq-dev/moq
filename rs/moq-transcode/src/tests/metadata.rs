//! Which track a timing reader's request is answered from.

use super::*;

async fn timing(viewer: &moq_net::broadcast::Consumer, name: &str) -> moq_net::Result<moq_net::meta::Ordered> {
	Ok(viewer.timestamps(name)?.subscribe(None).await?.ordered())
}

fn config() -> Config {
	let mut config = Config {
		ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
		..Default::default()
	};
	config.encoder.backend = moq_video::encode::Backend::Software;
	config.decoder.backend = moq_video::decode::Backend::Software;
	config
}

/// The output's timing comes apart from its payload, so a track published beside the rungs
/// would otherwise have no timing at all. One still open does not hold up the shutdown.
#[tokio::test(start_paused = true)]
async fn a_track_beside_the_rungs_keeps_its_frame_timing() {
	let mut source = source_catalog(320, 240);
	let output = moq_net::broadcast::Info::default().produce();
	let info = hang::container::track_info(0).with_timescale(moq_net::Timescale::MICRO);
	let notes = output.create_track("notes", info).unwrap();
	let viewer = output.consume();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(viewer.track(hang::Catalog::DEFAULT_NAME).unwrap());
	let transcoder = tokio::spawn(transcoder.run());
	await_catalog(&mut catalogs, |root| root.video.renditions.contains_key("video/120p")).await;

	let mut group = notes
		.append_group(Frame::new(moq_net::Timestamp::from_micros(5).unwrap(), "a"))
		.unwrap();
	group
		.write_frame(Frame::new(moq_net::Timestamp::from_micros(7).unwrap(), "b"))
		.unwrap();
	group.finish_at(9).unwrap();
	let mut reader = timing(&viewer, "notes").await.unwrap();
	let mut group = reader.next_group().await.unwrap().unwrap();
	for at in [5, 7] {
		let frame = group.next_frame().await.unwrap().unwrap();
		assert_eq!(frame.timestamp.value(), at);
	}
	assert!(group.next_frame().await.unwrap().is_none());
	assert_eq!((group.start, group.end()), (5, Some(9)));
	assert_eq!(
		timing(&viewer, "missing").await.err().unwrap().to_string(),
		moq_net::Error::Stream(moq_net::StreamError::NotFound).to_string()
	);

	source.catalog.finish().unwrap();
	transcoder.await.unwrap().unwrap();
	drop(notes);
}

/// A retired rung may still be encoding its last group for its viewers. A timing reader of the
/// old name must not become one of them.
#[tokio::test(start_paused = true)]
async fn a_retired_rung_is_not_read_for_its_timing() {
	let mut source = source_catalog(320, 240);
	let output = moq_net::broadcast::Info::default().produce();
	let viewer = output.consume();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(viewer.track(hang::Catalog::DEFAULT_NAME).unwrap());
	let transcoder = tokio::spawn(transcoder.run());
	await_catalog(&mut catalogs, |root| root.video.renditions.contains_key("video/120p")).await;

	let mut payload = subscribe(&viewer, "video/120p").await;
	let open = media_group(&source._track, Open::Append, frames(0, 1));
	let _group = payload.recv_group().await.unwrap().unwrap();
	source.resize(640, 360);
	await_catalog(&mut catalogs, |root| !root.video.renditions.contains_key("video/120p")).await;
	assert_eq!(
		timing(&viewer, "video/120p").await.err().unwrap().to_string(),
		moq_net::Error::Stream(moq_net::StreamError::NotFound).to_string()
	);
	drop(open);
	transcoder.abort();
}
