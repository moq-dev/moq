mod live;

use super::*;
use hang::catalog::{AudioConfig, H264, VideoCodec, VideoConfig};
use moq_net::path::Relative;

/// Build an origin producer, spawning its driver on the ambient runtime.
fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	if tokio::runtime::Handle::try_current().is_ok() {
		tokio::spawn(moq_net::clock::run(driver));
	} else {
		// A sync test: nothing polls the driver, and dropping it would tear
		// the origin down, so leak it and rely on the synchronous half.
		std::mem::forget(driver);
	}
	producer
}

/// The source of a catalog, at `a/pub`, whose references may not climb past the root.
fn source() -> moq_mux::Source {
	let origin = produce_origin();
	let route = (origin.route("a/pub", moq_net::origin::RouteOptions::hidden())).unwrap();
	moq_mux::Source::new(origin.consume(), route.broadcast().consume())
}

fn h264(level: u8) -> VideoConfig {
	VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0,
		level,
		in_band: false,
	})
}

fn opus(bitrate: u64) -> AudioConfig {
	let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	config.bitrate = Some(bitrate);
	config
}

fn format(codec: Codec, pt: u8) -> Format {
	Format {
		codec,
		pt: Pt::new_with_value(pt),
		clock_rate: match codec.is_audio() {
			true => Frequency::FORTY_EIGHT_KHZ,
			false => Frequency::NINETY_KHZ,
		},
	}
}

#[test]
fn catalog_codecs_ignores_codecs_available_only_via_escaping_references() {
	let mut catalog = Catalog::default();
	let mut escaped_audio = opus(32_000);
	escaped_audio.broadcast = Some(Relative::new("../../source").unwrap());
	catalog.audio.renditions.insert("opus".to_string(), escaped_audio);
	for (name, mut config, broadcast) in [
		("h264", h264(0x1e), "../../source"),
		("vp8", VideoConfig::new(VideoCodec::VP8), "./source"),
	] {
		config.broadcast = Some(Relative::new(broadcast).unwrap());
		catalog.video.renditions.insert(name.to_string(), config);
	}

	let egress = EgressState {
		timelines: watch::Sender::new(HashMap::new()),
		source: source(),
		catalog: watch::channel(catalog).1,
		writes_tx: None,
	};

	assert_eq!(egress.catalog_codecs(), vec![Codec::Vp8]);
}

/// A line serves the best enabled rendition the peer negotiated and the source can reach, in that
/// codec's payload type, whatever the renditions are named and whichever codec the peer offers first.
#[test]
fn picks_the_best_rendition_the_peer_takes() {
	let source = source();

	// Name order would pick the lowest H.264 rendition.
	let mut ladder = Catalog::default();
	for (name, height) in [("a", 360), ("b", 1080), ("c", 720)] {
		let mut config = h264(0x1e);
		(config.coded_width, config.coded_height) = (Some(height * 16 / 9), Some(height));
		ladder.video.renditions.insert(name.to_string(), config);
	}
	let vp8 = VideoConfig::new(VideoCodec::VP8);
	ladder.video.renditions.insert("d".to_string(), vp8);

	// An H.265 source beside its own H.264 compatibility transcode, which has the higher bitrate.
	let mut transcode = Catalog::default();
	let h265 = VideoConfig::new("hvc1.1.6.L93.B0".parse::<VideoCodec>().unwrap());
	for (name, mut config, bitrate, preference) in
		[("source", h265, 2_000_000, 0), ("fallback", h264(0x1f), 4_000_000, -1)]
	{
		(config.coded_width, config.coded_height) = (Some(1280), Some(720));
		(config.bitrate, config.preference) = (Some(bitrate), preference);
		transcode.video.renditions.insert(name.to_string(), config);
	}

	// Name order would pick the weakest Opus. The louder AAC is not Opus, and the loudest Opus is
	// out of the source's reach.
	let mut audio = Catalog::default();
	let mut aac = AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
	aac.bitrate = Some(256_000);
	let mut escaped = opus(512_000);
	escaped.broadcast = Some(Relative::new("../../source").unwrap());
	for (name, config) in [("a", opus(32_000)), ("b", aac), ("c", opus(128_000)), ("d", escaped)] {
		audio.audio.renditions.insert(name.to_string(), config);
	}

	let (h264, h265) = (format(Codec::H264, 102), format(Codec::H265, 49));
	let (vp8, av1, opus) = (format(Codec::Vp8, 96), format(Codec::Av1, 45), format(Codec::Opus, 111));
	let cases = [
		(&ladder, "", &[h264][..], Some(("b", 102))),
		(&ladder, "", &[vp8], Some(("d", 96))),
		(&ladder, "", &[av1], None),
		(&ladder, "b", &[h264], Some(("c", 102))),
		(&ladder, "d", &[vp8], None),
		(&transcode, "", &[h264, h265], Some(("source", 49))),
		(&transcode, "", &[h264], Some(("fallback", 102))),
		(&audio, "", &[opus], Some(("c", 111))),
		(&audio, "c", &[opus], Some(("a", 111))),
	];
	for (n, (catalog, disabled, formats, expected)) in cases.into_iter().enumerate() {
		let mut catalog = catalog.clone();
		if let Some(config) = catalog.video.renditions.get_mut(disabled) {
			config.enabled = false;
		}
		if let Some(config) = catalog.audio.renditions.get_mut(disabled) {
			config.enabled = false;
		}
		let candidates = candidates(&source, &catalog, formats);
		let picked = candidates.first().map(|best| (best.rendition.name(), *best.format.pt));
		assert_eq!(picked, expected, "case {n}");
	}
}

type Media = moq_mux::container::Producer<moq_mux::catalog::hang::Wire>;

/// A video line for the broadcast `live`.
struct Line {
	origin: moq_net::origin::Producer,
	live: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer,
	registry: moq_net::stats::Registry,
	egress: EgressState,
	writes: Writes,
}

impl Line {
	/// A line negotiating `formats` for `renditions`, and the track of each.
	async fn new<const N: usize>(
		renditions: [(&'static str, VideoConfig); N],
		formats: Vec<Format>,
	) -> (Self, [Media; N]) {
		let origin = produce_origin();
		let live = origin.route("live", Default::default()).unwrap();
		let mut catalog = moq_mux::catalog::Producer::new(&mut live.broadcast().clone(), Default::default()).unwrap();
		let tracks = renditions.map(|(name, mut config)| {
			let media = media(&live, true, config.track.as_deref().unwrap_or(name));
			config.container = hang::catalog::Container::Legacy;
			let mut catalog = catalog.modify(None).unwrap();
			catalog.video.renditions.insert(name.to_string(), config);
			media
		});

		let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
		let session = (registry.tier(moq_net::stats::Tier::default()))
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer")));
		let consumer = origin.consume().with_stats(session);
		let resolved = consumer.request("live", None).await.unwrap();
		let egress = (EgressSource::new(moq_mux::Source::new(consumer, resolved)).await).unwrap();
		let (mut egress, writes, _catalog_end) = egress.into_parts();
		egress.on_track(Mid::from("0"), formats).unwrap();
		let line = Self {
			origin,
			live,
			catalog,
			registry,
			egress,
			writes,
		};
		(line, tracks)
	}

	/// A line that played the first frame of a `high` VP8 rendition, or of a `low` one while
	/// `high` is disabled.
	async fn pair(enabled: bool) -> (Self, Media, Media) {
		let mut top = vp8(1080);
		top.enabled = enabled;
		let renditions = [("high", top), ("low", vp8(360))];
		let (mut line, [mut high, mut low]) = Self::new(renditions, vec![format(Codec::Vp8, 96)]).await;
		high.write(frame(0, b"high-0", true)).unwrap();
		low.write(frame(0, b"low-0", true)).unwrap();
		line.plays(if enabled { b"high-0" } else { b"low-0" }).await;
		(line, high, low)
	}

	/// Enable or disable `name`, which writes nothing by itself.
	async fn enable(&mut self, name: &str, enabled: bool) {
		self.set_enabled(name, enabled);
		self.idle().await;
	}

	fn set_enabled(&mut self, name: &str, enabled: bool) {
		let mut catalog = self.catalog.modify(None).unwrap();
		catalog.video.renditions.get_mut(name).unwrap().enabled = enabled;
	}

	/// Require `payload` next.
	async fn plays(&mut self, payload: &'static [u8]) {
		assert_eq!(written(&mut self.writes).await, payload);
	}

	async fn idle(&mut self) {
		idle(&mut self.writes).await;
	}

	/// The payload bytes counted so far.
	fn billed(&self) -> u64 {
		(self.registry.snapshot().traffic().into_iter())
			.map(|(_, _, traffic)| traffic.bytes)
			.sum()
	}
}

/// A VP8 rendition of `height` lines.
fn vp8(height: u32) -> VideoConfig {
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.coded_width = Some(height * 16 / 9);
	config.coded_height = Some(height);
	config
}

fn frame(millis: u64, payload: &'static [u8], keyframe: bool) -> moq_mux::container::Frame {
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_millis(millis).unwrap(),
		Bytes::from_static(payload),
	)
	.with_keyframe(keyframe)
}

/// The next write, required without another frame arriving, counted as an uncapped session
/// counts what str0m takes.
async fn next_write(writes: &mut Writes) -> WriteRequest {
	let request = kio::clock::timeout(Duration::from_millis(10), writes.recv(true))
		.await
		.expect("a frame is written")
		.expect("the pump is alive");
	let (bill, bytes) = &request.charge;
	bill.deliver(*bytes);
	request
}

async fn written(writes: &mut Writes) -> Bytes {
	next_write(writes).await.payload
}

/// Nothing is written without another frame arriving.
async fn idle(writes: &mut Writes) {
	let next = kio::clock::timeout(Duration::from_millis(10), writes.recv(true)).await;
	assert!(
		next.is_err(),
		"unexpected write: {:?}",
		next.map(|w| w.map(|w| w.payload))
	);
}

/// A media line follows the catalog for the session's life: a disabled rendition hands
/// the line to its enabled sibling, nothing enabled serves nothing, and a re-enabled top
/// rendition wins the line back at its first keyframe past the playhead, never replaying
/// the stale group a new subscription starts on.
#[tokio::test(start_paused = true)]
async fn a_media_line_follows_the_catalog() {
	let (mut line, mut high, mut low) = Line::pair(true).await;

	// The top rendition is disabled: the line moves to the low one at its next keyframe.
	line.enable("high", false).await;
	low.write(frame(100, b"low-1", true)).unwrap();
	line.plays(b"low-1").await;
	low.write(frame(133, b"low-2", false)).unwrap();
	line.plays(b"low-2").await;

	// Nothing enabled serves nothing, even when a disabled rendition still sends.
	line.enable("low", false).await;
	low.write(frame(166, b"low-3", false)).unwrap();
	line.idle().await;

	// The top rendition re-enables. Its stale group is skipped, and the line takes it
	// back at its first fresh keyframe.
	line.enable("high", true).await;
	high.write(frame(200, b"high-1", true)).unwrap();
	line.plays(b"high-1").await;
}

/// A rendition the catalog moves to another track, in its broadcast or a sibling one, keeps
/// its media line: the line switches to the new track at its first keyframe past the
/// playhead and serves nothing more of the track it left, even while that one still sends.
#[tokio::test(start_paused = true)]
async fn a_moved_rendition_follows_its_new_track() {
	let at = |track: &str, broadcast: Option<&str>| {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.container = hang::catalog::Container::Legacy;
		config.track = Some(track.to_string());
		config.broadcast = broadcast.map(|rel| Relative::new(rel).unwrap());
		config
	};
	let (mut line, [mut a]) = Line::new([("main", at("a", None))], vec![format(Codec::Vp8, 96)]).await;
	let mut b = media(&line.live, true, "b");
	let other = line.origin.route("other", Default::default()).unwrap();
	let mut sibling = media(&other, true, "a");
	let point = |line: &mut Line, config| {
		let mut catalog = line.catalog.modify(None).unwrap();
		catalog.video.renditions.insert("main".to_string(), config);
	};

	a.write(frame(0, b"a-0", true)).unwrap();
	line.plays(b"a-0").await;

	// Moved within the broadcast: the old track is paced to the new one until its keyframe.
	point(&mut line, at("b", None));
	line.idle().await;
	a.write(frame(33, b"a-1", false)).unwrap();
	line.idle().await;
	b.write(frame(66, b"b-2", true)).unwrap();
	line.plays(b"a-1").await;
	line.plays(b"b-2").await;
	a.write(frame(100, b"a-3", false)).unwrap();
	line.idle().await;

	// Moved to a sibling broadcast.
	point(&mut line, at("a", Some("other")));
	line.idle().await;
	sibling.write(frame(100, b"sibling-3", true)).unwrap();
	line.plays(b"sibling-3").await;
	a.write(frame(133, b"a-4", false)).unwrap();
	b.write(frame(133, b"b-4", false)).unwrap();
	line.idle().await;
	sibling.write(frame(133, b"sibling-4", false)).unwrap();
	line.plays(b"sibling-4").await;
}

/// A line that negotiated both codecs serves the preferred rendition in its payload type,
/// and switches payload type when it falls back.
#[tokio::test(start_paused = true)]
async fn a_fallback_switches_the_payload_type() {
	let preferred = VideoConfig::new("vp09.00.10.08".parse::<VideoCodec>().unwrap());
	let mut fallback = VideoConfig::new(VideoCodec::VP8);
	fallback.preference = -1;
	let renditions = [("source", preferred), ("fallback", fallback)];
	let formats = vec![format(Codec::Vp8, 96), format(Codec::Vp9, 98)];
	let (mut line, [mut preferred, mut fallback]) = Line::new(renditions, formats).await;

	preferred.write(frame(0, b"vp9-0", true)).unwrap();
	fallback.write(frame(0, b"vp8-0", true)).unwrap();
	let write = next_write(&mut line.writes).await;
	assert_eq!((write.payload.as_ref(), *write.pt), (&b"vp9-0"[..], 98));

	line.enable("source", false).await;
	fallback.write(frame(100, b"vp8-1", true)).unwrap();
	let write = next_write(&mut line.writes).await;
	assert_eq!((write.payload.as_ref(), *write.pt), (&b"vp8-1"[..], 96));
}

/// A switch wins a keyframe time it shares with the current rendition, even when the
/// current one keeps sending and delivers that time first. What it drops counts nothing.
#[tokio::test(start_paused = true)]
async fn a_switch_takes_a_shared_keyframe() {
	let (mut line, mut high, mut low) = Line::pair(false).await;
	line.enable("high", true).await;

	// The current rendition is paced to the new one while the switch is pending.
	low.write(frame(33, b"low-1", false)).unwrap();
	line.idle().await;
	high.write(frame(33, b"high-1", false)).unwrap();
	line.plays(b"low-1").await;

	// Both rungs open a group at 66 and the low one arrives first: the high one still wins,
	// and the low one's frame, read and dropped, counts nothing.
	let before = line.billed();
	low.write(frame(66, b"low-2", true)).unwrap();
	line.idle().await;
	high.write(frame(66, b"high-2", true)).unwrap();
	line.plays(b"high-2").await;
	assert_eq!(line.billed() - before, b"high-2".len() as u64);
	low.write(frame(100, b"low-3", false)).unwrap();
	high.write(frame(100, b"high-3", false)).unwrap();
	line.plays(b"high-3").await;
	line.idle().await;
}

/// A switch to a rendition whose frames arrive several frames behind the current one's
/// still takes over at its first keyframe.
#[tokio::test(start_paused = true)]
async fn a_switch_waits_for_a_lagging_rendition() {
	let (mut line, mut high, mut low) = Line::pair(false).await;
	line.enable("high", true).await;

	// The low rendition runs three frames ahead, through the next keyframe.
	low.write(frame(33, b"low-1", false)).unwrap();
	low.write(frame(66, b"low-2", false)).unwrap();
	low.write(frame(100, b"low-3", true)).unwrap();
	low.write(frame(133, b"low-4", false)).unwrap();
	line.idle().await;

	// Each low frame plays once the high rendition reaches its time.
	high.write(frame(33, b"high-1", false)).unwrap();
	line.plays(b"low-1").await;
	line.idle().await;
	high.write(frame(66, b"high-2", false)).unwrap();
	line.plays(b"low-2").await;
	line.idle().await;

	// The high rendition's keyframe is still past the playhead, so it takes over.
	high.write(frame(100, b"high-3", true)).unwrap();
	line.plays(b"high-3").await;
	high.write(frame(133, b"high-4", false)).unwrap();
	line.plays(b"high-4").await;
	low.write(frame(166, b"low-5", false)).unwrap();
	line.idle().await;
}

/// A switch to a rendition that stalls holds the line back by at most
/// [`MAX_SWITCH_LAG_US`] rather than freezing it.
#[tokio::test(start_paused = true)]
async fn a_stalled_switch_bounds_the_lag() {
	let (mut line, _high, mut low) = Line::pair(false).await;

	// The high rendition never sends again.
	line.enable("high", true).await;
	low.write(frame(100, b"low-1", false)).unwrap();
	low.write(frame(600, b"low-2", false)).unwrap();
	line.idle().await;

	// Past the bound, the oldest held frame plays, one per frame the low rendition sends.
	low.write(frame(700, b"low-3", false)).unwrap();
	line.plays(b"low-1").await;
	line.idle().await;
	low.write(frame(1200, b"low-4", false)).unwrap();
	line.plays(b"low-2").await;
	line.idle().await;

	// Abandoning the switch plays everything held.
	line.set_enabled("high", false);
	line.plays(b"low-3").await;
	line.plays(b"low-4").await;
	line.idle().await;
}

/// A frame held for a pending switch is dropped once nothing is enabled, so it neither
/// plays nor moves the playhead.
#[tokio::test(start_paused = true)]
async fn nothing_enabled_drops_a_held_frame() {
	let (mut line, mut high, mut low) = Line::pair(false).await;

	// A switch is pending, so the low rendition's next frame is held.
	line.enable("high", true).await;
	low.write(frame(33, b"low-1", true)).unwrap();
	line.idle().await;

	for config in line.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.enabled = false;
	}
	line.idle().await;

	// The held time was never played, so a rendition re-enabling can open there.
	line.enable("high", true).await;
	high.write(frame(33, b"high-1", true)).unwrap();
	line.plays(b"high-1").await;
}

/// A better rendition whose subscription never resolves doesn't stall the line, nor
/// stop it following the catalog.
#[tokio::test(start_paused = true)]
async fn a_pending_subscription_keeps_the_line_serving() {
	let (mut line, [mut low]) = Line::new([("low", vp8(360))], vec![format(Codec::Vp8, 96)]).await;
	low.write(frame(0, b"low-0", true)).unwrap();
	line.plays(b"low-0").await;

	// The better rendition lives in a broadcast whose request is never answered.
	let _handler = line.origin.claim("missing", Default::default()).unwrap();
	let mut config = vp8(1080);
	config.container = hang::catalog::Container::Legacy;
	config.broadcast = Some(Relative::new("./missing").unwrap());
	(line.catalog.modify(None).unwrap().video.renditions).insert("high".to_string(), config);
	line.idle().await;
	low.write(frame(33, b"low-1", false)).unwrap();
	line.plays(b"low-1").await;

	line.enable("high", false).await;
	low.write(frame(66, b"low-2", false)).unwrap();
	line.plays(b"low-2").await;
}

/// A line whose rendition references a broadcast nothing announces ends with the catalog, so it
/// never holds the peer's session open, but waits for the broadcast until then.
#[tokio::test(start_paused = true)]
async fn an_unannounced_reference_ends_with_the_catalog() {
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.broadcast = Some(Relative::new("source").unwrap());
	let (mut line, _tracks) = Line::new([("remote", config)], vec![format(Codec::Vp8, 96)]).await;
	line.idle().await;

	line.catalog.finish().unwrap();
	line.egress.end();
	let end = kio::clock::timeout(Duration::from_secs(1), line.writes.recv(true))
		.await
		.expect("the line outlived its catalog");
	assert!(end.is_none());
}

/// An idle line ends with its session rather than holding its subscription.
#[tokio::test(start_paused = true)]
async fn a_closed_session_ends_an_idle_line() {
	let (mut line, [mut low]) = Line::new([("low", vp8(360))], vec![format(Codec::Vp8, 96)]).await;
	low.write(frame(0, b"low-0", true)).unwrap();
	line.plays(b"low-0").await;

	drop(line.writes);
	let mut demand = low.demand();
	let unwanted = async {
		while demand.wanted_changed().await? {}
		moq_net::Result::Ok(())
	};
	kio::clock::timeout(Duration::from_secs(1), unwanted)
		.await
		.expect("the line unsubscribes")
		.unwrap();
}

/// Each step maps a media time dequeued at a wallclock to the wallclock it was live, in ms.
#[test]
fn egress_clock_maps_media_time_whatever_the_dequeue_jitter() {
	let t0 = Instant::now();
	for steps in [
		// Two tracks dequeue the same presentation time 50 ms apart. Their sender-report
		// wallclocks must still agree.
		[(1_000, 0, 0), (1_100, 100, 100), (1_200, 250, 200), (1_200, 300, 200)].as_slice(),
		// 100 ms of buffered media arrives at once. It re-anchors at now instead of handing str0m
		// a future wallclock, and another track uses the same mapping even when it dequeues later.
		&[(1_000, 0, 0), (1_100, 0, 0), (1_100, 50, 0)],
	] {
		let mut clock = EgressClock::default();
		for &(media, now, live) in steps {
			let at = |ms| t0.saturating_add(Duration::from_millis(ms));
			let mapped = clock.wallclock(MediaTime::from_millis(media), at(now));
			assert_eq!(mapped, at(live), "media {media} at {now} of {steps:?}");
		}
	}
}

/// What str0m takes before the peer connects waits there, and goes nowhere if the peer
/// never connects, so it counts nothing.
#[tokio::test(start_paused = true)]
async fn a_write_before_the_peer_connects_counts_nothing() {
	use str0m::media::{Direction, MediaKind};

	let origin = produce_origin();
	let route = origin.route("live", Default::default()).unwrap();
	let _track = (route.broadcast())
		.create_track(
			"video",
			moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
	let session = (registry.tier(moq_net::stats::Tier::default()))
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer")));
	let consumer = origin.consume().with_stats(session);
	let resolved = consumer.request("live", None).await.unwrap();
	let mut subscriber = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let bill = subscriber.bill();

	let now = kio::clock::now().into_std();
	let mut server = crate::session::rtc_config().build(now);
	let mut client = crate::session::rtc_config().build(now);
	let mut offer = server.sdp_api();
	let mid = offer.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
	let (offer, pending) = offer.apply().unwrap();
	let answer = client.sdp_api().accept_offer(offer).unwrap();
	server.sdp_api().accept_answer(pending, answer).unwrap();
	let pt = server.writer(mid).unwrap().payload_params().next().unwrap().pt();
	assert!(!server.is_connected());

	let request = WriteRequest {
		group: Group::Video { start: true },
		mid,
		pt,
		time: MediaTime::new(0, Frequency::NINETY_KHZ),
		payload: Bytes::from_static(b"frame"),
		charge: (bill, 5),
	};
	assert!(!dispatch(&mut server, &request, kio::clock::now()));
	let billed: u64 = (registry.snapshot().traffic().into_iter())
		.map(|(_, _, traffic)| traffic.bytes)
		.sum();
	assert_eq!(billed, 0);
}

/// A sibling broadcast that restarts on another clock, while its catalog's broadcast stays, plays
/// on right after what already played, whether it went offline first or not.
#[tokio::test(start_paused = true)]
async fn a_restarted_sibling_plays_on() {
	// The old publisher went offline first, the line plays audio too, which arrives first though
	// video sets the offset, and where the new publisher's clock starts.
	for (offline, audio, start) in [
		(false, false, 11_000),
		(true, false, 11_000),
		(false, false, 0),
		(false, true, 0),
	] {
		replace_sibling(offline, audio, start).await;
	}
}

async fn replace_sibling(offline: bool, audio: bool, start: u64) {
	let origin = produce_origin();
	let live = origin.route("live", Default::default()).unwrap();
	let mut catalog = moq_mux::catalog::Producer::new(&mut live.broadcast().clone(), Default::default()).unwrap();
	rank_rendition(&mut catalog, true, "other", 1);
	if audio {
		let mut config = opus(1);
		config.container = hang::catalog::Container::Legacy;
		config.broadcast = Some(Relative::new("other").unwrap());
		(catalog.modify(None).unwrap().audio.renditions).insert("sound".into(), config);
	}
	let old = announce(&origin, "other");
	let mut video = media(&old, true, "media");
	let mut sound = media(&old, false, "sound");
	let broadcast = origin.consume().request("live", None).await.unwrap();
	let egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast))
		.await
		.unwrap();
	let (mut egress, mut writes, _catalog_end) = egress.into_parts();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();
	if audio {
		egress.on_track(Mid::from("1"), vec![format(Codec::Opus, 111)]).unwrap();
		sound.write(frame(9000, b"old audio", true)).unwrap();
		assert_eq!(written(&mut writes).await.as_ref(), b"old audio");
	}
	video.write(frame(9967, b"old video", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"old video");
	video.write(frame(10000, b"last", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"last");
	if offline {
		drop((old, video, sound));
		idle(&mut writes).await;
	}
	let new = announce(&origin, "other");
	let mut replacement = media(&new, true, "media");
	let mut opus = media(&new, false, "sound");
	if audio {
		opus.write(frame(start, b"audio", true)).unwrap();
		idle(&mut writes).await;
	}
	replacement.write(frame(start + 200, b"video", true)).unwrap();
	let mut times = std::collections::HashMap::new();
	for _ in 0..=usize::from(audio) {
		let request = kio::clock::timeout(Duration::from_secs(1), writes.recv(true))
			.await
			.unwrap()
			.unwrap();
		times.insert(request.payload, Duration::from(request.time));
	}
	let first = times[b"video".as_slice()];
	assert_eq!(first, Duration::from_millis(10_033));
	if audio {
		assert_eq!(first - times[b"audio".as_slice()], Duration::from_millis(200));
	}
	replacement.write(frame(start + 233, b"delta", false)).unwrap();
	let delta = kio::clock::timeout(Duration::from_secs(1), writes.recv(true))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(Duration::from(delta.time) - first, Duration::from_millis(33));

	// An idle line leaves the shared cutover, but rejoining this publisher still
	// needs the same mapping and must skip the already played keyframe.
	if !audio && start == 0 {
		for enabled in [false, true] {
			catalog
				.modify(None)
				.unwrap()
				.video
				.renditions
				.get_mut("other")
				.unwrap()
				.enabled = enabled;
			idle(&mut writes).await;
		}
		replacement.write(frame(start + 266, b"resumed", true)).unwrap();
		assert_eq!(written(&mut writes).await.as_ref(), b"resumed");
	}
}

/// A line whose catalog ranks renditions best first, each the track `media` of a broadcast of
/// its own named after it.
struct Ranked {
	video: bool,
	origin: moq_net::origin::Producer,
	_live: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer,
	egress: EgressState,
	writes: Writes,
}

/// A rendition's announced broadcast and its track.
struct Rung {
	route: moq_net::origin::Route,
	media: Media,
}

impl Rung {
	/// Whether anything subscribes to the track.
	fn wanted(&self) -> bool {
		self.media.demand().wanted()
	}

	/// Send `payload`, which opens a group in audio and in video only as a keyframe.
	fn send(&mut self, millis: u64, payload: &'static [u8], keyframe: bool) {
		self.media.write(frame(millis, payload, keyframe)).unwrap();
	}
}

impl Ranked {
	/// A line for the renditions `names`, reading their broadcasts through `references`.
	async fn new(
		origin: moq_net::origin::Producer,
		references: moq_net::origin::Consumer,
		video: bool,
		names: &[&str],
	) -> Self {
		let live = origin.route("live", Default::default()).unwrap();
		let mut catalog = moq_mux::catalog::Producer::new(&mut live.broadcast().clone(), Default::default()).unwrap();
		for (rank, name) in names.iter().enumerate() {
			rank_rendition(&mut catalog, video, name, 1_000_000 - rank as u64);
		}
		let broadcast = origin.consume().request("live", None).await.unwrap();
		let egress = EgressSource::new(moq_mux::Source::new(references, broadcast))
			.await
			.unwrap();
		let (egress, writes, _catalog_end) = egress.into_parts();
		let mut ranked = Self {
			video,
			origin,
			_live: live,
			catalog,
			egress,
			writes,
		};
		ranked.line("0", video);
		ranked
	}

	fn line(&mut self, mid: &str, video: bool) {
		let format = match video {
			true => format(Codec::Vp8, 96),
			false => format(Codec::Opus, 111),
		};
		self.egress.on_track(Mid::from(mid), vec![format]).unwrap();
	}

	/// Announce a fresh identity of the broadcast `name`, serving its track.
	fn publish(&self, name: &str) -> Rung {
		let route = self.announce(name);
		let media = media(&route, self.video, "media");
		Rung { route, media }
	}

	/// Announce a fresh identity of the broadcast `name` without any track.
	fn announce(&self, name: &str) -> moq_net::origin::Route {
		announce(&self.origin, name)
	}

	/// The next write's payload and time, within the origin's update hold.
	async fn next(&mut self) -> (Bytes, Duration) {
		let request = kio::clock::timeout(Duration::from_secs(1), self.writes.recv(true))
			.await
			.expect("a frame is written")
			.expect("the pump is alive");
		(request.payload, request.time.into())
	}

	/// Require `payload` next.
	async fn plays(&mut self, payload: &'static [u8]) {
		assert_eq!(self.next().await.0, payload, "video: {}", self.video);
	}

	/// Outlast the origin's update hold, in which nothing is written.
	async fn quiet(&mut self) {
		let next = kio::clock::timeout(Duration::from_secs(1), self.writes.recv(true)).await;
		assert!(
			next.is_err(),
			"unexpected write: {:?}",
			next.unwrap().map(|w| w.payload)
		);
	}
}

fn announce(origin: &moq_net::origin::Producer, name: &str) -> moq_net::origin::Route {
	let options = moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	origin.route(name, options).unwrap()
}

fn media(route: &moq_net::origin::Route, video: bool, name: &str) -> Media {
	let kind = match video {
		true => moq_mux::container::Kind::Video,
		false => moq_mux::container::Kind::Audio,
	};
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	moq_mux::container::Producer::new(
		route.broadcast().clone().create_track(name, info).unwrap(),
		moq_mux::catalog::hang::Wire::legacy(kind),
	)
}

/// List rendition `name`, the track `media` of the broadcast `name`.
fn rank_rendition(catalog: &mut moq_mux::catalog::Producer, video: bool, name: &str, bitrate: u64) {
	let mut catalog = catalog.modify(None).unwrap();
	let broadcast = Some(Relative::new(name).unwrap());
	if video {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.container = hang::catalog::Container::Legacy;
		config.track = Some("media".into());
		(config.broadcast, config.bitrate) = (broadcast, Some(bitrate));
		catalog.video.renditions.insert(name.into(), config);
	} else {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = hang::catalog::Container::Legacy;
		config.track = Some("media".into());
		(config.broadcast, config.bitrate) = (broadcast, Some(bitrate));
		catalog.audio.renditions.insert(name.into(), config);
	}
}

/// A top rendition this session may not read yields to the next one at once.
#[tokio::test(start_paused = true)]
async fn a_reference_beyond_the_grant_falls_back() {
	for video in [true, false] {
		let origin = produce_origin();
		let scope = moq_net::Prefixes::from("low".parse::<moq_net::Prefix>().unwrap());
		let references = origin.consume().scope("", &scope).unwrap();
		let top = announce(&origin, "top");
		let top = media(&top, video, "media");
		let low = announce(&origin, "low");
		let mut low = Rung {
			media: media(&low, video, "media"),
			route: low,
		};
		let mut line = Ranked::new(origin, references, video, &["top", "low"]).await;
		low.send(0, b"low-0", true);
		assert_eq!(written(&mut line.writes).await.as_ref(), b"low-0");
		assert!(!top.demand().wanted());
	}
}

/// A top rendition whose broadcast is claimed but refused yields once refused, not before.
#[tokio::test(start_paused = true)]
async fn a_refused_broadcast_falls_back() {
	for video in [true, false] {
		let origin = produce_origin();
		let claim = origin.claim("top", Default::default()).unwrap();
		let mut line = Ranked::new(origin.clone(), origin.consume(), video, &["top", "low"]).await;
		let mut low = line.publish("low");
		low.send(0, b"low-0", true);
		let request = kio::clock::timeout(Duration::from_secs(1), claim.requested())
			.await
			.expect("the top broadcast is requested")
			.unwrap();
		line.quiet().await;
		assert!(!low.wanted());

		request.reject(moq_net::Error::Stream(moq_net::StreamError::Unauthorized));
		assert_eq!(written(&mut line.writes).await.as_ref(), b"low-0");

		// The refused broadcast is still followed, so a publisher that answers takes over.
		drop(claim);
		let mut top = line.publish("top");
		line.quiet().await;
		top.send(33, b"top-1", true);
		line.plays(b"top-1").await;
	}
}

/// An unannounced top rendition yields as soon as discovery settles. Announced late, it takes
/// the line at its first keyframe past the playhead while the lower one plays without a gap.
#[tokio::test(start_paused = true)]
async fn an_unannounced_rendition_falls_back_until_it_is_announced() {
	for video in [true, false] {
		let origin = produce_origin();
		let references = origin.consume();
		let low = announce(&origin, "low");
		let mut low = Rung {
			media: media(&low, video, "media"),
			route: low,
		};
		let mut line = Ranked::new(origin, references, video, &["top", "low"]).await;
		low.send(1000, b"low-0", true);
		assert_eq!(written(&mut line.writes).await.as_ref(), b"low-0");

		let mut top = line.publish("top");
		// Its latest group is behind the playhead, so the line never steps back to it.
		top.send(900, b"top-stale", true);
		line.quiet().await;
		assert!(top.wanted() && low.wanted());
		low.send(1033, b"low-1", false);
		line.quiet().await;
		top.send(1033, b"top-1", true);
		line.plays(b"top-1").await;
		line.quiet().await;
		assert!(top.wanted() && !low.wanted());
		low.send(1066, b"low-2", true);
		line.quiet().await;
		top.send(1066, b"top-2", false);
		line.plays(b"top-2").await;
	}
}

/// Only the chosen rendition is subscribed. Losing it mid-play moves the line to the next one
/// at once, skipping what already played, and its return takes the line back.
#[tokio::test(start_paused = true)]
async fn a_lost_rendition_falls_back_and_returns() {
	for video in [true, false] {
		let origin = produce_origin();
		let references = origin.consume();
		let mut line = Ranked::new(origin, references, video, &["top", "mid", "low"]).await;
		let (mut top, mut mid, low) = (line.publish("top"), line.publish("mid"), line.publish("low"));
		top.send(0, b"top-0", true);
		mid.send(0, b"mid-0", true);
		line.plays(b"top-0").await;
		line.quiet().await;
		assert!(top.wanted() && !mid.wanted() && !low.wanted());

		drop(top);
		line.quiet().await;
		assert!(mid.wanted() && !low.wanted());
		mid.send(33, b"mid-1", true);
		line.plays(b"mid-1").await;

		let mut top = line.publish("top");
		line.quiet().await;
		top.send(66, b"top-2", true);
		let (payload, time) = line.next().await;
		// The returning publisher shares the clock of what played meanwhile.
		assert_eq!((payload.as_ref(), time), (&b"top-2"[..], Duration::from_millis(66)));
		line.quiet().await;
		assert!(!mid.wanted() && !low.wanted());
	}
}

/// A rendition whose track ends falls back though its broadcast stays online, and is not
/// subscribed again.
#[tokio::test(start_paused = true)]
async fn an_ended_track_falls_back() {
	for video in [true, false] {
		let origin = produce_origin();
		let references = origin.consume();
		let mut line = Ranked::new(origin, references, video, &["top", "low"]).await;
		let (mut top, mut low) = (line.publish("top"), line.publish("low"));
		top.send(0, b"top-0", true);
		line.plays(b"top-0").await;
		let _ended = top.media.finish().unwrap();
		line.quiet().await;
		assert!(low.wanted());
		low.send(33, b"low-1", true);
		line.plays(b"low-1").await;
		// Nothing paces the line to a rendition it gave up on.
		low.send(66, b"low-2", false);
		line.plays(b"low-2").await;
		drop(top.route);
	}
}

/// A track that refuses its subscription is asked for once per publisher, whatever else the
/// catalog changes, and the lower rendition plays throughout.
#[tokio::test(start_paused = true)]
async fn a_failed_subscription_is_not_retried() {
	for video in [true, false] {
		let origin = produce_origin();
		let references = origin.consume();
		let mut line = Ranked::new(origin, references, video, &["top", "low"]).await;
		let mut low = line.publish("low");
		let mut routes = Vec::new();
		for publisher in 0..2 {
			let route = line.announce("top");
			let mut requests = route.broadcast().requests();
			routes.push(route);
			let request = kio::clock::timeout(Duration::from_secs(1), requests.requested_track())
				.await
				.expect("the top track is requested")
				.unwrap();
			request.reject(moq_net::Error::Stream(moq_net::StreamError::App(1)));
			for i in 0..3 {
				rank_rendition(&mut line.catalog, video, "other", 1 + i);
				low.send(publisher * 1000 + i * 33, b"low", i == 0);
				line.plays(b"low").await;
			}
			let retried = kio::clock::timeout(Duration::from_secs(1), requests.requested_track()).await;
			assert!(retried.is_err(), "a failed track was requested again");
		}
	}
}

/// A top rendition that comes and goes without ever sending never interrupts the lower one.
#[tokio::test(start_paused = true)]
async fn a_flapping_rendition_never_interrupts() {
	for video in [true, false] {
		let origin = produce_origin();
		let references = origin.consume();
		let mut line = Ranked::new(origin, references, video, &["top", "low"]).await;
		let mut low = line.publish("low");
		low.send(0, b"low", true);
		line.plays(b"low").await;
		for i in 0..5 {
			let top = line.publish("top");
			line.quiet().await;
			assert!(top.wanted() && low.wanted());
			low.send(33 + i * 33, b"low", false);
			drop(top);
			// Paced to the top rendition until it goes.
			line.plays(b"low").await;
			assert!(low.wanted());
		}
	}
}

/// Falling back to a publisher on another clock, such as after every source restarted, plays it
/// right after what already played rather than freezing until its clock catches up.
#[tokio::test(start_paused = true)]
async fn a_fallback_on_another_clock_realigns() {
	for video in [true, false] {
		let origin = produce_origin();
		let references = origin.consume();
		let mut line = Ranked::new(origin, references, video, &["top", "low"]).await;
		let mut top = line.publish("top");
		top.send(100_000, b"top-0", true);
		line.plays(b"top-0").await;
		drop(top);
		line.quiet().await;

		let mut low = line.publish("low");
		low.send(0, b"low-0", true);
		line.quiet().await;
		low.send(33, b"low-1", true);
		let (payload, first) = line.next().await;
		assert_eq!(payload.as_ref(), b"low-1");
		assert!(first > Duration::from_secs(100) && first < Duration::from_millis(100_100));
		low.send(66, b"low-2", false);
		let (payload, second) = line.next().await;
		assert_eq!(
			(payload.as_ref(), second - first),
			(&b"low-2"[..], Duration::from_millis(33))
		);
	}
}

/// A top rendition that restarts its clock still takes the line back from the one that plays
/// meanwhile, right after what already played.
#[tokio::test(start_paused = true)]
async fn a_return_on_another_clock_realigns() {
	for video in [true, false] {
		let origin = produce_origin();
		let references = origin.consume();
		let mut line = Ranked::new(origin, references, video, &["top", "low"]).await;
		let (mut top, mut low) = (line.publish("top"), line.publish("low"));
		top.send(100_000, b"top-0", true);
		line.plays(b"top-0").await;
		drop(top);
		line.quiet().await;
		low.send(100_033, b"low-1", true);
		line.plays(b"low-1").await;

		let mut top = line.publish("top");
		line.quiet().await;
		top.send(0, b"top-1", true);
		line.quiet().await;
		top.send(33, b"top-2", true);
		let (payload, time) = line.next().await;
		assert_eq!(payload.as_ref(), b"top-2");
		assert!(time > Duration::from_millis(100_033) && time < Duration::from_millis(100_100));
		line.quiet().await;
		assert!(!low.wanted());
	}
}

/// Audio and video falling back together to a publisher on another clock keep their sync.
#[tokio::test(start_paused = true)]
async fn lines_realign_together() {
	let origin = produce_origin();
	let references = origin.consume();
	let mut line = Ranked::new(origin, references, true, &["top", "low"]).await;
	for (rank, name) in ["top", "low"].into_iter().enumerate() {
		let mut catalog = line.catalog.modify(None).unwrap();
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = hang::catalog::Container::Legacy;
		config.track = Some("sound".into());
		config.broadcast = Some(Relative::new(name).unwrap());
		config.bitrate = Some(10 - rank as u64);
		catalog.audio.renditions.insert(format!("{name}-sound"), config);
	}
	line.line("1", false);
	let mut top = line.publish("top");
	let mut sound = media(&top.route, false, "sound");
	top.send(100_000, b"video", true);
	line.plays(b"video").await;
	sound.write(frame(99_000, b"sound", true)).unwrap();
	line.plays(b"sound").await;
	drop((top, sound));
	line.quiet().await;

	let mut low = line.publish("low");
	let mut sound = media(&low.route, false, "sound");
	low.send(0, b"video-0", true);
	sound.write(frame(0, b"sound-0", true)).unwrap();
	line.quiet().await;
	// Audio finds the clock wrong first and waits for video to agree on the shift.
	sound.write(frame(50, b"sound-1", true)).unwrap();
	line.quiet().await;
	low.send(100, b"video-1", true);
	let mut times = HashMap::from([line.next().await, line.next().await]);
	let video = times.remove(&b"video-1"[..]).unwrap();
	assert!(video > Duration::from_secs(100));
	// Each time rounds to a tick of its own RTP clock.
	let apart = video - times[&b"sound-1"[..]];
	assert!(
		apart.abs_diff(Duration::from_millis(50)) < Duration::from_millis(1),
		"{apart:?}"
	);
}

/// The catalog's end lets a line fall back and play out before it ends.
#[tokio::test(start_paused = true)]
async fn a_line_falls_back_past_the_catalogs_end() {
	let origin = produce_origin();
	let references = origin.consume();
	let mut line = Ranked::new(origin, references, true, &["top", "low"]).await;
	let (mut top, mut low) = (line.publish("top"), line.publish("low"));
	top.send(0, b"top-0", true);
	line.plays(b"top-0").await;
	line.catalog.finish().unwrap();
	line.egress.end();
	drop(top);
	line.quiet().await;
	low.send(33, b"low-1", true);
	line.plays(b"low-1").await;
	drop(low);
	let end = kio::clock::timeout(Duration::from_secs(1), line.writes.recv(true)).await;
	assert!(end.expect("the line ends").is_none());
}
