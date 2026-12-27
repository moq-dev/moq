use super::{super::*, records_the_start};

const WATCHED: &str = "video/md";

/// Publish a ten-frame clip as a three-rung ladder with only [`WATCHED`] watched, returning how
/// many frames each rendition kept, smallest first.
async fn kept(flags: &[&str]) -> Vec<(String, usize)> {
	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("clip.y4m");
	let size = moq_video::Size::new(320, 240);
	let mut writer = y4m::Writer::new(File::create(&path).unwrap(), moq_video::FrameRate::new(30, 1).unwrap());
	for _ in 0..10 {
		let picture = moq_video::I420::new(size, vec![0x80; moq_video::I420::len(size).unwrap()]).unwrap();
		writer.write(&picture).unwrap();
	}
	writer.finish().unwrap();
	let mut argv = vec!["--software", "--rendition", "sd=0.25", "--rendition", "md=0.5"];
	argv.extend(["--video-file", path.to_str().unwrap()]);
	argv.extend_from_slice(flags);
	let args = crate::publish::tests::raw_args(&argv);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let video = Video::open(&path, &args, moq_net::bandwidth::Allocator::unlimited()).unwrap();
	let mut ladder = video.publish(&broadcast, &catalog).await.unwrap();
	let names: Vec<_> = ladder.demands().map(|demand| demand.name().to_owned()).collect();
	assert_eq!(names[..2], ["video/sd", "video/md"]);

	let consumer = broadcast.consume();
	let history = || moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let viewer = consumer.track(WATCHED).unwrap().subscribe(history()).await.unwrap();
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
	let mut kept = Vec::new();
	for name in names {
		let mut track = consumer.track(&name).unwrap().subscribe(history()).await.unwrap();
		let mut frames = 0;
		while let Some(mut group) = track.recv_group().await.unwrap() {
			while group.next_frame().await.unwrap().is_some() {
				frames += 1;
			}
		}
		kept.push((name, frames));
	}
	kept
}

/// Every rung of a file's ladder keeps its recent past before anyone watches it.
#[tokio::test(start_paused = true)]
async fn unwatched_rungs_keep_their_past() {
	let kept = kept(&[]).await;
	assert_eq!(kept.len(), 3);
	assert!(kept.iter().all(|(_, frames)| *frames == 10), "{kept:?}");
}

/// With `--demand` every rung encodes only while watched, the file's own size included: the
/// watched one delivers, and the others stay advertised with nothing published.
#[tokio::test(start_paused = true)]
async fn unwatched_rungs_on_demand_publish_nothing() {
	let kept = kept(&["--demand"]).await;
	assert_eq!(kept.len(), 3);
	for (name, frames) in kept {
		assert_eq!(frames, if name == WATCHED { 10 } else { 0 }, "{name}");
	}
}

/// `--metrics` records the first picture's start once it is wanted, readable while it plays.
#[tokio::test(start_paused = true)]
async fn metrics_record_when_the_video_starts() {
	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("clip.y4m");
	let size = moq_video::Size::new(320, 240);
	let mut writer = y4m::Writer::new(File::create(&path).unwrap(), moq_video::FrameRate::new(30, 1).unwrap());
	let picture = moq_video::I420::new(size, vec![0x80; moq_video::I420::len(size).unwrap()]).unwrap();
	writer.write(&picture).unwrap();
	writer.finish().unwrap();
	records_the_start(&["--software", "--video-file", path.to_str().unwrap()]).await;
}
