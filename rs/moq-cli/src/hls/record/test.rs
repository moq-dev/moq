use super::*;

type Video = moq_mux::container::Producer<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>;

/// A broadcast publishing VP8 renditions with aligned two-second GOPs.
struct Publisher {
	origin: moq_net::origin::Producer,
	broadcast: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer,
	video: Vec<Video>,
	finished: Vec<moq_mux::container::Finished<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>>,
}

impl Publisher {
	fn new(names: &[&str]) -> Self {
		Self::with_config(names, config_of(320))
	}

	fn with_config(names: &[&str], video_config: hang::catalog::VideoConfig) -> Self {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		// A join interval declared up front lists every rendition before any media, so each
		// is recorded from its first segment.
		let mut seeded = moq_mux::catalog::hang::Catalog::<()>::default();
		seeded.sync.interval = Some(Duration::from_secs(2));
		let config = moq_mux::catalog::Config::default().with_catalog(seeded);
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), config).unwrap();
		let reserved = catalog.reserve();
		let video = names
			.iter()
			.map(|name| {
				// Media's max age, so a segment stays fetchable once its successor starts.
				let info = moq_net::track::Info::default()
					.with_timescale(moq_net::Timescale::MILLI)
					.with_max_age(hang::container::MAX_AGE);
				let track = broadcast.broadcast().create_track(*name, info).unwrap();
				let container = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
				reserved.video(track, container, video_config.clone()).unwrap()
			})
			.collect();
		drop(reserved);
		Self {
			origin,
			broadcast,
			catalog,
			video,
			finished: Vec::new(),
		}
	}

	fn broadcaster(&self) -> Broadcaster {
		let source = moq_mux::Source::new(self.origin.consume(), self.broadcast.broadcast().consume());
		let (broadcaster, driver) = Broadcaster::new(source, moq_hls::export::Config::default());
		tokio::spawn(driver.run());
		broadcaster
	}

	/// Write GOP `n`, two seconds from `2n`, to every rendition.
	fn gop(&mut self, n: u64) {
		for video in &mut self.video {
			video.write(frame(n * 2_000_000, true)).unwrap();
			video.write(frame(n * 2_000_000 + 1_000_000, false)).unwrap();
		}
	}

	fn finish(&mut self) {
		self.finished = self.video.drain(..).map(|video| video.finish().unwrap()).collect();
		self.catalog.finish().unwrap();
	}
}

fn config_of(width: u32) -> hang::catalog::VideoConfig {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.coded_width = Some(width);
	config.coded_height = Some(240);
	config.framerate = Some(30.0);
	config
}

fn frame(micros: u64, keyframe: bool) -> moq_mux::container::Frame {
	let payload = if keyframe {
		&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00][..]
	} else {
		&[0x31, 0x00, 0x00][..]
	};
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_micros(micros).unwrap(),
		Bytes::copy_from_slice(payload),
	)
	.with_keyframe(keyframe)
}

const TIMEOUT: Duration = Duration::from_secs(10);

async fn record(dir: &Path, broadcaster: &Broadcaster) -> anyhow::Result<()> {
	let recording = Recording::create(dir.to_path_buf())?;
	kio::clock::timeout(TIMEOUT, recording.run(broadcaster))
		.await
		.expect("the recording ends")
}

fn read(path: PathBuf) -> String {
	std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// The segment numbers a media playlist lists, in order.
fn listed(playlist: &str) -> Vec<u64> {
	playlist
		.lines()
		.filter_map(|line| line.strip_suffix(".m4s"))
		.map(|segment| segment.parse().unwrap())
		.collect()
}

fn spawn(dir: &Path, broadcaster: &Broadcaster) -> tokio::task::JoinHandle<anyhow::Result<()>> {
	let recording = Recording::create(dir.to_path_buf()).unwrap();
	let broadcaster = broadcaster.clone();
	tokio::spawn(async move { recording.run(&broadcaster).await })
}

/// Wait until the video rendition `name` recorded its first segment.
async fn recorded(dir: &Path, name: &str) {
	let playlist = dir.join("video").join(name).join("media.m3u8");
	// The recording writes from blocking threads, which wake nothing here.
	kio::clock::timeout(TIMEOUT, async {
		while !std::fs::read_to_string(&playlist).is_ok_and(|text| text.contains("\n0.m4s\n")) {
			tokio::task::yield_now().await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{name} never recorded a segment: {:?}", walk(dir)));
}

/// The segment numbers a media playlist lists as `EXT-X-GAP`.
fn gaps(playlist: &str) -> Vec<u64> {
	let mut gap = false;
	let mut gaps = Vec::new();
	for line in playlist.lines() {
		if line == "#EXT-X-GAP" {
			gap = true;
		} else if let Some(segment) = line.strip_suffix(".m4s")
			&& std::mem::take(&mut gap)
		{
			gaps.push(segment.parse().unwrap());
		}
	}
	gaps
}

fn consecutive(segments: &[u64], first: u64) -> bool {
	segments.iter().copied().eq(first..first + segments.len() as u64)
}

/// The sum of a media playlist's `EXTINF` durations.
fn duration(playlist: &str) -> Duration {
	playlist
		.lines()
		.filter_map(|line| line.strip_prefix("#EXTINF:")?.strip_suffix(','))
		.map(|secs| Duration::from_secs_f64(secs.parse().unwrap()))
		.sum()
}

fn walk(dir: &Path) -> Vec<String> {
	let mut found = Vec::new();
	for entry in std::fs::read_dir(dir).unwrap() {
		let path = entry.unwrap().path();
		if path.is_dir() {
			found.extend(walk(&path));
		} else {
			found.push(path.display().to_string());
		}
	}
	found
}

#[tokio::test(start_paused = true)]
async fn a_finished_broadcast_records_every_segment() {
	let mut publisher = Publisher::new(&["video0", "video1"]);
	let broadcaster = publisher.broadcaster();
	for n in 0..3 {
		publisher.gop(n);
	}
	publisher.finish();

	let dir = tempfile::tempdir().unwrap();
	record(dir.path(), &broadcaster).await.unwrap();

	let master = read(dir.path().join("master.m3u8"));
	for name in ["video0", "video1"] {
		assert!(master.contains(&format!("\nvideo/{name}/media.m3u8\n")), "{master}");
		let rendition = dir.path().join("video").join(name);
		let playlist = read(rendition.join("media.m3u8"));
		let segments = listed(&playlist);
		assert!(segments.len() > 1 && consecutive(&segments, 0), "{playlist}");
		assert_eq!(duration(&playlist), Duration::from_secs(6), "{playlist}");
		// The exporter's target: twice the 2s join interval.
		assert!(playlist.contains("\n#EXT-X-TARGETDURATION:4\n"), "{playlist}");
		assert!(playlist.contains("\n#EXT-X-MEDIA-SEQUENCE:0\n"), "{playlist}");
		assert!(
			playlist.contains("#EXT-X-MAP:URI=\"init.0.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:"),
			"{playlist}"
		);
		assert!(playlist.ends_with(".m4s\n#EXT-X-ENDLIST\n"), "{playlist}");
		assert!(!playlist.contains("DISCONTINUITY"), "{playlist}");
		// Aligned GOPs on the grid leave no gap, and every segment has its file.
		assert!(gaps(&playlist).is_empty(), "{playlist}");
		let files = segments.iter().map(|segment| format!("{segment}.m4s"));
		for file in files.chain(["init.0.mp4".to_string()]) {
			assert!(
				!std::fs::read(rendition.join(&file)).unwrap().is_empty(),
				"{name}/{file}"
			);
		}
	}
	let partial = walk(dir.path()).into_iter().filter(|path| path.ends_with(".partial"));
	assert_eq!(partial.count(), 0, "every write landed whole");
}

/// A reconfigured rendition keeps one playlist: the replacement continues after the last
/// segment its predecessor recorded, under its own init, behind a discontinuity only its own
/// playlist marks.
#[tokio::test(start_paused = true)]
async fn a_reconfigured_rendition_continues_its_playlist() {
	let mut publisher = Publisher::new(&["video0", "video1"]);
	let broadcaster = publisher.broadcaster();
	let dir = tempfile::tempdir().unwrap();
	let recording = spawn(dir.path(), &broadcaster);

	// A sibling resolves a segment once its own media passes the segment's end.
	for n in 0..5 {
		publisher.gop(n);
	}
	recorded(dir.path(), "video1").await;
	publisher.video[1].set(config_of(640)).unwrap();
	for n in 5..8 {
		publisher.gop(n);
	}
	publisher.finish();
	kio::clock::timeout(TIMEOUT, recording)
		.await
		.expect("the recording ends")
		.unwrap()
		.unwrap();

	let reconfigured = read(dir.path().join("video/video1/media.m3u8"));
	let sibling = read(dir.path().join("video/video0/media.m3u8"));
	let segments = listed(&reconfigured);
	assert!(consecutive(&segments, 0), "{reconfigured}");
	assert_eq!(duration(&reconfigured), Duration::from_secs(16), "{reconfigured}");
	assert_eq!(listed(&sibling), segments, "{sibling}");
	let switched = reconfigured
		.split("#EXT-X-DISCONTINUITY\n")
		.nth(1)
		.expect("the switch is a discontinuity");
	assert!(
		switched.starts_with("#EXT-X-MAP:URI=\"init.1.mp4\"\n"),
		"{reconfigured}"
	);
	assert!(!sibling.contains("#EXT-X-DISCONTINUITY"), "{sibling}");
	assert!(dir.path().join("video/video1/init.1.mp4").exists());
	let master = read(dir.path().join("master.m3u8"));
	assert!(master.contains("RESOLUTION=640x240"), "{master}");
}

/// A rendition removed mid-recording is released once its cursor drains, while the master
/// playlist keeps listing what it recorded.
#[tokio::test(start_paused = true)]
async fn a_removed_rendition_is_released_once_drained() {
	let mut publisher = Publisher::new(&["video0", "video1"]);
	let broadcaster = publisher.broadcaster();
	let dir = tempfile::tempdir().unwrap();
	let recording = spawn(dir.path(), &broadcaster);
	// A sibling resolves a segment once its own media passes the segment's end.
	for n in 0..5 {
		publisher.gop(n);
	}
	recorded(dir.path(), "video1").await;
	let removed = Arc::downgrade(&broadcaster.rendition(Kind::Video, "video1").unwrap());
	// Finishing bounds its last segment, so the removed identity's cursor drains.
	let _finished = publisher.video.remove(1).finish().unwrap();
	publisher
		.catalog
		.mutate(
			|catalog| {
				catalog.video.renditions.remove("video1");
			},
			None,
		)
		.unwrap();
	publisher.gop(5);
	publisher.gop(6);
	kio::clock::timeout(TIMEOUT, async {
		while removed.strong_count() > 0 {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("the drained rendition was released");

	publisher.gop(7);
	publisher.finish();
	kio::clock::timeout(TIMEOUT, recording)
		.await
		.expect("the recording ends")
		.unwrap()
		.unwrap();
	let master = read(dir.path().join("master.m3u8"));
	assert!(master.contains("\nvideo/video1/media.m3u8\n"), "{master}");
}

/// A rendition whose directory another rendition already holds, as two names differing only
/// in case do on a case-insensitive filesystem, fails the recording instead of mixing files.
#[tokio::test(start_paused = true)]
async fn renditions_sharing_a_directory_are_refused() {
	let mut publisher = Publisher::new(&["video0"]);
	let broadcaster = publisher.broadcaster();
	publisher.gop(0);
	publisher.finish();

	let dir = tempfile::tempdir().unwrap();
	let recording = Recording::create(dir.path().to_path_buf()).unwrap();
	// Stands in for the colliding sibling, which a case-sensitive filesystem cannot produce.
	std::fs::create_dir_all(dir.path().join("video").join("video0")).unwrap();
	let err = kio::clock::timeout(TIMEOUT, recording.run(&broadcaster))
		.await
		.expect("the recording ends")
		.unwrap_err();
	assert!(err.to_string().contains("another rendition"), "{err:#}");
}

/// A publisher that drops its session fails the recording, leaving playlists unended.
#[tokio::test(start_paused = true)]
async fn an_abrupt_end_fails_the_recording() {
	let mut publisher = Publisher::new(&["video0"]);
	let broadcaster = publisher.broadcaster();
	let dir = tempfile::tempdir().unwrap();
	let recording = spawn(dir.path(), &broadcaster);
	for n in 0..3 {
		publisher.gop(n);
	}
	recorded(dir.path(), "video0").await;

	let Publisher { catalog, video, .. } = publisher;
	drop((video, catalog));

	let ended = kio::clock::timeout(TIMEOUT, recording)
		.await
		.expect("the recording ends");
	let err = ended.unwrap().expect_err("an abrupt end fails");
	let playlist = read(dir.path().join("video/video0/media.m3u8"));
	assert!(!playlist.contains("ENDLIST"), "{err:#}: {playlist}");
}

#[test]
fn a_used_directory_is_refused() {
	let dir = tempfile::tempdir().unwrap();
	std::fs::write(dir.path().join("master.m3u8"), "").unwrap();
	let err = Recording::create(dir.path().to_path_buf()).err().expect("refused");
	assert!(!dir.path().join(".lock").exists());
	assert!(format!("{err:#}").contains("not empty"), "{err:#}");
	assert!(
		Recording::create(dir.path().join("fresh")).is_ok(),
		"an absent one is created"
	);
}

fn identity(after: Option<(u64, u64)>) -> Identity {
	Identity {
		index: 1,
		codec: "vp8".into(),
		init: None,
		track: "video".into(),
		after: after.map(|(segment, discontinuity)| Last {
			track: "video".into(),
			segment,
			discontinuity,
		}),
		overlapped: false,
		started: false,
	}
}

#[test]
fn a_replacement_discards_what_its_predecessor_recorded() {
	let mut replacement = identity(Some((5, 0)));
	for segment in 3..=5 {
		assert_eq!(replacement.admit(segment, 0).unwrap(), Admit::Discard);
	}
	assert_eq!(replacement.admit(6, 1).unwrap(), Admit::Record { transition: true });
	assert_eq!(replacement.admit(7, 1).unwrap(), Admit::Record { transition: false });

	// One whose oldest row is the very next segment overlaps nothing, and needs not.
	let mut adjacent = identity(Some((5, 0)));
	assert_eq!(adjacent.admit(6, 0).unwrap(), Admit::Record { transition: true });

	let mut first = identity(None);
	assert_eq!(first.admit(40, 3).unwrap(), Admit::Record { transition: false });
}

/// Another track numbers its segments on the same grid: it discards what the predecessor
/// recorded, and may start a few slots later.
#[test]
fn a_replacement_on_another_track_continues_the_grid() {
	let mut replacement = Identity {
		track: "video-640".into(),
		..identity(Some((5, 0)))
	};
	assert_eq!(replacement.admit(5, 1).unwrap(), Admit::Discard);
	assert_eq!(replacement.admit(7, 1).unwrap(), Admit::Record { transition: true });
	assert_eq!(replacement.admit(8, 1).unwrap(), Admit::Record { transition: false });

	// The recording numbers its segments on from the predecessor's.
	let mut playlist = Playlist::new(2, false);
	for source in 3..=5 {
		let number = playlist.next(source);
		playlist.push(entry(number, 0));
	}
	assert_eq!(playlist.next(0), 6);
}

#[test]
fn a_replacement_refuses_a_gap_or_a_reset() {
	// Rows evicted before the replacement subscribed are missing from both cursors.
	let err = identity(Some((5, 0))).admit(8, 0).unwrap_err();
	assert!(format!("{err}").contains("missed segments 6 to 7"), "{err}");

	// A reused number from a newer discontinuity is another run's content.
	let mut reset = identity(Some((5, 0)));
	assert_eq!(reset.admit(4, 0).unwrap(), Admit::Discard);
	let err = reset.admit(5, 1).unwrap_err();
	assert!(format!("{err}").contains("restarted"), "{err}");
}

fn entry(segment: u64, discontinuity: u64) -> Entry {
	Entry {
		segment,
		duration: Duration::from_secs(2),
		gap: false,
		discontinuity,
		program_date_time: None,
		map: (segment == 0).then(|| "init.0.mp4".to_string()),
	}
}

#[test]
fn a_text_recording_playlist_writes_webvtt_segments_without_a_map() {
	let mut playlist = Playlist::new(2, true);
	playlist.push(Entry {
		map: None,
		..entry(3, 0)
	});
	assert!(!playlist.pending.contains("EXT-X-MAP"), "{}", playlist.pending);
	assert!(playlist.pending.ends_with("3.vtt\n"), "{}", playlist.pending);
}

/// The wall clock is written on the first entry and after each discontinuity, where the
/// running sum of durations no longer gives it.
#[test]
fn a_discontinuity_restates_the_program_date_time() {
	let at = |secs| Some(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(secs));
	let mut playlist = Playlist::new(2, false);
	for (segment, discontinuity, secs) in [(0, 0, 0), (1, 0, 2), (2, 1, 10), (3, 1, 12)] {
		playlist.push(Entry {
			program_date_time: at(secs),
			..entry(segment, discontinuity)
		});
	}
	let text = &playlist.pending;
	assert!(
		text.contains("#EXT-X-MAP:URI=\"init.0.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:00.000Z\n"),
		"{text}"
	);
	assert!(
		text.contains("1.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:10.000Z\n#EXTINF:"),
		"{text}"
	);
	assert_eq!(text.matches("PROGRAM-DATE-TIME").count(), 2, "{text}");
	// An append continuing the same run restates nothing.
	assert!(!text.split("2.m4s\n").nth(1).unwrap().contains("PROGRAM-DATE-TIME"));
}

/// A publisher's wall clock is hostile input: one at the end of `Wall`'s range derives no next
/// time rather than panicking, and the next entry states its own.
#[test]
fn a_wall_clock_at_its_limit_never_panics() {
	let last = kio::clock::Wall::UNIX_EPOCH + Duration::from_nanos(u64::MAX - 1_000_000_000);
	let mut playlist = Playlist::new(2, false);
	for segment in 0..2 {
		playlist.push(Entry {
			program_date_time: Some(last),
			..entry(segment, 0)
		});
	}
	let text = &playlist.pending;
	assert_eq!(text.matches("PROGRAM-DATE-TIME").count(), 2, "{text}");
}

/// An entry whose media starts off its grid line by another amount than the one before
/// restates its wall clock, also when appended.
#[test]
fn a_moved_media_offset_restates_the_program_date_time() {
	let at = |millis| Some(kio::clock::Wall::UNIX_EPOCH + Duration::from_millis(millis));
	let mut playlist = Playlist::new(2, false);
	for (segment, millis) in [(0, 0), (1, 2_050), (2, 4_000), (3, 6_000)] {
		playlist.push(Entry {
			program_date_time: at(millis),
			..entry(segment, 0)
		});
	}
	let stated = |text: &str| -> Vec<String> {
		text.lines()
			.filter_map(|line| line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:"))
			.map(str::to_string)
			.collect()
	};
	assert_eq!(
		stated(&playlist.pending),
		[
			"1970-01-01T00:00:00.000Z",
			"1970-01-01T00:00:02.050Z",
			"1970-01-01T00:00:04.000Z"
		]
	);
	assert_eq!(
		stated(playlist.pending.split("1.m4s\n").nth(1).unwrap()),
		["1970-01-01T00:00:04.000Z"]
	);
	assert!(stated(playlist.pending.split("2.m4s\n").nth(1).unwrap()).is_empty());
}

/// A switch follows the last entry with a discontinuity even when the new identity's own
/// sequence starts below the recording's.
#[test]
fn a_switch_to_a_lower_sequence_is_a_discontinuity() {
	let mut playlist = Playlist::new(2, false);
	playlist.push(entry(0, 0));
	playlist.push(entry(1, 2));
	playlist.transition();
	playlist.push(entry(2, 0));
	playlist.push(entry(3, 0));
	assert_eq!(playlist.pending.matches("#EXT-X-DISCONTINUITY\n").count(), 3);
	let text = &playlist.pending;
	assert!(
		text.contains("1.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2.00000,\n2.m4s\n#EXTINF:"),
		"{text}"
	);
}

/// A switch to a reconfigured identity and the rendition's own break are each a
/// discontinuity, appended; only a raised header rewrites the playlist.
#[tokio::test]
async fn a_transition_appends_a_discontinuity() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("media.m3u8");
	let mut playlist = Playlist::new(2, false);
	for segment in 0..3 {
		playlist.push(entry(segment, 0));
		playlist.flush(dir.path()).await.unwrap();
	}
	assert_eq!(listed(&read(path.clone())), [0, 1, 2]);

	playlist.transition();
	playlist.push(entry(3, 0));
	playlist.push(entry(4, 1));
	playlist.flush(dir.path()).await.unwrap();
	let text = read(path.clone());
	assert_eq!(listed(&text), [0, 1, 2, 3, 4]);
	// The switch at 3, then the rendition's own discontinuity at 4.
	assert!(
		text.contains("2.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2.00000,\n3.m4s\n#EXT-X-DISCONTINUITY\n"),
		"{text}"
	);

	// A gap raises the version, which rewrites the header; one past the target duration
	// leaves the target as declared.
	playlist.push(Entry {
		duration: Duration::from_millis(4_500),
		gap: true,
		..entry(5, 1)
	});
	playlist.flush(dir.path()).await.unwrap();
	let text = read(path);
	assert!(
		text.starts_with("#EXTM3U\n#EXT-X-VERSION:8\n#EXT-X-TARGETDURATION:2\n"),
		"{text}"
	);
	assert!(text.ends_with("#EXT-X-GAP\n#EXTINF:4.50000,\n5.m4s\n"), "{text}");
	assert_eq!(text.matches("#EXT-X-DISCONTINUITY\n").count(), 2, "{text}");

	playlist.push(Entry {
		duration: Duration::ZERO,
		gap: true,
		..entry(6, 1)
	});
	playlist.flush(dir.path()).await.unwrap();
	assert_eq!(read(dir.path().join("media.m3u8")), text);
	playlist.push(entry(7, 1));
	playlist.flush(dir.path()).await.unwrap();
	assert_eq!(listed(&read(dir.path().join("media.m3u8"))), [0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn exclusive_until_drop_even_after_a_crash() {
	let dir = tempfile::tempdir().unwrap();
	let create = || Recording::create(dir.path().to_owned());
	let first = create().unwrap();
	assert!(create().is_err());
	drop(first);
	assert!(walk(dir.path()).is_empty());
	std::fs::write(dir.path().join(".lock"), []).unwrap();
	let recovered = create().unwrap();
	assert!(create().is_err());
	drop(recovered);
	assert!(walk(dir.path()).is_empty());
}

async fn add_codec(recording: &mut Recording, codec: &str) -> Option<Read> {
	let mut config = config_of(320);
	config.codec = codec.parse().unwrap();
	let publisher = Publisher::with_config(&["video"], config);
	let broadcaster = publisher.broadcaster();
	let mut changes = broadcaster.renditions();
	loop {
		if let renditions::Event::Added(rendition) = changes.next().await.unwrap().unwrap() {
			assert_eq!(rendition.codec, codec);
			return recording.add(rendition).unwrap();
		}
	}
}

// Feed cursor results explicitly to control when each queued replacement drains.
async fn record_segment(recording: &mut Recording, read: Read, number: u64, codecs: &str) -> Read {
	let Read { key, cursor, .. } = read;
	let segment = segments::Segment {
		segment: number,
		media: Some(Bytes::from_static(b"media")),
		duration: Duration::from_secs(2),
		program_date_time: None,
		discontinuity: 0,
	};
	let following = recording
		.step(Step {
			key,
			cursor,
			result: Ok(Some((segment, Some(Bytes::from_static(b"init"))))),
		})
		.await
		.unwrap()
		.unwrap();
	let master = std::fs::read_to_string(recording.dir.join("master.m3u8")).unwrap();
	assert!(master.contains(&format!("CODECS=\"{codecs}\"")), "{master}");
	following
}

async fn drain(recording: &mut Recording, read: Read) -> Option<Read> {
	recording
		.step(Step {
			key: read.key,
			cursor: read.cursor,
			result: Ok(None),
		})
		.await
		.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_mid_recording_codec_change_keeps_both_codecs() {
	let dir = tempfile::tempdir().unwrap();
	let mut recording = Recording::create(dir.path().to_owned()).unwrap();
	let first = add_codec(&mut recording, "vp8").await.unwrap();
	let first = record_segment(&mut recording, first, 0, "vp8").await;
	assert!(drain(&mut recording, first).await.is_none());
	let second = add_codec(&mut recording, "vp09.00.41.08").await.unwrap();
	record_segment(&mut recording, second, 1, "vp09.00.41.08,vp8").await;
}

#[tokio::test(start_paused = true)]
async fn queued_codecs_appear_only_when_recorded() {
	let dir = tempfile::tempdir().unwrap();
	let mut recording = Recording::create(dir.path().to_owned()).unwrap();
	let mut next = add_codec(&mut recording, "vp8").await;
	for codec in ["vp09.00.41.08", "vp09.00.10.08", "vp09.00.20.08"] {
		assert!(add_codec(&mut recording, codec).await.is_none());
	}
	for (number, codecs) in [
		(0, "vp8"),
		(1, "vp09.00.41.08,vp8"),
		// This identity only repeats its predecessor's segment.
		(1, "vp09.00.41.08,vp8"),
		(2, "vp09.00.20.08,vp09.00.41.08,vp8"),
	] {
		let following = record_segment(&mut recording, next.unwrap(), number, codecs).await;
		next = drain(&mut recording, following).await;
	}
}

#[tokio::test(start_paused = true)]
async fn late_gap_preserves_the_flushed_prefix() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("media.m3u8");
	let mut playlist = Playlist::new(2, false);
	let mut capacity = None;
	for n in 1000..1400 {
		playlist.push(entry(n, 3));
		assert_eq!(
			*capacity.get_or_insert(playlist.pending.capacity()),
			playlist.pending.capacity()
		);
		playlist.flush(dir.path()).await.unwrap();
	}
	let before = read(path.clone());
	assert!(before.contains("#EXT-X-VERSION:6\n"));
	playlist.push(Entry {
		gap: true,
		..entry(1400, 3)
	});
	playlist.flush(dir.path()).await.unwrap();
	assert_eq!(
		read(path),
		before.replace("VERSION:6", "VERSION:8") + "#EXT-X-GAP\n#EXTINF:2.00000,\n1400.m4s\n"
	);
	assert!(playlist.pending.is_empty());
}
