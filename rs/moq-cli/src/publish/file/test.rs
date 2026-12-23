#![cfg(any(feature = "openh264", feature = "kodecs-h264-encode"))]

use super::*;

/// Every rung of a file's ladder encodes only while watched, its own size included: the watched
/// one delivers, and the others stay advertised with nothing published.
#[tokio::test(start_paused = true)]
async fn unwatched_rungs_publish_nothing() {
	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("clip.y4m");
	let size = moq_video::Size::new(320, 240);
	let mut writer = y4m::Writer::new(File::create(&path).unwrap(), moq_video::FrameRate::new(30, 1).unwrap());
	for _ in 0..10 {
		let picture = moq_video::I420::new(size, vec![0x80; moq_video::I420::len(size).unwrap()]).unwrap();
		writer.write(&picture).unwrap();
	}
	writer.finish().unwrap();
	let args = super::super::tests::raw_args(&[
		"--software",
		"--rendition",
		"sd=0.25",
		"--rendition",
		"md=0.5",
		"--video-file",
		path.to_str().unwrap(),
	]);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let video = Video::open(&path, &args, moq_net::bandwidth::Allocator::unlimited()).unwrap();
	let mut ladder = video.publish(&broadcast, &catalog).await.unwrap();
	let names: Vec<_> = ladder.demands().map(|demand| demand.name().to_owned()).collect();
	assert_eq!(names[..2], ["video/sd", "video/md"]);

	let consumer = broadcast.consume();
	let history = || moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let watched = "video/md";
	let viewer = consumer.track(watched).unwrap().subscribe(history()).await.unwrap();
	let stop = moq_mux::Stop::default();
	ladder
		.run(Instant::now(), &catalog.clock(), false, &stop)
		.await
		.unwrap();
	let renditions = catalog.snapshot().video.renditions;
	assert!(names.iter().all(|name| renditions[name].enabled));
	let mut finished = Vec::new();
	for producer in ladder.producers {
		finished.push(producer.finish().await.unwrap());
	}

	drop(viewer);
	for name in &names {
		let mut track = consumer.track(name).unwrap().subscribe(history()).await.unwrap();
		let mut frames = 0;
		while let Some(mut group) = track.recv_group().await.unwrap() {
			while group.next_frame().await.unwrap().is_some() {
				frames += 1;
			}
		}
		assert_eq!(frames, if name == watched { 10 } else { 0 }, "{name}");
	}
}
