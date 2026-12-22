//! Rung names beside the source renditions a derivative passes through.

use super::*;

/// An H.264 320x240 rendition read from the `video` track.
fn picture() -> hang::catalog::VideoConfig {
	let mut video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	video.coded_width = Some(320);
	video.coded_height = Some(240);
	video.bitrate = Some(1_000_000);
	video.framerate = Some(30.0);
	video.track = Some("video".to_string());
	video
}

/// A source broadcast whose catalog `edit` fills in, with an empty `video` track: enough to
/// resolve a ladder, since no rung encodes until someone asks.
fn source(edit: impl FnOnce(&mut moq_mux::catalog::hang::Catalog)) -> Source {
	let mut broadcast = moq_net::broadcast::Info::default().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut guard = catalog.modify(None).unwrap();
	edit(&mut guard);
	guard.commit().unwrap();
	Source {
		broadcast,
		catalog,
		_track: track,
		size: (320, 240),
	}
}

/// A running transcoder's outputs.
struct Derived {
	catalogs: moq_mux::catalog::Consumer<()>,
	active: active::Consumer,
	output: moq_net::broadcast::Consumer,
	task: tokio::task::JoinHandle<Result<(), Error>>,
}

/// A transcoder passing `source` through beside `rungs`, and its derived catalog.
fn transcode(source: &Source, rungs: impl IntoIterator<Item = Rung>) -> Derived {
	derive(source, rungs, Some(moq_net::path::Relative::new(".").unwrap()))
}

/// A transcoder over `source` with `rungs`, passing the source through from `passthrough`.
fn derive(
	source: &Source,
	rungs: impl IntoIterator<Item = Rung>,
	passthrough: Option<moq_net::path::Relative>,
) -> Derived {
	let config = Config {
		ladder: Ladder::new(rungs).unwrap(),
		encoder: crate::Encoder {
			backend: moq_video::encode::Backend::Software,
			..Default::default()
		},
		decoder: crate::Decoder {
			backend: moq_video::decode::Backend::Software,
			..Default::default()
		},
		source: passthrough,
		..Default::default()
	};
	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config).unwrap();
	let catalogs = moq_mux::catalog::Consumer::<()>::hang(consumer.track(hang::Catalog::DEFAULT_NAME).unwrap());
	let active = transcoder.active();
	Derived {
		catalogs,
		active,
		output: consumer,
		task: tokio::spawn(transcoder.run()),
	}
}

fn rung(short_side: u32, bps: u64) -> Rung {
	Rung::new(short_side, moq_net::bandwidth::Rate::from_bps(bps))
}

/// The derived video IDs, and which of them pass the source through.
fn ids(catalog: &moq_mux::catalog::hang::Catalog) -> Vec<(&str, bool)> {
	catalog
		.video
		.renditions
		.iter()
		.map(|(id, config)| (id.as_str(), config.broadcast.is_some()))
		.collect()
}

/// A source rendition, video or audio, keeps its ID in the derivative, and a rung that would
/// have taken it takes the next name instead.
#[tokio::test]
async fn a_rung_is_named_past_the_source_ids() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let source = source(|catalog| {
		catalog.video.insert("video/120p", picture()).unwrap();
		let audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		catalog.audio.insert("video/180p", audio).unwrap();
	});
	let Derived { mut catalogs, task, .. } = transcode(&source, [rung(120, 100_000), rung(180, 200_000)]);
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 3).await;
	assert_eq!(
		ids(&derived),
		[("video/120p", true), ("video/120p.2", false), ("video/180p.2", false)]
	);
	assert!(derived.audio.renditions["video/180p"].broadcast.is_some());
	task.abort();
}

/// A source rendition that later takes a serving rung's ID keeps it, and the rung moves to a
/// fresh name, its old one retiring, while the rest of the ladder serves on untouched.
#[tokio::test]
async fn a_source_id_taken_later_moves_the_rung() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source(|catalog| {
		catalog.video.insert("video", picture()).unwrap();
	});
	let Derived { mut catalogs, task, .. } = transcode(&source, [rung(120, 100_000), rung(180, 200_000)]);
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 3).await;
	assert_eq!(
		ids(&derived),
		[("video", true), ("video/120p", false), ("video/180p", false)]
	);
	let entry = derived.video.renditions["video/180p"].clone();

	let mut low = picture();
	low.coded_width = Some(160);
	low.coded_height = Some(120);
	low.track = Some("low".to_string());
	let mut guard = source.catalog.modify(None).unwrap();
	guard.video.insert("video/180p", low).unwrap();
	guard.commit().unwrap();

	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 4).await;
	assert_eq!(
		ids(&derived),
		[
			("video", true),
			("video/120p", false),
			("video/180p", true),
			("video/180p.2", false)
		]
	);
	// The same rung under a new name, described exactly as before.
	assert_eq!(derived.video.renditions["video/180p.2"], entry);
	task.abort();
}

/// A capped rung waits out a source with no frame rate, then joins the ladder once one arrives.
#[tokio::test]
async fn a_capped_rung_joins_once_the_rate_is_known() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source(|catalog| {
		let mut video = picture();
		video.framerate = None;
		catalog.video.insert("video", video).unwrap();
	});
	let mut capped = rung(120, 100_000);
	capped.max_framerate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	let Derived { mut catalogs, task, .. } = transcode(&source, [capped, rung(180, 200_000)]);
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 2).await;
	assert_eq!(ids(&derived), [("video", true), ("video/180p", false)]);

	let mut guard = source.catalog.modify(None).unwrap();
	guard.video.renditions.get_mut("video").unwrap().framerate = Some(60.0);
	guard.commit().unwrap();

	// The uncapped rung now encodes at a known rate too, so it is a fresh incarnation.
	let derived = await_catalog(&mut catalogs, |snapshot| {
		snapshot.video.renditions.contains_key("video/120p")
	})
	.await;
	assert_eq!(
		ids(&derived),
		[("video", true), ("video/120p", false), ("video/180p.2", false)]
	);
	assert_eq!(derived.video.renditions["video/120p"].framerate, Some(30.0));
	assert_eq!(derived.video.renditions["video/180p.2"].framerate, Some(60.0));
	task.abort();
}

/// A source whose longest group holds a single 60 fps frame keeps every picture of each group, so
/// a rung capped at 30 can't meet its cap. It retires once the source says so, its meter stops
/// claiming the capped rate, and an uncapped rung serves on.
#[tokio::test]
async fn a_cap_short_groups_rule_out_is_left_out() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source(|catalog| {
		let mut video = picture();
		video.framerate = Some(60.0);
		catalog.video.insert("video", video).unwrap();
	});
	let mut capped = rung(120, 100_000);
	capped.max_framerate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	let Derived {
		mut catalogs,
		mut active,
		output,
		task,
	} = transcode(&source, [capped, rung(180, 200_000)]);
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 3).await;
	assert_eq!(
		ids(&derived),
		[("video", true), ("video/120p", false), ("video/180p", false)]
	);
	let mut renditions = std::collections::BTreeMap::new();
	while renditions.len() < 2 {
		let update = active.next().await.unwrap();
		renditions.insert(update.rendition.name().to_string(), update.rendition);
	}
	let rate = |fps| Some(moq_video::FrameRate::new(fps, 1).unwrap());
	assert_eq!(renditions["video/120p"].framerate(), rate(30));
	let mut watching = subscribe(&output, "video/120p").await;

	let mut guard = source.catalog.modify(None).unwrap();
	guard.sync.interval = Some(std::time::Duration::from_millis(17));
	guard.commit().unwrap();

	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 2).await;
	assert_eq!(ids(&derived), [("video", true), ("video/180p", false)]);
	// The handle a biller already holds stops claiming the rate its frames never met.
	assert!(!renditions["video/120p"].published());
	assert_eq!(renditions["video/120p"].framerate(), None);
	assert!(renditions["video/180p"].published());
	assert_eq!(renditions["video/180p"].framerate(), rate(60));
	// A viewer of the retired rung is refused rather than left waiting on it.
	let ended = watching.recv_group().await;
	assert!(
		matches!(ended, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
		"{:?}",
		ended.err()
	);
	task.abort();
}

/// A rung the source's groups rule out retires even when resolving the rest fails: here the only
/// other rung is H.265, which no software encoder opens.
#[tokio::test]
async fn a_failed_probe_never_keeps_a_rung_short_groups_rule_out() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source(|catalog| {
		let mut video = picture();
		video.framerate = Some(60.0);
		catalog.video.insert("video", video).unwrap();
	});
	let mut capped = rung(120, 100_000);
	capped.max_framerate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	let mut h265 = rung(180, 200_000);
	h265.codec = Some(moq_video::encode::Codec::H265);
	let Derived { mut catalogs, task, .. } = transcode(&source, [capped, h265]);
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 2).await;
	assert_eq!(ids(&derived), [("video", true), ("video/120p", false)]);

	let mut guard = source.catalog.modify(None).unwrap();
	guard.sync.interval = Some(std::time::Duration::from_millis(17));
	guard.commit().unwrap();

	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 1).await;
	assert_eq!(ids(&derived), [("video", true)]);
	task.abort();
}

/// A source at `fps` with the capped rung beside an H.265 one no software encoder opens, so every
/// resolve after the first fails and keeps the ladder as it was.
async fn capped_beside_a_refused_rung(fps: f64) -> (Source, Derived) {
	let source = source(|catalog| {
		let mut video = picture();
		video.framerate = Some(fps);
		catalog.video.insert("video", video).unwrap();
	});
	let mut capped = rung(120, 100_000);
	capped.max_framerate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	let mut h265 = rung(180, 200_000);
	h265.codec = Some(moq_video::encode::Codec::H265);
	let mut derived = transcode(&source, [capped, h265]);
	let catalog = await_catalog(&mut derived.catalogs, |snapshot| snapshot.video.renditions.len() == 2).await;
	assert_eq!(ids(&catalog), [("video", true), ("video/120p", false)]);
	(source, derived)
}

/// A capped rung encoding every picture of a 30 fps source retires once the source doubles its
/// rate with groups too short to halve, even though the failed resolve keeps the rest as it was.
#[tokio::test]
async fn a_rate_change_short_groups_rule_out_retires_the_rung() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (mut source, Derived { mut catalogs, task, .. }) = capped_beside_a_refused_rung(30.0).await;
	let mut guard = source.catalog.modify(None).unwrap();
	guard.sync.interval = Some(std::time::Duration::from_millis(17));
	guard.commit().unwrap();
	let mut guard = source.catalog.modify(None).unwrap();
	guard.video.renditions.get_mut("video").unwrap().framerate = Some(60.0);
	guard.commit().unwrap();

	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 1).await;
	assert_eq!(ids(&derived), [("video", true)]);
	task.abort();
}

/// A capped rung retires once the source stops declaring its rate, even though the failed
/// resolve keeps the rest as it was, since its cadence no longer follows from anything known. A
/// source renaming its rendition in place on the same track at the same time is still the one
/// the rung decodes. The rung returns under a fresh name once the rate does.
#[tokio::test]
async fn a_rate_gone_unknown_retires_the_capped_rung() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (
		mut source,
		Derived {
			mut catalogs,
			output,
			task,
			..
		},
	) = capped_beside_a_refused_rung(60.0).await;
	let mut watching = subscribe(&output, "video/120p").await;

	let mut guard = source.catalog.modify(None).unwrap();
	let mut renamed = guard.video.renditions.remove("video").unwrap();
	renamed.framerate = None;
	guard.video.renditions.insert("main".to_string(), renamed);
	guard.commit().unwrap();
	let derived = await_catalog(&mut catalogs, |snapshot| {
		!snapshot.video.renditions.contains_key("video/120p")
	})
	.await;
	assert_eq!(ids(&derived), [("main", true)]);
	let ended = watching.recv_group().await;
	assert!(
		matches!(ended, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
		"{:?}",
		ended.err()
	);

	let mut guard = source.catalog.modify(None).unwrap();
	guard.video.renditions.get_mut("main").unwrap().framerate = Some(60.0);
	guard.commit().unwrap();
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 2).await;
	assert_eq!(ids(&derived), [("main", true), ("video/120p.2", false)]);
	task.abort();
}

/// A capped rung that moved to a fresh name keeps billing under the handle a cursor already
/// holds, so that handle too stops claiming the capped rate once short groups rule the cap out.
#[tokio::test]
async fn a_moved_rung_old_handle_drops_a_rate_short_groups_rule_out() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source(|catalog| {
		let mut video = picture();
		video.framerate = Some(60.0);
		catalog.video.insert("video", video).unwrap();
	});
	let mut capped = rung(120, 100_000);
	capped.max_framerate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	let Derived {
		mut catalogs,
		mut active,
		task,
		..
	} = transcode(&source, [capped, rung(180, 200_000)]);
	let mut renditions = std::collections::BTreeMap::new();
	let mut collect = async |name: &str| {
		while !renditions.contains_key(name) {
			let update = active.next().await.unwrap();
			renditions
				.entry(update.rendition.name().to_string())
				.or_insert(update.rendition);
		}
	};
	collect("video/120p").await;

	let mut low = picture();
	low.coded_width = Some(160);
	low.coded_height = Some(120);
	low.track = Some("low".to_string());
	let mut guard = source.catalog.modify(None).unwrap();
	guard.video.insert("video/120p", low).unwrap();
	guard.commit().unwrap();
	collect("video/120p.2").await;
	let rate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	assert!(!renditions["video/120p"].published());
	assert_eq!(renditions["video/120p"].framerate(), rate);

	let mut guard = source.catalog.modify(None).unwrap();
	guard.sync.interval = Some(std::time::Duration::from_millis(17));
	guard.commit().unwrap();
	let derived = await_catalog(&mut catalogs, |snapshot| {
		!snapshot.video.renditions.contains_key("video/120p.2")
	})
	.await;
	assert_eq!(
		ids(&derived),
		[("video", true), ("video/120p", true), ("video/180p", false)]
	);
	assert_eq!(renditions["video/120p"].framerate(), None);
	assert_eq!(renditions["video/120p.2"].framerate(), None);
	task.abort();
}

/// A capped rung withdrawn while the source briefly advertises no usable picture returns, under
/// a fresh name, once the source advertises the same picture again.
#[tokio::test]
async fn a_withdrawn_rung_returns_once_the_source_does() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source(|catalog| {
		let mut video = picture();
		video.framerate = Some(60.0);
		catalog.video.insert("video", video).unwrap();
	});
	let mut capped = rung(120, 100_000);
	capped.max_framerate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	let Derived { mut catalogs, task, .. } = transcode(&source, [capped, rung(180, 200_000)]);
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 3).await;
	assert_eq!(
		ids(&derived),
		[("video", true), ("video/120p", false), ("video/180p", false)]
	);

	// A reopened camera, republished before it knows its own mode.
	let mut guard = source.catalog.modify(None).unwrap();
	let video = guard.video.renditions.get_mut("video").unwrap();
	video.coded_width = None;
	video.coded_height = None;
	video.framerate = None;
	guard.commit().unwrap();
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 2).await;
	assert_eq!(ids(&derived), [("video", true), ("video/180p", false)]);

	let mut guard = source.catalog.modify(None).unwrap();
	let mut video = picture();
	video.framerate = Some(60.0);
	guard.video.renditions.insert("video".to_string(), video);
	guard.commit().unwrap();
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 3).await;
	assert_eq!(
		ids(&derived),
		[("video", true), ("video/120p.2", false), ("video/180p", false)]
	);
	task.abort();
}

/// A ladder over `rendition` with a 120p rung capped at 30 and an uncapped 180p one, decoding a
/// source track with no media yet, the meters it publishes to, and its session budget, whose
/// probe permit a test holds to stop the ladder at its next probe.
async fn capped_ladder(
	rendition: &hang::catalog::VideoConfig,
) -> (
	moq_net::broadcast::Producer,
	crate::pipeline::Pipeline,
	active::Producer,
	crate::Sessions,
) {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let sessions = crate::Sessions::new(std::num::NonZeroUsize::MIN);
	let mut capped = rung(120, 100_000);
	capped.max_framerate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	let config = Config {
		ladder: Ladder::new([capped, rung(180, 200_000)]).unwrap(),
		sessions: sessions.clone(),
		encoder: crate::Encoder {
			backend: moq_video::encode::Backend::Software,
			..Default::default()
		},
		decoder: crate::Decoder {
			backend: moq_video::decode::Backend::Software,
			..Default::default()
		},
		..Default::default()
	};
	let decoders = crate::catalog::Decoders::new(config.decoder());
	let active = active::Producer::default();
	let pipeline = crate::pipeline::Pipeline::new(
		broadcast.consume(),
		config,
		crate::pipeline::Outputs {
			active: active.clone(),
			..Default::default()
		},
		decoders,
		"video".into(),
		rendition.clone(),
		hang::container::TIMESCALE,
		Default::default(),
	)
	.await
	.unwrap();
	(broadcast, pipeline, active, sessions)
}

/// The rung names a ladder publishes, sorted.
fn names(pipeline: &crate::pipeline::Pipeline) -> Vec<String> {
	let mut names: Vec<_> = pipeline
		.rungs()
		.iter()
		.map(|published| published.rung.name.clone())
		.collect();
	names.sort();
	names
}

/// What a cursor reports next, as rendition names and whether each is published, by name.
fn drain(cursor: &mut active::Consumer) -> Vec<(String, bool)> {
	let mut updates: Vec<_> = std::iter::from_fn(|| cursor.try_next())
		.map(|update| (update.rendition.name().to_string(), update.published))
		.collect();
	updates.sort();
	updates
}

/// A rate change retires a capped rung and publishes its replacement in one change, so a cursor
/// never sees the ladder without it while the replacement's probe runs. Cancelled mid-probe, the
/// dropped ladder still retires it.
#[tokio::test]
async fn a_cursor_never_sees_a_rate_change_half_done() {
	let mut original = picture();
	original.framerate = Some(60.0);
	let mut changed = original.clone();
	changed.framerate = Some(50.0);
	let mut snapshot = hang::catalog::Video::default();
	snapshot.insert("video", changed).unwrap();

	let (_broadcast, mut pipeline, active, sessions) = capped_ladder(&original).await;
	let mut cursor = active.consume();
	drain(&mut cursor);
	{
		// Held, so the ladder stops at its first probe.
		let probing = sessions.probe().await;
		let mut follow = std::pin::pin!(pipeline.follow(&snapshot));
		assert!(
			futures::poll!(&mut follow).is_pending(),
			"the new shapes probe an encoder"
		);
		assert_eq!(drain(&mut cursor), [], "nothing moves before the snapshot commits");
		drop(probing);
		assert!(follow.await.is_none(), "the stream it serves");
	}
	assert_eq!(
		drain(&mut cursor),
		[
			("video/120p".to_string(), false),
			("video/120p.2".to_string(), true),
			("video/180p".to_string(), false),
			("video/180p.2".to_string(), true),
		]
	);

	let (_broadcast, mut pipeline, active, sessions) = capped_ladder(&original).await;
	let mut cursor = active.consume();
	drain(&mut cursor);
	{
		let _probing = sessions.probe().await;
		let mut follow = std::pin::pin!(pipeline.follow(&snapshot));
		assert!(
			futures::poll!(&mut follow).is_pending(),
			"the new shapes probe an encoder"
		);
	}
	drop(pipeline);
	assert_eq!(
		drain(&mut cursor),
		[("video/120p".to_string(), false), ("video/180p".to_string(), false)]
	);
}

/// A capped rung withdrawn by a snapshot that moves the ladder to another stream returns, under
/// a fresh name, when the next snapshot takes the move back before it lands.
#[tokio::test]
async fn a_withdrawn_rung_returns_when_its_move_is_taken_back() {
	let mut original = picture();
	original.framerate = Some(60.0);
	let (_broadcast, mut pipeline, _active, _sessions) = capped_ladder(&original).await;
	assert_eq!(names(&pipeline), ["video/120p", "video/180p"]);

	// Another profile on the same track, at a rate the capped rung no longer divides by two.
	let mut moved = original.clone();
	moved.codec = hang::catalog::H264 {
		in_band: true,
		profile: 0x4d,
		constraints: 0,
		level: 30,
	}
	.into();
	moved.framerate = Some(30.0);
	let mut snapshot = hang::catalog::Video::default();
	snapshot.insert("video", moved).unwrap();
	let next = pipeline.follow(&snapshot).await;
	assert!(next.is_some(), "a new stream waits on its timescale");
	drop(next);
	assert_eq!(names(&pipeline), ["video/180p"]);

	let mut snapshot = hang::catalog::Video::default();
	snapshot.insert("video", original).unwrap();
	assert!(pipeline.follow(&snapshot).await.is_none(), "the stream it serves");
	assert_eq!(names(&pipeline), ["video/120p.2", "video/180p"]);
}

/// A derivative that passes nothing through has no source IDs to avoid, so its rungs keep their
/// first names even where the source uses the same IDs.
#[tokio::test]
async fn without_passthrough_rungs_keep_their_names() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let source = source(|catalog| {
		catalog.video.insert("video/120p", picture()).unwrap();
	});
	let Derived { mut catalogs, task, .. } = derive(&source, [rung(120, 100_000)], None);
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 1).await;
	assert_eq!(ids(&derived), [("video/120p", false)]);
	task.abort();
}
