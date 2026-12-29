/// The AV1 init and first fragment, before a final moof without media.
pub(crate) const AV1: &[u8] = include_bytes!("../../../moq-mux/src/container/fmp4/test_data/av1.mp4")
	.split_at(1160)
	.0;

use std::time::Duration;

use bytes::BytesMut;
use moq_mux::catalog::hang::{Catalog, Wire};
use moq_mux::catalog::{CatalogFormat, Stream as _};
use moq_mux::container::ts::{self as tscat, Export, Import};
use moq_mux::container::{Consumer, Frame, Producer};
use moq_net::Timestamp;

use super::*;

/// The device's own channel count is what gets coded and advertised, keeping the other settings.
#[tokio::test(start_paused = true)]
async fn the_capture_layout_reaches_the_catalog() {
	use moq_audio::encode::{Input, Kind, Options, Producer};

	let mut encode = Options::default();
	encode.config.kind = Some(Kind::Voice);
	encode.config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(40_000));
	for channels in [1, 2] {
		let input = Input::new(48_000, moq_audio::Layout::from_channels(channels).unwrap());
		let options = follow_layout(encode.clone(), &input);
		assert_eq!(options.config.kind, encode.config.kind);
		assert_eq!(options.config.bitrate, encode.config.bitrate);

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let _producer = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();

		let renditions = catalog.snapshot().audio.renditions;
		let coded: Vec<_> = renditions.values().map(|config| config.channel_count).collect();
		assert_eq!(coded, [channels]);
	}
}

/// Each wait in a run of reopens that never open, from the first failure until giving up.
#[cfg(feature = "capture")]
fn reopen_waits(reopen: &mut Reopen, mut now: kio::clock::Instant) -> Vec<Duration> {
	let mut waits = Vec::new();
	while let Some(wait) = reopen.failed(None, now) {
		waits.push(wait);
		now = now.saturating_add(wait);
	}
	waits
}

#[cfg(feature = "capture")]
#[test]
fn a_failing_audio_capture_backs_off_then_gives_up() {
	let ms = Duration::from_millis;
	let waits = reopen_waits(&mut Reopen::default(), kio::clock::Instant::ZERO);
	assert_eq!(waits, [ms(500), ms(1000), ms(2000), ms(4000), ms(4000)]);
	assert!(waits.iter().sum::<Duration>() >= Reopen::BUDGET);
}

#[cfg(feature = "capture")]
#[test]
fn a_healthy_audio_capture_restarts_its_reopens() {
	let start = kio::clock::Instant::ZERO;
	let mut reopen = Reopen::default();
	reopen_waits(&mut reopen, start);

	// A capture that ran past healthy recovered, however long the failures before it.
	let live = start.saturating_add(Duration::from_secs(60));
	let failed = live.saturating_add(Reopen::HEALTHY);
	assert_eq!(reopen.failed(Some(live), failed), Some(Reopen::MIN));
	assert_eq!(
		reopen.failed(None, failed.saturating_add(Reopen::MIN)),
		Some(Reopen::MIN * 2)
	);
}

#[cfg(feature = "capture")]
#[test]
fn a_flapping_audio_capture_still_gives_up() {
	// Opens that fail sooner than healthy are no recovery, so the budget still runs out.
	let mut reopen = Reopen::default();
	let mut now = kio::clock::Instant::ZERO;
	let mut attempts = 0;
	while let Some(wait) = reopen.failed(Some(now), now.saturating_add(Reopen::HEALTHY / 2)) {
		now = now.saturating_add(Reopen::HEALTHY / 2 + wait);
		attempts += 1;
		assert!(attempts < 100, "a flapping capture never gave up");
	}
	assert_eq!(attempts, 5);
}

#[cfg(feature = "capture")]
fn capture_args(flags: &[&str]) -> CaptureArgs {
	let mut argv = vec!["moq", "--connect", "http://localhost", "import", "capture"];
	argv.extend_from_slice(flags);
	let cli = crate::args::Invocation::try_parse_from(argv).unwrap();
	let crate::args::Command::Import(import) = cli.stages.into_iter().next().unwrap() else {
		panic!("expected import");
	};
	let crate::args::ImportSource::Capture(args) = import.source else {
		panic!("expected capture");
	};
	args
}

pub(super) fn raw_args(flags: &[&str]) -> RawArgs {
	let mut argv = vec!["moq", "--connect", "http://localhost", "import", "raw"];
	argv.extend_from_slice(flags);
	let cli = crate::args::Invocation::try_parse_from(argv).unwrap();
	let crate::args::Command::Import(import) = cli.stages.into_iter().next().unwrap() else {
		panic!("expected import");
	};
	let crate::args::ImportSource::Raw(args) = import.source else {
		panic!("expected raw");
	};
	args
}

#[cfg(feature = "capture")]
#[test]
fn capture_modes_are_independent() {
	use moq_net::bandwidth::Allocator;

	let args = capture_args(&[]);
	assert!(!args.video_capture(Allocator::unlimited()).unwrap().on_demand);
	assert!(args.video_capture(Allocator::unlimited()).unwrap().thumbnail);
	assert!(
		!capture_args(&["--no-thumbnail"])
			.video_capture(Allocator::unlimited())
			.unwrap()
			.thumbnail
	);
	assert!(args.audio_capture(Allocator::unlimited()).2);

	for (video, audio) in [("on", "on"), ("on", "demand"), ("demand", "on"), ("demand", "demand")] {
		let args = capture_args(&["--video", video, "--audio", audio]);
		args.validate().unwrap();
		assert_eq!(
			args.video_capture(Allocator::unlimited()).unwrap().on_demand,
			video == "demand"
		);
		assert_eq!(args.audio_capture(Allocator::unlimited()).2, audio == "demand");
	}
}

/// `--rendition` repeats, each `NAME=SCALE` reaching the video capture, and a malformed one
/// fails parsing.
#[cfg(feature = "capture")]
#[test]
fn renditions_reach_the_video_capture() {
	use moq_net::bandwidth::Allocator;

	let args = capture_args(&["--rendition", "sd=0.25", "--rendition", "ld=0.1"]);
	let renditions = args.video_capture(Allocator::unlimited()).unwrap().renditions;
	let parsed: Vec<_> = renditions.iter().map(|r| (r.name(), r.scale())).collect();
	assert_eq!(parsed, [("sd", 0.25), ("ld", 0.1)]);
	assert!(capture_args(&[]).encode.renditions.is_empty());

	for bad in ["sd", "sd=1", "a/b=0.5"] {
		let argv = [
			"moq",
			"--connect",
			"http://localhost",
			"import",
			"capture",
			"--rendition",
			bad,
		];
		assert!(crate::args::Invocation::try_parse_from(argv).is_err(), "{bad}");
	}
}

#[cfg(feature = "capture")]
#[test]
fn the_audio_source_sets_its_kind() {
	use moq_audio::encode::Kind;
	use moq_net::bandwidth::Allocator;

	for (flags, kind) in [
		(&[][..], Kind::Voice),
		(&["--microphone"][..], Kind::Voice),
		(&["--system-audio"][..], Kind::Music),
		(&["--app-audio", "1234"][..], Kind::Music),
	] {
		let options = capture_args(flags).audio_capture(Allocator::unlimited()).1;
		assert_eq!(options.config.kind, Some(kind), "{flags:?}");
	}
}

/// A bare `--window` opens the desktop's own picker where one exists, and a named one is that
/// window. Neither shares the capture with another source.
#[cfg(feature = "capture")]
#[test]
fn a_captured_window_is_picked_or_named() {
	for id in ["39193", "x11:0x400001"] {
		let config = capture_args(&["--window", id]).video_config().unwrap();
		assert!(matches!(config.source, moq_video::capture::Source::Window(value) if value == id));
	}
	// The flag after a bare one is not its value.
	let args = capture_args(&["--window", "--audio", "off"]);
	assert_eq!((args.window.clone(), args.audio), (Some(None), Mode::Off));
	let picked = args.video_config();
	#[cfg(all(target_os = "linux", feature = "pipewire"))]
	assert!(matches!(picked.unwrap().source, moq_video::capture::Source::Portal(_)));
	#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
	assert!(picked.unwrap_err().to_string().contains("pipewire feature"));

	for flag in ["--camera", "--display", "--app"] {
		let argv = ["moq", "import", "capture", "--window", flag, "other"];
		assert!(crate::args::Invocation::try_parse_from(argv).is_err(), "{flag}");
	}
}

/// Real H.264 + AAC TS, reused to give the manufactured input a video clock
/// (section-framed verbatim export requires one) and decodable media tracks.
const BBB: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb.ts");

/// A libklvanc public-sample SCTE-35 splice_info_section (table_id 0xFC), carried
/// on a section-framed PID. Same bytes the moq-mux export round-trip test uses.
const CUE: &[u8] = &[
	0xfc, 0x30, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xf0, 0x0a, 0x05, 0x00, 0x00, 0x2b, 0xb4, 0x7f,
	0xdf, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xad, 0x25, 0xe8, 0x39,
];

/// A whole PES of an undecoded stream (private_stream_1, no PTS), carried on its own PID.
const PES: &[u8] = &[
	0x00, 0x00, 0x01, 0xBD, 0x00, 0x09, 0x84, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02,
];

const SECTION_PID: u16 = 0x102;
const PES_PID: u16 = 0x104;

async fn open_export(
	source: moq_mux::Source,
	format: CatalogFormat,
	delay: Duration,
) -> moq_mux::Result<Export<moq_mux::catalog::Consumer<tscat::Ext>>> {
	let catalog = source.catalog::<tscat::Ext>(format).await?;
	Ok(Export::new(source, catalog, delay))
}

/// Drain an exporter, concatenating every frame's payload until output stops. The
/// producers stay alive (retained tracks), so the stream never hard-ends; pull until a
/// `next()` blocks, surfaced here as a timeout once the buffered frames are gone.
async fn drain(mut exporter: Export<moq_mux::catalog::Consumer<tscat::Ext>>) -> Vec<u8> {
	let mut out = Vec::new();
	// Past the export's release delay and the send-ahead window behind it, so the first
	// frame goes out before it ends.
	let wait = RECORDING_MAX_AGE * 3 + Duration::from_secs(1);
	while let Ok(res) = kio::clock::timeout(wait, exporter.next()).await {
		match res.expect("exporter error") {
			Some(frame) => out.extend_from_slice(&frame.payload),
			None => break,
		}
	}
	out
}

/// Manufacture a TS feed carrying real video/audio plus one section-framed
/// verbatim stream (SCTE-35) and one whole-PES stream, by importing
/// `bbb.ts` into a broadcast that also holds the two ancillary tracks and
/// re-exporting with the `mpegts` catalog extension.
/// Let the origin's driver run the fronts that requests and announcements
/// started: they serve asynchronously, shortly after the call returns.
async fn settle() {
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
}

async fn manufacture_input() -> Vec<u8> {
	// Create the broadcast on a throwaway origin so the exporter can resolve it by path.
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin.route("cli", moq_net::origin::RouteOptions::default()).unwrap();
	settle().await;
	let config = moq_mux::catalog::Config::default().with_catalog(Catalog::<tscat::Ext>::default());
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), config).unwrap();
	// Reserve before the hand-written tracks below, so their catalog edits are withheld and
	// the import still places the clock, keeping bbb's PTS those tracks are stamped against.
	let reserved = catalog.reserve();

	// Section-framed verbatim stream (SCTE-35, stream_type 0x86).
	let section = broadcast
		.broadcast()
		.unique_track(".scte35", hang::container::track_info(hang::catalog::PRIORITY.text));
	let mut section_track = tscat::Track::new(SECTION_PID);
	section_track.verbatim = Some(tscat::Verbatim::new(0x86, tscat::Framing::Section));
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert(section.name().to_string(), section_track);
	let mut section_producer = Producer::new(section, Wire::legacy(moq_mux::container::Kind::Data));
	// The export joins each media track at its newest group, bbb's last at about
	// 1.446 s; stamp the ancillary streams just after it so they clear the keyframe
	// alignment (anything before the first keyframe is dropped on tune-in).
	section_producer
		.write(Frame::new(Timestamp::from_millis(1450).unwrap(), bytes::Bytes::from_static(CUE)).with_keyframe(true))
		.unwrap();
	section_producer.cut(None).unwrap();
	let _finished = section_producer.finish().unwrap();

	// Whole-PES stream (undecoded private data, stream_type 0x06).
	let pes = broadcast
		.broadcast()
		.unique_track(".data", hang::container::track_info(hang::catalog::PRIORITY.text));
	let mut pes_track = tscat::Track::new(PES_PID);
	pes_track.pes_packet = Some(tscat::PesPacket::new(0x06));
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert(pes.name().to_string(), pes_track);
	let mut pes_producer = Producer::new(pes, Wire::legacy(moq_mux::container::Kind::Data));
	pes_producer
		.write(Frame::new(Timestamp::from_millis(1450).unwrap(), bytes::Bytes::from_static(PES)).with_keyframe(true))
		.unwrap();
	pes_producer.cut(None).unwrap();
	let _finished = pes_producer.finish().unwrap();

	// Add the real video/audio (moves `broadcast` into the importer).
	let mut import = Import::new(broadcast.broadcast().clone(), reserved);
	import.decode_at(&BytesMut::from(BBB), None).unwrap();
	let _finished = import.finish().unwrap();

	// `catalog`, the producers, and `import` stay alive: the exporter subscribes to
	// the retained tracks.
	drain(
		open_export(resolved(&origin, "cli").await, CatalogFormat::Hang, RECORDING_MAX_AGE)
			.await
			.unwrap(),
	)
	.await
}

/// A stdin import of `demo` on `origin`.
fn stdin(origin: &moq_net::origin::Producer, format: &PublishFormat) -> Publish {
	Publish::stdin(origin, "demo", moq_net::Identity::random(), format, Default::default()).unwrap()
}

/// A stdin TS import of `demo` on an origin of its own, and a reader of its first identity's
/// broadcast.
fn ts_stdin() -> (Publish, moq_net::broadcast::Consumer) {
	read_stdin(&PublishFormat::Ts { program: None })
}

/// As [`ts_stdin`], of any `format`.
fn read_stdin(format: &PublishFormat) -> (Publish, moq_net::broadcast::Consumer) {
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	if tokio::runtime::Handle::try_current().is_ok() {
		tokio::spawn(moq_net::clock::run(driver));
	} else {
		// Nothing polls the driver in a sync test, and dropping it would tear the origin down.
		std::mem::forget(driver);
	}
	let publish = stdin(&origin, format);
	let consumer = match (&publish.source, &publish.broadcast) {
		(
			Source::Stream {
				decoder: PublishDecoder::Ts(republish),
				..
			},
			_,
		) => republish.broadcast().consume(),
		(_, Some(broadcast)) => broadcast.consume(),
		_ => panic!("an import with no broadcast"),
	};
	(publish, consumer)
}

/// A source for the broadcast at `path`, resolved through `origin`.
async fn resolved(origin: &moq_net::origin::Producer, path: &str) -> moq_mux::Source {
	let consumer = origin.consume();
	let broadcast = consumer.request(path, None).await.unwrap();
	moq_mux::Source::new(consumer, broadcast)
}

/// The export's delay, long enough to reach the ancillary tracks: these tests publish a
/// whole feed before exporting it, and the media tracks start at their newest group.
const RECORDING_MAX_AGE: std::time::Duration = Duration::from_secs(30);
/// Full CLI round-trip over the hang catalog.
#[tokio::test(start_paused = true)]
async fn ts_verbatim_streams_round_trip_through_cli() {
	ts_verbatim_round_trip(CatalogFormat::Hang).await;
}

/// The same round-trip over the MSF catalog: the `mpegts` section rides the MSF
/// track's root, so the export rebuilds the multiplex from either catalog.
#[tokio::test(start_paused = true)]
async fn ts_verbatim_streams_round_trip_through_msf() {
	ts_verbatim_round_trip(CatalogFormat::Msf).await;
}

/// Full CLI round-trip: a TS feed with undecoded streams goes through `Publish`
/// (which selects the `mpegts` catalog) and the subscribe-side catalog stream,
/// and the SCTE-35 section and the whole PES survive with their PIDs and every byte.
async fn ts_verbatim_round_trip(format: CatalogFormat) {
	// Paused time auto-advances when the exporter parks, so the `drain` timeouts
	// fire instantly instead of waiting on the wall clock.
	let input = manufacture_input().await;

	// Publish side: a TS import uses the `mpegts` catalog, so the verbatim streams land in
	// the broadcast instead of being dropped by the media-only path. The broadcast is created
	// on a throwaway origin so the exporter can resolve it by path, announced once its
	// catalog goes out.
	let origin = moq_tokio::origin::spawn();
	let publish = Publish::stdin(
		&origin,
		"cli",
		moq_net::Identity::random(),
		&PublishFormat::Ts { program: None },
		Default::default(),
	)
	.unwrap();
	let Source::Stream { mut decoder, .. } = publish.source else {
		panic!("expected a stream source");
	};
	decoder.decode_chunk(&input).unwrap();
	let _decoder = decoder.finish().unwrap();

	// Subscribe side: the same catalog stream `run_ts` selects, re-emitting the
	// ancillary streams verbatim.
	let output = drain(
		open_export(resolved(&origin, "cli").await, format, RECORDING_MAX_AGE)
			.await
			.unwrap(),
	)
	.await;

	// Re-import the round-tripped TS and inspect the recovered `mpegts` section.
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let config = moq_mux::catalog::Config::default().with_catalog(Catalog::<tscat::Ext>::default());
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&output[..]), None).unwrap();
	let _finished = import.finish().unwrap();
	let snapshot = catalog.snapshot();

	let (section_name, section) = snapshot
		.ext
		.mpegts
		.tracks
		.iter()
		.find(|(_, t)| t.verbatim.as_ref().is_some_and(|v| v.stream_type == 0x86))
		.expect("SCTE-35 section survived the round-trip");
	assert_eq!(section.pid, SECTION_PID, "section PID preserved");
	assert_eq!(
		section.verbatim.as_ref().unwrap().framing,
		tscat::Framing::Section,
		"section framing preserved"
	);
	let section_name = section_name.clone();

	let (pes_name, pes) = snapshot
		.ext
		.mpegts
		.tracks
		.iter()
		.find(|(_, t)| t.pes_packet.as_ref().is_some_and(|p| p.stream_type == 0x06))
		.expect("the PES track survived the round-trip");
	assert_eq!(pes.pid, PES_PID, "PES PID preserved");
	let pes_name = pes_name.clone();

	assert_eq!(
		read_frame(&consumer, &section_name).await,
		CUE,
		"SCTE-35 section round-trips byte-for-byte"
	);
	assert_eq!(
		read_frame(&consumer, &pes_name).await,
		PES,
		"the PES round-trips byte-for-byte"
	);
}

const KYRION: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/kyrion_mpeg2av_ac3.ts");

fn has_pcr(pkt: &[u8; 188]) -> bool {
	pkt[3] & 0x20 != 0 && pkt[4] > 0 && pkt[5] & 0x10 != 0
}

fn pcr_base(pkt: &[u8; 188]) -> u64 {
	pkt[6..11].iter().fold(0u64, |base, byte| base << 8 | u64::from(*byte)) >> 7
}

fn shift_pcr(input: &[u8], seconds: u64, flagged: bool) -> Vec<u8> {
	let mut copy = input.to_vec();
	let mut pcrs = copy
		.as_chunks_mut::<188>()
		.0
		.iter_mut()
		.filter(|pkt| has_pcr(pkt))
		.peekable();
	if flagged {
		pcrs.peek_mut().expect("a PCR")[5] |= 0x80;
	}
	for pkt in pcrs {
		let base = pcr_base(pkt);
		let base = ((base + seconds * 90_000) & ((1 << 33) - 1)) << 7 | u64::from(pkt[10] & 0x7f);
		pkt[6..11].copy_from_slice(&base.to_be_bytes()[3..]);
	}
	copy
}

fn publish_passthrough(origin: &moq_net::origin::Producer) -> Publish {
	let publish = Publish::stdin(
		origin,
		"pt.hang",
		moq_net::Identity::random(),
		&PublishFormat::TsPassthrough { pcr_pid: Some(33) },
		Default::default(),
	)
	.unwrap();
	publish.route.as_ref().unwrap().announce().unwrap();
	publish
}

/// Bounds each step of a passthrough read, so a stall names the step instead of hanging.
const WAIT: Duration = Duration::from_secs(10);

/// One hop over real sockets through a real relay. The paused-time test below covers the
/// other versions, where a stall is proven rather than timed.
#[tokio::test]
async fn ts_passthrough_crosses_a_real_relay() {
	kio::clock::host_time();
	if !test_env::Env::without(&["MOQ_CONNECT", "MOQ_HOP"]).isolate() {
		return;
	}
	moq_tokio::crypto::install_default();
	let version = "moq-lite-07";
	let fixture = moq_relay::test_relay().await.unwrap();
	let ready = fixture.relay.ready();
	tokio::spawn(fixture.relay.run());
	ready.wait().await.unwrap();
	let net = crate::Net::default();
	let url = fixture.url.to_string();
	let client = || {
		let cli = crate::args::Invocation::try_parse_from([
			"moq",
			"--connect",
			&url,
			"--connect-tls-fingerprint",
			&fixture.fingerprint,
			"--connect-version",
			version,
			"fetch",
			"x",
		])
		.unwrap();
		net.client(&cli.moq).unwrap().with_reconnect(false)
	};

	let publisher = moq_tokio::origin::spawn();
	let _publisher = client()
		.with_publisher(publisher.consume())
		.connect(fixture.url.clone())
		.await
		.expect("connecting the publisher");
	let viewer = moq_tokio::origin::spawn();
	let _subscriber = client()
		.with_subscriber(viewer.clone())
		.connect(fixture.url.clone())
		.await
		.expect("connecting the subscriber");
	passthrough_crosses_a_flagged_jump(version, &publisher, &viewer).await;
}

/// The passthrough track crosses a relay byte for byte on the lite and the IETF wire, through
/// a flagged PCR jump, and its recording ends. Paused time only advances once every task is
/// parked, so a timeout here means a group or track end was lost, never a slow host.
#[tokio::test(start_paused = true)]
async fn ts_passthrough_crosses_a_relay_through_a_flagged_jump() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-18"] {
		let (publisher, viewer, _sessions) = passthrough_relay(version.parse().unwrap()).await;
		passthrough_crosses_a_flagged_jump(version, &publisher, &viewer).await;
	}
}

/// Publishes a feed whose PCR jumps twenty seconds forward, and reads it back from `viewer`.
/// The next group starts at the jump and all objects carry only TS packets.
async fn passthrough_crosses_a_flagged_jump(
	version: &str,
	publisher: &moq_net::origin::Producer,
	viewer: &moq_net::origin::Producer,
) {
	// One capture spans the first group and the catalog's wakeup interval. The short second
	// slice carries four PCRs, enough to deliver the jump and some clock progress after it.
	let lead = KYRION;
	let second = shift_pcr(&KYRION[..188 * 160], 24, true);
	let input = [lead, &second].concat();

	let publish = publish_passthrough(publisher);
	let Source::Stream { mut decoder, .. } = publish.source else {
		panic!("expected a stream source");
	};
	// The catalog names the track once the lead opens its first group.
	decoder.decode_chunk(lead).unwrap();
	let consumer = kio::clock::timeout(WAIT, viewer.consume().follow("pt.hang", None).unwrap().available())
		.await
		.unwrap_or_else(|err| panic!("{version}: waiting for the broadcast: {err}"))
		.unwrap()
		.unwrap();
	let mut catalogs = kio::clock::timeout(WAIT, hang::catalog::Catalog::<ts::Ext>::subscribe(&consumer))
		.await
		.unwrap_or_else(|err| panic!("{version}: subscribing to the catalog: {err}"))
		.unwrap();
	let catalog = kio::clock::timeout(WAIT, catalogs.next())
		.await
		.unwrap_or_else(|err| panic!("{version}: waiting for the catalog: {err}"))
		.unwrap()
		.expect("a catalog")
		.value;
	assert!(catalog.video.renditions.is_empty() && catalog.audio.renditions.is_empty());
	let passthrough = catalog.ext.mpegts.passthrough.expect("the passthrough track");
	assert!(passthrough.random_access, "{version}");

	// Attach before decoding the jump: IETF starts at the publisher's current group
	// when SUBSCRIBE arrives. Drain all groups once the input finishes.
	let track = consumer.track(&passthrough.track).unwrap();
	let mut recording = kio::clock::timeout(WAIT, track.subscribe(passthrough_history(RECORDING_MAX_AGE)))
		.await
		.unwrap_or_else(|err| panic!("{version}: subscribing to the recording: {err}"))
		.unwrap();
	let first = kio::clock::timeout(WAIT, recording.recv_group())
		.await
		.unwrap_or_else(|err| panic!("{version}: waiting for the first group: {err}"))
		.unwrap();
	decoder.decode_chunk(&second).unwrap();
	let _decoder = decoder.finish().unwrap();
	let groups = passthrough_groups(version, recording, first).await;
	let output = groups
		.iter()
		.flat_map(|(_, bytes)| bytes.iter().copied())
		.collect::<Vec<_>>();
	assert!(output.len() > second.len(), "{version}: both sides of the jump crossed");
	assert!(
		input.ends_with(&output),
		"{version}: byte-identical from the first group"
	);
	assert!(
		groups.iter().any(|(_, bytes)| starts_at_pcr_jump(bytes)),
		"{version}: the PCR break started its own group"
	);
}

fn passthrough_history(age: Duration) -> moq_net::track::Subscription {
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(moq_net::track::Start::Live {
		min: None,
		max: Some(age),
	})])
}

/// Drains a recording to its end, in group order. A read that outlasts [`WAIT`] fails with
/// the groups received so far and whether a group or the track is what never ended.
async fn passthrough_groups(
	label: &str,
	mut track: moq_net::track::Subscriber,
	mut next: Option<moq_net::group::Consumer>,
) -> Vec<(u64, Vec<u8>)> {
	let mut groups: Vec<(u64, Vec<u8>)> = Vec::new();
	let received = |groups: &[(u64, Vec<u8>)]| {
		let sizes: Vec<_> = groups.iter().map(|(start, bytes)| (*start, bytes.len())).collect();
		format!("whole groups received as (start, bytes): {sizes:?}")
	};
	while let Some(mut group) = next {
		let mut bytes = Vec::new();
		while let Some(frame) = kio::clock::timeout(WAIT, group.read_frame())
			.await
			.unwrap_or_else(|err| {
				panic!(
					"{label}: waiting for the next frame or end of group {} after {} bytes: {err}; {}",
					group.start,
					bytes.len(),
					received(&groups)
				)
			})
			.unwrap()
		{
			assert!(!frame.payload.is_empty());
			assert_eq!(frame.payload.len() % 188, 0);
			bytes.extend_from_slice(&frame.payload);
		}
		groups.push((group.start, bytes));
		next = kio::clock::timeout(WAIT, track.recv_group())
			.await
			.unwrap_or_else(|err| {
				panic!(
					"{label}: waiting for another group or the track end: {err}; {}",
					received(&groups)
				)
			})
			.unwrap();
	}
	groups.sort_by_key(|(start, _)| *start);
	assert!(
		groups.windows(2).all(|pair| pair[0].0 < pair[1].0),
		"{label}: each group arrived once"
	);
	groups
}

fn starts_at_pcr_jump(bytes: &[u8]) -> bool {
	bytes
		.first_chunk::<188>()
		.is_some_and(|pkt| has_pcr(pkt) && pkt[5] & 0x80 != 0)
}

/// A publisher and a viewer joined by an in-memory relay, for as long as the sessions are held.
pub(crate) async fn passthrough_relay(
	version: moq_net::Version,
) -> (
	moq_net::origin::Producer,
	moq_net::origin::Producer,
	[(moq_net::Session, moq_net::Session); 2],
) {
	let publisher = moq_tokio::origin::spawn();
	let mut config = moq_net::origin::Config::default();
	config.proxy = true;
	let relay = moq_tokio::origin::spawn_config(config);
	let viewer = moq_tokio::origin::spawn();
	let upstream = passthrough_link(version, &publisher, &relay).await;
	let downstream = passthrough_link(version, &relay, &viewer).await;
	(publisher, viewer, [upstream, downstream])
}

async fn passthrough_link(
	version: moq_net::Version,
	from: &moq_net::origin::Producer,
	to: &moq_net::origin::Producer,
) -> (moq_net::Session, moq_net::Session) {
	let mut config = moq_net::transport::memory::Config::default();
	config.protocol = Some(version.alpn().into());
	let (client, server) = moq_net::transport::memory::pair(config);
	let client_config = moq_net::Client::new()
		.with_versions(version.into())
		.with_publisher(from.consume());
	let server_config = moq_net::Server::new()
		.with_versions(version.into())
		.with_subscriber(to.clone());
	tokio::join!(
		async {
			let (session, driver) = client_config.connect(kio::clock::now(), client).await.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		},
		async {
			let (session, driver) = server_config.accept(kio::clock::now(), server).await.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		},
	)
}

/// Test media deadlines without spending a budget on host scheduling and socket I/O.
#[tokio::test(start_paused = true)]
async fn ts_passthrough_paces_both_catalogs_and_keeps_history_across_a_jump_through_a_relay() {
	// Two continuous captures put a catalog window after the first group. The third
	// starts with a flagged jump of twenty seconds, which the import splices rather than
	// carries, so the groups before it stay within a late reader's Max Age.
	let lead = [KYRION, &shift_pcr(KYRION, 4, false)].concat();
	let second = shift_pcr(KYRION, 24, true);
	let (publisher, viewer, _sessions) = passthrough_relay("moq-lite-07".parse().unwrap()).await;
	let publish = publish_passthrough(&publisher);
	let Source::Stream { mut decoder, .. } = publish.source else {
		panic!("expected a stream source");
	};
	decoder.decode_chunk(&lead).unwrap();

	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let delay = Duration::from_millis(250);
		let mut release = ts::Release::new(resolved(&viewer, "pt.hang").await, format, delay)
			.await
			.unwrap();
		let mut previous = None;
		for _ in 0..3 {
			let (pcr, stamp) = loop {
				let run = release.next().await.unwrap().expect("a passthrough run");
				let packet = run.payload.first_chunk::<188>().expect("a whole TS packet");
				if has_pcr(packet) {
					break (pcr_base(packet), run.timestamp.as_micros().unwrap() * 90 / 1000);
				}
			};
			let now = kio::clock::now();
			if let Some((before, then)) = previous {
				// Each qualifying run starts between the previous PCR and the PCR in its first packet.
				assert!(
					u128::from(before) < stamp && stamp <= u128::from(pcr),
					"{format:?}: run timestamp {stamp} outside PCRs {before}..={pcr}"
				);
				assert!(now > then, "{format:?}: successive PCR runs are paced");
			}
			previous = Some((pcr, now));
		}
	}

	decoder.decode_chunk(&second).unwrap();
	let _decoder = decoder.finish().unwrap();
	let source = resolved(&viewer, "pt.hang").await;
	let consumer = source.broadcast();
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let catalog = moq_mux::catalog::Consumer::<ts::Ext>::new(&consumer, format)
			.await
			.unwrap()
			.next()
			.await
			.unwrap()
			.unwrap()
			.value;
		let name = catalog.ext.mpegts.passthrough.unwrap().track;
		let track = consumer.track(&name).unwrap();
		let mut whole = track.subscribe(passthrough_history(RECORDING_MAX_AGE)).await.unwrap();
		let first = whole.recv_group().await.unwrap();
		let whole = passthrough_groups("the whole recording", whole, first).await;
		let jump = whole.iter().position(|(_, bytes)| starts_at_pcr_jump(bytes)).unwrap();
		let mut late = track
			.subscribe(passthrough_history(Duration::from_secs(10)))
			.await
			.unwrap();
		let first = late.recv_group().await.unwrap();
		let late = passthrough_groups("the late read", late, first).await;
		assert!(
			late.ends_with(&whole[jump..]),
			"{format:?}: a late read keeps every group from the jump on"
		);
		assert!(
			late.iter().any(|(start, _)| *start == whole[jump - 1].0),
			"{format:?}: the jump ages out none of the groups before it"
		);
	}
}

/// `moq import ts` publishes the feed's own PTS (1.4s into bbb) and anchors the catalog
/// clock on it, so the first frame is live on arrival.
#[tokio::test(start_paused = true)]
async fn ts_import_anchors_the_catalog_clock_on_arrival() {
	let (publish, consumer) = ts_stdin();
	let Source::Stream { mut decoder, .. } = publish.source else {
		panic!("expected a stream source");
	};
	let before = kio::clock::wall();
	decoder.decode_chunk(BBB).unwrap();
	let after = kio::clock::wall();
	let _decoder = decoder.finish().unwrap();

	let catalog = hang::catalog::Catalog::<()>::subscribe(&consumer)
		.await
		.unwrap()
		.next()
		.await
		.unwrap()
		.expect("a catalog")
		.value;
	let clock = catalog.sync.clock.expect("the catalog advertises a clock");
	let (name, config) = catalog.video.renditions.iter().next().expect("a video rendition");
	// The import already finished, so the default live join's zero max would age its last
	// group out as the wall clock passes its span: read the whole clip as history instead.
	let history = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let track = consumer.track(name).unwrap().subscribe(history).await.unwrap();
	let container = moq_mux::catalog::hang::Wire::try_from(config).unwrap();
	let first = next_frame(&mut Consumer::new(track, container)).await.timestamp;
	assert!(
		first.as_micros().unwrap() < Duration::from_secs(5).as_micros(),
		"the feed's own PTS: {first:?}"
	);
	// The PES that anchors the mapping need not be this frame: the mux spaces them apart.
	let skew = Duration::from_secs(2);
	let wall = clock.wall_clock(first).unwrap();
	assert!(
		before - skew <= wall && wall <= after + skew,
		"the first frame is live on arrival"
	);
}

/// A solicitation waits for the input's tracks rather than publishing a catalog, which
/// would announce a stdin import before it can serve anything.
#[tokio::test(start_paused = true)]
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
async fn echo_rides_the_first_catalog() {
	let (publish, consumer) = ts_stdin();
	let echo = hang::catalog::Echo::new(moq_net::path::Relative::new("viewers").unwrap());
	let publish = publish.with_echo(echo.clone()).unwrap();
	let mut track = consumer.track(Catalog::DEFAULT_NAME).unwrap();
	let mut published = || {
		matches!(
			track.poll_largest(&kio::Waiter::noop()),
			std::task::Poll::Ready(Some(_))
		)
	};
	assert!(!published(), "a catalog went out before the input declared a track");

	let Source::Stream { mut decoder, .. } = publish.source else {
		panic!("expected a stream source");
	};
	decoder.decode_chunk(BBB).unwrap();
	let _decoder = decoder.finish().unwrap();
	assert!(published(), "the input's tracks release the catalog");
	let catalog = Catalog::<()>::subscribe(&consumer)
		.await
		.unwrap()
		.next()
		.await
		.unwrap()
		.expect("a catalog")
		.value;
	assert_eq!(catalog.echo, Some(echo));
	assert!(!catalog.video.renditions.is_empty(), "beside the tracks");
}

/// A ready TS packet is consumed in one read, without splitting it into blocking
/// stdin handoffs smaller than the packet itself.
#[tokio::test(start_paused = true)]
async fn stdin_reads_whole_available_packets() {
	struct Packets<'a> {
		remaining: &'a [u8],
		reads: usize,
	}
	impl tokio::io::AsyncRead for Packets<'_> {
		fn poll_read(
			mut self: std::pin::Pin<&mut Self>,
			_: &mut std::task::Context<'_>,
			buffer: &mut tokio::io::ReadBuf<'_>,
		) -> std::task::Poll<std::io::Result<()>> {
			self.reads += 1;
			let n = self.remaining.len().min(188).min(buffer.remaining());
			buffer.put_slice(&self.remaining[..n]);
			self.remaining = &self.remaining[n..];
			std::task::Poll::Ready(Ok(()))
		}
	}

	let (publish, _) = ts_stdin();
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("expected a stream source");
	};
	let mut input = Packets {
		remaining: BBB,
		reads: 0,
	};
	decode(decoder, catalog, &mut input, Publication::default())
		.await
		.unwrap();
	assert_eq!(
		input.reads,
		BBB.len().div_ceil(188) + 1,
		"one read per available packet, then EOF"
	);
}

/// Reports file-backed import throughput, including the blocking IO handoffs used by stdin.
#[tokio::test]
#[ignore = "benchmark, run in nightly CI"]
async fn benchmark_stream_import() {
	use std::io::Write;

	const INPUT: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts")
		.split_at(144_948)
		.0;
	let mut null = [0xff; 188];
	null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
	let padding = null.repeat(INPUT.len() / 188);
	println!("copies,ns_per_byte");
	for copies in [1, 16, 128] {
		let mut file = tempfile::NamedTempFile::new().unwrap();
		file.write_all(INPUT).unwrap();
		for _ in 1..copies {
			file.write_all(&padding).unwrap();
		}
		file.flush().unwrap();
		let input = tokio::fs::File::open(file.path()).await.unwrap();
		let (publish, _) = ts_stdin();
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let start = kio::clock::now();
		decode(decoder, catalog, input, Publication::default()).await.unwrap();
		let elapsed = start.elapsed();
		let bytes = INPUT.len() * copies;
		println!("{copies},{:.3}", elapsed.as_nanos() as f64 / bytes as f64);
	}
}

/// An fMP4 import of a TTML track with a cue at each of `cues` milliseconds, the video track
/// beside it when `video`. No cue has a duration, so only the one after it ends each.
fn ttml(video: bool, cues: &[u64]) -> Vec<u8> {
	use mp4_atom::{Decode as _, Encode as _};

	const CUE: &[u8] =
		br#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="0s" end="1s">Hello</p></div></body></tt>"#;
	let mut cursor = std::io::Cursor::new(AV1);
	let ftyp = mp4_atom::Ftyp::decode(&mut cursor).unwrap();
	let mut moov = mp4_atom::Moov::decode(&mut cursor).unwrap();
	let id = moov.trak.iter().map(|trak| trak.tkhd.track_id).max().unwrap() + 1;
	let mut trak = moov.trak[0].clone();
	trak.tkhd.track_id = id;
	trak.mdia.hdlr.handler = b"subt".into();
	trak.mdia.mdhd.timescale = 1000;
	trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Metx(mp4_atom::Metx {
		metadata: mp4_atom::MetaData {
			data_reference_index: 1,
		},
		content_encoding: "http://www.w3.org/ns/ttml".into(),
		namespace: String::new(),
		schema_location: String::new(),
		btrt: None,
	})];
	let mvex = moov.mvex.as_mut().unwrap();
	let mut trex = mvex.trex[0].clone();
	trex.track_id = id;
	if !video {
		moov.trak.clear();
		mvex.trex.clear();
	}
	moov.trak.push(trak);
	mvex.trex.push(trex);

	let mut out = Vec::new();
	ftyp.encode(&mut out).unwrap();
	moov.encode(&mut out).unwrap();
	// mp4-atom writes TTML's `stpp` entry as the `metx` it shares a layout with.
	let at = out.windows(4).position(|kind| kind == b"metx").unwrap();
	out[at..at + 4].copy_from_slice(b"stpp");
	for (sequence, &time) in (1..).zip(cues) {
		let moof = mp4_atom::Moof {
			mfhd: mp4_atom::Mfhd {
				sequence_number: sequence,
			},
			traf: vec![mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: id,
					default_sample_duration: Some(0),
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: time,
				}),
				trun: vec![mp4_atom::Trun {
					data_offset: None,
					samples: vec![mp4_atom::TrunEntry {
						size: Some(CUE.len() as u32),
						..Default::default()
					}]
					.into(),
				}],
				..Default::default()
			}],
		};
		moof.encode(&mut out).unwrap();
		mp4_atom::Mdat { data: CUE.to_vec() }.encode(&mut out).unwrap();
	}
	out
}

/// H.264 whose last access unit is cut short, with no delimiter after it to say so.
fn h264_cut() -> Vec<u8> {
	const SPS: &[u8] = &[
		0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x5a, 0x02, 0x27, 0xe5, 0xc3, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04,
		0x00, 0x00, 0x03, 0x00, 0xca, 0x3c, 0x60, 0xc6, 0x58,
	];
	const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];
	const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x11];
	const AUD: &[u8] = &[0x09, 0xf0];
	const CUT: &[u8] = &[0x41, 0x9a, 0xde, 0xad];
	[SPS, PPS, IDR, AUD, CUT]
		.iter()
		.flat_map(|nal| [&[0, 0, 0, 1], *nal].concat())
		.collect()
}

/// A transport stream ending one packet into a video PES of several, past its first keyframe.
fn ts_cut() -> &'static [u8] {
	const TS: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
	let video = |packet: &[u8; 188]| u16::from_be_bytes([packet[1] & 0x1f, packet[2]]) == 0x100;
	let starts = |packet: &[u8; 188]| packet[1] & 0x40 != 0;
	let packets = TS.as_chunks::<188>().0;
	let cut = (30..packets.len())
		.find(|&at| {
			let (last, next) = (&packets[at - 1], &packets[at]);
			video(last) && starts(last) && video(next) && !starts(next)
		})
		.expect("a video PES of several packets");
	&TS[..cut * 188]
}

/// Every frame an import of `input` leaves on each track its catalog lists, by track, once
/// `stop` or the end of the input ends it. The import succeeds, and the tracks and the catalog
/// all end cleanly.
async fn imported(format: &PublishFormat, input: &[u8], stop: bool) -> Vec<Vec<bytes::Bytes>> {
	use tokio::io::AsyncWriteExt;

	let (publish, consumer) = read_stdin(format);
	let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&consumer).await.unwrap();
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("expected a stream source");
	};
	let signal = moq_mux::Stop::default();
	let publication = Publication {
		stop: signal.clone(),
		broadcast: publish.broadcast,
		// Skipped by a stop, which would otherwise outlast the test.
		linger: if stop { Duration::MAX } else { Duration::ZERO },
		..Default::default()
	};
	let (mut stdin, reader) = tokio::io::duplex(input.len());
	stdin.write_all(input).await.unwrap();
	let mut import = std::pin::pin!(decode(decoder, catalog, reader, publication));
	assert!(futures_util::poll!(&mut import).is_pending(), "ended with stdin open");

	let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
	let names = (catalog.video.renditions.into_keys())
		.chain(catalog.audio.renditions.into_keys())
		.chain(catalog.text.renditions.into_keys())
		.chain(catalog.ext.mpegts.passthrough.map(|passthrough| passthrough.track));
	let mut tracks = Vec::new();
	for name in names {
		let history = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::ALL.with_order(moq_net::track::Order::Ascending)]);
		tracks.push(consumer.track(&name).unwrap().subscribe(history).await.unwrap());
	}
	assert!(!tracks.is_empty(), "a catalog with no track");

	if stop {
		signal.stop();
	} else {
		drop(stdin);
	}
	import.await.unwrap();

	let mut read = Vec::new();
	for mut track in tracks {
		let mut frames = Vec::new();
		while let Some(mut group) = track.recv_group().await.expect("the track ends cleanly") {
			while let Some(frame) = group.read_frame().await.unwrap() {
				frames.push(frame.payload);
			}
		}
		read.push(frames);
	}
	while catalogs.next().await.expect("the catalog ends cleanly").is_some() {}
	read
}

/// A signal mid-stream ends every track and the catalog cleanly, at once.
#[tokio::test(start_paused = true)]
async fn stopping_mid_stream_finishes_what_was_declared() {
	const MP4: &[u8] = include_bytes!("../../../moq-mux/src/container/mp4/test_data/faststart.mp4");
	for (name, format, input) in [
		("ts", PublishFormat::Ts { program: None }, BBB),
		("passthrough", PublishFormat::TsPassthrough { pcr_pid: None }, KYRION),
		("mp4", PublishFormat::Mp4, &MP4[..MP4.len() * 3 / 4]),
		// The second cue is still held for its end.
		("fmp4", PublishFormat::Fmp4 { cmaf: false }, &ttml(false, &[0, 1_000])),
	] {
		let tracks = imported(&format, input, true).await;
		assert!(tracks.iter().all(|frames| !frames.is_empty()), "{name}");
	}
}

/// A signal can land inside a frame, whose bytes so far are no frame. The end of the input
/// flushes the same bytes, as a file's last frame has nothing after it.
#[tokio::test(start_paused = true)]
async fn stopping_mid_frame_drops_the_cut_frame() {
	for (name, format, input) in [
		("h264", PublishFormat::H264, h264_cut().as_slice()),
		("ts", PublishFormat::Ts { program: None }, ts_cut()),
	] {
		let stopped = imported(&format, input, true).await.remove(0);
		let mut ended = imported(&format, input, false).await.remove(0);
		assert!(!stopped.is_empty(), "{name}");
		ended.pop().expect("the cut frame");
		assert_eq!(stopped, ended, "{name}");
	}
}

/// A signal before the input declared a track is a clean end, and announces nothing.
#[tokio::test(start_paused = true)]
async fn stopping_before_any_track_is_clean_and_unannounced() {
	use tokio::io::AsyncWriteExt;

	const MP4: &[u8] = include_bytes!("../../../moq-mux/src/container/mp4/test_data/faststart.mp4");
	let programs = two_programs();
	for (name, format, input) in [
		("ts", PublishFormat::Ts { program: None }, &BBB[..0]),
		("ts", PublishFormat::Ts { program: None }, &BBB[..188]),
		("fmp4", PublishFormat::Fmp4 { cmaf: false }, &AV1[..0]),
		("fmp4", PublishFormat::Fmp4 { cmaf: false }, &AV1[..8]),
		("mp4", PublishFormat::Mp4, &MP4[..0]),
		("mp4", PublishFormat::Mp4, &MP4[..8]),
		// Every program, short of the PAT and then of any media.
		("ts programs", PublishFormat::Ts { program: Some(0) }, &programs[..100]),
		(
			"ts programs",
			PublishFormat::Ts { program: Some(0) },
			&programs[..3 * 188],
		),
	] {
		let origin = moq_tokio::origin::spawn();
		let mut announced = origin.consume().announced();
		let publish = match format {
			PublishFormat::Ts { program: Some(0) } => {
				Publish::ts_programs(origin.clone(), moq_net::Path::from_static("demo"), Default::default())
			}
			_ => stdin(&origin, &format),
		};
		let pending = publish.route.clone().map(|route| Pending::new(route).unwrap());
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let stop = moq_mux::Stop::default();
		let publication = Publication {
			stop: stop.clone(),
			broadcast: publish.broadcast,
			pending,
			..Default::default()
		};
		let (mut stdin, reader) = tokio::io::duplex(input.len().max(1));
		stdin.write_all(input).await.unwrap();
		let mut import = std::pin::pin!(decode(decoder, catalog, reader, publication));
		assert!(futures_util::poll!(&mut import).is_pending(), "{name}");
		stop.stop();
		import.await.unwrap();
		let event = kio::clock::timeout(Duration::from_millis(50), announced.next()).await;
		assert!(event.is_err(), "{name}: announced an empty broadcast: {event:?}");
	}
}

/// Read `broadcast` as a player does, its final catalog and then the video it lists, returning
/// how many video frames arrive before the track ends.
async fn watch(broadcast: moq_net::broadcast::Consumer) -> usize {
	let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
	let mut last = None;
	while let Some(catalog) = catalogs.next().await.expect("the catalog ends cleanly") {
		last = Some(catalog.value);
	}
	let last = last.expect("a catalog");
	assert_eq!((last.video.renditions.len(), last.audio.renditions.len()), (1, 1));
	let name = last.video.renditions.into_keys().next().unwrap();
	let mut track = broadcast.track(&name).unwrap().subscribe(None).await.unwrap();
	let mut frames = 0;
	while let Some(mut group) = track.recv_group().await.expect("the video ends cleanly") {
		while group.read_frame().await.unwrap().is_some() {
			frames += 1;
		}
	}
	frames
}

/// A finished import serves its media for the linger, to subscribers that request it only after
/// the final catalog: one attached before EOF, one arriving right after, and one arriving just
/// before the deadline. The import then returns, and its path stops routing.
#[tokio::test(start_paused = true)]
async fn a_finished_import_serves_its_tracks_for_the_linger() {
	use tokio::io::AsyncWriteExt;

	const LINGER: Duration = Duration::from_secs(30);
	/// About one second of HEVC and Opus.
	const SHORT: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts")
		.split_at(256 * 188)
		.0;

	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announced = consumer.announced();
	let publish = stdin(&origin, &PublishFormat::Ts { program: None });
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("expected a stream source");
	};
	let publication = Publication {
		broadcast: publish.broadcast,
		linger: LINGER,
		..Default::default()
	};
	let (mut input, reader) = tokio::io::duplex(SHORT.len());
	input.write_all(SHORT).await.unwrap();
	let mut import = std::pin::pin!(decode(decoder, catalog, reader, publication));
	assert!(futures_util::poll!(&mut import).is_pending(), "ended with stdin open");
	let event = announced.next().await.expect("origin closed");
	assert!(matches!(event, moq_net::announce::Event::Present(_)), "{event:?}");
	let mut attached = std::pin::pin!(watch(consumer.request("demo", None).await.unwrap()));
	assert!(
		futures_util::poll!(&mut attached).is_pending(),
		"the catalog ended before EOF"
	);

	drop(input);
	let ended = kio::clock::now();
	let watching = async {
		let attached = attached.await;
		assert!(attached > 0, "the attached subscriber received no video");
		let prompt = watch(consumer.request("demo", None).await.unwrap()).await;
		assert_eq!(prompt, attached, "a subscriber right after EOF");

		kio::clock::sleep_until(ended.checked_add(LINGER - Duration::from_secs(1)).unwrap()).await;
		let late = watch(consumer.request("demo", None).await.unwrap()).await;
		assert_eq!(late, attached, "a subscriber just before the deadline");
	};
	tokio::select! {
		res = &mut import => panic!("the import returned before its linger: {res:?}"),
		() = watching => {}
	}

	import.await.unwrap();
	assert_eq!(kio::clock::now() - ended, LINGER);
	let expired = consumer.request("demo", None).await;
	assert!(
		matches!(expired, Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))),
		"still routed past the linger"
	);
}

/// `export ts` succeeds once an import it reads ends at EOF or on the first signal, and fails
/// once the import is dropped mid-stream, either way after waiting out its follow.
#[tokio::test(start_paused = true)]
async fn an_export_fails_only_when_its_import_is_dropped() {
	use crate::subscribe::{ExportMode, Subscribe, SubscribeArgs, TsMode};
	use tokio::io::AsyncWriteExt;

	#[derive(Clone, Copy, Debug, PartialEq)]
	enum End {
		Eof,
		Signal,
		Drop,
	}
	const FOLLOW: Duration = Duration::from_secs(10);
	/// 5 s of H.265 and Opus at a constant 400 kb/s.
	const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");

	for end in [End::Eof, End::Signal, End::Drop] {
		let origin = moq_tokio::origin::spawn();
		let format = PublishFormat::Ts { program: None };
		let publish = stdin(&origin, &format);
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected stdin");
		};
		let stop = moq_mux::Stop::default();
		let publication = Publication {
			stop: stop.clone(),
			linger: Duration::from_secs(1),
			..Default::default()
		};
		let (mut stdin, input) = tokio::io::duplex(CLIP.len());

		let import = async {
			let mut import = Box::pin(decode(decoder, catalog, input, publication));
			// About real time.
			let feed = async {
				for chunk in CLIP.chunks(188 * 40) {
					stdin.write_all(chunk).await.unwrap();
					kio::clock::sleep(Duration::from_millis(150)).await;
				}
			};
			tokio::select! {
				ended = &mut import => panic!("{end:?}: the import ended with stdin open: {ended:?}"),
				() = feed => {}
			}
			let ended = kio::clock::now();
			match end {
				End::Eof => {
					drop(stdin);
					import.await.unwrap();
				}
				End::Signal => {
					stop.stop();
					import.await.unwrap();
				}
				End::Drop => drop(import),
			}
			ended
		};
		let export = async {
			let consumer = origin.consume();
			let mut following = consumer.follow("demo", None).unwrap();
			let resolved = following.available().await.unwrap().unwrap();
			let args = SubscribeArgs {
				mode: ExportMode::Ts {
					delay: None,
					follow: FOLLOW,
					stitch: false,
					mode: TsMode::Semantic {
						mux_rate: None,
						tracks: Vec::new(),
					},
				},
				catalog: None,
				select: Default::default(),
			};
			let source = moq_mux::Source::new(consumer, resolved);
			let mut output = Vec::new();
			let result = Subscribe::new(source, moq_mux::catalog::CatalogFormat::Hang)
				.run(args, &mut output)
				.await;
			(result, output, kio::clock::now())
		};
		let (ended, (result, output, exited)) = tokio::join!(import, export);
		assert!(!output.is_empty(), "{end:?}: the export wrote media: {result:?}");
		assert_eq!(result.is_err(), end == End::Drop, "{end:?}: {result:?}");
		assert!(exited - ended >= FOLLOW, "{end:?}: exited after {:?}", exited - ended);
	}
}

/// An fMP4 import whose last TTML cue has no duration, so nothing ever ends it, fails: the
/// other tracks finish, but `moq import` exits non-zero naming the failed one.
#[tokio::test(start_paused = true)]
async fn an_unended_last_cue_fails_the_import() {
	let origin = moq_tokio::origin::spawn();
	let publish = stdin(&origin, &PublishFormat::Fmp4 { cmaf: false });
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("expected a stream source");
	};
	let publication = Publication {
		broadcast: publish.broadcast,
		..Default::default()
	};
	let err = decode(decoder, catalog, &ttml(true, &[0])[..], publication)
		.await
		.unwrap_err();
	assert!(err.to_string().starts_with("tracks failed: "), "{err:#}");
}

/// A stdin import announces only once its input has declared its tracks, so whoever
/// resolves the broadcast the moment it is announced finds them (#4352).
#[tokio::test(start_paused = true)]
async fn an_import_announces_once_its_input_declares_its_tracks() {
	// Longer than the two seconds a TS import measures its mux rate over.
	const TS: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
	const MP4: &[u8] = include_bytes!("../../../moq-mux/src/container/mp4/test_data/bframes.mp4");
	for (format, input) in [
		(PublishFormat::Ts { program: None }, TS),
		(PublishFormat::TsPassthrough { pcr_pid: None }, TS),
		(PublishFormat::Fmp4 { cmaf: false }, AV1),
		(PublishFormat::Fmp4 { cmaf: true }, AV1),
		(PublishFormat::Mp4, MP4),
	] {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let mut announced = consumer.announced();
		let publish = stdin(&origin, &format);
		// A TS import announces through its own route.
		let pending = publish.route.clone().map(|route| Pending::new(route).unwrap());
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let (mut stdin, input_end) = tokio::io::duplex(input.len());
		let publication = Publication {
			pending,
			..Default::default()
		};
		let mut import = std::pin::pin!(decode(decoder, catalog, input_end, publication));

		tokio::select! {
			res = &mut import => panic!("the import returned before its input ended: {res:?}"),
			event = kio::clock::timeout(Duration::from_secs(5), announced.next()) => {
				assert!(event.is_err(), "announced before any input: {event:?}");
			}
		}

		tokio::io::AsyncWriteExt::write_all(&mut stdin, input).await.unwrap();
		let resolved = tokio::select! {
			res = &mut import => panic!("the import returned before its input ended: {res:?}"),
			_ = kio::clock::sleep(Duration::from_secs(30)) => panic!("never announced"),
			resolved = async {
				let event = announced.next().await.expect("origin closed");
				assert!(matches!(event, moq_net::announce::Event::Present(_)), "{event:?}");
				let broadcast = consumer.request("demo", None).await.unwrap();
				let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&broadcast).await.unwrap();
				let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
				// A passthrough carries the multiplex on one track, named in the mpegts section.
				let name = match catalog.ext.mpegts.passthrough {
					Some(passthrough) => passthrough.track,
					None => catalog.video.renditions.keys().next().expect("a video rendition").clone(),
				};
				broadcast.track(&name).unwrap().subscribe(None).await
			} => resolved,
		};
		assert!(resolved.is_ok(), "the announced track serves: {:?}", resolved.err());

		drop(stdin);
		import.await.unwrap();
	}
}

/// A stdin failure fails the publish and ends the catalog in error rather than cleanly.
#[tokio::test(start_paused = true)]
async fn a_stdin_failure_ends_the_catalog_unfinished() {
	struct Broken;
	impl tokio::io::AsyncRead for Broken {
		fn poll_read(
			self: std::pin::Pin<&mut Self>,
			_cx: &mut std::task::Context<'_>,
			_buf: &mut tokio::io::ReadBuf<'_>,
		) -> std::task::Poll<std::io::Result<()>> {
			std::task::Poll::Ready(Err(std::io::Error::other("stdin failed")))
		}
	}
	let (publish, consumer) = ts_stdin();
	let mut catalog_reader = consumer
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("stream source");
	};
	let err = decode(decoder, catalog, Broken, Publication::default())
		.await
		.unwrap_err();
	assert_eq!(err.to_string(), "stdin failed");
	let ended = catalog_reader.recv_group().await;
	assert!(ended.is_err(), "{:?}", ended.map(|group| group.map(|_| ())));
}

/// A source whose clock steps back republishes the path under a new identity, announced once
/// its catalog goes out, with the sections the first identity's catalog carried. The new
/// catalog reuses the first identity's mux rate, so an export of it pads without a fresh
/// measurement window.
#[tokio::test(start_paused = true)]
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
async fn a_clock_step_republishes_under_a_new_identity() {
	// 5 s of H.264 and AAC at a constant 400 kb/s, its clock on PID 0x100.
	const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");
	// Its first 1.5 s: short of a measurement window, so only a reused rate is in the catalog.
	const HEAD: &[u8] = CLIP.split_at(400 * 188).0;
	let mut flag = vec![0x47, 0x01, 0x00, 0x20, 183, 0x80];
	flag.resize(188, 0xff);

	let origin = moq_tokio::origin::spawn();
	let mut announced = origin.consume().announced();
	let first = moq_net::Identity::random();
	let publish = Publish::stdin(
		&origin,
		"demo",
		first.clone(),
		&PublishFormat::Ts { program: None },
		Default::default(),
	)
	.unwrap()
	.with_echo(hang::catalog::Echo::new(
		moq_net::path::Relative::new("viewer").unwrap(),
	))
	.unwrap();
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("expected a stream source");
	};
	let publication = Publication {
		sections: publish.sections,
		..Default::default()
	};
	let (mut stdin, input_end) = tokio::io::duplex(2 * CLIP.len() + flag.len());
	let mut import = std::pin::pin!(decode(decoder, catalog, input_end, publication));

	// The identity of the next identity announced on the path.
	let mut next = async |import: &mut std::pin::Pin<&mut _>| {
		tokio::select! {
			res = import => panic!("the import returned before its input ended: {res:?}"),
			_ = kio::clock::sleep(Duration::from_secs(30)) => panic!("never announced"),
			identity = async {
				loop {
					use moq_net::announce::Event;
					if let Event::Present(announce) = announced.next().await.unwrap() {
						break announce.route.identity().clone();
					}
				}
			} => identity,
		}
	};
	tokio::io::AsyncWriteExt::write_all(&mut stdin, CLIP).await.unwrap();
	assert_eq!(next(&mut import).await, first);
	let broadcast = origin.consume().request("demo", None).await.unwrap();
	let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&broadcast).await.unwrap();
	let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
	let rate = catalog
		.ext
		.mpegts
		.mux_rate
		.expect("the first identity measured its rate");
	drop(catalogs);

	// The encoder restarts its clock and plays the clip again: a rewind, flagged.
	tokio::io::AsyncWriteExt::write_all(&mut stdin, &[&flag[..], HEAD].concat())
		.await
		.unwrap();
	assert_ne!(next(&mut import).await, first, "the new identity has its own identity");
	let broadcast = origin.consume().request("demo", None).await.unwrap();
	let mut catalogs = hang::catalog::Catalog::<ts::Ext>::subscribe(&broadcast).await.unwrap();
	let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
	assert!(catalog.echo.is_some(), "the new identity solicits feedback too");
	assert_eq!(
		catalog.ext.mpegts.mux_rate,
		Some(rate),
		"the new identity reuses the rate"
	);
	// Its first group is already out with the catalog.
	let (name, _) = catalog.video.renditions.iter().next().expect("a video rendition");
	let mut track = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
	track
		.recv_group()
		.await
		.unwrap()
		.expect("the new identity's first group");
	drop(stdin);
	import.await.unwrap();
}

/// An unflagged rewind puts its leading PAT/PMT before the step. The replacement carries no
/// program map over, so it starts at the source's next keyframe after the tables repeat. A
/// live stitched export joins that first group, rather than waiting for a later one, and the
/// old program drains through the cut.
#[tokio::test(start_paused = true)]
async fn a_stitched_republish_joins_the_first_group() {
	use mpeg2ts::pes::{PesPacketReader, ReadPesPacket};
	use mpeg2ts::ts::TsPacketReader;
	use std::task::Poll;

	const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");
	let origin = moq_tokio::origin::spawn();
	let mut announced = origin.consume().announced();
	let publish = stdin(&origin, &PublishFormat::Ts { program: None });
	let Source::Stream { decoder, catalog } = publish.source else {
		panic!("a stream source");
	};
	let mut identity = Identity {
		decoder,
		catalog,
		pending: None,
		control: None,
		broadcast: None,
		report: None,
	};
	let mut log = ts::stats::Log::default();
	let mut follower = None;
	let mut listed = false;
	let mut output = [Vec::new(), Vec::new()];
	for chunk in CLIP.iter().chain(CLIP).copied().collect::<Vec<_>>().chunks(8 * 188) {
		if let Some(republished) = feed(&mut identity.decoder, &mut identity.pending, chunk).unwrap() {
			identity
				.republished(&Sections::default(), republished, &mut log)
				.unwrap();
		}
		while let Some(event) = announced.try_next() {
			listed |= matches!(event, moq_net::announce::Event::Present(_));
		}
		if follower.is_none() && listed {
			let export = open_export(
				resolved(&origin, "demo").await,
				CatalogFormat::Hang,
				Duration::from_secs(1),
			)
			.await
			.unwrap();
			follower = Some(
				ts::Follower::new(export)
					.unwrap()
					.with_follow(Duration::from_secs(30))
					.with_stitch(true),
			);
		}
		if let Some(follower) = &mut follower {
			loop {
				match follower.poll_next(&kio::Waiter::noop()) {
					Poll::Ready(Ok(Some(frame))) => {
						output[follower.export().discontinuity() as usize].extend_from_slice(&frame.payload)
					}
					Poll::Ready(end) => panic!("a live feed ended: {end:?}"),
					Poll::Pending => break,
				}
			}
		}
		tokio::time::advance(Duration::from_micros(30_080)).await;
	}
	let Identity {
		decoder,
		mut catalog,
		control,
		broadcast,
		pending,
		report,
	} = identity;
	let decoder = decoder.finish().unwrap();
	catalog.finish().unwrap();
	drop((decoder, catalog, control, broadcast, pending, report));
	let mut follower = follower.unwrap();
	while let Some(frame) = follower.next().await.unwrap() {
		output[follower.export().discontinuity() as usize].extend_from_slice(&frame.payload);
	}
	assert_eq!(follower.export().discontinuity(), 1, "one program switch");
	let pictures = |bytes: &[u8]| {
		let mut reader = PesPacketReader::new(TsPacketReader::new(std::io::Cursor::new(bytes)));
		let mut pictures = Vec::new();
		while let Some(pes) = reader.read_pes_packet().unwrap() {
			if !pes.header.stream_id.is_video() {
				continue;
			}
			let mut payload = BytesMut::from(pes.data.as_slice());
			let mut nals = moq_mux::codec::annexb::NalIterator::new(&mut payload);
			// HEVC slices only: the export may repeat parameter sets at a keyframe.
			let mut slices = Vec::new();
			let mut keyframe = false;
			let mut all: Vec<_> = nals.by_ref().map(Result::unwrap).collect();
			all.extend(nals.flush().unwrap());
			for nal in all {
				let kind = (nal[0] >> 1) & 0x3f;
				if kind < 32 {
					keyframe |= (16..=23).contains(&kind);
					slices.push(nal);
				}
			}
			pictures.push((pes.header.pts.unwrap().as_u64(), keyframe, slices));
		}
		pictures
	};
	let source = pictures(CLIP);
	let keyframes: Vec<_> = source.iter().filter(|picture| picture.1).collect();
	assert!(
		keyframes.len() >= 2 && keyframes[0].2 != keyframes[1].2,
		"the clip has a second, distinct group"
	);
	let replacement = pictures(&output[1]);
	assert_eq!(
		replacement.first().map(|picture| &picture.2),
		Some(&keyframes[1].2),
		"the export joins the replacement's first group: the source's second keyframe"
	);
	// Compare picture bytes: Hang normalizes PTS to microseconds, which can lose a 90 kHz tick.
	assert_eq!(
		pictures(&output[0])
			.iter()
			.max_by_key(|picture| picture.0)
			.map(|picture| &picture.2),
		source.iter().max_by_key(|picture| picture.0).map(|picture| &picture.2),
		"the old program drains through the cut"
	);
}

/// Input that ends before declaring any track fails, rather than announcing a broadcast
/// with nothing in it. These inputs hold only metadata (a PMT, an FLV header, an AUD)
/// that configures no track.
#[tokio::test(start_paused = true)]
async fn an_import_with_no_track_fails_unannounced() {
	let tables = two_programs()[..3 * 188].to_vec();
	let flv_header = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
	let aud = vec![0, 0, 0, 1, 9, 0xf0];
	for (format, input) in [
		(PublishFormat::Ts { program: None }, Vec::new()),
		(PublishFormat::Ts { program: Some(1) }, tables),
		(PublishFormat::Flv, flv_header),
		(PublishFormat::H264, aud),
	] {
		let origin = moq_tokio::origin::spawn();
		let mut announced = origin.consume().announced();
		let publish = stdin(&origin, &format);
		// A TS import announces through its own route.
		let pending = publish.route.clone().map(|route| Pending::new(route).unwrap());
		let Source::Stream { decoder, catalog } = publish.source else {
			panic!("expected a stream source");
		};
		let publication = Publication {
			pending,
			..Default::default()
		};
		let err = decode(decoder, catalog, &input[..], publication).await.unwrap_err();
		assert!(err.to_string().contains("declared"), "{err:#}");
		let event = kio::clock::timeout(Duration::from_secs(1), announced.next()).await;
		assert!(event.is_err(), "announced an empty broadcast: {event:?}");
	}
}

/// A PAT listing two programs, then one MP2 PES of each: program 1 on PID `0x61` at 1 s
/// with fill bytes `0xAA`/`0xBB`, program 2 on PID `0x71` an hour later with `0xCC`/`0xDD`.
pub(crate) fn two_programs() -> Vec<u8> {
	use mpeg2ts::es::StreamType;
	use mpeg2ts::ts::payload::{Pat, Pmt};
	use mpeg2ts::ts::{
		ContinuityCounter, EsInfo, Pid, ProgramAssociation, TransportScramblingControl, TsHeader, TsPacket,
		TsPacketWriter, TsPayload, VersionNumber, WriteTsPacket,
	};

	let write = |out: &mut Vec<u8>, pid: u16, payload: TsPayload| {
		let packet = TsPacket {
			header: TsHeader {
				transport_error_indicator: false,
				transport_priority: false,
				pid: Pid::new(pid).unwrap(),
				transport_scrambling_control: TransportScramblingControl::NotScrambled,
				continuity_counter: ContinuityCounter::default(),
			},
			adaptation_field: None,
			payload: Some(payload),
		};
		TsPacketWriter::new(out).write_ts_packet(&packet).unwrap();
	};
	let programs = [
		(1, 0x100, 0x61, 90_000, [0xAA, 0xBB]),
		(2, 0x200, 0x71, 3_601 * 90_000, [0xCC, 0xDD]),
	];

	let mut out = Vec::new();
	let pat = Pat {
		transport_stream_id: 1,
		version_number: VersionNumber::default(),
		table: programs
			.iter()
			.map(|&(program_num, pmt_pid, ..)| ProgramAssociation {
				program_num,
				program_map_pid: Pid::new(pmt_pid).unwrap(),
			})
			.collect(),
	};
	write(&mut out, Pid::PAT, TsPayload::Pat(pat));
	for &(program_num, pmt_pid, es_pid, ..) in &programs {
		let pmt = Pmt {
			program_num,
			pcr_pid: Some(Pid::new(es_pid).unwrap()),
			version_number: VersionNumber::default(),
			program_info: Vec::new(),
			es_info: vec![EsInfo {
				stream_type: StreamType::Mpeg1Audio,
				elementary_pid: Pid::new(es_pid).unwrap(),
				descriptors: Vec::new(),
			}],
		};
		write(&mut out, pmt_pid, TsPayload::Pmt(pmt));
	}
	for &(_, _, es_pid, pts, fills) in &programs {
		out.extend(mp2_pes_packet(es_pid, pts, fills));
	}
	out
}

/// One TS packet on `pid` holding a PES of two MP2 frames at `pts`, the second confirming
/// the first so the legacy path publishes it.
fn mp2_pes_packet(pid: u16, pts: u64, fills: [u8; 2]) -> Vec<u8> {
	let mut payload = Vec::new();
	for fill in fills {
		let mut frame = vec![0xFF, 0xF5, 0x18, 0xC0];
		frame.resize(72, fill);
		payload.extend(frame);
	}
	let mut pes = vec![0x00, 0x00, 0x01, 0xc0];
	let len = 3 + 5 + payload.len();
	pes.extend([(len >> 8) as u8, len as u8, 0x80, 0x80, 0x05]);
	pes.extend([
		0x21 | (((pts >> 30) & 0x07) << 1) as u8,
		(pts >> 22) as u8,
		0x01 | (((pts >> 15) & 0x7f) << 1) as u8,
		(pts >> 7) as u8,
		0x01 | ((pts & 0x7f) << 1) as u8,
	]);
	pes.extend(payload);

	let stuffing = 184 - 1 - pes.len();
	let mut packet = vec![0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x30, stuffing as u8];
	if stuffing > 0 {
		packet.push(0x00);
		packet.resize(5 + stuffing, 0xff);
	}
	packet.extend(pes);
	assert_eq!(packet.len(), 188);
	packet
}

/// Plain `import ts` refuses a multiplex, naming its programs and the flag that picks one.
#[test]
fn a_multiplex_is_refused_with_the_programs_and_the_flag() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let (mut publish, _) = ts_stdin();
	let Source::Stream { decoder, .. } = &mut publish.source else {
		panic!("expected a stream source");
	};
	let err = format!("{:#}", decoder.decode_chunk(&two_programs()).unwrap_err());
	assert!(err.contains("--program") && err.contains("programs (1, 2)"), "{err}");
}

/// Read the first frame of a verbatim track back as raw bytes.
async fn read_frame(consumer: &moq_net::broadcast::Consumer, name: &str) -> Vec<u8> {
	let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut reader = Consumer::new(track, Wire::legacy(moq_mux::container::Kind::Data));
	let frame = kio::clock::timeout(Duration::from_secs(1), next_frame(&mut reader))
		.await
		.expect("verbatim read timed out");
	frame.payload.to_vec()
}

/// The next frame, passing over gaps and ends.
async fn next_frame<C: moq_mux::container::Container>(reader: &mut Consumer<C>) -> moq_mux::container::Frame
where
	C::Error: std::fmt::Debug,
{
	loop {
		let read = reader.read().await.unwrap().expect("a published frame");
		if let moq_mux::container::Read::Frame { frame, .. } = read {
			return frame;
		}
	}
}
