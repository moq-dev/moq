//! Rung names beside the source renditions a derivative passes through.

use super::*;

/// A source declaring one 320x240 rendition at `fps`, or an unknown rate.
fn source_at(fps: Option<f64>) -> Source {
	let mut video = picture(320, 240);
	video.framerate = fps;
	let mut source = source_catalog(320, 240);
	source.publish("video", video);
	source
}

/// Edit the source's catalog in one update.
fn edit(source: &mut Source, edit: impl FnOnce(&mut moq_mux::catalog::hang::Catalog)) {
	edit(&mut source.catalog.modify(None).unwrap());
}

fn set_rate(source: &mut Source, name: &str, fps: Option<f64>) {
	edit(source, |catalog| {
		catalog.video.renditions.get_mut(name).unwrap().framerate = fps
	});
}

/// Declare a longest group of one 60 fps frame, which a rung capped at 30 can't divide.
fn shorten_groups(source: &mut Source) {
	edit(source, |catalog| {
		catalog.sync.interval = Some(Duration::from_millis(17))
	});
}

/// A 120p rung capped at 30 fps.
fn capped() -> Rung {
	let mut capped = rung(120, 100_000);
	capped.max_framerate = Some(moq_video::FrameRate::new(30, 1).unwrap());
	capped
}

fn rate(fps: u32) -> Option<moq_video::FrameRate> {
	Some(moq_video::FrameRate::new(fps, 1).unwrap())
}

/// A transcoder passing `source` through beside `rungs`.
fn transcode(source: &Source, rungs: impl IntoIterator<Item = Rung>) -> Running {
	let config = Config {
		ladder: Ladder::new(rungs).unwrap(),
		source: Some(moq_net::path::Relative::new(".").unwrap()),
		..software(&[])
	};
	Running::start(&source.broadcast, config)
}

/// Check that the first derived catalog with as many video IDs as `expected` lists those, each
/// marked by whether it passes the source through.
async fn lists(run: &mut Running, expected: &[(&str, bool)]) -> moq_mux::catalog::hang::Catalog {
	let catalog = run
		.until(|catalog| catalog.video.renditions.len() == expected.len())
		.await;
	let ids: Vec<_> = catalog
		.video
		.renditions
		.iter()
		.map(|(id, config)| (id.as_str(), config.broadcast.is_some()))
		.collect();
	assert_eq!(ids, expected);
	catalog
}

/// Every rendition a cursor reports, by name, until `name` is one of them.
async fn collect(
	run: &mut Running,
	renditions: &mut std::collections::BTreeMap<String, active::Rendition>,
	name: &str,
) {
	while !renditions.contains_key(name) {
		let update = run.active.next().await.unwrap();
		renditions
			.entry(update.rendition.name().to_string())
			.or_insert(update.rendition);
	}
}

/// A source rendition, video or audio, keeps its ID in the derivative, and a rung that would
/// have taken it takes the next name instead. A derivative that passes nothing through has no
/// source IDs to avoid.
#[tokio::test]
async fn a_rung_is_named_past_the_source_ids() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	edit(&mut source, |catalog| {
		let mut video = catalog.video.renditions.remove("video").unwrap();
		video.track = Some("video".to_string());
		catalog.video.renditions.insert("video/120p".into(), video);
		let audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		catalog.audio.insert("video/180p", audio).unwrap();
	});
	let mut run = transcode(&source, [rung(120, 100_000), rung(180, 200_000)]);
	let expected = [("video/120p", true), ("video/120p.2", false), ("video/180p.2", false)];
	let derived = lists(&mut run, &expected).await;
	assert!(derived.audio.renditions["video/180p"].broadcast.is_some());

	let mut run = Running::start(&source.broadcast, software(&[120]));
	lists(&mut run, &[("video/120p", false)]).await;
}

/// A source rendition that later takes a serving rung's ID keeps it, and the rung moves to a
/// fresh name, its old one retiring, while the rest of the ladder serves on untouched. The moved rung
/// keeps billing under the handle a cursor already holds, so that handle too stops claiming the
/// capped rate once short groups rule the cap out.
#[tokio::test]
async fn a_source_id_taken_later_moves_the_rung() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_at(Some(60.0));
	let mut run = transcode(&source, [capped(), rung(180, 200_000)]);
	let expected = [("video", true), ("video/120p", false), ("video/180p", false)];
	let derived = lists(&mut run, &expected).await;
	let entry = &derived.video.renditions["video/120p"];
	let mut renditions = Default::default();
	collect(&mut run, &mut renditions, "video/120p").await;

	let mut low = picture(160, 120);
	low.track = Some("low".to_string());
	edit(&mut source, |catalog| catalog.video.insert("video/120p", low).unwrap());
	let moved = [
		("video", true),
		("video/120p", true),
		("video/120p.2", false),
		("video/180p", false),
	];
	let derived = lists(&mut run, &moved).await;
	// The same rung under a new name, described exactly as before.
	assert_eq!(&derived.video.renditions["video/120p.2"], entry);
	collect(&mut run, &mut renditions, "video/120p.2").await;
	assert!(!renditions["video/120p"].published());
	assert_eq!(renditions["video/120p"].framerate(), rate(30));

	shorten_groups(&mut source);
	let expected = [("video", true), ("video/120p", true), ("video/180p", false)];
	lists(&mut run, &expected).await;
	assert_eq!(renditions["video/120p"].framerate(), None);
	assert_eq!(renditions["video/120p.2"].framerate(), None);
}

/// A capped rung waits out a source with no frame rate, then joins the ladder once one arrives.
#[tokio::test]
async fn a_capped_rung_joins_once_the_rate_is_known() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_at(None);
	let mut run = transcode(&source, [capped(), rung(180, 200_000)]);
	lists(&mut run, &[("video", true), ("video/180p", false)]).await;

	// The uncapped rung now encodes at a known rate too, so it is a fresh incarnation.
	set_rate(&mut source, "video", Some(60.0));
	let expected = [("video", true), ("video/120p", false), ("video/180p.2", false)];
	let derived = lists(&mut run, &expected).await;
	assert_eq!(derived.video.renditions["video/120p"].framerate, Some(30.0));
	assert_eq!(derived.video.renditions["video/180p.2"].framerate, Some(60.0));
}

/// A source whose longest group holds a single 60 fps frame keeps every picture of each group, so
/// a rung capped at 30 can't meet its cap. It retires once the source says so, its meter stops
/// claiming the capped rate, and an uncapped rung serves on.
#[tokio::test]
async fn a_cap_short_groups_rule_out_is_left_out() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_at(Some(60.0));
	let mut run = transcode(&source, [capped(), rung(180, 200_000)]);
	let expected = [("video", true), ("video/120p", false), ("video/180p", false)];
	lists(&mut run, &expected).await;
	let mut renditions = Default::default();
	for name in ["video/120p", "video/180p"] {
		collect(&mut run, &mut renditions, name).await;
	}
	assert_eq!(renditions["video/120p"].framerate(), rate(30));
	let watching = subscribe(&run.output, "video/120p").await;

	shorten_groups(&mut source);
	lists(&mut run, &[("video", true), ("video/180p", false)]).await;
	// The handle a biller already holds stops claiming the rate its frames never met.
	assert!(!renditions["video/120p"].published());
	assert_eq!(renditions["video/120p"].framerate(), None);
	assert!(renditions["video/180p"].published());
	assert_eq!(renditions["video/180p"].framerate(), rate(60));
	// A viewer of the retired rung is refused rather than left waiting on it.
	retired(watching).await;
}

/// A capped rung retires once its cadence is ruled out even when resolving the rest of the ladder
/// fails, which keeps the rest as it was: here the only other rung is H.265, which no software
/// encoder opens. Its groups become too short to halve, or its rate doubles over groups already that
/// short, or its rate goes unknown. A source renaming its rendition in place on the same track at the
/// same time is still the one the rung decodes, and the rung returns under a fresh name once its rate
/// does.
#[tokio::test]
async fn a_failed_probe_never_keeps_a_rung_its_source_rules_out() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	enum Change {
		ShortGroups,
		Rate,
		Unknown,
	}
	for (fps, change) in [
		(60.0, Change::ShortGroups),
		(30.0, Change::Rate),
		(60.0, Change::Unknown),
	] {
		let mut source = source_at(Some(fps));
		let mut h265 = rung(180, 200_000);
		h265.codec = Some(moq_video::encode::Codec::H265);
		let mut run = transcode(&source, [capped(), h265]);
		lists(&mut run, &[("video", true), ("video/120p", false)]).await;
		let watching = subscribe(&run.output, "video/120p").await;
		match change {
			Change::ShortGroups => {
				shorten_groups(&mut source);
				lists(&mut run, &[("video", true)]).await;
			}
			Change::Rate => {
				shorten_groups(&mut source);
				set_rate(&mut source, "video", Some(60.0));
				lists(&mut run, &[("video", true)]).await;
			}
			Change::Unknown => {
				edit(&mut source, |catalog| {
					let mut renamed = catalog.video.renditions.remove("video").unwrap();
					renamed.framerate = None;
					renamed.track = Some("video".to_string());
					catalog.video.renditions.insert("main".to_string(), renamed);
				});
				lists(&mut run, &[("main", true)]).await;
			}
		}
		retired(watching).await;
		if let Change::Unknown = change {
			set_rate(&mut source, "main", Some(60.0));
			lists(&mut run, &[("main", true), ("video/120p.2", false)]).await;
		}
	}
}

/// A capped rung withdrawn while the source briefly advertises no usable picture returns, under
/// a fresh name, once the source advertises the same picture again.
#[tokio::test]
async fn a_withdrawn_rung_returns_once_the_source_does() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_at(Some(60.0));
	let mut run = transcode(&source, [capped(), rung(180, 200_000)]);
	let expected = [("video", true), ("video/120p", false), ("video/180p", false)];
	lists(&mut run, &expected).await;
	let video = source.video();

	// A reopened camera, republished before it knows its own mode.
	edit(&mut source, |catalog| {
		let video = catalog.video.renditions.get_mut("video").unwrap();
		(video.coded_width, video.coded_height, video.framerate) = (None, None, None);
	});
	lists(&mut run, &[("video", true), ("video/180p", false)]).await;

	source.publish("video", video);
	let expected = [("video", true), ("video/120p.2", false), ("video/180p", false)];
	lists(&mut run, &expected).await;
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
	let sessions = crate::Sessions::new(NonZeroUsize::MIN);
	let config = Config {
		ladder: Ladder::new([capped(), rung(180, 200_000)]).unwrap(),
		lifecycle: crate::Lifecycle::Limited(sessions.clone()),
		..software(&[])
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
	let mut original = picture(320, 240);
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
			futures_util::poll!(&mut follow).is_pending(),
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
			futures_util::poll!(&mut follow).is_pending(),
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
	let mut original = picture(320, 240);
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
