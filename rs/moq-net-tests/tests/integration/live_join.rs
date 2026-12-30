//! Viewers joining a live broadcast through a relay, at every point of a group, on a link that takes
//! time to carry one: https://github.com/moq-dev/moq/issues/13269.

use std::time::Duration;

use hang::catalog::{Container, H264, PRIORITY, VideoConfig};
use kio::clock::{now, sleep, sleep_until, timeout};
use moq_mux::Source;
use moq_mux::catalog::{self, CatalogFormat, hang::Wire};
use moq_mux::codec::h264;
use moq_mux::container::{Delay, Frame, Kind, Playout, Read, export, flv, fmp4, mkv};
use moq_net::{Version, broadcast, origin, track};

use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn};

const RATE: u64 = 30;
/// Frames in each two-second group, and the bytes of each frame.
const GOP: u64 = 60;
const SIZE: usize = 1000;
/// Bits per second of media.
const BITRATE: u64 = RATE * SIZE as u64 * 8;
/// Half of a hop's round trip.
const LATENCY: Duration = Duration::from_millis(30);
const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde, 0xad, 0xbe, 0xef];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

fn origin(hop: u64, proxy: bool) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = proxy;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// Have `to` pull everything `from` publishes, at `rate` bits per second behind `queue` when given.
async fn link(
	version: &str,
	from: &origin::Producer,
	to: &origin::Producer,
	bottleneck: Option<(u64, Duration)>,
) -> MockPair {
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	options.latency = LATENCY;
	let pair = connect_mock(options).await;
	if let Some((rate, queue)) = bottleneck {
		pair.server_transport.set_bottleneck(rate, queue);
	}
	pair
}

/// Frame `index`, whose slice names it.
fn frame(index: u64) -> Frame {
	let keyframe = index.is_multiple_of(GOP);
	let mut payload = Vec::with_capacity(SIZE + 64);
	if keyframe {
		for nal in [SPS, PPS] {
			payload.extend_from_slice(&[0, 0, 0, 1]);
			payload.extend_from_slice(nal);
		}
	}
	payload.extend_from_slice(&[0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }, 0x88]);
	payload.extend_from_slice(format!("#{index:06}#").as_bytes());
	payload.resize(SIZE, 0xab);
	Frame::new(
		moq_net::Timestamp::from_micros(index * 1_000_000 / RATE).unwrap(),
		payload,
	)
	.with_keyframe(keyframe)
}

/// The frames named in `bytes`, in order.
fn frames(bytes: &[u8]) -> Vec<u64> {
	bytes
		.windows(8)
		.filter(|w| w[0] == b'#' && w[7] == b'#' && w[1..7].iter().all(u8::is_ascii_digit))
		.map(|w| std::str::from_utf8(&w[1..7]).unwrap().parse().unwrap())
		.collect()
}

/// A broadcast publishing a frame each thirtieth of a second, from frame 0 as the clock starts.
async fn publish(origin: origin::Producer) {
	let route = origin.route("live", Default::default()).unwrap();
	let catalog = catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	let mut config = VideoConfig::new(H264 {
		profile: SPS[1],
		constraints: SPS[2],
		level: SPS[3],
		in_band: true,
	});
	config.coded_width = Some(1280);
	config.coded_height = Some(720);
	config.framerate = Some(RATE as f64);
	config.container = Container::Legacy;
	let track = route
		.broadcast()
		.create_track("video", hang::container::track_info(PRIORITY.video))
		.unwrap();
	let mut media = catalog.video(track, Wire::legacy(Kind::Video), config).unwrap();
	let start = now();
	let mut index = 0;
	loop {
		sleep_until(start.saturating_add(Duration::from_micros(index * 1_000_000 / RATE))).await;
		media.write(frame(index)).unwrap();
		index += 1;
	}
}

#[derive(Clone, Copy, Debug)]
enum Format {
	Fmp4,
	H264,
	Mkv,
	Flv,
	/// A player holding `max` as its buffer.
	Player,
	/// A player holding 200 ms as its buffer, and waiting `max` for a late group.
	Patient,
}

/// What a viewer was handed: each frame, in order.
async fn watch(
	source: Source,
	broadcast: broadcast::Consumer,
	format: Format,
	max: Option<Duration>,
	seconds: u64,
) -> Vec<u64> {
	let catalog: catalog::Consumer = source.catalog(CatalogFormat::Hang).await.unwrap();
	let delay = Delay::default().with_max(max);
	let behind = max.map_or(export::Delay::Unbounded, export::Delay::Fixed);
	let mut out = Vec::new();
	let deadline = now().saturating_add(Duration::from_secs(seconds));
	macro_rules! read {
		($export:expr) => {{
			let mut export = $export;
			while let Ok(chunk) = timeout(deadline.saturating_duration_since(now()), export.next()).await {
				out.extend_from_slice(&chunk.unwrap().expect("a live broadcast"));
			}
		}};
	}
	match format {
		Format::Fmp4 => read!(fmp4::Export::new(source, catalog).with_delay(behind)),
		Format::H264 => read!(h264::Export::new(source, catalog).with_delay(delay)),
		Format::Mkv => read!(mkv::Export::new(source, catalog).with_delay(behind)),
		Format::Flv => read!(flv::Export::new(source, catalog).with_delay(behind)),
		Format::Player | Format::Patient => {
			let min = match format {
				Format::Patient => Some(Duration::from_millis(200)),
				_ => max,
			};
			#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
			let playout = Playout::new(delay.with_min(min), Duration::ZERO);
			let subscription = playout.subscription(track::Range::ALL.into());
			let track = broadcast.track("video").unwrap().subscribe(subscription).await.unwrap();
			let mut reader = playout.consumer(track, Wire::legacy(Kind::Video));
			while let Ok(read) = timeout(deadline.saturating_duration_since(now()), reader.read()).await {
				if let Read::Frame { frame, .. } = read.unwrap().expect("a live broadcast") {
					out.extend_from_slice(&frame.payload);
				}
			}
		}
	}
	frames(&out)
}

/// One viewer joining every 100 ms over a group, each on its own link from the relay, by how far
/// into the group it joined.
async fn sweep(
	version: &'static str,
	format: Format,
	max: Option<Duration>,
	bottleneck: (u64, Duration),
	seconds: u64,
) -> Vec<(u64, Vec<u64>)> {
	let publisher = origin(1, false);
	let relay = origin(2, true);
	let _upstream = link(version, &publisher, &relay, None).await;
	drop(kio::clock::sim::spawn(publish(publisher)));
	sleep(Duration::from_secs(8)).await;

	// The lost-wakeup probe polls every viewer at every stall, over ten times the work, so it gets
	// a quarter of them.
	let every = match std::env::var("KIO_SIM_PROBE").as_deref() {
		Ok("1") => 4,
		_ => 1,
	};
	let mut viewers = Vec::new();
	for step in (0..20).step_by(every) {
		let relay = relay.clone();
		viewers.push(kio::clock::sim::spawn(async move {
			let viewer = origin(100 + step, false);
			let _link = link(version, &relay, &viewer, Some(bottleneck)).await;
			let consumer = viewer.consume();
			let broadcast = consumer
				.follow("live", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let source = Source::new(consumer, broadcast.clone());
			let read = watch(source, broadcast, format, max, seconds).await;
			(step * 100, read)
		}));
		sleep(Duration::from_millis(100) * every as u32).await;
	}
	let mut read = Vec::new();
	for viewer in viewers {
		read.push(viewer.await.unwrap());
	}
	read
}

/// The pairs of frames read one after the other with something missing between them.
fn jumps(read: &[u64]) -> Vec<[u64; 2]> {
	let pairs = read.windows(2).map(|pair| [pair[0], pair[1]]);
	pairs.filter(|[last, next]| *next != last + 1).collect()
}

/// Every viewer is handed whole groups from a keyframe on, with nothing missing between them, on a
/// link quick enough to carry the group it joined on before that expires.
async fn plays_whole_groups(version: &'static str, format: Format, max: Duration) {
	let link = (6 * BITRATE, Duration::from_millis(100));
	for (joined, read) in sweep(version, format, Some(max), link, 3).await {
		assert!(
			read.first().is_some_and(|first| first.is_multiple_of(GOP)) && jumps(&read).is_empty(),
			"joined {joined} ms into a group: {:?}, jumps {:?}",
			read.first(),
			jumps(&read)
		);
	}
}

/// On a link with little to spare over the media and a second of queue, the group a viewer joined on
/// may not fit its budget. It gives that up once at most, for the next group whole, and keeps up
/// from there.
async fn catches_up_once(format: Format, max: Duration) {
	const SECONDS: u64 = 5;
	let link = (BITRATE * 6 / 5, Duration::from_secs(1));
	for (joined, read) in sweep("moq-lite-07", format, Some(max), link, SECONDS).await {
		let (jumps, last) = (jumps(&read), read.last().copied().unwrap_or_default());
		assert!(
			read.first().is_some_and(|first| first.is_multiple_of(GOP))
				&& jumps.len() <= 1
				&& jumps.iter().all(|[_, next]| next.is_multiple_of(GOP)),
			"joined {joined} ms into a group: {:?}, jumps {jumps:?}",
			read.first()
		);
		// An fmp4 fragment is a whole group.
		let live = (8 + SECONDS) * RATE + joined * RATE / 1000;
		assert!(
			last + GOP + RATE >= live,
			"joined {joined} ms into a group: {last} at {live}"
		);
	}
}

/// Without a max delay, every viewer is handed the broadcast from its first frame with nothing
/// missing, and catches up with the live edge.
async fn reads_from_the_start(version: &'static str, format: Format) {
	const SECONDS: u64 = 5;
	let link = (6 * BITRATE, Duration::from_millis(100));
	for (joined, read) in sweep(version, format, None, link, SECONDS).await {
		let last = read.last().copied().unwrap_or_default();
		assert!(
			read.first() == Some(&0) && jumps(&read).is_empty(),
			"joined {joined} ms into a group: {:?}, jumps {:?}",
			read.first(),
			jumps(&read)
		);
		// An fmp4 fragment is a whole group.
		let live = (8 + SECONDS) * RATE + joined * RATE / 1000;
		assert!(
			last + GOP + RATE >= live,
			"joined {joined} ms into a group: {last} at {live}"
		);
	}
}

macro_rules! joins {
	($($name:ident: $play:expr;)*) => {$(
		#[kio::test]
		async fn $name() {
			$play.await;
		}
	)*};
}

const SHORT: Duration = Duration::from_millis(500);
const LONG: Duration = Duration::from_secs(5);

joins! {
	fmp4: plays_whole_groups("moq-lite-07", Format::Fmp4, SHORT);
	fmp4_reaching_back: plays_whole_groups("moq-lite-07", Format::Fmp4, LONG);
	h264: plays_whole_groups("moq-lite-07", Format::H264, SHORT);
	mkv: plays_whole_groups("moq-lite-07", Format::Mkv, SHORT);
	mkv_reaching_back: plays_whole_groups("moq-lite-07", Format::Mkv, LONG);
	flv: plays_whole_groups("moq-lite-07", Format::Flv, SHORT);
	patient_player: plays_whole_groups("moq-lite-07", Format::Patient, Duration::from_secs(1));
	patient_player_reaching_back: plays_whole_groups("moq-lite-07", Format::Patient, LONG);
	player: plays_whole_groups("moq-lite-07", Format::Player, SHORT);
	older_wire: plays_whole_groups("moq-lite-06", Format::Fmp4, SHORT);
	fmp4_from_the_start: reads_from_the_start("moq-lite-07", Format::Fmp4);
	h264_from_the_start: reads_from_the_start("moq-lite-07", Format::H264);
	older_wire_from_the_start: reads_from_the_start("moq-lite-06", Format::Fmp4);
	congested_fmp4: catches_up_once(Format::Fmp4, SHORT);
	congested_player: catches_up_once(Format::Player, SHORT);
}

/// With the random schedule and lost-wakeup probe, the relay delivers the older
/// group first and the viewer runs out of budget after frame 229.
#[test]
fn older_wire_seed_1() {
	kio::clock::sim::run_seeded(1, plays_whole_groups("moq-lite-06", Format::Fmp4, SHORT));
}
