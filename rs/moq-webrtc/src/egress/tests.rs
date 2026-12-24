mod live;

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

use super::*;
use hang::catalog::{AudioConfig, H264, VideoCodec, VideoConfig};
use moq_net::path::Relative;

#[test]
fn catalog_codecs_ignores_codecs_available_only_via_escaping_references() {
	let origin = produce_origin();
	let source = moq_mux::Source::new(
		origin.consume(),
		origin
			.route("a/pub", moq_net::origin::RouteOptions::hidden())
			.unwrap()
			.broadcast()
			.consume(),
	);
	let mut catalog = Catalog::default();

	let mut escaped_audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	escaped_audio.broadcast = Some(Relative::new("../../source").unwrap());
	catalog.audio.renditions.insert("opus".to_string(), escaped_audio);

	let mut escaped_video = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0,
		level: 0x1e,
		in_band: false,
	});
	escaped_video.broadcast = Some(Relative::new("../../source").unwrap());
	catalog.video.renditions.insert("h264".to_string(), escaped_video);

	let mut valid_video = VideoConfig::new(VideoCodec::VP8);
	valid_video.broadcast = Some(Relative::new("./source").unwrap());
	catalog.video.renditions.insert("vp8".to_string(), valid_video);

	let egress = EgressSource {
		timelines: watch::Sender::new(HashMap::new()),
		source,
		catalog: watch::channel(catalog).1,
		catalog_end: None,
		writes_tx: None,
		writes: None,
	};

	assert_eq!(egress.catalog_codecs(), vec![Codec::Vp8]);
}

#[test]
fn picks_the_best_video_rendition_whatever_its_name() {
	let origin = produce_origin();
	let source = moq_mux::Source::new(
		origin.consume(),
		origin
			.route("a/pub", moq_net::origin::RouteOptions::hidden())
			.unwrap()
			.broadcast()
			.consume(),
	);
	let mut catalog = Catalog::default();

	let rendition = |height: u32| {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0,
			level: 0x1e,
			in_band: false,
		});
		config.coded_width = Some(height * 16 / 9);
		config.coded_height = Some(height);
		config
	};
	// Name order would pick the lowest rendition.
	catalog.video.renditions.insert("a".to_string(), rendition(360));
	catalog.video.renditions.insert("b".to_string(), rendition(1080));
	catalog.video.renditions.insert("c".to_string(), rendition(720));
	catalog
		.video
		.renditions
		.insert("d".to_string(), VideoConfig::new(VideoCodec::VP8));

	let h264 = [format(Codec::H264, 102)];
	let vp8 = [format(Codec::Vp8, 96)];
	assert_eq!(picked(&source, &catalog, &h264), Some(("b", 102)));
	assert_eq!(picked(&source, &catalog, &vp8), Some(("d", 96)));
	assert_eq!(picked(&source, &catalog, &[format(Codec::Av1, 45)]), None);

	// A disabled rendition is never picked, so the next best serves instead, and a codec
	// with nothing enabled serves nothing.
	catalog.video.renditions.get_mut("b").unwrap().enabled = false;
	assert_eq!(picked(&source, &catalog, &h264), Some(("c", 102)));
	catalog.video.renditions.get_mut("d").unwrap().enabled = false;
	assert_eq!(picked(&source, &catalog, &vp8), None);
}

#[test]
fn picks_the_preferred_codec_whatever_the_peer_offers_first() {
	let origin = produce_origin();
	let source = moq_mux::Source::new(
		origin.consume(),
		origin
			.route("a/pub", moq_net::origin::RouteOptions::hidden())
			.unwrap()
			.broadcast()
			.consume(),
	);
	let mut catalog = Catalog::default();

	// An H.265 source beside its own H.264 compatibility transcode, which has the higher bitrate.
	let mut h265 = VideoConfig::new("hvc1.1.6.L93.B0".parse::<VideoCodec>().unwrap());
	h265.coded_width = Some(1280);
	h265.coded_height = Some(720);
	h265.bitrate = Some(2_000_000);
	catalog.video.renditions.insert("source".to_string(), h265);
	let mut h264 = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0,
		level: 0x1f,
		in_band: false,
	});
	h264.coded_width = Some(1280);
	h264.coded_height = Some(720);
	h264.bitrate = Some(4_000_000);
	h264.preference = -1;
	catalog.video.renditions.insert("fallback".to_string(), h264);

	// The peer offers the fallback's codec first, yet negotiated the source's too.
	let both = [format(Codec::H264, 102), format(Codec::H265, 49)];
	assert_eq!(picked(&source, &catalog, &both), Some(("source", 49)));

	// A peer without the source's codec gets the fallback.
	assert_eq!(
		picked(&source, &catalog, &[format(Codec::H264, 102)]),
		Some(("fallback", 102))
	);
}

fn format(codec: Codec, pt: u8) -> Format {
	Format {
		codec,
		pt: Pt::new_with_value(pt),
		clock_rate: Frequency::NINETY_KHZ,
	}
}

/// The video rendition and payload type a line negotiating `formats` serves.
fn picked<'a>(source: &moq_mux::Source, catalog: &'a Catalog, formats: &[Format]) -> Option<(&'a str, u8)> {
	let best = candidates(source, catalog, formats).into_iter().next()?;
	let (name, _) = catalog.video.renditions.get_key_value(best.rendition.name())?;
	Some((name.as_str(), *best.format.pt))
}

#[test]
fn picks_the_best_opus_rendition_whatever_its_name() {
	let origin = produce_origin();
	let source = moq_mux::Source::new(
		origin.consume(),
		origin
			.route("a/pub", moq_net::origin::RouteOptions::hidden())
			.unwrap()
			.broadcast()
			.consume(),
	);
	let mut catalog = Catalog::default();
	let best = |catalog: &Catalog| {
		candidates(&source, catalog, &[format(Codec::Opus, 111)])[0]
			.rendition
			.name()
			.to_owned()
	};

	let opus = |bitrate: Option<u64>| {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.bitrate = bitrate;
		config
	};
	// Name order would pick the weakest Opus. The louder AAC is not Opus.
	catalog.audio.renditions.insert("a".to_string(), opus(Some(32_000)));
	let mut louder = AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
	louder.bitrate = Some(256_000);
	catalog.audio.renditions.insert("b".to_string(), louder);
	catalog.audio.renditions.insert("c".to_string(), opus(Some(128_000)));

	assert_eq!(best(&catalog), "c");

	// A higher-bitrate Opus this source cannot reach loses to the best one it can.
	let mut escaped = opus(Some(512_000));
	escaped.broadcast = Some(Relative::new("../../source").unwrap());
	catalog.audio.renditions.insert("d".to_string(), escaped);
	assert_eq!(best(&catalog), "c");

	// A disabled Opus rendition is never picked.
	catalog.audio.renditions.get_mut("c").unwrap().enabled = false;
	assert_eq!(best(&catalog), "a");
}

/// A live VP8 rendition `name` of `height` lines, registered in `catalog`.
fn vp8(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &mut moq_mux::catalog::Producer,
	name: &str,
	height: u32,
) -> moq_mux::container::Producer<moq_mux::catalog::hang::Wire> {
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.coded_width = Some(height * 16 / 9);
	config.coded_height = Some(height);
	video(broadcast, catalog, name, config)
}

/// A live video rendition `name` with `config`, registered in `catalog`.
fn video(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &mut moq_mux::catalog::Producer,
	name: &str,
	mut config: VideoConfig,
) -> moq_mux::container::Producer<moq_mux::catalog::hang::Wire> {
	config.container = hang::catalog::Container::Legacy;
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(name.to_string(), config);
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	moq_mux::container::Producer::new(
		broadcast.create_track(name, info).unwrap(),
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
	)
}

fn frame(millis: u64, payload: &'static [u8], keyframe: bool) -> moq_mux::container::Frame {
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_millis(millis).unwrap(),
		Bytes::from_static(payload),
	)
	.with_keyframe(keyframe)
}

/// The payload of the next write, required without another frame arriving, counted as
/// an uncapped session counts what str0m takes.
async fn written(writes: &mut Writes) -> Bytes {
	let request = kio::clock::timeout(Duration::from_millis(10), writes.recv(true))
		.await
		.expect("a frame is written")
		.expect("the pump is alive");
	let (bill, bytes) = &request.charge;
	bill.deliver(*bytes);
	request.payload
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
	let origin = produce_origin();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut high = vp8(&mut broadcast, &mut catalog, "high", 1080);
	let mut low = vp8(&mut broadcast, &mut catalog, "low", 360);
	let set_enabled = |catalog: &mut moq_mux::catalog::Producer, name: &str, enabled: bool| {
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.get_mut(name)
			.unwrap()
			.enabled = enabled;
	};

	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast.consume()))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();

	high.write(frame(0, b"high-0", true)).unwrap();
	low.write(frame(0, b"low-0", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"high-0");

	// The top rendition is disabled: the line moves to the low one at its next keyframe.
	set_enabled(&mut catalog, "high", false);
	idle(&mut writes).await;
	low.write(frame(100, b"low-1", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-1");
	low.write(frame(133, b"low-2", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-2");

	// Nothing enabled serves nothing, even when a disabled rendition still sends.
	set_enabled(&mut catalog, "low", false);
	idle(&mut writes).await;
	low.write(frame(166, b"low-3", false)).unwrap();
	idle(&mut writes).await;

	// The top rendition re-enables. Its stale group is skipped, and the line takes it
	// back at its first fresh keyframe.
	set_enabled(&mut catalog, "high", true);
	idle(&mut writes).await;
	high.write(frame(200, b"high-1", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"high-1");
}

/// A rendition the catalog moves to another track, in its broadcast or a sibling one, keeps
/// its media line: the line switches to the new track at its first keyframe past the
/// playhead and serves nothing more of the track it left, even while that one still sends.
#[tokio::test(start_paused = true)]
async fn a_moved_rendition_follows_its_new_track() {
	let origin = produce_origin();
	let live = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
	let other = origin.route("other", moq_net::origin::RouteOptions::default()).unwrap();
	let mut catalog =
		moq_mux::catalog::Producer::new(&mut live.broadcast().clone(), moq_mux::catalog::Config::default()).unwrap();
	let track = |broadcast: &mut moq_net::broadcast::Producer, name: &str| {
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		moq_mux::container::Producer::new(
			broadcast.create_track(name, info).unwrap(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
		)
	};
	let mut a = track(&mut live.broadcast().clone(), "a");
	let mut b = track(&mut live.broadcast().clone(), "b");
	let mut sibling = track(&mut other.broadcast().clone(), "a");
	let point = |catalog: &mut moq_mux::catalog::Producer, track: &str, broadcast: Option<&str>| {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.container = hang::catalog::Container::Legacy;
		config.track = Some(track.to_string());
		config.broadcast = broadcast.map(|rel| Relative::new(rel).unwrap());
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert("main".to_string(), config);
	};
	point(&mut catalog, "a", None);

	let broadcast = origin.consume().request("live", None).await.unwrap();
	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();

	a.write(frame(0, b"a-0", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"a-0");

	// Moved within the broadcast: the old track is paced to the new one until its keyframe.
	point(&mut catalog, "b", None);
	idle(&mut writes).await;
	a.write(frame(33, b"a-1", false)).unwrap();
	idle(&mut writes).await;
	b.write(frame(66, b"b-2", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"a-1");
	assert_eq!(written(&mut writes).await.as_ref(), b"b-2");
	a.write(frame(100, b"a-3", false)).unwrap();
	idle(&mut writes).await;

	// Moved to a sibling broadcast.
	point(&mut catalog, "a", Some("other"));
	idle(&mut writes).await;
	sibling.write(frame(100, b"sibling-3", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"sibling-3");
	a.write(frame(133, b"a-4", false)).unwrap();
	b.write(frame(133, b"b-4", false)).unwrap();
	idle(&mut writes).await;
	sibling.write(frame(133, b"sibling-4", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"sibling-4");
}

/// A line that negotiated both codecs serves the preferred rendition in its payload type,
/// and switches payload type when it falls back.
#[tokio::test(start_paused = true)]
async fn a_fallback_switches_the_payload_type() {
	let origin = produce_origin();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut preferred = video(
		&mut broadcast,
		&mut catalog,
		"source",
		VideoConfig::new("vp09.00.10.08".parse::<VideoCodec>().unwrap()),
	);
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.preference = -1;
	let mut fallback = video(&mut broadcast, &mut catalog, "fallback", config);

	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast.consume()))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress
		.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96), format(Codec::Vp9, 98)])
		.unwrap();

	let next = async |writes: &mut Writes| {
		let write = kio::clock::timeout(Duration::from_millis(10), writes.recv(true))
			.await
			.expect("a frame is written")
			.expect("the pump is alive");
		(write.payload, *write.pt)
	};

	preferred.write(frame(0, b"vp9-0", true)).unwrap();
	fallback.write(frame(0, b"vp8-0", true)).unwrap();
	assert_eq!(next(&mut writes).await, (Bytes::from_static(b"vp9-0"), 98));

	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.get_mut("source")
		.unwrap()
		.enabled = false;
	idle(&mut writes).await;
	fallback.write(frame(100, b"vp8-1", true)).unwrap();
	assert_eq!(next(&mut writes).await, (Bytes::from_static(b"vp8-1"), 96));
}

/// A switch wins a keyframe time it shares with the current rendition, even when the
/// current one keeps sending and delivers that time first. What it drops counts nothing.
#[tokio::test(start_paused = true)]
async fn a_switch_takes_a_shared_keyframe() {
	let origin = produce_origin();
	let route = origin.route("live", Default::default()).unwrap();
	let mut broadcast = route.broadcast().clone();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut high = vp8(&mut broadcast, &mut catalog, "high", 1080);
	let mut low = vp8(&mut broadcast, &mut catalog, "low", 360);
	let set_enabled = |catalog: &mut moq_mux::catalog::Producer, enabled: bool| {
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.get_mut("high")
			.unwrap()
			.enabled = enabled;
	};
	set_enabled(&mut catalog, false);

	let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
	let session = (registry.tier(moq_net::stats::Tier::default()))
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer")));
	let consumer = origin.consume().with_stats(session);
	let resolved = consumer.request("live", None).await.unwrap();
	let billed = || -> u64 {
		(registry.snapshot().traffic().into_iter())
			.map(|(_, _, traffic)| traffic.bytes)
			.sum()
	};
	let mut egress = EgressSource::new(moq_mux::Source::new(consumer, resolved))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();

	high.write(frame(0, b"high-0", true)).unwrap();
	low.write(frame(0, b"low-0", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-0");

	set_enabled(&mut catalog, true);
	idle(&mut writes).await;

	// The current rendition is paced to the new one while the switch is pending.
	low.write(frame(33, b"low-1", false)).unwrap();
	idle(&mut writes).await;
	high.write(frame(33, b"high-1", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-1");

	// Both rungs open a group at 66 and the low one arrives first: the high one still wins,
	// and the low one's frame, read and dropped, counts nothing.
	let before = billed();
	low.write(frame(66, b"low-2", true)).unwrap();
	idle(&mut writes).await;
	high.write(frame(66, b"high-2", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"high-2");
	assert_eq!(billed() - before, b"high-2".len() as u64);
	low.write(frame(100, b"low-3", false)).unwrap();
	high.write(frame(100, b"high-3", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"high-3");
	idle(&mut writes).await;
}

/// A switch to a rendition whose frames arrive several frames behind the current one's
/// still takes over at its first keyframe.
#[tokio::test(start_paused = true)]
async fn a_switch_waits_for_a_lagging_rendition() {
	let origin = produce_origin();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut high = vp8(&mut broadcast, &mut catalog, "high", 1080);
	let mut low = vp8(&mut broadcast, &mut catalog, "low", 360);
	let set_enabled = |catalog: &mut moq_mux::catalog::Producer, enabled: bool| {
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.get_mut("high")
			.unwrap()
			.enabled = enabled;
	};
	set_enabled(&mut catalog, false);

	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast.consume()))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();

	high.write(frame(0, b"high-0", true)).unwrap();
	low.write(frame(0, b"low-0", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-0");

	set_enabled(&mut catalog, true);
	idle(&mut writes).await;

	// The low rendition runs three frames ahead, through the next keyframe.
	low.write(frame(33, b"low-1", false)).unwrap();
	low.write(frame(66, b"low-2", false)).unwrap();
	low.write(frame(100, b"low-3", true)).unwrap();
	low.write(frame(133, b"low-4", false)).unwrap();
	idle(&mut writes).await;

	// Each low frame plays once the high rendition reaches its time.
	high.write(frame(33, b"high-1", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-1");
	idle(&mut writes).await;
	high.write(frame(66, b"high-2", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-2");
	idle(&mut writes).await;

	// The high rendition's keyframe is still past the playhead, so it takes over.
	high.write(frame(100, b"high-3", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"high-3");
	high.write(frame(133, b"high-4", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"high-4");
	low.write(frame(166, b"low-5", false)).unwrap();
	idle(&mut writes).await;
}

/// A switch to a rendition that stalls holds the line back by at most
/// [`MAX_SWITCH_LAG_US`] rather than freezing it.
#[tokio::test(start_paused = true)]
async fn a_stalled_switch_bounds_the_lag() {
	let origin = produce_origin();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut high = vp8(&mut broadcast, &mut catalog, "high", 1080);
	let mut low = vp8(&mut broadcast, &mut catalog, "low", 360);
	let set_enabled = |catalog: &mut moq_mux::catalog::Producer, enabled: bool| {
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.get_mut("high")
			.unwrap()
			.enabled = enabled;
	};
	set_enabled(&mut catalog, false);

	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast.consume()))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();

	high.write(frame(0, b"high-0", true)).unwrap();
	low.write(frame(0, b"low-0", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-0");

	// The high rendition never sends again.
	set_enabled(&mut catalog, true);
	idle(&mut writes).await;
	low.write(frame(100, b"low-1", false)).unwrap();
	low.write(frame(600, b"low-2", false)).unwrap();
	idle(&mut writes).await;

	// Past the bound, the oldest held frame plays, one per frame the low rendition sends.
	low.write(frame(700, b"low-3", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-1");
	idle(&mut writes).await;
	low.write(frame(1200, b"low-4", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-2");
	idle(&mut writes).await;

	// Abandoning the switch plays everything held.
	set_enabled(&mut catalog, false);
	assert_eq!(written(&mut writes).await.as_ref(), b"low-3");
	assert_eq!(written(&mut writes).await.as_ref(), b"low-4");
	idle(&mut writes).await;
}

/// A frame held for a pending switch is dropped once nothing is enabled, so it neither
/// plays nor moves the playhead.
#[tokio::test(start_paused = true)]
async fn nothing_enabled_drops_a_held_frame() {
	let origin = produce_origin();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut high = vp8(&mut broadcast, &mut catalog, "high", 1080);
	let mut low = vp8(&mut broadcast, &mut catalog, "low", 360);
	let set_enabled = |catalog: &mut moq_mux::catalog::Producer, name: &str, enabled: bool| {
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.get_mut(name)
			.unwrap()
			.enabled = enabled;
	};
	set_enabled(&mut catalog, "high", false);

	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast.consume()))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();

	high.write(frame(0, b"high-0", true)).unwrap();
	low.write(frame(0, b"low-0", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-0");

	// A switch is pending, so the low rendition's next frame is held.
	set_enabled(&mut catalog, "high", true);
	idle(&mut writes).await;
	low.write(frame(33, b"low-1", true)).unwrap();
	idle(&mut writes).await;

	{
		let mut modify = catalog.modify(None).unwrap();
		for config in modify.video.renditions.values_mut() {
			config.enabled = false;
		}
	}
	idle(&mut writes).await;

	// The held time was never played, so a rendition re-enabling can open there.
	set_enabled(&mut catalog, "high", true);
	idle(&mut writes).await;
	high.write(frame(33, b"high-1", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"high-1");
}

/// A better rendition whose subscription never resolves doesn't stall the line, nor
/// stop it following the catalog.
#[tokio::test(start_paused = true)]
async fn a_pending_subscription_keeps_the_line_serving() {
	let origin = produce_origin();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut low = vp8(&mut broadcast, &mut catalog, "low", 360);

	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast.consume()))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();
	low.write(frame(0, b"low-0", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-0");

	// The better rendition lives in a broadcast whose request is never answered.
	let _handler = origin
		.claim("missing", moq_net::origin::RouteOptions::default())
		.unwrap();
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.container = hang::catalog::Container::Legacy;
	config.coded_width = Some(1920);
	config.coded_height = Some(1080);
	config.broadcast = Some(Relative::new("./missing").unwrap());
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert("high".to_string(), config);
	idle(&mut writes).await;
	low.write(frame(33, b"low-1", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-1");

	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.get_mut("high")
		.unwrap()
		.enabled = false;
	idle(&mut writes).await;
	low.write(frame(66, b"low-2", false)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-2");
}

/// A line whose rendition references a broadcast nothing announces ends with the catalog, so it
/// never holds the peer's session open, but waits for the broadcast until then.
#[tokio::test(start_paused = true)]
async fn an_unannounced_reference_ends_with_the_catalog() {
	let origin = produce_origin();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.broadcast = Some(Relative::new("source").unwrap());
	let _video = video(&mut broadcast, &mut catalog, "remote", config);

	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast.consume()))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();
	idle(&mut writes).await;

	catalog.finish().unwrap();
	egress.end();
	let end = kio::clock::timeout(Duration::from_secs(1), writes.recv(true))
		.await
		.expect("the line outlived its catalog");
	assert!(end.is_none());
}

/// An idle line ends with its session rather than holding its subscription.
#[tokio::test(start_paused = true)]
async fn a_closed_session_ends_an_idle_line() {
	let origin = produce_origin();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut low = vp8(&mut broadcast, &mut catalog, "low", 360);

	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast.consume()))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();
	low.write(frame(0, b"low-0", true)).unwrap();
	assert_eq!(written(&mut writes).await.as_ref(), b"low-0");

	drop(writes);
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

#[test]
fn egress_clock_ignores_cross_track_dequeue_jitter() {
	let mut clock = EgressClock::default();
	let t0 = Instant::now();

	assert_eq!(clock.wallclock(MediaTime::from_millis(1_000), t0), t0);
	assert_eq!(
		clock.wallclock(
			MediaTime::from_millis(1_100),
			t0.saturating_add(Duration::from_millis(100))
		),
		t0.saturating_add(Duration::from_millis(100))
	);

	// Two tracks dequeue the same presentation time 50 ms apart. Their
	// sender-report wallclocks must still agree.
	let audio = clock.wallclock(
		MediaTime::from_millis(1_200),
		t0.saturating_add(Duration::from_millis(250)),
	);
	let video = clock.wallclock(
		MediaTime::from_millis(1_200),
		t0.saturating_add(Duration::from_millis(300)),
	);
	assert_eq!(audio, t0.saturating_add(Duration::from_millis(200)));
	assert_eq!(video, audio);
}

#[test]
fn egress_clock_moves_epoch_earlier_for_catch_up_bursts() {
	let mut clock = EgressClock::default();
	let t0 = Instant::now();

	assert_eq!(clock.wallclock(MediaTime::from_millis(1_000), t0), t0);
	// The next 100 ms of media was already buffered and arrives immediately.
	// Re-anchor it at now instead of handing str0m a future wallclock.
	assert_eq!(clock.wallclock(MediaTime::from_millis(1_100), t0), t0);

	// Once the live edge is known, another track uses the same mapping even
	// when its frames dequeue later.
	assert_eq!(
		clock.wallclock(
			MediaTime::from_millis(1_100),
			t0.saturating_add(Duration::from_millis(50))
		),
		t0
	);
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

#[tokio::test(start_paused = true)]
async fn sibling_takeover() {
	replace_sibling(false, false, 11000).await;
}

#[tokio::test(start_paused = true)]
async fn sibling_returns_after_going_offline() {
	replace_sibling(true, false, 11000).await;
}

#[tokio::test(start_paused = true)]
async fn sibling_restarts_below_the_playhead() {
	replace_sibling(false, false, 0).await;
}

#[tokio::test(start_paused = true)]
async fn sibling_audio_arrives_first_but_video_sets_the_offset() {
	replace_sibling(false, true, 0).await;
}

async fn replace_sibling(offline: bool, audio: bool, start: u64) {
	use moq_mux::container::Kind;
	let origin = produce_origin();
	let live = origin.route("live", Default::default()).unwrap();
	let publish = || {
		origin
			.route(
				"other",
				moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0),
			)
			.unwrap()
	};
	let track = |broadcast: &moq_net::broadcast::Producer, name: &str, kind| {
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		moq_mux::container::Producer::new(
			broadcast.clone().create_track(name, info).unwrap(),
			moq_mux::catalog::hang::Wire::legacy(kind),
		)
	};
	let mut catalog = moq_mux::catalog::Producer::new(&mut live.broadcast().clone(), Default::default()).unwrap();
	{
		let mut snapshot = catalog.modify(None).unwrap();
		let mut video = VideoConfig::new(VideoCodec::VP8);
		video.container = hang::catalog::Container::Legacy;
		video.broadcast = Some(Relative::new("other").unwrap());
		snapshot.video.renditions.insert("v".into(), video);
		if audio {
			let mut opus = AudioConfig::new(AudioCodec::Opus, 48000, 2);
			opus.container = hang::catalog::Container::Legacy;
			opus.broadcast = Some(Relative::new("other").unwrap());
			snapshot.audio.renditions.insert("a".into(), opus);
		}
	}
	let old = publish();
	let mut video = track(old.broadcast(), "v", Kind::Video);
	let mut sound = track(old.broadcast(), "a", Kind::Audio);
	let broadcast = origin.consume().request("live", None).await.unwrap();
	let mut egress = EgressSource::new(moq_mux::Source::new(origin.consume(), broadcast))
		.await
		.unwrap();
	let mut writes = egress.take_writes();
	egress.on_track(Mid::from("0"), vec![format(Codec::Vp8, 96)]).unwrap();
	if audio {
		egress
			.on_track(
				Mid::from("1"),
				vec![Format {
					clock_rate: Frequency::FORTY_EIGHT_KHZ,
					..format(Codec::Opus, 111)
				}],
			)
			.unwrap();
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
	let new = publish();
	let mut replacement = track(new.broadcast(), "v", Kind::Video);
	let mut opus = track(new.broadcast(), "a", Kind::Audio);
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
				.get_mut("v")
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
	egress: EgressSource,
	writes: Writes,
}

/// A rendition's announced broadcast and its track.
struct Rung {
	route: moq_net::origin::Route,
	media: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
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
		let mut egress = EgressSource::new(moq_mux::Source::new(references, broadcast))
			.await
			.unwrap();
		let writes = egress.take_writes();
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
			false => Format {
				clock_rate: Frequency::FORTY_EIGHT_KHZ,
				..format(Codec::Opus, 111)
			},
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

fn media(
	route: &moq_net::origin::Route,
	video: bool,
	name: &str,
) -> moq_mux::container::Producer<moq_mux::catalog::hang::Wire> {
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
