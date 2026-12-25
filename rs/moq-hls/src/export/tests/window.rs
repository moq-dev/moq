//! The playlist window against each track's max age: every listed segment stays fetchable.

use super::*;

const CONFIGURED: Duration = Duration::from_secs(50);

/// A track published at the pace of its own timeline.
struct Paced {
	rendition: &'static str,
	media: Gops,
	open: Option<moq_net::group::Producer>,
	/// Milliseconds between frames.
	step: u64,
	/// Whether the frame at a time starts a group.
	key: fn(u64) -> bool,
}

impl Paced {
	/// Two-second GOPs of 200 ms frames.
	fn video(broadcast: &moq_net::broadcast::Producer, track: &'static str, max_age: Option<Duration>) -> Self {
		Self {
			rendition: track,
			media: Gops {
				track: broadcast.create_track(track, timed().with_max_age(max_age)).unwrap(),
			},
			open: None,
			step: 200,
			key: |ms| ms.is_multiple_of(2_000),
		}
	}

	fn write(&mut self, ms: u64) {
		if (self.key)(ms) {
			if let Some(open) = self.open.take() {
				open.finish().unwrap();
			}
			self.open = Some(self.media.open(ms));
		} else {
			let frame = vp8_frame(ms * 1_000, false);
			hang::container::Frame {
				timestamp: frame.timestamp,
				payload: frame.payload,
			}
			.write_to(self.open.as_mut().expect("starts on a key"))
			.unwrap();
		}
	}
}

/// Export `test`'s broadcast again with a [`CONFIGURED`] window.
fn widen(test: &mut Groups) {
	test.renditions = renditions::Producer::spawned(CONFIGURED);
	test.sync();
}

/// Fetch every segment `rendition` lists, returning their numbers.
async fn fetch_listed(rendition: &Arc<Rendition>, context: &str) -> Vec<u64> {
	let snapshot = rendition.snapshot();
	for segment in &snapshot.segments {
		let id = segments::Id {
			generation: None,
			tag: segment.tag.clone(),
			at: segments::At::Sequence(segment.segment),
		};
		let body = rendition.segment(&id).await;
		assert!(
			matches!(&body, Ok(Some(body)) if !body.is_empty()),
			"{context}: segment {} of {:?} answered {body:?}",
			segment.segment,
			numbers(&snapshot),
		);
	}
	numbers(&snapshot)
}

/// Publish `tracks` from `from` up to `to` milliseconds in real time, fetching everything listed
/// just before each group that may list another segment.
async fn play(test: &Groups, tracks: &mut [Paced], from: u64, to: u64) {
	let step = tracks[0].step;
	for ms in (from..to).step_by(step as usize) {
		for track in tracks.iter_mut() {
			// Short audio groups start a segment only on a line.
			if (track.key)(ms) && (step >= 200 || ms.is_multiple_of(1_000)) {
				let context = format!("{} at {ms} ms", track.rendition);
				fetch_listed(&test.rendition(track.rendition), &context).await;
			}
		}
		for track in tracks.iter_mut() {
			track.write(ms);
		}
		kio::clock::sleep(Duration::from_millis(step)).await;
	}
}

fn listed(test: &Groups, name: &str) -> usize {
	test.rendition(name).snapshot().segments.len()
}

const fn secs(secs: u64) -> Option<Duration> {
	Some(Duration::from_secs(secs))
}

// Each rendition lists what its own track's max age serves, and an archive, which has none, lists
// the configured window.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn each_rendition_lists_what_its_max_age_serves() {
	let mut test = Groups::with(&["video0", "video1", "video2"], &[]);
	widen(&mut test);
	let mut tracks = [("video0", secs(30)), ("video1", secs(14)), ("video2", None)]
		.map(|(name, max_age)| Paced::video(&test.broadcast, name, max_age));
	play(&test, &mut tracks, 0, 70_000).await;
	assert_eq!(
		["video0", "video1", "video2"].map(|name| listed(&test, name)),
		[14, 6, 25]
	);
	logs_assert(|lines| {
		for (name, warnings) in [("video0", 1), ("video1", 1), ("video2", 0)] {
			let rendition = format!("rendition={name}");
			let found = (lines.iter())
				.filter(|line| line.contains("listing fewer segments") && line.contains(&rendition))
				.count();
			assert_eq!(found, warnings, "{name}");
		}
		Ok(())
	});
}

// The default window lists every segment it holds under the default max age, whose ten-second GOPs
// are x264's default at 25 fps.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn the_default_window_is_unchanged() {
	default_lists(2, |ms| ms.is_multiple_of(2_000), 8).await;
	default_lists(6, |ms| ms.is_multiple_of(6_000), 3).await;
	default_lists(10, |ms| ms.is_multiple_of(10_000), 2).await;
	assert!(!logs_contain("listing fewer segments"));
}

async fn default_lists(interval: u64, key: fn(u64) -> bool, count: usize) {
	let test = Groups::joined(&["video0"], &[], Duration::from_secs(interval));
	let mut tracks = [Paced {
		key,
		..Paced::video(&test.broadcast, "video0", secs(30))
	}];
	play(&test, &mut tracks, 0, 70_000).await;
	assert_eq!(listed(&test, "video0"), count, "{interval} s GOPs");
}

// GOPs within the interval can start a segment almost an interval before its line, so the oldest
// and the newest segment both run almost twice the segment length.
#[tokio::test(start_paused = true)]
async fn uneven_gops_stay_fetchable() {
	for max_age in 20..=30 {
		uneven_gops(secs(max_age)).await;
	}
}

async fn uneven_gops(max_age: Option<Duration>) {
	let mut test = Groups::with(&["video0"], &[]);
	widen(&mut test);
	let mut tracks = [Paced {
		key: |ms| ms == 0 || matches!(ms % 4_000, 200 | 2_000 | 2_200),
		..Paced::video(&test.broadcast, "video0", max_age)
	}];
	play(&test, &mut tracks, 0, 70_000).await;
	assert!(listed(&test, "video0") > 6);
}

// The oldest group of a segment of 20 ms groups expires almost a segment before its last one.
#[tokio::test(start_paused = true)]
async fn short_audio_groups_stay_fetchable() {
	let mut test = Groups::joined(&[], &["audio0"], Duration::from_millis(20));
	widen(&mut test);
	let mut tracks = [Paced {
		step: 20,
		key: |_| true,
		..Paced::video(&test.broadcast, "audio0", secs(10))
	}];
	play(&test, &mut tracks, 0, 20_020).await;
	assert_eq!(listed(&test, "audio0"), 8);
}

// A max age too short for any live playlist lists the newest segment and warns, but fails nothing.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn a_tiny_max_age_lists_one_segment() {
	let mut test = Groups::with(&["video0"], &[]);
	widen(&mut test);
	let mut video = Paced::video(&test.broadcast, "video0", secs(1));
	for ms in (0..20_200).step_by(200) {
		video.write(ms);
		kio::clock::sleep(Duration::from_millis(200)).await;
	}
	let snapshot = test.rendition("video0").try_snapshot().unwrap();
	assert_eq!(numbers(&snapshot), [9]);
	assert!(!snapshot.finished);
	logs_assert(|lines| {
		let warnings = lines.iter().filter(|line| line.contains("listing fewer segments"));
		assert_eq!(warnings.count(), 1);
		Ok(())
	});
}

// A reconfigured rendition still lists its predecessor's segments, on the same track or another
// whose max age differs, only while they are served.
#[tokio::test(start_paused = true)]
async fn inherited_segments_stay_fetchable() {
	let mut test = Groups::with(&["video0"], &[]);
	widen(&mut test);
	let mut tracks = [Paced::video(&test.broadcast, "video0", secs(30))];
	play(&test, &mut tracks, 0, 40_000).await;
	resize(&mut test, 1280);
	play(&test, &mut tracks, 40_000, 50_000).await;
	assert_eq!(listed(&test, "video0"), 14, "both identities share one window");

	// The archive track lists on once the shorter-lived rows it follows are gone.
	test.catalog.video.renditions.get_mut("video0").unwrap().track = Some("archive".into());
	test.sync();
	let mut archive = Paced::video(&test.broadcast, "archive", None);
	archive.rendition = "video0";
	let [mut video] = tracks;
	video.open.take().unwrap().finish().unwrap();
	video.media.finish();
	let mut tracks = [archive];
	play(&test, &mut tracks, 50_000, 64_000).await;
	let snapshot = test.rendition("video0").snapshot();
	assert!(snapshot.segments[0].segment < 25, "it lists its predecessors' segments");
	assert!(snapshot.segments.len() <= 14);
	play(&test, &mut tracks, 64_000, 120_000).await;
	assert_eq!(listed(&test, "video0"), 25);
}

// A recording reads what the shorter playlist dropped, up to the configured window.
#[tokio::test(start_paused = true)]
async fn a_recording_keeps_the_configured_window() {
	let mut test = Groups::with(&["video0"], &[]);
	widen(&mut test);
	let mut cursor = test.rendition("video0").segments();
	let mut tracks = [Paced::video(&test.broadcast, "video0", secs(14))];
	play(&test, &mut tracks, 0, 14_200).await;
	assert_eq!(numbers(&test.rendition("video0").snapshot()), [1, 2, 3, 4, 5, 6]);
	let mut late = test.rendition("video0").segments();
	for cursor in [&mut cursor, &mut late] {
		for expected in 0..7 {
			let segment = cursor.next().await.unwrap().expect("still live");
			assert_eq!(segment.segment, expected);
			assert!(segment.media.is_some());
		}
	}
}

// The manifest advertises the shortest window its live representations list.
#[tokio::test(start_paused = true)]
async fn the_manifest_advertises_the_shortest_window() {
	let origin = produce_origin();
	let route = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
	settle().await;
	let mut catalog = hls_catalog(&mut route.broadcast().clone());
	catalog
		.mutate(
			|catalog| {
				for name in ["video0", "video1"] {
					catalog.video.renditions.insert(name.into(), video_config());
				}
			},
			None,
		)
		.unwrap();
	let mut tracks = [("video0", secs(30)), ("video1", secs(14))]
		.map(|(name, max_age)| Paced::video(route.broadcast(), name, max_age));
	let config = Config {
		window: CONFIGURED,
		..Config::default()
	};
	let broadcaster = Broadcaster::spawned(crate::resolved(&origin, "live").await, config);
	for ms in (0..20_200).step_by(200) {
		for track in &mut tracks {
			track.write(ms);
		}
		kio::clock::sleep(Duration::from_millis(200)).await;
	}
	// The first render starts building the inits.
	broadcaster.manifest(None).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	let manifest = broadcaster.manifest(None).unwrap().expect("listed");
	assert!(
		manifest.contains("id=\"video/video0\"") && manifest.contains("id=\"video/video1\""),
		"{manifest}"
	);
	assert!(manifest.contains(" timeShiftBufferDepth=\"PT12.000S\""), "{manifest}");
}

// A window longer than the watcher's backlog budget reaches back that far only to join: once live,
// a group that never ends holds up the playlist no longer than under a short window.
#[tokio::test(start_paused = true)]
async fn a_long_window_does_not_wait_longer_on_a_stuck_group() {
	stuck_group(None).await;
}

// A relay carries metadata on a copy of its own, so audio is listed while its payload track stays
// idle, never saying where the live edge is.
#[tokio::test(start_paused = true)]
async fn a_long_window_over_a_relay_does_not_wait_longer_on_a_stuck_group() {
	stuck_group(Some("moq-lite-07")).await;
}

/// Join 90 s of media under a ten-minute window, over a relay speaking `version` if any, then
/// leave a group open.
async fn stuck_group(version: Option<&str>) {
	let mut test = Groups::with(&["video0"], &["audio0"]);
	test.renditions = renditions::Producer::spawned(Duration::from_secs(600));
	let origin = produce_origin();
	let route = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
	test.broadcast = route.broadcast().clone();
	let mut tracks = ["video0", "audio0"].map(|name| test.publish(name));
	for track in &mut tracks {
		for i in 0..45 {
			track.gop(i);
		}
	}
	route.announce().unwrap();
	let edge = produce_origin();
	let (source, _sessions) = match version {
		Some(version) => (&edge, Some(relay_publisher(&origin, &edge, version).await)),
		None => (&origin, None),
	};
	test.renditions
		.sync(&crate::resolved(source, "live").await, &test.catalog);
	for name in ["video0", "audio0"] {
		let joined = test.listed(name, 43).await;
		assert_eq!(
			numbers(&joined),
			(0..44).collect::<Vec<_>>(),
			"{name} joined at the start"
		);
	}

	let _stuck = tracks.each_mut().map(|track| track.open(90_000));
	for i in 46..64 {
		for track in &mut tracks {
			track.gop(i);
		}
		kio::clock::sleep(INTERVAL).await;
	}
	for name in ["video0", "audio0"] {
		test.listed(name, 62).await;
	}
}

/// The segment starting at `ms`, by number or by start.
fn segment_ids(rendition: &Rendition, ms: u64) -> [segments::Id; 2] {
	[segments::At::Sequence(ms / 2_000), segments::At::Pts(ms)].map(|at| segments::Id {
		generation: None,
		tag: rendition.tag().to_string(),
		at,
	})
}

// A segment stays served for its duration plus the longest playlist that listed it once it leaves
// the playlist (RFC 8216 6.2.2), even with nothing more published, and is never listed again.
#[tokio::test(start_paused = true)]
async fn a_removed_segment_stays_served() {
	let test = Groups::with(&["video0"], &[]);
	let mut video = Paced::video(&test.broadcast, "video0", None);
	let rendition = test.rendition("video0");
	let step = Duration::from_millis(200);
	let mut longest = Duration::ZERO;
	let mut ms = 0;
	loop {
		video.write(ms);
		ms += 200;
		kio::clock::sleep(step).await;
		let listed = rendition.snapshot().segments;
		match listed.first() {
			Some(first) if first.segment > 0 => break,
			_ => longest = longest.max(listed.iter().map(|segment| segment.duration).sum()),
		}
	}
	let [sequence, start] = segment_ids(&rendition, 0);
	let grace = INTERVAL + longest;
	assert!(grace >= Duration::from_secs(18), "{grace:?}");

	// It left within the last step.
	kio::clock::sleep(grace - step).await;
	let body = rendition.segment(&start).await.unwrap();
	assert!(body.is_some());
	assert_eq!(rendition.segment(&sequence).await.unwrap(), body);
	assert!(rendition.live().holds(&sequence.tag, sequence.at));
	assert!(!numbers(&rendition.snapshot()).contains(&0));

	kio::clock::sleep(step).await;
	assert!(rendition.segment(&start).await.unwrap().is_none());
	assert!(!rendition.live().holds(&sequence.tag, sequence.at));
	assert_eq!(
		rendition.segment(&sequence).await.unwrap(),
		body,
		"the recording still holds it"
	);
}

// A pause fills the playlist with gaps in one burst, however long it lasted, yet players may be just
// about to fetch what was listed before it.
#[tokio::test(start_paused = true)]
async fn segments_before_a_pause_stay_served() {
	for max_age in [None, secs(60)] {
		let test = Groups::with(&["video0"], &[]);
		let mut video = Paced::video(&test.broadcast, "video0", max_age);
		let rendition = test.rendition("video0");
		for ms in (0..20_000).step_by(200) {
			video.write(ms);
			kio::clock::sleep(Duration::from_millis(200)).await;
		}
		video.open.take().unwrap().finish().unwrap();
		let before = fetch_listed(&rendition, "before the pause").await;
		kio::clock::sleep(Duration::from_secs(20)).await;
		for ms in (40_000..42_400).step_by(200) {
			video.write(ms);
		}
		kio::clock::sleep(Duration::from_millis(10)).await;
		let after = numbers(&rendition.snapshot());
		assert!(before.iter().all(|segment| !after.contains(segment)), "{after:?}");

		// The oldest's grace is its two seconds and the playlist's sixteen.
		kio::clock::sleep(Duration::from_secs(17)).await;
		for segment in &before {
			for id in segment_ids(&rendition, segment * 2_000) {
				assert!(rendition.segment(&id).await.unwrap().is_some(), "{max_age:?}: {id:?}");
			}
		}
		kio::clock::sleep(Duration::from_secs(5)).await;
		for segment in &before {
			let [_, start] = segment_ids(&rendition, segment * 2_000);
			assert!(rendition.segment(&start).await.unwrap().is_none(), "{start:?}");
		}
	}
}

// Grace promises nothing the track no longer serves, but default settings serve a removed segment
// for as long as its max age allows.
#[tokio::test(start_paused = true)]
async fn a_removed_segment_expires_with_its_track() {
	let test = Groups::with(&["video0"], &[]);
	let mut video = Paced::video(&test.broadcast, "video0", secs(30));
	let rendition = test.rendition("video0");
	let ids = segment_ids(&rendition, 0);
	let mut removed = None;
	let mut lost = None;
	for ms in (0..40_000).step_by(200) {
		video.write(ms);
		kio::clock::sleep(Duration::from_millis(200)).await;
		let listed = numbers(&rendition.snapshot());
		if removed.is_none() && listed.first().is_some_and(|first| *first > 0) {
			removed = Some(ms);
		}
		if removed.is_some() && lost.is_none() {
			let [sequence, start] = [
				rendition.segment(&ids[0]).await.unwrap().is_some(),
				rendition.segment(&ids[1]).await.unwrap().is_some(),
			];
			assert_eq!(sequence, start, "at {ms} ms");
			if !start {
				lost = Some(ms);
			}
		}
	}
	let served = lost.expect("expired") - removed.expect("removed");
	assert!((10_000..=14_000).contains(&served), "{served} ms");
}
