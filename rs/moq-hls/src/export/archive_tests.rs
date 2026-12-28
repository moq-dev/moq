//! Serving a `moq-archive` recording as HLS.
//!
//! A source broadcast, catalog included, is recorded by an [`moq_archive::Producer`] and served
//! back by an [`moq_archive::Consumer`], so the exporter serves the archived catalog exactly like a
//! live broadcast, numbering every rendition's groups on the catalog's join interval. These tests
//! pin the storage traffic that composition produces, to the byte: playlists download only the
//! tables of a metadata-indexed rendition, a segment only its own groups, and a cached one nothing.

use moq_net::frame::Frame;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::stream::BoxStream;
use moq_archive::Store;
use moq_net::{Timescale, Timestamp, track};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
	CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMultipartOptions,
	PutOptions, PutPayload, PutResult,
};

use super::*;

mod history;
mod vod;

/// The path and bytes of one GET.
type Download = (String, Range<u64>);

/// In-memory store that records every GET.
#[derive(Debug, Clone, Default)]
struct Counting {
	inner: Arc<InMemory>,
	gets: Arc<Mutex<Vec<Download>>>,
	/// The paths whose GETs fail.
	broken: Arc<Mutex<Vec<String>>>,
}

impl Counting {
	/// Fail every GET of an object whose path contains one of `paths`.
	fn fail(&self, paths: &[String]) {
		*self.broken.lock().unwrap() = paths.to_vec();
	}

	/// The path of every GET since the last call.
	fn take(&self) -> Vec<String> {
		self.downloads().into_iter().map(|(path, _)| path).collect()
	}

	/// Every GET since the last call.
	fn downloads(&self) -> Vec<Download> {
		std::mem::take(&mut *self.gets.lock().unwrap())
	}

	/// Every GET of a media object since the last call.
	fn media(&self) -> Vec<Download> {
		let mut downloads = self.downloads();
		downloads.retain(|(path, _)| is_media(path));
		downloads
	}
}

impl std::fmt::Display for Counting {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Counting")
	}
}

#[async_trait::async_trait]
impl ObjectStore for Counting {
	async fn put_opts(
		&self,
		location: &Path,
		payload: PutPayload,
		opts: PutOptions,
	) -> object_store::Result<PutResult> {
		self.inner.put_opts(location, payload, opts).await
	}

	async fn put_multipart_opts(
		&self,
		location: &Path,
		opts: PutMultipartOptions,
	) -> object_store::Result<Box<dyn MultipartUpload>> {
		self.inner.put_multipart_opts(location, opts).await
	}

	async fn get_opts(&self, location: &Path, options: GetOptions) -> object_store::Result<GetResult> {
		let path = location.to_string();
		if self.broken.lock().unwrap().iter().any(|broken| path.contains(broken)) {
			let source = "outage".into();
			return Err(object_store::Error::Generic {
				store: "Counting",
				source,
			});
		}
		let got = self.inner.get_opts(location, options).await?;
		self.gets
			.lock()
			.unwrap()
			.push((location.to_string(), got.range.clone()));
		Ok(got)
	}

	fn delete_stream(
		&self,
		locations: BoxStream<'static, object_store::Result<Path>>,
	) -> BoxStream<'static, object_store::Result<Path>> {
		self.inner.delete_stream(locations)
	}

	fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
		self.inner.list(prefix)
	}

	async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
		self.inner.list_with_delimiter(prefix).await
	}

	async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> object_store::Result<()> {
		self.inner.copy_opts(from, to, options).await
	}
}

/// One rendition of the source: its media track.
struct Source {
	media: track::Producer,
}

/// A source broadcast recorded into a store as it publishes.
struct Recording {
	/// The store's own handle, for its GET log.
	counting: Counting,
	store: Store<Counting>,
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_json::snapshot::Producer<hang::Catalog>,
	sources: HashMap<String, Source>,
	recorder: tokio::task::JoinHandle<moq_archive::Result<moq_archive::producer::Summary>>,
}

impl Recording {
	async fn new() -> Self {
		Self::with_catalog(catalog()).await
	}

	/// Record a source publishing `source` as its catalog using the default archive format version.
	async fn with_catalog(source: hang::Catalog) -> Self {
		Self::with_config(source, Default::default()).await
	}

	/// Record as [`Self::with_catalog`] does, with objects cut as `config` says.
	async fn with_config(source: hang::Catalog, config: moq_archive::producer::Config) -> Self {
		Self::stamped(source, Timestamp::ZERO, config).await
	}

	/// Record as [`Self::with_config`] does, the catalog stamped `at`.
	async fn stamped(source: hang::Catalog, at: Timestamp, config: moq_archive::producer::Config) -> Self {
		let counting = Counting::default();
		let store = Store::new(counting.clone(), "rec");
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		let mut json = moq_json::snapshot::Config::default();
		json.deltas = false;
		let mut catalog = moq_json::snapshot::Producer::new(track, json);
		catalog.update(&source, at).unwrap();

		let mut sources = HashMap::new();
		for name in ["360p", "1080p", "audio"] {
			// Legacy media is stamped in microseconds. It is published in bursts, so it sets no
			// publisher max age and the recorder stores every superseded group.
			let media = track::Info::default()
				.with_timescale(Timescale::new(1_000_000).unwrap())
				.with_priority(1)
				.with_max_age(None);
			let media = broadcast.create_track(name, media).unwrap();
			sources.insert(name.to_string(), Source { media });
		}

		let config = config.with_flush(Duration::from_millis(100));
		let recorder = tokio::spawn(moq_archive::Producer::new(store.clone(), broadcast.consume(), config).run());
		// Subscribed before anything is published, so every group is recorded live.
		for source in sources.values() {
			while source.media.subscription().is_none() {
				kio::clock::sleep(Duration::from_millis(1)).await;
			}
		}
		Self {
			counting,
			store,
			broadcast,
			catalog,
			sources,
			recorder,
		}
	}

	/// Publish `groups` on `track`, each a `(frames, end)` pair of frame timestamps in micros and
	/// an optional declared GROUP_END (in micros), starting at its first frame.
	fn add_ended(&mut self, track: &str, groups: &[(&[u64], Option<u64>)]) {
		let source = self.sources.get_mut(track).unwrap();
		for &(frames, end) in groups {
			let mut group = source
				.media
				.append_group(Frame::new(
					Timestamp::from_micros(frames[0]).unwrap(),
					legacy(track, frames[0], true),
				))
				.unwrap();
			for &micros in &frames[1..] {
				let timestamp = Timestamp::from_micros(micros).unwrap();
				group
					.write_frame(Frame::new(timestamp, legacy(track, micros, false)))
					.unwrap();
			}
			match end {
				Some(end) => drop(group.finish_at(end).unwrap()),
				None => drop(group.finish().unwrap()),
			}
		}
	}

	/// Publish `groups` on `track` without declared GROUP_ENDs.
	fn add(&mut self, track: &str, groups: &[&[u64]]) {
		let groups: Vec<_> = groups.iter().map(|frames| (*frames, None)).collect();
		self.add_ended(track, &groups);
	}

	/// Wait until the recorder subscribed to every track and stored what was published.
	async fn stored(&self) {
		kio::clock::sleep(Duration::from_secs(5)).await;
	}

	/// End the source cleanly, then wait for the recorder to mark the archive complete.
	async fn finish(mut self) -> Store<Counting> {
		drop(self.catalog.clone().finish().unwrap());
		for source in self.sources.values_mut() {
			drop(source.media.clone().finish().unwrap());
		}
		self.stored().await;
		self.broadcast.close();
		self.recorder.await.unwrap().unwrap();
		self.store
	}

	/// Every GET since the last call.
	fn gets(&self) -> Vec<String> {
		self.counting.take()
	}
}

/// One Legacy frame: a VP8 keyframe for video (geometry the muxer can parse), filler otherwise.
fn legacy(track: &str, micros: u64, keyframe: bool) -> Bytes {
	let payload: &'static [u8] = match (track.starts_with("audio"), keyframe) {
		(true, _) => &[0xFC, 0xFF, 0xFE],
		(false, true) => &[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00],
		(false, false) => &[0x31, 0x00, 0x00],
	};
	let frame = hang::container::Frame {
		timestamp: Timestamp::from_micros(micros).unwrap(),
		payload: Bytes::from_static(payload),
	};
	let mut encoded = BytesMut::new();
	frame.encode(&mut encoded).unwrap();
	encoded.freeze()
}

/// The source's catalog: every rendition's config, on a two-second join interval. Out-of-band
/// configs, so no init needs media.
fn catalog() -> hang::Catalog {
	let mut catalog = hang::Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(2));
	for (name, width, height) in [("360p", 640, 360), ("1080p", 1920, 1080)] {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.coded_width = Some(width);
		config.coded_height = Some(height);
		catalog.video.renditions.insert(name.to_string(), config);
	}
	let audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	catalog.audio.renditions.insert("audio".to_string(), audio);
	catalog
}

/// An archive served back through an origin by a consumer.
struct Served {
	origin: moq_net::origin::Producer,
	/// Keeps the served broadcast announced.
	_route: moq_net::origin::Route,
	consumer: tokio::task::JoinHandle<moq_archive::Result<()>>,
	driver: tokio::task::JoinHandle<moq_net::Error>,
}

impl Served {
	async fn open(store: &Store<Counting>, cache: u64) -> Self {
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		let driver = tokio::spawn(moq_net::clock::run(driver));
		let broadcast = origin.route("rec", moq_net::origin::RouteOptions::hidden()).unwrap();
		let serving = moq_archive::consumer::Config::default().with_cache(cache);
		let consumer = moq_archive::Consumer::open(store.clone(), broadcast.broadcast().clone(), serving)
			.await
			.unwrap();
		let consumer = tokio::spawn(consumer.run());
		broadcast.announce().unwrap();
		Self {
			origin,
			_route: broadcast,
			consumer,
			driver,
		}
	}

	async fn source(&self) -> moq_mux::Source {
		crate::resolved(&self.origin, "rec").await
	}
}

/// A served archive and a broadcaster exporting it.
struct Replay {
	broadcaster: Broadcaster,
	#[cfg_attr(
		not(feature = "server"),
		expect(dead_code, reason = "keeps the archive alive even without HTTP requests")
	)]
	served: Served,
}

impl Replay {
	async fn open(store: &Store<Counting>, cache: u64) -> Self {
		let replay = Self::serve(store, cache, Config::default()).await;
		kio::clock::timeout(Duration::from_secs(5), replay.broadcaster.ready())
			.await
			.expect("a rendition becomes playable or fails");
		replay
	}

	/// Serve `store` back, exporting it with `config` without waiting for a rendition.
	async fn serve(store: &Store<Counting>, cache: u64, config: Config) -> Self {
		let served = Served::open(store, cache).await;
		let broadcaster = Broadcaster::spawned(served.source().await, config);
		Self { broadcaster, served }
	}

	fn rendition(&self, kind: Kind, name: &str) -> Arc<Rendition> {
		self.broadcaster
			.rendition(kind, name)
			.expect("rendition in the catalog")
	}

	async fn playlist(&self, kind: Kind, name: &str) -> String {
		let rendition = self.rendition(kind, name);
		kio::clock::timeout(Duration::from_secs(5), rendition.playlist(None))
			.await
			.expect("playlist renders")
			.unwrap()
			.expect("playlist is servable")
	}

	/// Wait until `name`'s playlist satisfies `ready`, then return it.
	async fn playlist_until(&self, kind: Kind, name: &str, ready: impl Fn(&str) -> bool) -> String {
		for _ in 0..500 {
			let playlist = self.playlist(kind, name).await;
			if ready(&playlist) {
				return playlist;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
		panic!("{name} playlist never became ready");
	}
}

impl Drop for Served {
	fn drop(&mut self) {
		self.consumer.abort();
		self.driver.abort();
	}
}

/// A stored media object: neither the catalog nor a marker.
fn is_media(path: &str) -> bool {
	let name = path.rsplit('/').next().unwrap_or_default();
	let marker = [".info", "end", ".end"].contains(&name);
	!marker && !path.contains("catalog")
}

/// `count` 2s segments: one keyframe group per video segment, four audio groups per audio one.
async fn segments(count: u64) -> Recording {
	let mut recording = Recording::new().await;
	for segment in 0..count {
		add_segment(&mut recording, segment);
	}
	recording
}

async fn segments_ended(count: u64, ended: bool) -> Recording {
	let mut recording = Recording::new().await;
	for segment in 0..count {
		if ended {
			add_segment(&mut recording, segment);
		} else {
			let pts = segment * 2_000_000;
			for video in ["360p", "1080p"] {
				recording.add(video, &[&[pts, pts + 1_000_000]]);
			}
			let audio: Vec<[u64; 1]> = (0..4).map(|i| [pts + i * 500_000]).collect();
			let audio: Vec<&[u64]> = audio.iter().map(|frames| &frames[..]).collect();
			recording.add("audio", &audio);
		}
	}
	recording
}

fn add_segment(recording: &mut Recording, segment: u64) {
	let pts = segment * 2_000_000;
	for video in ["360p", "1080p"] {
		recording.add_ended(video, &[(&[pts, pts + 1_000_000], Some(pts + 2_000_000))]);
	}
	let audio: Vec<([u64; 1], Option<u64>)> = (0..4)
		.map(|i| ([pts + i * 500_000], Some(pts + (i + 1) * 500_000)))
		.collect();
	let audio: Vec<(&[u64], Option<u64>)> = audio.iter().map(|(frames, end)| (&frames[..], *end)).collect();
	recording.add_ended("audio", &audio);
}

#[tokio::test(start_paused = true)]
async fn renditions_share_the_grid_and_segments_get_their_own_objects() {
	let recording = segments(3).await;
	recording.stored().await;
	let replay = Replay::open(&recording.store, 64 * 1024 * 1024).await;

	let master = replay.broadcaster.master_playlist(None);
	assert!(master.contains("video/360p/media.m3u8") && master.contains("video/1080p/media.m3u8"));

	// Every rendition numbers its segments on the one grid. Video's line-aligned segment 2 closes
	// on its declared GROUP_END, while audio's final 5.5 s group still waits in `pending` for a
	// successor or track end.
	for (kind, name, expected) in [
		(Kind::Video, "1080p", 3),
		(Kind::Video, "360p", 3),
		(Kind::Audio, "audio", 2),
	] {
		let tag = replay.broadcaster.rendition(kind, name).unwrap().tag().to_string();
		let last = expected - 1;
		let playlist = replay
			.playlist_until(kind, name, |playlist| {
				playlist.contains(&format!("seg/{tag}.{last}.m4s\n"))
			})
			.await;
		for segment in 0..3 {
			let line = format!("seg/{tag}.{segment}.m4s\n");
			assert_eq!(playlist.contains(&line), segment < expected, "{name}: {playlist}");
		}
		assert!(!playlist.contains("#EXT-X-ENDLIST"), "the recording is still growing");
	}
	let gets = recording.gets();
	for rendition in ["360p", "1080p", "audio"] {
		assert!(
			gets.contains(&format!("rec/{rendition}/.info")),
			"track properties bind before media: {gets:?}"
		);
	}

	// Switching renditions downloads only the selected rendition's objects, if any.
	for (kind, name, segment) in [
		(Kind::Video, "360p", 1),
		(Kind::Video, "1080p", 1),
		// An audio segment spans four groups.
		(Kind::Audio, "audio", 1),
	] {
		let media = replay
			.rendition(kind, name)
			.listed_segment(segment)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(&media[4..8], b"moof");
		let gets = recording.gets();
		assert!(
			gets.iter().all(|path| path.starts_with(&format!("rec/{name}/"))),
			"{name}: {gets:?}"
		);
	}

	// A repeated request hits the consumer's cache.
	replay
		.rendition(Kind::Video, "360p")
		.listed_segment(1)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(recording.gets(), Vec::<String>::new());
}

/// Default archive recordings with declared `GROUP_END` replay every segment complete, while
/// default recordings lacking `GROUP_END` (and v3 skips) conservatively refuse unprovable slots
/// as `EXT-X-GAP` rather than serving truncated media.
#[tokio::test(start_paused = true)]
async fn default_archive_replays_group_end_segments_and_refuses_unended_holes() {
	let ended = segments_ended(3, true).await.finish().await;
	let unended = segments_ended(3, false).await.finish().await;

	let complete = Replay::open(&ended, 64 * 1024 * 1024).await;
	let bare = Replay::open(&unended, 64 * 1024 * 1024).await;

	let project = |segments: &[playlist::Segment]| {
		segments
			.iter()
			.map(|s| {
				(
					s.segment,
					s.tag.clone(),
					s.map.clone(),
					s.duration,
					s.gap,
					s.discontinuity,
				)
			})
			.collect::<Vec<_>>()
	};

	for name in ["360p", "1080p", "audio"] {
		let kind = if name == "audio" { Kind::Audio } else { Kind::Video };
		for replay in [&complete, &bare] {
			replay
				.playlist_until(kind, name, |playlist| playlist.contains("#EXT-X-ENDLIST"))
				.await;
		}
		let c = project(&complete.rendition(kind, name).snapshot().segments);
		let b = project(&bare.rendition(kind, name).snapshot().segments);

		assert_eq!(c.len(), 3, "{name} default archive with GROUP_END lists all segments");
		assert!(
			c.iter().all(|segment| !segment.4),
			"{name} default archive replay is complete: {c:?}"
		);
		// Without GROUP_END or v3 skips, the inter-group holes after segments 0 and 1 cannot be
		// proven empty, so neither segment 0 nor segment 1 is served as media.
		assert!(
			!b.iter().any(|segment| segment.0 < 2 && !segment.4),
			"{name} unended archive without skips refuses unprovable segments: {b:?}"
		);
		for segment in 0..3 {
			let media = complete
				.rendition(kind, name)
				.listed_segment(segment)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(&media[4..8], b"moof");
		}
	}
}

/// A pause and an overrun leave grid slots no group starts a segment in, listed as gaps without a
/// discontinuity, since the timestamps never broke.
#[tokio::test(start_paused = true)]
async fn skipped_grid_slots_are_gaps() {
	let mut recording = Recording::new().await;
	// 1080p: two 2s groups, a pause, then content resumes at 10s.
	recording.add_ended(
		"1080p",
		&[
			(&[0, 1_000_000], Some(2_000_000)),
			(&[2_000_000, 3_000_000], Some(4_000_000)),
		],
	);
	recording.add_ended("1080p", &[(&[10_000_000, 11_000_000], Some(12_000_000))]);
	// 360p overruns its first group to 3.5s, so it starts segment 2 there, and pauses too.
	recording.add_ended(
		"360p",
		&[
			(&[0, 1_000_000], Some(3_500_000)),
			(&[3_500_000, 4_500_000], Some(6_000_000)),
		],
	);
	recording.add_ended("360p", &[(&[10_000_000, 11_000_000], Some(12_000_000))]);
	recording.add_ended("audio", &[(&[0, 1_000_000], Some(2_000_000))]);
	let counting = recording.counting.clone();
	let store = recording.finish().await;

	let replay = Replay::open(&store, 64 * 1024 * 1024).await;
	replay
		.playlist_until(Kind::Video, "360p", |playlist| playlist.contains("#EXT-X-ENDLIST"))
		.await;
	let low = replay.rendition(Kind::Video, "360p").snapshot();
	let flags = |snapshot: &playlist::Snapshot| {
		snapshot
			.segments
			.iter()
			.map(|s| (s.segment, s.gap, s.discontinuity))
			.collect::<Vec<_>>()
	};
	assert_eq!(
		flags(&low),
		[
			(0, false, false),
			(1, true, false),
			(2, false, false),
			(3, true, false),
			(4, true, false),
			(5, false, false),
		]
	);
	replay
		.playlist_until(Kind::Video, "1080p", |playlist| playlist.contains("#EXT-X-ENDLIST"))
		.await;
	let high = replay.rendition(Kind::Video, "1080p").snapshot();
	assert_eq!(
		flags(&high),
		[
			(0, false, false),
			(1, false, false),
			(2, true, false),
			(3, true, false),
			(4, true, false),
			(5, false, false),
		]
	);

	// A gap is never fetched.
	counting.take();
	let rendition = replay.rendition(Kind::Video, "360p");
	assert!(rendition.listed_segment(1).await.unwrap().is_none());
	assert!(!counting.take().iter().any(|path| is_media(path)));
	let late = rendition.listed_segment(2).await.unwrap().unwrap();
	assert_eq!(&late[4..8], b"moof");
	let after = rendition.listed_segment(5).await.unwrap().unwrap();
	assert_eq!(&after[4..8], b"moof");
}

/// A growing recording is followed as the archive grows, and ends once its producer marks it
/// complete.
#[tokio::test(start_paused = true)]
async fn a_growing_recording_ends_with_its_markers() {
	let mut recording = segments(3).await;
	recording.stored().await;
	let replay = Replay::open(&recording.store, 64 * 1024 * 1024).await;
	replay.playlist(Kind::Video, "1080p").await;
	let tag = replay
		.broadcaster
		.rendition(Kind::Video, "1080p")
		.unwrap()
		.tag()
		.to_string();

	add_segment(&mut recording, 3);
	recording.stored().await;
	let playlist = replay
		.playlist_until(Kind::Video, "1080p", |playlist| {
			playlist.contains(&format!("seg/{tag}.2.m4s\n"))
		})
		.await;
	assert!(
		!playlist.contains("#EXT-X-ENDLIST"),
		"a recording without markers stays live"
	);

	recording.finish().await;
	let playlist = replay
		.playlist_until(Kind::Video, "1080p", |playlist| playlist.contains("#EXT-X-ENDLIST"))
		.await;
	assert!(playlist.contains(&format!("seg/{tag}.3.m4s\n")), "{playlist}");
}

/// A durable track still lists only the default 16s window: a live playlist stays bounded however
/// much the store retains.
#[tokio::test(start_paused = true)]
async fn a_durable_recording_lists_the_window() {
	let recording = segments(13).await;
	recording.stored().await;
	let replay = Replay::open(&recording.store, 64 * 1024 * 1024).await;
	let tag = replay
		.broadcaster
		.rendition(Kind::Video, "1080p")
		.unwrap()
		.tag()
		.to_string();
	let playlist = replay
		.playlist_until(Kind::Video, "1080p", |playlist| {
			playlist.contains(&format!("seg/{tag}.12.m4s\n"))
		})
		.await;
	// Eight 2s segments cover the window (5..=12).
	assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:5\n"), "{playlist}");
	assert!(!playlist.contains(&format!("seg/{tag}.4.m4s\n")), "{playlist}");
}

/// A window longer than a live reader's backlog budget still lists in full from a recording made
/// before the export joined, whether it is still growing or finished, and a cursor reads it all.
#[tokio::test(start_paused = true)]
async fn a_recording_lists_a_long_window() {
	let config = Config {
		window: Duration::from_secs(60),
		..Config::default()
	};
	let renditions = [(Kind::Video, "1080p"), (Kind::Audio, "audio")];

	let recording = segments(45).await;
	recording.stored().await;
	let replay = Replay::serve(&recording.store, 64 * 1024 * 1024, config.clone()).await;
	kio::clock::timeout(Duration::from_secs(5), replay.broadcaster.ready())
		.await
		.expect("a rendition becomes playable");
	// Audio's last segment stays open until a later group or the end of the track.
	for ((kind, name), last) in renditions.into_iter().zip([44, 43]) {
		let tag = replay.rendition(kind, name).tag().to_string();
		let playlist = replay
			.playlist_until(kind, name, |playlist| {
				playlist.contains(&format!("seg/{tag}.{last}.m4s\n"))
			})
			.await;
		// Thirty 2s segments cover the window.
		let first = last - 29;
		assert!(
			playlist.contains(&format!("#EXT-X-MEDIA-SEQUENCE:{first}\n")),
			"{name}: {playlist}"
		);
		assert!(!playlist.contains("#EXT-X-ENDLIST"), "{name}: {playlist}");
	}

	let store = recording.finish().await;
	let replay = Replay::serve(&store, 64 * 1024 * 1024, config).await;
	kio::clock::timeout(Duration::from_secs(5), replay.broadcaster.ready())
		.await
		.expect("a rendition becomes playable");
	for (kind, name) in renditions {
		let playlist = replay
			.playlist_until(kind, name, |playlist| playlist.contains("#EXT-X-ENDLIST"))
			.await;
		assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:15\n"), "{name}: {playlist}");

		let mut cursor = replay.rendition(kind, name).segments();
		let mut read = Vec::new();
		while let Some(segment) = kio::clock::timeout(Duration::from_secs(5), cursor.next())
			.await
			.expect("a listed segment is served")
			.unwrap()
		{
			assert!(segment.media.is_some(), "{name}: segment {} is a gap", segment.segment);
			read.push(segment.segment);
		}
		assert_eq!(read, (15..45).collect::<Vec<_>>(), "{name}");
	}
}

/// A finished three-segment recording whose catalog declares `interval`, if any.
async fn recorded(interval: Option<Duration>) -> Store<Counting> {
	let mut source = catalog();
	source.sync.interval = interval;
	let mut recording = Recording::with_catalog(source).await;
	for segment in 0..3 {
		add_segment(&mut recording, segment);
	}
	recording.finish().await
}

/// An export numbering segments on `interval` while the catalog declares none.
fn fallback(interval: Duration) -> Config {
	Config {
		fallback_interval: Some(interval),
		..Config::default()
	}
}

/// Without a fallback, a recording whose catalog never declared a join interval lists nothing,
/// since no grid numbers its segments.
#[tokio::test(start_paused = true)]
async fn a_recording_without_an_interval_lists_nothing_by_default() {
	let store = recorded(None).await;
	let replay = Replay::serve(&store, 64 * 1024 * 1024, Config::default()).await;
	let ended = kio::clock::timeout(Duration::from_secs(5), replay.broadcaster.renditions().next())
		.await
		.expect("the finished catalog ends the cursor");
	assert!(matches!(ended, Ok(None)), "nothing was added before the catalog ended");
	assert!(replay.broadcaster.rendition(Kind::Video, "1080p").is_none());
	assert!(replay.broadcaster.rendition(Kind::Audio, "audio").is_none());
	assert!(!replay.broadcaster.master_playlist(None).contains("media.m3u8"));
}

/// A fallback interval exports a recording whose catalog never declared one: a recorder reads
/// every rendition, and each lists the whole recording on the fallback grid.
#[tokio::test(start_paused = true)]
async fn a_fallback_interval_exports_a_recording_without_one() {
	let store = recorded(None).await;
	let replay = Replay::serve(&store, 64 * 1024 * 1024, fallback(Duration::from_secs(2))).await;

	let mut cursor = replay.broadcaster.renditions();
	let mut added = Vec::new();
	while let Some(event) = kio::clock::timeout(Duration::from_secs(5), cursor.next())
		.await
		.expect("the rendition set settles")
		.unwrap()
	{
		if let renditions::Event::Added(rendition) = event {
			assert_eq!(rendition.interval(), Duration::from_secs(2), "{}", rendition.name);
			added.push(rendition.name.clone());
		}
	}
	added.sort();
	assert_eq!(added, ["1080p", "360p", "audio"]);

	for (kind, name) in [(Kind::Video, "1080p"), (Kind::Video, "360p"), (Kind::Audio, "audio")] {
		let tag = replay.rendition(kind, name).tag().to_string();
		let playlist = replay
			.playlist_until(kind, name, |playlist| playlist.contains("#EXT-X-ENDLIST"))
			.await;
		for segment in 0..3 {
			assert!(
				playlist.contains(&format!("seg/{tag}.{segment}.m4s\n")),
				"{name}: {playlist}"
			);
		}
		let media = replay.rendition(kind, name).listed_segment(2).await.unwrap().unwrap();
		assert_eq!(&media[4..8], b"moof");
	} // Every rendition has indexed the whole recording by now.
	let master = replay.broadcaster.master_playlist(None);
	assert!(master.contains("video/1080p/media.m3u8") && master.contains("audio/audio/media.m3u8"));
}

/// A catalog that declares its join interval keeps it over the fallback.
#[tokio::test(start_paused = true)]
async fn a_declared_interval_wins_over_the_fallback() {
	let store = recorded(Some(Duration::from_secs(2))).await;
	let replay = Replay::serve(&store, 64 * 1024 * 1024, fallback(Duration::from_secs(4))).await;
	kio::clock::timeout(Duration::from_secs(5), replay.broadcaster.ready())
		.await
		.expect("a rendition becomes playable");
	assert_eq!(
		replay.rendition(Kind::Video, "1080p").interval(),
		Duration::from_secs(2)
	);
}

/// The most a read of a table downloads before knowing how long the table is.
const TABLE_READ: u64 = 4096;

/// Group `micros` of avc1 `track`: two access units, a `size`-byte IDR then a delta.
fn avc_group(track: &track::Producer, micros: u64, size: usize) -> u64 {
	let unit = |kind: u8, size: usize| {
		let mut unit = (size as u32 + 1).to_be_bytes().to_vec();
		unit.push(kind);
		unit.resize(size + 5, 0x88);
		unit
	};
	let mut bytes = 0;
	let mut frame = |micros, payload: Vec<u8>| {
		let timestamp = Timestamp::from_micros(micros).unwrap();
		let mut encoded = BytesMut::new();
		let frame = hang::container::Frame {
			timestamp,
			payload: payload.into(),
		};
		frame.encode(&mut encoded).unwrap();
		bytes += encoded.len() as u64;
		Frame::new(timestamp, encoded.freeze())
	};
	let mut group = track.append_group(frame(micros, unit(0x65, size))).unwrap();
	group.write_frame(frame(micros + 1_000_000, unit(0x41, 100))).unwrap();
	drop(group.finish_at(micros + 2_000_000).unwrap());
	bytes
}

/// Everything a viewer needs before its first segment comes from tables alone, and that segment
/// downloads the payload of its own groups and nothing else, from objects holding several.
#[tokio::test(start_paused = true)]
async fn playlists_download_no_media_and_segments_only_their_own() {
	let mut source = catalog();
	for config in source.video.renditions.values_mut() {
		*config = tests::avc::avc1();
	}
	let config = moq_archive::producer::Config::default().with_duration(Duration::from_secs(8));
	let mut recording = Recording::with_config(source, config).await;
	let mut size = 0;
	for segment in 0..6 {
		let pts = segment * 2_000_000;
		for video in ["360p", "1080p"] {
			size = avc_group(&recording.sources[video].media, pts, 200_000);
		}
		let audio: Vec<([u64; 1], Option<u64>)> = (0..4)
			.map(|i| ([pts + i * 500_000], Some(pts + (i + 1) * 500_000)))
			.collect();
		let audio: Vec<(&[u64], Option<u64>)> = audio.iter().map(|(frames, end)| (&frames[..], *end)).collect();
		recording.add_ended("audio", &audio);
	}
	let counting = recording.counting.clone();
	let store = recording.finish().await;
	counting.downloads();

	let replay = Replay::open(&store, 64 * 1024 * 1024).await;
	let master = replay.broadcaster.master_playlist(None);
	assert!(master.contains("video/360p/media.m3u8") && master.contains("video/1080p/media.m3u8"));
	for name in ["360p", "1080p"] {
		let playlist = replay
			.playlist_until(Kind::Video, name, |playlist| playlist.contains("#EXT-X-ENDLIST"))
			.await;
		assert_eq!(playlist.matches("#EXTINF:2.00000").count(), 6, "{playlist}");
	}
	let mut indexed = counting.media();
	indexed.retain(|(path, _)| !path.contains("audio"));
	assert!(
		indexed.iter().all(|(_, range)| *range == (0..TABLE_READ)),
		"indexing downloads tables alone: {indexed:?}"
	);
	// Six groups of two seconds, four to an object.
	assert_eq!(indexed.len(), 4, "one read per object: {indexed:?}");

	for (name, segment) in [("360p", 1), ("360p", 2), ("360p", 5), ("1080p", 5)] {
		let rendition = replay.rendition(Kind::Video, name);
		assert_eq!(rendition.probes.load(std::sync::atomic::Ordering::Relaxed), 0);
		let media = rendition.listed_segment(segment).await.unwrap().unwrap();
		assert_eq!(&media[4..8], b"moof");
		let downloads = counting.media();
		assert!(
			downloads
				.iter()
				.all(|(path, _)| path.starts_with(&format!("rec/{name}/"))),
			"{downloads:?}"
		);
		let bytes: u64 = downloads.iter().map(|(_, range)| range.end - range.start).sum();
		assert_eq!(bytes, size, "exactly the group read: {downloads:?}");
	}

	// Every segment is served, whatever order a player asks in, the first ones included.
	for order in [[0, 1, 2, 3, 4, 5], [4, 0, 1, 2, 3, 5], [5, 4, 3, 2, 1, 0]] {
		let replay = Replay::open(&store, 64 * 1024 * 1024).await;
		for (kind, name) in [(Kind::Audio, "audio"), (Kind::Video, "360p"), (Kind::Video, "1080p")] {
			let ended = |playlist: &str| playlist.contains("#EXT-X-ENDLIST");
			replay.playlist_until(kind, name, ended).await;
			let rendition = replay.rendition(kind, name);
			for segment in order {
				let media = kio::clock::timeout(Duration::from_secs(5), rendition.listed_segment(segment)).await;
				let media = media.unwrap_or_else(|_| panic!("{name} segment {segment} of {order:?} stalled"));
				assert_eq!(&media.unwrap().unwrap()[4..8], b"moof");
			}
		}
	}
}
