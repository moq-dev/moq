//! Text renditions served as WebVTT subtitles beside the media.
//!
//! Each test publishes a VP8 video rendition and a text rendition through one catalog, serves them,
//! and reads the playlists, manifest, and segments back with the small parsers below, written
//! independently of the export's own writers.

use std::time::Duration;

use hang::catalog::{TextConfig, TextFormat, TextRole, VideoConfig};

use super::*;

/// The join interval the catalog declares, and so the segment length.
const INTERVAL: Duration = Duration::from_secs(2);

type Media<R> = moq_mux::container::Producer<moq_mux::catalog::hang::Wire, R>;

fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	producer
}

/// A millisecond track with no publisher max age, so every listed segment stays fetchable.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None)
}

async fn settle() {
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
}

fn video_config() -> VideoConfig {
	let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	config.framerate = Some(30.0);
	config
}

/// A VP8 key frame at `millis`.
fn keyframe(millis: u64) -> moq_mux::container::Frame {
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_millis(millis).unwrap(),
		bytes::Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
	)
	.with_keyframe(true)
}

/// A text frame at `millis`, opening a group when `keyframe`.
fn text(millis: u64, payload: &str, keyframe: bool) -> moq_mux::container::Frame {
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_millis(millis).unwrap(),
		bytes::Bytes::copy_from_slice(payload.as_bytes()),
	)
	.with_keyframe(keyframe)
}

/// A transcript revision of segment `id`, starting at `millis` and ending at `end` seconds.
fn revision(millis: u64, id: u64, done: bool, end: f64, words: &str, keyframe: bool) -> moq_mux::container::Frame {
	let start = millis as f64 / 1000.0;
	let payload = format!(r#"{{"id":{id},"final":{done},"start":{start},"end":{end},"text":"{words}"}}"#);
	text(millis, &payload, keyframe)
}

/// A broadcast of one video rendition, `video0`, and one text rendition, `subs`.
struct Live {
	origin: moq_net::origin::Producer,
	_broadcast: moq_net::origin::Route,
	_catalog: moq_mux::catalog::Producer,
	video: Media<VideoConfig>,
	text: Media<TextConfig>,
}

impl Live {
	async fn new(config: TextConfig) -> Self {
		let origin = produce_origin();
		let broadcast = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		catalog.sync.interval = Some(INTERVAL);
		let config_catalog = moq_mux::catalog::Config::default().with_catalog(catalog);
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), config_catalog).unwrap();
		let wire = || moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data);
		let video = catalog
			.video(
				broadcast.broadcast().create_track("video0", timed()).unwrap(),
				wire(),
				video_config(),
			)
			.unwrap();
		let text = catalog
			.text(
				broadcast.broadcast().create_track("subs", timed()).unwrap(),
				wire(),
				config,
			)
			.unwrap();
		Self {
			origin,
			_broadcast: broadcast,
			_catalog: catalog,
			video,
			text,
		}
	}

	/// Write a video key frame every interval from 0 through `last` milliseconds: every segment
	/// before the last is complete.
	fn video_through(&mut self, first: u64, last: u64) {
		for millis in (first..=last).step_by(INTERVAL.as_millis() as usize) {
			self.video.write(keyframe(millis)).unwrap();
		}
	}

	async fn serve(&self) -> (Broadcaster, Arc<Rendition>, Arc<Rendition>) {
		let broadcaster = Broadcaster::spawned(crate::resolved(&self.origin, "live").await, Config::default());
		kio::clock::timeout(Duration::from_secs(5), broadcaster.advertised())
			.await
			.expect("the video is advertised");
		let video = broadcaster.rendition(Kind::Video, "video0").expect("video rendition");
		let text = broadcaster.rendition(Kind::Text, "subs").expect("text rendition");
		(broadcaster, video, text)
	}
}

/// Wait until `rendition` lists segment `segment`.
async fn listed(rendition: &Rendition, segment: u64) {
	kio::clock::timeout(Duration::from_secs(5), async {
		while !rendition.snapshot().segments.iter().any(|row| row.segment == segment) {
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("segment {segment} is never listed"));
}

/// The segment numbers a media playlist lists, by its URIs, with each `EXTINF` in milliseconds.
fn playlist(body: &str, extension: &str) -> Vec<(u64, u64)> {
	let mut segments = Vec::new();
	let mut duration = None;
	for line in body.lines() {
		if let Some(extinf) = line.strip_prefix("#EXTINF:") {
			let seconds: f64 = extinf.trim_end_matches(',').parse().unwrap();
			duration = Some((seconds * 1000.0).round() as u64);
		} else if let Some(uri) = line.strip_prefix("seg/") {
			let stem = uri
				.strip_suffix(extension)
				.unwrap_or_else(|| panic!("{uri} is no {extension}"));
			let number = stem.rsplit('.').next().unwrap().parse().unwrap();
			segments.push((number, duration.take().expect("an EXTINF before each URI")));
		}
	}
	segments
}

/// The cues of a WebVTT segment as `(start ms, end ms, text)`.
fn cues(body: &[u8]) -> Vec<(u64, u64, String)> {
	let body = std::str::from_utf8(body).unwrap();
	let mut blocks = body.split("\n\n").filter(|block| !block.is_empty());
	assert!(
		blocks
			.next()
			.is_some_and(|header| header.lines().next() == Some("WEBVTT")),
		"{body}"
	);
	let stamp = |stamp: &str| -> u64 {
		let (clock, millis) = stamp.split_once('.').unwrap();
		let clock = clock
			.split(':')
			.fold(0, |total, part| total * 60 + part.parse::<u64>().unwrap());
		clock * 1000 + millis.parse::<u64>().unwrap()
	};
	blocks
		.map(|block| {
			let (timing, text) = block.split_once('\n').unwrap();
			let (start, end) = timing.split_once(" --> ").unwrap();
			(stamp(start), stamp(end), text.to_string())
		})
		.collect()
}

fn cue(start: u64, end: u64, text: &str) -> (u64, u64, String) {
	(start, end, text.to_string())
}

/// A `utf8` rendition becomes a subtitles rendition beside the video, numbered on its grid: each
/// cue lasts until the next frame, even across groups, a cue crossing a line repeats in both
/// segments, and the spans the media passed in silence are empty segments.
#[tokio::test(start_paused = true)]
async fn utf8_subtitles_line_up_with_the_video() {
	let mut config = TextConfig::new(TextFormat::Utf8);
	config.lang = Some("en".to_string());
	config.label = Some("English".to_string());
	let mut live = Live::new(config).await;
	live.text.write(text(500, "hello", true)).unwrap();
	live.text.write(text(2_500, "world", false)).unwrap();
	live.text.cut(None).unwrap();
	// Ends "world" from the next group; a blank frame clears "bye".
	live.text.write(text(3_000, "bye", true)).unwrap();
	live.text.write(text(3_500, " ", false)).unwrap();
	live.text.cut(None).unwrap();
	live.video_through(0, 10_000);

	let (broadcaster, video, subs) = live.serve().await;
	listed(&video, 4).await;
	listed(&subs, 4).await;

	let token = broadcaster.token();
	let master = broadcaster.master_playlist(None);
	assert!(
		master.contains(&format!(
			"#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"text\",NAME=\"English\",DEFAULT=NO,AUTOSELECT=YES,LANGUAGE=\"en\",URI=\"@{token}/text/subs/media.m3u8\"\n"
		)),
		"{master}"
	);
	let variants: Vec<_> = master
		.lines()
		.filter(|line| line.starts_with("#EXT-X-STREAM-INF:"))
		.collect();
	assert!(!variants.is_empty(), "{master}");
	assert!(
		variants.iter().all(|line| line.ends_with(",SUBTITLES=\"text\"")),
		"{master}"
	);

	// The subtitles list the same segment numbers as the video, each one segment long.
	let rendered = subs.playlist(None).await.unwrap().expect("a subtitles playlist");
	assert!(!rendered.contains("#EXT-X-MAP"), "{rendered}");
	let numbered = playlist(&rendered, ".vtt");
	assert_eq!(numbered, (0..=4).map(|segment| (segment, 2_000)).collect::<Vec<_>>());
	let video_rendered = video.playlist(None).await.unwrap().expect("a video playlist");
	let video_numbers: Vec<_> = playlist(&video_rendered, ".m4s").into_iter().map(|(n, _)| n).collect();
	assert_eq!(video_numbers, [0, 1, 2, 3, 4]);
	let tag = subs.tag();
	assert!(rendered.contains(&format!("\nseg/{tag}.0.vtt\n")), "{rendered}");

	let segment = |n| {
		let subs = subs.clone();
		async move { subs.listed_segment(n).await.unwrap().expect("a listed segment") }
	};
	assert_eq!(cues(&segment(0).await), [cue(500, 2_500, "hello")]);
	assert_eq!(
		cues(&segment(1).await),
		[
			cue(500, 2_500, "hello"),
			cue(2_500, 3_000, "world"),
			cue(3_000, 3_500, "bye")
		]
	);
	for silent in 2..=4 {
		assert!(
			std::str::from_utf8(&segment(silent).await)
				.unwrap()
				.starts_with("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:"),
			"segment {silent}"
		);
	}
	// A recorder's cursor yields the same segments.
	let mut cursor = subs.segments();
	let first = cursor.next().await.unwrap().expect("a segment");
	assert_eq!((first.segment, first.media), (0, Some(segment(0).await)));
}

/// A transcript exports only final segments, and a span waits for the segment still open in it,
/// even while its utterance's group is open, whatever the media did.
#[tokio::test(start_paused = true)]
async fn transcript_subtitles_wait_for_final_segments() {
	let mut config = TextConfig::new(TextFormat::Transcript);
	config.role = TextRole::Caption;
	let mut live = Live::new(config).await;
	live.text.write(revision(1_000, 0, false, 1.2, "hel", true)).unwrap();
	live.text.write(revision(1_000, 0, true, 1.5, "hello", false)).unwrap();
	// Never finalized before its utterance ends.
	live.text.write(revision(1_600, 1, false, 2.0, "wor", false)).unwrap();
	live.text.cut(None).unwrap();
	// Crosses the line at 4 s.
	live.text.write(revision(2_500, 0, true, 4.5, "across", true)).unwrap();
	live.text.cut(None).unwrap();
	// Still open at 5 s, in a group the publisher is still writing.
	live.text.write(revision(5_000, 0, false, 5.2, "op", true)).unwrap();
	live.video_through(0, 10_000);

	let (_broadcaster, video, subs) = live.serve().await;
	listed(&video, 4).await;
	listed(&subs, 1).await;
	// Segment 2 holds a cue not yet final.
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(subs.snapshot().segments.last().map(|row| row.segment), Some(1));

	live.text.write(revision(5_000, 0, true, 5.5, "open", false)).unwrap();
	listed(&subs, 4).await;

	let segment = |n| {
		let subs = subs.clone();
		async move { cues(&subs.listed_segment(n).await.unwrap().expect("a listed segment")) }
	};
	assert_eq!(segment(0).await, [cue(1_000, 1_500, "hello")]);
	assert_eq!(segment(1).await, [cue(2_500, 4_500, "across")]);
	// Read from a group still open, no further than the frames it was listed with.
	assert_eq!(
		segment(2).await,
		[cue(2_500, 4_500, "across"), cue(5_000, 5_500, "open")]
	);
	assert_eq!(segment(3).await, []);

	drop(live);
}

/// A text rendition alone never holds the video's master playlist or manifest.
#[tokio::test(start_paused = true)]
async fn subtitles_never_hold_back_the_video() {
	let mut live = Live::new(TextConfig::new(TextFormat::Vtt)).await;
	live.video_through(0, 4_000);
	let (broadcaster, video, subs) = live.serve().await;
	listed(&video, 1).await;
	assert!(broadcaster.master_playlist(None).contains("video/video0/media.m3u8"));
	// Quiet spans close as the media passes them, as empty segments.
	listed(&subs, 1).await;
	assert!(
		std::str::from_utf8(&subs.listed_segment(1).await.unwrap().unwrap())
			.unwrap()
			.starts_with("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:"),
	);
}

/// Malformed text frames are skipped while later valid cues continue to export.
#[tokio::test(start_paused = true)]
async fn malformed_text_frames_do_not_fail_the_rendition() {
	let mut live = Live::new(TextConfig::new(TextFormat::Vtt)).await;
	live.text.write(text(500, "not WebVTT", true)).unwrap();
	live.text
		.write(text(500, "WEBVTT\n\n00:00.500 --> 00:01.500\nhello\n", false))
		.unwrap();
	live.video_through(0, 4_000);
	let (_broadcaster, _video, subs) = live.serve().await;
	listed(&subs, 0).await;
	let segment = subs.listed_segment(0).await.unwrap().expect("segment 0");
	assert_eq!(cues(&segment), [cue(500, 1_500, "hello")]);
}

/// Text that jumps far ahead of the media lists only the window behind it, rather than a row per
/// segment of the gap.
#[tokio::test(start_paused = true)]
async fn a_text_jump_lists_only_the_window_behind_it() {
	let mut live = Live::new(TextConfig::new(TextFormat::Utf8)).await;
	live.video_through(0, 4_000);
	live.text.write(text(500, "hello", true)).unwrap();
	// Half a billion segments past the media.
	live.text.write(text(1_000_000_000_000, "far", false)).unwrap();
	let (_broadcaster, _video, subs) = live.serve().await;
	let last = 1_000_000_000_000 / INTERVAL.as_millis() as u64 - 1;
	listed(&subs, last).await;
	let segments = subs.snapshot().segments;
	assert!(
		segments.len() <= crate::export::segments::MAX_SEGMENTS,
		"{}",
		segments.len()
	);
	assert!(
		subs.snapshot().discontinuity_sequence > 0,
		"a horizon jump starts a new discontinuity"
	);
}

/// Replacing a publisher generation clears the text window and lets the watcher rebuild its
/// decoder instead of carrying a pending cue from the previous run.
#[tokio::test(start_paused = true)]
async fn a_text_generation_reset_restarts_the_watch_index() {
	let mut live = Live::new(TextConfig::new(TextFormat::Utf8)).await;
	live.text.write(text(500, "old", true)).unwrap();
	live.text.write(text(2_500, "old-next", true)).unwrap();
	live.text.cut(None).unwrap();
	live.video_through(0, 8_000);
	let (broadcaster, _video, subs) = live.serve().await;
	listed(&subs, 0).await;
	broadcaster.set_generation(Some("run-1")).unwrap();
	broadcaster.set_generation(Some("run-2")).unwrap();
	assert!(subs.snapshot().segments.is_empty(), "the old text window was reset");
	live.video.write(keyframe(14_000)).unwrap();
	live.text.write(text(10_500, "new", true)).unwrap();
	live.text.write(text(12_500, "new-end", false)).unwrap();
	live.text.cut(None).unwrap();
	listed(&subs, 5).await;
	let playlist = subs.playlist(None).await.unwrap().expect("new text playlist");
	assert!(playlist.contains("seg/run-2."), "{playlist}");
}

/// A WebVTT cue held across a group cut remains pending until the next frame settles it.
#[tokio::test(start_paused = true)]
async fn a_cut_keeps_a_held_hls_cue_until_the_next_frame() {
	let mut live = Live::new(TextConfig::new(TextFormat::Utf8)).await;
	live.text.write(text(500, "held", true)).unwrap();
	live.text.cut(None).unwrap();
	live.text.write(text(2_500, "next", true)).unwrap();
	live.video_through(0, 6_000);
	let (_broadcaster, _video, subs) = live.serve().await;
	listed(&subs, 0).await;
	let segment = subs.listed_segment(0).await.unwrap().expect("segment 0");
	assert_eq!(cues(&segment), [cue(500, 2_500, "held")]);
}
