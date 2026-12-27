//! Shared scaffolding for exporter tests.

use ::hang::catalog::{AudioConfig, Container, H264, VideoConfig};
use bytes::{Bytes, BytesMut};
use moq_net::Timestamp;

/// A live single-track Legacy broadcast. All producers stay open, so an
/// exporter sees a stream that has not ended.
pub(crate) struct Live {
	pub(crate) track: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
	pub(crate) catalog: moq_mux::catalog::Producer,
	pub(crate) consumer: moq_net::broadcast::Consumer,
	pub(crate) broadcast: moq_net::broadcast::Producer,
}

impl Live {
	/// One track named `name`, with `insert` registering its catalog rendition.
	pub(crate) fn new(name: &str, insert: impl FnOnce(&mut moq_mux::catalog::Producer, String)) -> Self {
		Self::on(moq_net::broadcast::Info::new().produce(), name, insert)
	}

	/// One track named `name` on `broadcast`, as [`Self::new`].
	pub(crate) fn on(
		mut broadcast: moq_net::broadcast::Producer,
		name: &str,
		insert: impl FnOnce(&mut moq_mux::catalog::Producer, String),
	) -> Self {
		let consumer = broadcast.consume();
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track(
				broadcast.unique_name(name),
				hang::container::track_info(::hang::catalog::PRIORITY.video),
			)
			.unwrap();
		insert(&mut catalog, track.name().to_string());
		let kind = if catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.contains_key(track.name())
		{
			moq_mux::container::Kind::Video
		} else {
			moq_mux::container::Kind::Audio
		};
		let format = moq_mux::catalog::hang::Wire::legacy(kind);
		Self {
			track: moq_mux::container::Producer::new(track, format),
			catalog,
			consumer,
			broadcast,
		}
	}

	/// Add another track named `name` to the same broadcast, with `insert`
	/// registering its catalog rendition. Used to build an A/V broadcast.
	pub(crate) fn add_track(
		&mut self,
		name: &str,
		insert: impl FnOnce(&mut moq_mux::catalog::Producer, String),
	) -> moq_mux::container::Producer<moq_mux::catalog::hang::Wire> {
		let name = self.broadcast.unique_name(name);
		let track = self
			.broadcast
			.create_track(name, hang::container::track_info(::hang::catalog::PRIORITY.audio))
			.unwrap();
		insert(&mut self.catalog, track.name().to_string());
		moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
		)
	}

	/// One Avc3-shape H.264 rendition (320x240 at 30 fps).
	pub(crate) fn avc3() -> Self {
		Self::new(".avc3", Self::insert_avc3)
	}

	pub(crate) fn insert_avc3(catalog: &mut moq_mux::catalog::Producer, name: String) {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		});
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(30.0);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	}

	/// One Legacy audio rendition.
	pub(crate) fn audio(mut config: AudioConfig) -> Self {
		config.container = Container::Legacy;
		Self::new(".audio", |catalog, name| {
			catalog.modify(None).unwrap().audio.renditions.insert(name, config);
		})
	}

	pub(crate) fn consumer(&self) -> moq_net::broadcast::Consumer {
		self.consumer.clone()
	}

	pub(crate) async fn source(&self) -> moq_mux::Source {
		super::announced(&self.consumer).await
	}

	pub(crate) async fn catalog_stream(&self) -> moq_mux::catalog::Consumer {
		self.source()
			.await
			.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.expect("catalog consumer")
	}
}

/// A [`Live::avc3`] broadcast read through an origin that counts its reads, as a gateway's does.
pub(crate) struct Metered {
	pub(crate) live: Live,
	pub(crate) registry: moq_net::stats::Registry,
	pub(crate) origin: moq_net::origin::Producer,
	pub(crate) _route: moq_net::origin::Route,
}

impl Metered {
	pub(crate) fn avc3() -> Self {
		let origin = super::produce_origin();
		let route = origin.route("live", Default::default()).unwrap();
		let live = Live::on(route.broadcast().clone(), ".avc3", Live::insert_avc3);
		Self {
			live,
			registry: moq_net::stats::Registry::new(moq_net::stats::Config::new()),
			origin,
			_route: route,
		}
	}

	/// A source whose reads count toward the registry.
	pub(crate) async fn source(&self) -> moq_mux::Source {
		let session = (self.registry)
			.tier(moq_net::stats::Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer")));
		let consumer = self.origin.consume().with_stats(session);
		let broadcast = consumer.request("live", None).await.expect("the broadcast resolves");
		moq_mux::Source::new(consumer, broadcast)
	}

	/// The payload bytes its reads counted, the catalog's included.
	pub(crate) fn billed(&self) -> u64 {
		(self.registry.snapshot().traffic().into_iter())
			.filter(|(_, role, _)| *role == moq_net::stats::Role::Publisher)
			.map(|(_, _, traffic)| traffic.bytes)
			.sum()
	}
}

/// A catalog broadcast `live` whose H.264 rendition [`Moving::RENDITION`] the catalog can
/// move between tracks: `a` and `b` in `live`, and `a` in the sibling broadcast `other`.
/// Every frame carries a mark byte, so an export shows which track it read ([`marks`]).
pub(crate) struct Moving {
	pub(crate) catalog: moq_mux::catalog::Producer,
	/// `live`'s track `a`, the one the rendition starts on.
	pub(crate) a: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
	/// `live`'s track `b`.
	pub(crate) b: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
	/// `other`'s track `a`.
	pub(crate) other: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
	pub(crate) origin: moq_net::origin::Producer,
	/// `live`'s and `other`'s routes, which keep them announced.
	pub(crate) routes: [moq_net::origin::Route; 2],
}

impl Moving {
	pub(crate) const RENDITION: &str = "main";

	/// A second SPS, a Main profile one, whose avcC differs from [`SPS`]'s.
	pub(crate) const MAIN_SPS: &[u8] = &[0x67, 0x4d, 0x40, 0x1f, 0xde, 0xad, 0xbe, 0xef];

	pub(crate) fn new() -> Self {
		let origin = super::produce_origin();
		let live = origin.route("live", Default::default()).unwrap();
		let other = origin.route("other", Default::default()).unwrap();
		let catalog =
			moq_mux::catalog::Producer::new(&mut live.broadcast().clone(), moq_mux::catalog::Config::default())
				.unwrap();
		let track = |broadcast: &mut moq_net::broadcast::Producer, name: &str| {
			let info = hang::container::track_info(::hang::catalog::PRIORITY.video);
			let track = broadcast.create_track(name, info).unwrap();
			let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
			moq_mux::container::Producer::new(track, wire)
		};
		let mut moving = Self {
			a: track(&mut live.broadcast().clone(), "a"),
			b: track(&mut live.broadcast().clone(), "b"),
			other: track(&mut other.broadcast().clone(), "a"),
			catalog,
			origin,
			routes: [live, other],
		};
		moving.point("a", None, SPS);
		moving
	}

	pub(crate) async fn source(&self) -> moq_mux::Source {
		super::resolved(&self.origin, "live").await
	}

	pub(crate) async fn catalog_stream(&self) -> moq_mux::catalog::Consumer {
		let source = self.source().await;
		source
			.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap()
	}

	/// `live` as a viewer reads it across a session, which the [`Link`] keeps up.
	pub(crate) async fn linked(&self) -> (Link, moq_mux::Source) {
		for route in &self.routes {
			route.announce().unwrap();
		}
		let viewer = origin();
		let link = Link::new(&self.origin, &viewer).await;
		(link, super::resolved(&viewer, "live").await)
	}

	/// Add an AAC rendition `audio` to `live`.
	pub(crate) fn add_audio(&mut self) -> moq_mux::container::Producer<moq_mux::catalog::hang::Wire> {
		let mut config = AudioConfig::new(::hang::catalog::AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		config.container = Container::Legacy;
		let mut catalog = self.catalog.modify(None).unwrap();
		catalog.audio.renditions.insert("audio".into(), config);
		let info = hang::container::track_info(::hang::catalog::PRIORITY.audio);
		let track = self.routes[0].broadcast().create_track("audio", info).unwrap();
		moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		)
	}

	/// A broadcast with audio whose video reorders two pictures deep, as only its SPS says, so an
	/// inferred clock holds each frame until later ones settle it.
	pub(crate) fn reordering() -> (Self, moq_mux::container::Producer<moq_mux::catalog::hang::Wire>) {
		use super::h264::{PPS, SPS_IPB};
		let mut moving = Self::new();
		let audio = moving.add_audio();
		let mut catalog = moving.catalog.modify(None).unwrap();
		let video = catalog.video.renditions.get_mut(Self::RENDITION).unwrap();
		let avcc = super::build_avcc(&[Bytes::from_static(SPS_IPB)], &[Bytes::from_static(PPS)]);
		video.description = Some(avcc.unwrap());
		video.reorder = None;
		drop(catalog);
		(moving, audio)
	}

	/// Everything `next` reads while [`Self::reordering`] sends both tracks from `start` ms on, in
	/// bursts of `burst` pictures: one keyframe, then ten pyramids of four, each written as it
	/// decodes with the audio of that time.
	pub(crate) async fn send_reordered(
		&mut self,
		audio: &mut moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
		(start, burst): (u64, u64),
		mut next: impl AsyncFnMut() -> Bytes,
	) -> Vec<u8> {
		const STEP: u64 = 40;
		let mut out = Vec::new();
		for index in 0..41u64 {
			let presented = match index {
				0 => 0,
				_ => (index - 1) / 4 * 4 + [4, 2, 1, 3][(index - 1) as usize % 4],
			};
			let mut frame = marked_frame(index, 0xb1);
			frame.keyframe = index == 0;
			frame.timestamp = moq_net::Timestamp::from_millis(start + presented * STEP).unwrap();
			self.a.write(frame).unwrap();
			// The clock decodes each picture two before the one its slot presents.
			if let Some(index) = index.checked_sub(2) {
				let at = (start + index * STEP) * 1000;
				audio.write(raw_frame(at, LateVideo::AUDIO, true)).unwrap();
			}
			if index % burst != 0 {
				continue;
			}
			// A burst comes long after a clock may hold the frames of the last one.
			let pause = match burst == 1 && index < 40 {
				true => std::time::Duration::from_millis(STEP),
				false => std::time::Duration::from_secs(5),
			};
			let until = kio::clock::now().saturating_add(pause);
			while let Ok(chunk) = kio::clock::timeout_at(until, next()).await {
				out.extend_from_slice(&chunk);
			}
		}
		out
	}

	/// Point the rendition at `track` in `broadcast` (`live` when `None`), described by `sps`.
	pub(crate) fn point(&mut self, track: &str, broadcast: Option<&str>, sps: &'static [u8]) {
		let config = Self::config(track, broadcast, sps);
		let mut catalog = self.catalog.modify(None).unwrap();
		catalog.video.renditions.insert(Self::RENDITION.to_string(), config);
	}

	/// The rendition's catalog entry reading `track` in `broadcast`, described by `sps`.
	pub(crate) fn config(track: &str, broadcast: Option<&str>, sps: &'static [u8]) -> VideoConfig {
		let mut config = VideoConfig::new(H264 {
			profile: sps[1],
			constraints: sps[2],
			level: sps[3],
			in_band: false,
		});
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(30.0);
		// Its pictures present in decode order, which the SPS leaves undeclared.
		config.reorder = Some(0);
		config.container = Container::Legacy;
		config.description = Some(super::build_avcc(&[Bytes::from_static(sps)], &[Bytes::from_static(PPS)]).unwrap());
		config.track = Some(track.to_string());
		config.broadcast = broadcast.map(|rel| moq_net::path::Relative::new(rel).unwrap());
		config
	}
}

pub(crate) type Media = moq_mux::container::Finished<moq_mux::catalog::hang::Wire>;

/// Forty seconds of a broadcast, its audio here at once and its video held on its way: each comes
/// over a link of its own, and the video's accepts groups only as [`Link::admit`] allows. A video
/// group and an audio group open each second.
pub(crate) struct LateVideo {
	pub(crate) catalog: moq_mux::catalog::Producer,
	pub(crate) link: Link,
	pub(crate) source: moq_mux::Source,
	/// What keeps both broadcasts served.
	pub(crate) _held: (Link, [moq_net::origin::Route; 2], [Media; 2]),
}

impl LateVideo {
	pub(crate) const SECONDS: u64 = 40;

	/// The video frames of each second.
	pub(crate) const RATE: u64 = 30;

	/// The audio frames of each second, each carrying [`Self::AUDIO`].
	pub(crate) const AUDIO_RATE: u64 = 10;

	pub(crate) const AUDIO: &[u8] = b"audio";

	pub(crate) async fn new() -> Self {
		// The live path hands a recorder every group, however old.
		let info = |priority| hang::container::track_info(priority).with_max_age(None);
		let [live, other, viewer] = [origin(), origin(), origin()];
		let routes = [
			live.route("live", moq_net::origin::RouteOptions::hidden()).unwrap(),
			other.route("other", moq_net::origin::RouteOptions::hidden()).unwrap(),
		];
		let mut catalog =
			moq_mux::catalog::Producer::new(&mut routes[0].broadcast().clone(), moq_mux::catalog::Config::default())
				.unwrap();
		{
			let mut audio = AudioConfig::new(::hang::catalog::AAC { profile: 2 }, 44100, 2);
			audio.description = Some(Bytes::from_static(&[0x12, 0x10]));
			audio.container = Container::Legacy;
			let mut catalog = catalog.modify(None).unwrap();
			catalog.audio.renditions.insert("audio".to_string(), audio);
			let video = Moving::config("video", Some("other"), SPS);
			catalog.video.renditions.insert("video".to_string(), video);
		}
		let track = |route: &moq_net::origin::Route, name, priority, kind| {
			let track = route.broadcast().create_track(name, info(priority)).unwrap();
			moq_mux::container::Producer::new(track, moq_mux::catalog::hang::Wire::legacy(kind))
		};
		use moq_mux::container::Kind;
		let mut audio = track(&routes[0], "audio", ::hang::catalog::PRIORITY.audio, Kind::Audio);
		let mut video = track(&routes[1], "video", ::hang::catalog::PRIORITY.video, Kind::Video);
		for index in 0..Self::SECONDS * Self::RATE {
			video.write(marked_frame(index, 0xb1)).unwrap();
		}
		for index in 0..Self::SECONDS * Self::AUDIO_RATE {
			let frame = raw_frame(
				index * 1_000_000 / Self::AUDIO_RATE,
				Self::AUDIO,
				index.is_multiple_of(Self::AUDIO_RATE),
			);
			audio.write(frame).unwrap();
		}
		let finished = [audio.finish().unwrap(), video.finish().unwrap()];
		for route in &routes {
			route.announce().unwrap();
		}
		let audio_link = Link::new(&live, &viewer).await;
		// SETUP and the Announce Stream take the first two uni streams.
		let link = Link::held(&other, &viewer, 2).await;
		let source = super::resolved(&viewer, "live").await;
		Box::leak(Box::new([live, other, viewer]));
		Self {
			catalog,
			link,
			source,
			_held: (audio_link, routes, finished),
		}
	}

	pub(crate) fn source(&self) -> moq_mux::Source {
		self.source.clone()
	}

	pub(crate) async fn catalog_stream(&self) -> moq_mux::catalog::Consumer {
		self.source
			.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap()
	}
}

/// One 30 fps length-prefixed H.264 frame `index` frames in, a keyframe opening each second,
/// whose slice carries `mark`.
pub(crate) fn marked_frame(index: u64, mark: u8) -> moq_mux::container::Frame {
	let keyframe = index.is_multiple_of(30);
	let nal = [if keyframe { 0x65 } else { 0x41 }, 0x88, mark, mark, mark, mark, 0x80];
	let mut payload = BytesMut::new();
	payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
	payload.extend_from_slice(&nal);
	{
		let mut value = moq_mux::container::Frame::new(
			Timestamp::from_micros(index * 1_000_000 / 30).unwrap(),
			payload.freeze(),
		);
		value.keyframe = keyframe;
		value
	}
}

/// The mark of each [`marked_frame`] slice in `bytes`, in order.
pub(crate) fn marks(bytes: &[u8]) -> Vec<u8> {
	bytes
		.windows(6)
		.filter(|w| matches!(w[0], 0x65 | 0x41) && w[1] == 0x88 && w[2] != 0 && w[2..].iter().all(|b| *b == w[2]))
		.map(|w| w[2])
		.collect()
}

/// H.264 NALs used by [`video_frame`], exposed for tests that assert on them.
pub(crate) const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde, 0xad, 0xbe, 0xef];

pub(crate) const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

pub(crate) const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21, 0x00, 0x11, 0x22, 0x33];

pub(crate) const DELTA: &[u8] = &[0x41, 0x9a, 0x00, 0x01];

/// One Annex-B H.264 frame with no duration: SPS + PPS + IDR for a keyframe,
/// otherwise a single delta slice.
pub(crate) fn video_frame(timestamp_us: u64, keyframe: bool) -> moq_mux::container::Frame {
	sps_frame(SPS, timestamp_us, keyframe)
}

/// [`video_frame`] under another SPS, such as one that declares a reorder depth.
pub(crate) fn sps_frame(sps: &'static [u8], timestamp_us: u64, keyframe: bool) -> moq_mux::container::Frame {
	let nals: &[&[u8]] = if keyframe { &[sps, PPS, IDR] } else { &[DELTA] };
	let mut payload = BytesMut::new();
	for nal in nals {
		payload.extend_from_slice(&[0, 0, 0, 1]);
		payload.extend_from_slice(nal);
	}
	{
		let mut value = moq_mux::container::Frame::new(Timestamp::from_micros(timestamp_us).unwrap(), payload.freeze());
		value.keyframe = keyframe;
		value
	}
}

/// One frame with a fixed payload and no duration.
pub(crate) fn raw_frame(timestamp_us: u64, payload: &'static [u8], keyframe: bool) -> moq_mux::container::Frame {
	{
		let mut value = moq_mux::container::Frame::new(
			Timestamp::from_micros(timestamp_us).unwrap(),
			Bytes::from_static(payload),
		);
		value.keyframe = keyframe;
		value
	}
}

/// Every frame timestamp, in micros, that each media rendition in `catalog` published, by track.
///
/// Reads through each rendition's own container, so an fMP4 timestamp comes from the fragment's
/// `tfdt` rather than the wire header. The importer must have finished its tracks.
pub(crate) async fn published<E>(
	consumer: &moq_net::broadcast::Consumer,
	catalog: &::hang::catalog::Catalog<E>,
) -> std::collections::BTreeMap<String, Vec<u128>> {
	let mut containers = Vec::new();
	for (name, config) in &catalog.video.renditions {
		containers.push((name.clone(), moq_mux::catalog::hang::Wire::try_from(config).unwrap()));
	}
	for (name, config) in &catalog.audio.renditions {
		containers.push((name.clone(), moq_mux::catalog::hang::Wire::try_from(config).unwrap()));
	}

	let mut out = std::collections::BTreeMap::new();
	for (name, container) in containers {
		let replay = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(std::time::Duration::from_secs(3600)),
			},
		)]);
		let track = consumer.track(&name).unwrap().subscribe(replay).await.unwrap();
		let mut reader = moq_mux::container::Consumer::new(track, container);
		let mut timestamps = Vec::new();
		while let Some(frame) = kio::clock::timeout(
			std::time::Duration::from_secs(5),
			super::ReadFrame::read_frame(&mut reader),
		)
		.await
		.expect("the importer finished its tracks")
		.unwrap()
		{
			timestamps.push(frame.timestamp.as_micros().unwrap());
		}
		out.insert(name, timestamps);
	}
	out
}

/// The one offset every published timestamp moved by between two imports of the same media,
/// within a tick of rounding: one mapping for every track, so A/V sync and B-frame order survive
/// exactly.
pub(crate) fn common_offset(
	verbatim: &std::collections::BTreeMap<String, Vec<u128>>,
	live: &std::collections::BTreeMap<String, Vec<u128>>,
) -> i128 {
	assert_eq!(verbatim.keys().count(), live.keys().count(), "the same tracks publish");
	let mut offset = None;
	for (v, l) in verbatim.values().zip(live.values()) {
		assert_eq!(v.len(), l.len(), "the same frames publish");
		for (v, l) in v.iter().zip(l) {
			let delta = *l as i128 - *v as i128;
			let first = *offset.get_or_insert(delta);
			assert!(
				(delta - first).abs() <= 1_000,
				"every frame moves by one offset: {delta} vs {first}"
			);
		}
	}
	offset.expect("frames were published")
}

/// An origin, its driver spawned. It may be a middle hop, so it forwards what
/// it learned as well as its own.
pub(crate) fn origin() -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::default();
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	tokio::spawn(moq_net::clock::run(driver));
	producer
}

/// A worker claiming `job` behind a lite-07 session, answering each request with a job of its own
/// identity. Each job serves a catalog, a timed `video` track carrying one finished group whose
/// payload names the job (`job0`, `job1`, ...), and a legacy `audio` container track whose one
/// frame is at the job's number in milliseconds.
pub(crate) struct ColdWorker {
	pub(crate) origin: moq_net::origin::Producer,
	pub(crate) jobs: std::sync::Arc<std::sync::Mutex<Vec<ColdJob>>>,
	pub(crate) _handler: tokio::task::JoinHandle<()>,
}

/// What one job of a [`ColdWorker`] publishes, held while the worker runs.
pub(crate) struct ColdJob {
	pub(crate) _route: moq_net::origin::Route,
	pub(crate) _catalog: moq_mux::catalog::Producer,
	pub(crate) _video: moq_net::track::Producer,
	pub(crate) _audio: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
}

impl ColdWorker {
	pub(crate) fn new() -> Self {
		let origin = self::origin();
		let claim = origin.claim("job", moq_net::origin::RouteOptions::default()).unwrap();
		let jobs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let served = jobs.clone();
		let handler = tokio::spawn(async move {
			while let Some(request) = claim.requested().await {
				let number = served.lock().unwrap().len();
				let route = request.route(moq_net::origin::RouteOptions::hidden()).unwrap();
				let mut broadcast = route.broadcast().clone();
				let catalog =
					moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
				let video = broadcast
					.create_track(
						"video",
						moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
					)
					.unwrap();
				let frame = moq_net::frame::Frame::new(Timestamp::ZERO, format!("job{number}").into_bytes());
				video.append_group(frame).unwrap().finish().unwrap();
				let mut audio = moq_mux::container::Producer::new(
					broadcast
						.create_track("audio", hang::container::track_info(::hang::catalog::PRIORITY.audio))
						.unwrap(),
					moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
				);
				audio.write(raw_frame(number as u64 * 1000, b"x", true)).unwrap();
				route.announce().unwrap();
				served.lock().unwrap().push(ColdJob {
					_route: route,
					_catalog: catalog,
					_video: video,
					_audio: audio,
				});
			}
		});
		Self {
			origin,
			jobs,
			_handler: handler,
		}
	}

	/// How many jobs the worker started.
	pub(crate) fn served(&self) -> usize {
		self.jobs.lock().unwrap().len()
	}
}

/// A session over memory carrying `from`'s broadcasts into `to`, open while held.
pub(crate) struct Link {
	pub(crate) _sessions: (moq_net::Session, moq_net::Session),
	pub(crate) gate: Gate,
}

impl Link {
	/// Link `from` into `to`, which accepts every stream.
	pub(crate) async fn new(from: &moq_net::origin::Producer, to: &moq_net::origin::Producer) -> Self {
		Self::held(from, to, usize::MAX).await
	}

	/// Link `from` into `to`, which accepts only its first `uni` uni streams until
	/// [`open`](Self::open), as a network can deliver one group stream well ahead of the
	/// rest. SETUP and the Announce Stream take the first two.
	pub(crate) async fn held(from: &moq_net::origin::Producer, to: &moq_net::origin::Producer, uni: usize) -> Self {
		Self::protocol(from, to, uni, "moq-lite-07").await
	}

	/// Publisher and viewer protocols and whether the relay already holds the track.
	/// Two cold moq-transport hops lose the skips between sparse groups (#14397).
	pub(crate) const REPLAYS: [(&str, &str, bool); 5] = [
		("moq-lite-07", "moq-lite-07", false),
		("moq-lite-06", "moq-lite-06", false),
		("moq-lite-07", "moq-transport-22", false),
		("moq-transport-22", "moq-lite-07", false),
		("moq-transport-22", "moq-transport-22", true),
	];

	/// Read a broadcast through two memory sessions, optionally warming a track at the relay.
	pub(crate) async fn relayed(
		from: &moq_net::origin::Producer,
		upstream: &str,
		version: &str,
		warm: Option<&str>,
	) -> ([Self; 2], Option<moq_net::track::Ordered>, moq_mux::Source) {
		let (relay, to) = (origin(), origin());
		let publish = Self::protocol(from, &relay, usize::MAX, upstream).await;
		let cached = if let Some(name) = warm {
			use moq_net::track::{Range, Subscription};
			let remote = relay.consume().request("live", None).await.unwrap();
			let track = remote.track(name).unwrap();
			let mut reader = track
				.subscribe(Subscription::default().with_ranges([Range::ALL]))
				.await
				.unwrap()
				.ordered();
			while let Some(mut group) = reader.next_group().await.unwrap() {
				while group.read_frame().await.unwrap().is_some() {}
			}
			Some(reader)
		} else {
			None
		};
		let pull = Self::pull(&relay, &to, true, version).await;
		let consumer = to.consume();
		let remote = consumer.request("live", None).await.unwrap();
		([publish, pull], cached, moq_mux::Source::new(consumer, remote))
	}

	pub(crate) async fn protocol(
		from: &moq_net::origin::Producer,
		to: &moq_net::origin::Producer,
		uni: usize,
		version: &str,
	) -> Self {
		use moq_net::transport::memory;

		let version: moq_net::Version = version.parse().unwrap();
		let mut config = memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (client_transport, server_transport) = memory::pair(config);
		let gate = Gate(std::sync::Arc::new(std::sync::Mutex::new((
			uni,
			kio::WaiterList::new(),
		))));
		let server_transport = Gated {
			inner: server_transport,
			gate: gate.clone(),
			answers: true,
		};
		let client = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(from.consume());
		let server = moq_net::Server::new()
			.with_versions(version.into())
			.with_subscriber(to.clone());
		// Each driver runs as soon as its handshake resolves: the accept waits on the client's SETUP.
		let sessions = tokio::join!(
			async {
				let (session, driver) = client
					.connect(moq_net::clock::Instant::now(), client_transport)
					.await
					.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			},
			async {
				let (session, driver) = server
					.accept(moq_net::clock::Instant::now(), server_transport)
					.await
					.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			}
		);
		Self {
			_sessions: sessions,
			gate,
		}
	}

	/// A lazily discovering client session subscribing into `to` from a server publishing
	/// `from`. A server that never `answers` accepts no request stream, as a stalled peer.
	pub(crate) async fn lazy(from: &moq_net::origin::Producer, to: &moq_net::origin::Producer, answers: bool) -> Self {
		Self::pull(from, to, answers, "moq-lite-07").await
	}

	async fn pull(
		from: &moq_net::origin::Producer,
		to: &moq_net::origin::Producer,
		answers: bool,
		version: &str,
	) -> Self {
		use moq_net::transport::memory;

		let version: moq_net::Version = version.parse().unwrap();
		let mut config = memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (client_transport, server_transport) = memory::pair(config);
		let gate = Gate(std::sync::Arc::new(std::sync::Mutex::new((
			usize::MAX,
			kio::WaiterList::new(),
		))));
		let server_transport = Gated {
			inner: server_transport,
			gate: gate.clone(),
			answers,
		};
		let client = moq_net::Client::new()
			.with_versions(version.into())
			.with_subscriber(to.clone());
		let server = moq_net::Server::new()
			.with_versions(version.into())
			.with_publisher(from.consume());
		let sessions = tokio::join!(
			async {
				let (session, driver) = client
					.connect(moq_net::clock::Instant::now(), client_transport)
					.await
					.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			},
			async {
				let (session, driver) = server
					.accept(moq_net::clock::Instant::now(), server_transport)
					.await
					.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			}
		);
		Self {
			_sessions: sessions,
			gate,
		}
	}

	/// Accept `streams` more uni streams, the held ones first.
	pub(crate) fn admit(&self, streams: usize) {
		let mut gate = self.gate.0.lock().unwrap();
		gate.0 = gate.0.saturating_add(streams);
		gate.1.wake();
	}

	/// Accept every stream from now on, the held ones first.
	pub(crate) fn open(&self) {
		let mut gate = self.gate.0.lock().unwrap();
		gate.0 = usize::MAX;
		gate.1.wake();
	}
}

/// The uni streams a [`Gated`] session may still accept, and the accepts parked on it.
#[derive(Clone)]
pub(crate) struct Gate(pub(crate) std::sync::Arc<std::sync::Mutex<(usize, kio::WaiterList)>>);

/// A memory session that accepts uni streams only while its [`Gate`] allows.
#[derive(Clone)]
pub(crate) struct Gated {
	pub(crate) inner: moq_net::transport::memory::Session,
	pub(crate) gate: Gate,
	/// Whether it accepts the peer's request (bidi) streams at all.
	pub(crate) answers: bool,
}

impl moq_net::transport::poll::Session for Gated {
	type SendStream = <moq_net::transport::memory::Session as moq_net::transport::poll::Session>::SendStream;
	type RecvStream = <moq_net::transport::memory::Session as moq_net::transport::poll::Session>::RecvStream;
	type Error = <moq_net::transport::memory::Session as moq_net::transport::poll::Session>::Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> std::task::Poll<Result<Self::RecvStream, Self::Error>> {
		{
			let mut gate = self.gate.0.lock().unwrap();
			if gate.0 == 0 {
				waiter.register(&mut gate.1);
				return std::task::Poll::Pending;
			}
		}
		let accepted = std::task::ready!(self.inner.poll_accept_uni(waiter));
		let mut gate = self.gate.0.lock().unwrap();
		gate.0 = gate.0.saturating_sub(1);
		std::task::Poll::Ready(accepted)
	}

	fn poll_accept_bi(
		&self,
		waiter: &kio::Waiter,
	) -> std::task::Poll<Result<moq_net::transport::poll::BiStreams<Self>, Self::Error>> {
		if !self.answers {
			return std::task::Poll::Pending;
		}
		self.inner.poll_accept_bi(waiter)
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: moq_net::transport::poll::SendOptions<'_, moq_net::transport::poll::Ungrouped>,
	) -> std::task::Poll<Result<Self::SendStream, Self::Error>> {
		self.inner.poll_open_uni(waiter, options)
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: moq_net::transport::poll::SendOptions<'_, moq_net::transport::poll::Ungrouped>,
	) -> std::task::Poll<Result<moq_net::transport::poll::BiStreams<Self>, Self::Error>> {
		self.inner.poll_open_bi(waiter, options)
	}

	fn send_group(&self, priority: i64) -> Option<moq_net::transport::poll::Ungrouped> {
		self.inner.send_group(priority)
	}

	fn send_datagram(
		&self,
		mut payload: Bytes,
		options: moq_net::transport::poll::SendOptions<'_, moq_net::transport::poll::Ungrouped>,
	) -> Result<(), Self::Error> {
		self.inner.send_datagram_buf(&mut payload, options)
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> std::task::Poll<Result<Bytes, Self::Error>> {
		self.inner.poll_recv_datagram(waiter)
	}

	fn max_datagram_size(&self) -> usize {
		self.inner.max_datagram_size()
	}

	fn protocol(&self) -> Option<&str> {
		self.inner.protocol()
	}

	fn address(&self) -> moq_net::transport::Address {
		self.inner.address()
	}

	fn close(&self, code: u32, reason: &str) {
		self.inner.close(code, reason)
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> std::task::Poll<Self::Error> {
		self.inner.poll_closed(waiter)
	}

	fn metrics(&self) -> impl moq_net::transport::Metrics {
		self.inner.metrics()
	}
}

/// Records whether it was woken since last asked.
#[derive(Default)]
pub(crate) struct Woken(pub(crate) std::sync::atomic::AtomicBool);

impl Woken {
	pub(crate) fn take(&self) -> bool {
		self.0.swap(false, std::sync::atomic::Ordering::SeqCst)
	}
}

impl std::task::Wake for Woken {
	fn wake(self: std::sync::Arc<Self>) {
		self.0.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

/// A live join `delay` behind the live edge, also skipping ahead once it lags by more.
pub(crate) fn live(delay: std::time::Duration) -> moq_net::track::Subscription {
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(moq_net::track::Start::Live {
		min: None,
		max: Some(delay),
	})])
}

/// [`live`], oldest first, as the tests read them back.
pub(crate) fn within(max: std::time::Duration) -> moq_net::track::Subscription {
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(moq_net::track::Start::Live {
		min: None,
		max: Some(max),
	})
	.with_order(moq_net::track::Order::Ascending)])
}

/// A group a test writes, created on its track by its first frame and keyed by that frame's
/// timestamp: appended with [`Self::new`], or out of order through a fill handler with
/// [`Self::creating`].
pub(crate) struct Lazy {
	pub(crate) track: moq_net::track::Producer,
	pub(crate) group: Option<moq_net::group::Producer>,
	pub(crate) requests: Option<moq_net::track::Requests>,
}

impl Lazy {
	/// A group that `append_group` makes on `track` with its first frame, skipping every start it passes.
	pub(crate) fn new(track: &moq_net::track::Producer) -> Self {
		Self {
			track: track.clone(),
			group: None,
			requests: None,
		}
	}

	/// A group that `requests` creates on `track` with its first frame, at any start, leaving the
	/// starts around it owed while a fill handler lives.
	pub(crate) fn creating(track: &moq_net::track::Producer, requests: &moq_net::track::Requests) -> Self {
		Self {
			requests: Some(requests.clone()),
			..Self::new(track)
		}
	}

	/// The group `group`, whose first frame landed on `track` some other way.
	pub(crate) fn landed(track: &moq_net::track::Producer, group: moq_net::group::Producer) -> Self {
		Self {
			group: Some(group),
			..Self::new(track)
		}
	}

	/// The group, once its first frame created it.
	pub(crate) fn into_inner(self) -> moq_net::group::Producer {
		self.group.expect("a group is created by its first frame")
	}

	pub(crate) fn finish(self) -> moq_net::Result<moq_net::group::Finished> {
		self.into_inner().finish()
	}

	pub(crate) fn finish_at(self, end: u64) -> moq_net::Result<moq_net::group::Finished> {
		self.into_inner().finish_at(end)
	}

	pub(crate) fn abort(self) {
		self.into_inner().abort()
	}
}

impl std::ops::Deref for Lazy {
	type Target = moq_net::group::Producer;

	fn deref(&self) -> &Self::Target {
		self.group.as_ref().expect("a group is created by its first frame")
	}
}

impl std::ops::DerefMut for Lazy {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.group.as_mut().expect("a group is created by its first frame")
	}
}

/// A broadcast whose catalog changes at chosen media times, to export from the start. Its frames each
/// end in a mark byte, so an export shows which track each came from: video at 10 fps with a keyframe
/// each second, audio in 20 ms packets grouped by 100 ms.
pub(crate) struct Recording {
	pub(crate) catalog: moq_mux::catalog::Producer,
	pub(crate) origin: moq_net::origin::Producer,
	pub(crate) route: moq_net::origin::Route,
	/// Where exports read from, once [relayed](Self::relay), and the sessions feeding it.
	pub(crate) relayed: Option<(moq_net::origin::Producer, [moq_net::Session; 2])>,
}

pub(crate) type Track = moq_mux::container::Producer<moq_mux::catalog::hang::Wire>;

impl Recording {
	pub(crate) fn new() -> Self {
		let origin = super::produce_origin();
		let route = origin.route("live", Default::default()).unwrap();
		let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		Self {
			catalog,
			origin,
			route,
			relayed: None,
		}
	}

	/// Have exports read a copy received over a moq-lite-07 session, as from a relay.
	pub(crate) async fn relay(&mut self) {
		let version: moq_net::Version = "moq-lite-07".parse().unwrap();
		let viewer = super::produce_origin();
		let mut transport = moq_net::transport::memory::Config::default();
		transport.protocol = Some(version.alpn().to_string());
		let (near, far) = moq_net::transport::memory::pair(transport);
		let client = moq_net::Client::new()
			.with_versions(version.into())
			.with_subscriber(viewer.clone());
		let server = moq_net::Server::new()
			.with_versions(version.into())
			.with_publisher(self.origin.consume());
		self.route.announce().unwrap();
		let now = kio::clock::now();
		// Each side's driver runs at once, since the other side's handshake waits on it.
		let (client, server) = tokio::join!(
			async {
				let (session, driver) = client.connect(now, near).await.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			},
			async {
				let (session, driver) = server.accept(now, far).await.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			}
		);
		self.relayed = Some((viewer, [client, server]));
	}

	/// Publish the catalog `edit` leaves, from `ms` on.
	pub(crate) fn at(&mut self, ms: u64, edit: impl FnOnce(&mut hang::Catalog)) {
		self.catalog.mutate(edit, Self::ms(ms)).unwrap();
	}

	pub(crate) fn ms(ms: u64) -> Timestamp {
		Timestamp::from_millis(ms).unwrap()
	}

	pub(crate) fn track(&self, name: &str, kind: moq_mux::container::Kind, priority: i8) -> Track {
		let track = (self.route.broadcast())
			.create_track(name, hang::container::track_info(priority))
			.unwrap();
		Track::new(track, moq_mux::catalog::hang::Wire::legacy(kind))
	}

	pub(crate) fn video(&self, name: &str) -> Track {
		self.track(name, moq_mux::container::Kind::Video, ::hang::catalog::PRIORITY.video)
	}

	pub(crate) fn audio(&self, name: &str) -> Track {
		self.track(name, moq_mux::container::Kind::Audio, ::hang::catalog::PRIORITY.audio)
	}

	/// Write video frames `ms` to `track`.
	pub(crate) fn film(track: &mut Track, ms: std::ops::Range<u64>, mark: u8) {
		for at in ms.step_by(100) {
			let keyframe = at.is_multiple_of(1_000);
			let nal = [if keyframe { 0x65 } else { 0x41 }, 0x88, mark, mark, mark, mark];
			let mut payload = BytesMut::new();
			payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
			payload.extend_from_slice(&nal);
			let frame = moq_mux::container::Frame::new(Self::ms(at), payload.freeze()).with_keyframe(keyframe);
			track.write(frame).unwrap();
		}
	}

	/// Write audio packets `ms` to `track`.
	pub(crate) fn speak(track: &mut Track, ms: std::ops::Range<u64>, mark: u8) {
		for at in ms.step_by(20) {
			// The first byte is an Opus TOC: one 20 ms frame.
			let frame = moq_mux::container::Frame::new(Self::ms(at), Bytes::copy_from_slice(&[0x08, mark, mark]))
				.with_keyframe(at.is_multiple_of(100));
			if at.is_multiple_of(100) && !track.needs_keyframe() {
				track.cut(Some(Self::ms(at))).unwrap();
			}
			track.write(frame).unwrap();
		}
	}

	/// The entry of a video rendition reading `track`, described by `sps`.
	pub(crate) fn video_config(track: &str, sps: &'static [u8]) -> VideoConfig {
		let mut config = Moving::config(track, None, sps);
		config.framerate = Some(10.0);
		config
	}

	/// The entry of an audio rendition reading `track`.
	pub(crate) fn audio_config(track: &str) -> AudioConfig {
		let mut config = AudioConfig::new(::hang::catalog::AudioCodec::Opus, 48_000, 2);
		config.container = Container::Legacy;
		config.track = Some(track.to_string());
		config
	}

	pub(crate) async fn source(&self) -> moq_mux::Source {
		let origin = self.relayed.as_ref().map_or(&self.origin, |(viewer, _)| viewer);
		super::resolved(origin, "live").await
	}

	pub(crate) async fn history(&self) -> moq_mux::catalog::Consumer {
		(self.source().await)
			.catalog_history::<()>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap()
	}
}

/// Consecutive samples of one mark, as `(mark, first, end)` in milliseconds.
pub(crate) fn runs(samples: impl IntoIterator<Item = (u8, u64, u64)>) -> Vec<(u8, u64, u64)> {
	let mut runs: Vec<(u8, u64, u64)> = Vec::new();
	for (mark, start, end) in samples {
		match runs.last_mut() {
			Some(last) if last.0 == mark && last.2 == start => last.2 = end,
			_ => runs.push((mark, start, end)),
		}
	}
	runs
}

/// When each catalog snapshot `broadcast` published takes effect, in milliseconds, and how many
/// renditions it lists.
pub(crate) async fn snapshots(broadcast: &moq_net::broadcast::Consumer) -> Vec<(u64, usize)> {
	use moq_mux::catalog::Stream;
	let mut catalog = moq_mux::catalog::Consumer::<()>::history(broadcast, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut snapshots = Vec::new();
	while let std::task::Poll::Ready(next) = catalog.poll_next(&kio::Waiter::noop()) {
		let Some(next) = next.unwrap() else { break };
		let listed = next.value.video.renditions.len() + next.value.audio.renditions.len();
		snapshots.push((next.at.as_millis().unwrap() as u64, listed));
	}
	snapshots
}

/// The samples an fMP4 export of `broadcast` from the start writes for each track, by track id.
pub(crate) async fn exported(broadcast: &moq_net::broadcast::Consumer) -> Vec<usize> {
	let source = super::announced(broadcast).await;
	let catalog = source
		.catalog_history::<()>(moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut export = moq_mux::container::fmp4::Export::new(source, catalog)
		.with_delay(moq_mux::container::Delay::default().with_max(None));
	let mut tracks = std::collections::BTreeMap::new();
	while let Ok(next) = kio::clock::timeout(std::time::Duration::from_millis(1), export.next_chunk()).await {
		let Some(chunk) = next.unwrap() else { break };
		let Some(fragment) = chunk.fragment() else { continue };
		let traf = super::first_traf(&fragment.data);
		*tracks.entry(traf.tfhd.track_id).or_default() +=
			traf.trun.iter().map(|trun| trun.samples.len()).sum::<usize>();
	}
	tracks.into_values().collect()
}
