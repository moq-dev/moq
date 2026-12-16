use super::*;

#[test]
fn negative_framerate_leaves_both_catalogs_unchanged() {
	let _clock = crate::clock::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
	let video = |framerate| {
		let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.framerate = Some(framerate);
		config
	};
	catalog
		.mutate(
			|catalog| {
				catalog.video.insert("v", video(29.97)).unwrap();
				catalog.video.insert("zero", video(0.0)).unwrap();
			},
			None,
		)
		.unwrap();
	let before = (sent(&catalog), msf_sent(&catalog));
	catalog
		.mutate(
			|catalog| {
				catalog.video.renditions.insert("bad".into(), video(-0.5));
			},
			None,
		)
		.unwrap_err();
	assert_eq!((sent(&catalog), msf_sent(&catalog)), before);
	let hang = wire(&catalog);
	assert_eq!(hang.video.renditions.len(), 2);
	assert_eq!(hang.video.renditions["zero"].framerate, None);
	assert_eq!(hang.video.renditions["v"].framerate, Some(29.97));
	let msf = msf_wire(&catalog);
	assert_eq!(msf.tracks.len(), 2);
	let rate = |name: &str| msf.tracks.iter().find(|track| track.name == name).unwrap().framerate;
	assert_eq!(rate("zero"), None);
	assert_eq!(rate("v"), Some(29.97));
}

#[test]
fn zero_framerate_allows_measurement() {
	let _clock = crate::clock::mock();
	let (_broadcast, catalog, mut renditions) = estimating(&["v"]);
	let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.framerate = Some(0.0);
	let video = &mut renditions[0];
	video.set(config).unwrap();
	video
		.estimate(crate::catalog::Estimate::default().with_framerate(25.0))
		.unwrap();
	assert_eq!(wire(&catalog).video.renditions["v"].framerate, Some(25.0));
	assert_eq!(msf_wire(&catalog).tracks[0].framerate, None);
}
