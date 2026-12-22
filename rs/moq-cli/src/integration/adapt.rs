//! A `--listen` publisher encodes for the sessions reading from it: behind a downlink that
//! narrows to a bufferbloated bottleneck and then widens again, its encoder lowers its bitrate
//! and recovers, rather than encoding at one fixed rate into the queue. A viewer behind such a
//! bottleneck slows only the tracks it reads.

use std::process::Stdio;
use std::time::Duration;

use kio::clock::Instant;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::y4m;

const TIMEOUT: Duration = Duration::from_secs(30);
const WIDTH: u32 = 128;
const HEIGHT: u32 = 72;
const FPS: u32 = 30;
/// What the encoder runs at unconstrained.
const BITRATE: u64 = 1_000_000;
/// What the audio encoder runs at.
const AUDIO_BITRATE: u64 = 128_000;
/// The downlink while open, far above the encoder's rate.
const OPEN: u64 = 50_000_000;
/// The bottleneck, well under the encoder's rate.
const NARROW: u64 = 200_000;
/// When the downlink narrows and widens again, from the shaper's start.
const NARROWS: Duration = Duration::from_secs(4);
const WIDENS: Duration = Duration::from_secs(14);
const ENDS: Duration = Duration::from_secs(22);
/// How long after each change the encoder has to settle before it is measured: the send
/// estimate takes about 5s to find the bottleneck, and the grant about as long to ramp back.
const SETTLE: Duration = Duration::from_secs(6);
/// The most a change may take to show: [`SETTLE`], and as long again on a busy host.
const ADAPTS: Duration = Duration::from_secs(12);

/// Two seconds of a scrolling gradient under grain: detailed enough that the encoder spends
/// whatever it is given, yet compressible enough that a lower rate shrinks every picture.
fn grain(path: &std::path::Path) {
	let mut writer = y4m::Writer::new(
		std::io::BufWriter::new(std::fs::File::create(path).unwrap()),
		moq_video::FrameRate::new(FPS, 1).unwrap(),
	);
	let (width, height) = (WIDTH as usize, HEIGHT as usize);
	let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
	let mut grain = || {
		// xorshift64: cheap and deterministic.
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		(state % 32) as usize
	};
	for index in 0..2 * FPS as usize {
		let mut data = vec![128; width * height * 3 / 2];
		for y in 0..height {
			for x in 0..width {
				data[y * width + x] = ((x + 2 * y + 3 * index) % 224 + grain()) as u8;
			}
		}
		let picture = moq_video::I420::new(moq_video::Size::new(WIDTH, HEIGHT), data).unwrap();
		writer.write(&picture).unwrap();
	}
	writer.finish().unwrap();
}

/// The mean frame size received between `from` and `to` after `start`.
fn mean(frames: &[(Instant, usize)], start: Instant, from: Duration, to: Duration) -> usize {
	let window: Vec<usize> = frames
		.iter()
		.filter(|(at, _)| {
			let at = at.saturating_duration_since(start);
			at >= from && at < to
		})
		.map(|(_, size)| *size)
		.collect();
	assert!(!window.is_empty(), "no frames arrived between {from:?} and {to:?}");
	window.iter().sum::<usize>() / window.len()
}

/// Two seconds of noise, so the audio encoder spends its whole bitrate.
fn noise(path: &std::path::Path) {
	let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
	let mut writer = crate::wav::Writer::new(file, 1).unwrap();
	let mut state: u32 = 0x9E37_79B9;
	let samples: Vec<f32> = (0..2 * crate::wav::SAMPLE_RATE)
		.map(|_| {
			state ^= state << 13;
			state ^= state >> 17;
			state ^= state << 5;
			state as f32 / u32::MAX as f32 - 0.5
		})
		.collect();
	writer.write(&samples).unwrap();
	writer.finish().unwrap();
}

/// A `--listen` publisher looping [`grain`].
struct Publisher {
	child: tokio::process::Child,
	addr: std::net::SocketAddr,
	/// Everything it logs, once it is killed.
	log: tokio::task::JoinHandle<String>,
	_directory: tempfile::TempDir,
}

impl Publisher {
	/// Publish [`noise`] beside the video when `audio`, and to the relay at `connect` (its URL
	/// and certificate fingerprint) too.
	async fn spawn(audio: bool, connect: Option<(&url::Url, &str)>) -> Self {
		Self::spawn_with(audio, connect, &[]).await
	}

	/// [`Self::spawn`] with more `capture` arguments.
	async fn spawn_with(audio: bool, connect: Option<(&url::Url, &str)>, capture: &[&str]) -> Self {
		let directory = tempfile::tempdir().unwrap();
		let video = directory.path().join("grain.y4m");
		grain(&video);

		let mut command = super::moq();
		command.env_remove("KIO_DENY_HOST_TIMERS");
		command.env_remove("KIO_DENY_HOST_WALL");
		for (name, _) in std::env::vars_os() {
			if name.to_string_lossy().starts_with("MOQ_") {
				command.env_remove(name);
			}
		}
		command.args([
			"--listen",
			"127.0.0.1:0",
			"--listen-tls-generate",
			"localhost",
			"--auth-public",
			"",
			"--broadcast",
			"demo",
		]);
		if let Some((url, fingerprint)) = connect {
			command.args(["--connect", url.as_str(), "--connect-tls-fingerprint", fingerprint]);
		}
		command.args(["import", "capture", "--software", "--bitrate", &BITRATE.to_string()]);
		command.args(capture);
		if audio {
			let path = directory.path().join("noise.wav");
			noise(&path);
			command
				.args(["--audio-bitrate", &AUDIO_BITRATE.to_string(), "--audio-file"])
				.arg(path);
		} else {
			command.args(["--audio", "off"]);
		}
		let mut child = command
			.args(["--loop", "--video-file"])
			.arg(&video)
			.env("RUST_LOG", "info,moq_video::encode::producer=debug")
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.unwrap();
		let mut lines = BufReader::new(child.stderr.take().unwrap());
		let mut log = String::new();
		let addr = kio::clock::timeout(TIMEOUT, async {
			loop {
				let mut line = String::new();
				assert_ne!(
					lines.read_line(&mut line).await.unwrap(),
					0,
					"moq stopped before listening: {log}"
				);
				log.push_str(&line);
				// The log may be colored, so read the address by its host rather than its field name.
				if line.contains(" listening")
					&& let Some((_, port)) = line.split_once("127.0.0.1:")
				{
					let port: String = port.chars().take_while(char::is_ascii_digit).collect();
					break std::net::SocketAddr::from(([127, 0, 0, 1], port.parse().unwrap()));
				}
			}
		})
		.await
		.expect("listener never bound");
		let log = tokio::spawn(async move {
			lines.read_to_string(&mut log).await.unwrap();
			log
		});
		Self {
			child,
			addr,
			log,
			_directory: directory,
		}
	}

	/// Stop it, returning the lines of its log about what it estimated and encoded at.
	async fn stop(mut self) -> String {
		self.child.kill().await.unwrap();
		let log = self.log.await.unwrap();
		log.lines()
			.filter(|line| line.contains("estimate") || line.contains("grant"))
			.flat_map(|line| [line, "\n"])
			.collect()
	}
}

/// A downlink from `target` starting at `bits_per_second` that passes `burst` bytes at once,
/// with a deep queue: the bottleneck delays before it drops.
async fn downlink(
	target: std::net::SocketAddr,
	bits_per_second: u64,
	burst: u64,
	steps: Vec<moq_shaper::Step>,
) -> moq_shaper::Shaper {
	moq_shaper::Shaper::bind(moq_shaper::Setup {
		config: moq_shaper::Config {
			bind: "127.0.0.1:0".parse().unwrap(),
			target,
			seed: 1,
			up: moq_shaper::Profile::default(),
			down: moq_shaper::Profile {
				rate: Some(moq_shaper::Rate {
					bits_per_second,
					burst,
					queue: Duration::from_millis(200),
				}),
				..Default::default()
			},
		},
		shared: false,
		up: Default::default(),
		down: moq_shaper::Options {
			steps,
			..Default::default()
		},
	})
	.await
	.unwrap()
}

/// One subscriber's session.
struct Viewer {
	broadcast: moq_net::broadcast::Consumer,
	catalog: hang::catalog::Catalog<()>,
	catalogs: hang::catalog::Consumer,
	_connection: moq_tokio::Connection,
}

impl Viewer {
	async fn connect(addr: std::net::SocketAddr) -> Self {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let connecting = async {
			let connection = connect(addr, origin).await.expect("subscriber connects");
			let broadcast = (consumer.follow("demo", None).unwrap().available().await)
				.expect("the broadcast resolves")
				.expect("the origin stays open");
			let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
			let catalog = catalogs.next().await.unwrap().unwrap().value;
			Self {
				broadcast,
				catalog,
				catalogs,
				_connection: connection,
			}
		};
		kio::clock::timeout(TIMEOUT, connecting)
			.await
			.expect("the broadcast never resolved")
	}

	async fn video(&self) -> Frames {
		let name = self.catalog.video.renditions.keys().next().unwrap();
		Frames::read(self.broadcast.track(name).unwrap().subscribe(None).await.unwrap())
	}

	/// The video renditions, each with its width and whether it is offered, widest first.
	fn ladder(&self) -> Vec<(String, u32, bool)> {
		let mut ladder: Vec<_> = (self.catalog.video.renditions.iter())
			.map(|(name, config)| (name.clone(), config.coded_width.unwrap_or_default(), config.enabled))
			.collect();
		ladder.sort_by_key(|(_, width, _)| std::cmp::Reverse(*width));
		ladder
	}

	/// Follow the catalog until the top rendition is offered or not, as `offered`, returning
	/// whether that happened soon enough.
	async fn top_offered(&mut self, offered: bool) -> bool {
		kio::clock::timeout(ADAPTS * 2, async {
			while self.ladder()[0].2 != offered {
				self.catalog = self.catalogs.next().await.unwrap().expect("the catalog ended").value;
			}
		})
		.await
		.is_ok()
	}

	async fn rendition(&self, name: &str) -> Frames {
		Frames::read(self.broadcast.track(name).unwrap().subscribe(None).await.unwrap())
	}

	async fn audio(&self) -> Frames {
		let name = self.catalog.audio.renditions.keys().next().unwrap();
		Frames::read(self.broadcast.track(name).unwrap().subscribe(None).await.unwrap())
	}
}

/// When each frame of a track arrived and its size, unsubscribing on drop.
struct Frames {
	seen: std::sync::Arc<std::sync::Mutex<Vec<(Instant, usize)>>>,
	_reading: tokio::task::JoinSet<()>,
}

impl Frames {
	/// Every group is read at once, so a stale group queued behind a bottleneck never holds up
	/// the newer ones the publisher sends first.
	fn read(mut track: moq_net::track::Subscriber) -> Self {
		let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let frames = seen.clone();
		let mut reading = tokio::task::JoinSet::new();
		reading.spawn(async move {
			let mut groups = tokio::task::JoinSet::new();
			while let Some(mut group) = track.recv_group().await.expect("a group") {
				let frames = frames.clone();
				groups.spawn(async move {
					// A newer group supersedes one stalled behind the bottleneck, ending its read early.
					while let Ok(Some(frame)) = group.read_frame().await {
						frames.lock().unwrap().push((Instant::now(), frame.payload.len()));
					}
				});
				while groups.try_join_next().is_some() {}
			}
			panic!("the looping media ended");
		});
		Self {
			seen,
			_reading: reading,
		}
	}

	fn seen(&self) -> Vec<(Instant, usize)> {
		self.seen.lock().unwrap().clone()
	}

	/// The mean frame size over a second, once `settled` accepts one, or the last once [`ADAPTS`] passes.
	async fn settle(&self, settled: impl Fn(usize) -> bool) -> usize {
		let window = Duration::from_secs(1);
		let start = Instant::now();
		loop {
			kio::clock::sleep(window).await;
			let elapsed = start.elapsed();
			let mean = mean(&self.seen(), start, elapsed.saturating_sub(window), elapsed);
			if settled(mean) || elapsed > ADAPTS {
				return mean;
			}
		}
	}
}

/// Dial the listener through `addr` as a subscriber into `origin`.
async fn connect(
	addr: std::net::SocketAddr,
	origin: moq_net::origin::Producer,
) -> anyhow::Result<moq_tokio::Connection> {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config
		.init(Default::default())?
		.with_subscriber(origin)
		.with_reconnect(false)
		.connect(format!("https://{addr}/").parse::<url::Url>()?)
		.await
		.map_err(Into::into)
}

#[tokio::test]
async fn a_listening_publisher_adapts_to_its_subscriber() {
	// Real processes and sockets, so the clock is the host's.
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let publisher = Publisher::spawn(false, None).await;
	let step = |at, bits_per_second| moq_shaper::Step {
		at,
		bits_per_second: Some(bits_per_second),
		..Default::default()
	};
	let shaper = downlink(
		publisher.addr,
		OPEN,
		16 * 1024,
		vec![step(NARROWS, NARROW), step(WIDENS, OPEN)],
	)
	.await;
	let start = Instant::now();

	let viewer = Viewer::connect(shaper.addr()).await;
	let video = viewer.video().await;
	kio::clock::sleep(ENDS.saturating_sub(start.elapsed())).await;
	let frames = video.seen();
	let published = publisher.stop().await;

	let open = mean(&frames, start, NARROWS - Duration::from_secs(2), NARROWS);
	let narrow = mean(&frames, start, NARROWS + SETTLE, WIDENS);
	let widened = mean(&frames, start, WIDENS + SETTLE, ENDS);
	// What arrived each second, and what the publisher estimated and encoded at, for a failure.
	let mut timeline = format!("mean frame bytes: open {open}, narrow {narrow}, widened {widened}\n");
	for second in 0..ENDS.as_secs() {
		let from = Duration::from_secs(second);
		let window: Vec<_> = frames
			.iter()
			.filter(|(at, _)| (from..from + Duration::from_secs(1)).contains(&at.saturating_duration_since(start)))
			.map(|(_, size)| *size)
			.collect();
		let bytes = window.iter().sum::<usize>();
		timeline.push_str(&format!("{second}s: {} frames, {bytes} bytes\n", window.len()));
	}
	timeline.push_str(&published);
	// A fixed-rate encoder keeps one frame size throughout; an adapting one spends what fits.
	assert!(narrow * 2 < open, "the encoder never lowered: {timeline}");
	assert!(widened > narrow * 2, "the encoder never recovered: {timeline}");
}

/// A congested viewer of the audio alone never slows the video another viewer reads.
#[tokio::test]
async fn a_congested_audio_viewer_leaves_the_video_alone() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let publisher = Publisher::spawn(true, None).await;
	let fast = Viewer::connect(publisher.addr).await;
	a_slow_viewer_slows_only_what_it_reads(publisher, fast).await;
}

/// Publishing both ways, nor does it slow the video the uplink reads.
#[tokio::test]
async fn a_congested_audio_viewer_leaves_the_uplink_alone() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let fixture = moq_relay::test_relay().await.unwrap();
	let ready = fixture.relay.ready();
	let shutdown = fixture.relay.shutdown_trigger().clone();
	let relay = tokio::spawn(Box::pin(fixture.relay.run()));
	ready.wait().await.unwrap();
	let publisher = Publisher::spawn(true, Some((&fixture.url, &fixture.fingerprint))).await;
	let fast = Viewer::connect(fixture.quic).await;
	a_slow_viewer_slows_only_what_it_reads(publisher, fast).await;
	shutdown.start();
	relay.await.unwrap().unwrap();
}

/// `fast` watches everything while a viewer on a link too narrow for the audio plays that,
/// then the video too, then leaves.
async fn a_slow_viewer_slows_only_what_it_reads(publisher: Publisher, fast: Viewer) {
	// Most of what the encoder spends when nothing holds it back.
	let full = (BITRATE / 8 / u64::from(FPS) * 2 / 3) as usize;
	let video = fast.video().await;
	let _audio = fast.audio().await;
	// A packet at a time, or the audio would pass in bursts and look like a wide link.
	let bottleneck = downlink(publisher.addr, AUDIO_BITRATE / 2, 1500, Vec::new()).await;
	let slow = Viewer::connect(bottleneck.addr()).await;
	let slow_audio = slow.audio().await;
	// Long enough for the slow session's estimate to find the bottleneck.
	kio::clock::sleep(SETTLE).await;
	let alone = video.settle(|size| size > full).await;
	assert!(!slow_audio.seen().is_empty(), "the slow viewer heard nothing");

	let slow_video = slow.video().await;
	let shared = video.settle(|size| size * 2 < alone).await;
	drop((slow_audio, slow_video, slow));
	let left = video.settle(|size| size > full).await;

	let published = publisher.stop().await;
	let report = format!("mean frame bytes: alone {alone}, shared {shared}, left {left}\n{published}");
	println!("{report}");
	assert!(alone > full, "a viewer of the audio alone slowed the video: {report}");
	assert!(
		shared * 2 < alone,
		"the encoder never lowered for both viewers: {report}"
	);
	assert!(left > full, "the encoder never recovered: {report}");
}

/// A paused viewer on a slow link never keeps the top rendition from one who joins later.
#[tokio::test]
async fn a_paused_slow_viewer_leaves_the_top_rendition_on_offer() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let publisher = Publisher::spawn_with(false, None, &["--rendition", "low=0.25"]).await;
	// Serialized byte by byte: a link that lets a packet through at once after an idle spell looks
	// far wider than it is to a session sending as little as a paused one does.
	let bottleneck = downlink(publisher.addr, NARROW, 1, Vec::new()).await;
	let mut slow = Viewer::connect(bottleneck.addr()).await;
	let ladder = slow.ladder();
	assert_eq!(ladder.len(), 2, "{ladder:?}");
	let (top, low) = (&ladder[0].0, &ladder[1].0);

	// The slow viewer plays the top rendition until its link switches that off, then pauses.
	let playing = slow.rendition(top).await;
	let off = slow.top_offered(false).await;
	drop(playing);

	let mut fast = Viewer::connect(publisher.addr).await;
	let joined = fast.ladder();
	let _playing = fast.rendition(low).await;
	let offered = fast.top_offered(true).await;

	drop(slow);
	let published = publisher.stop().await;
	let report = format!("off {off}, joined to {joined:?}, offered {offered}\n{published}");
	println!("{report}");
	assert!(off, "the slow link never switched the top rendition off: {report}");
	assert!(offered, "a paused viewer kept the top rendition off: {report}");
}

#[test]
fn only_adapting_imports_accept_feedback_and_only_below_the_resolved_prefix() {
	for source in ["capture", "ts"] {
		let cli = crate::Invocation::try_parse_from([
			"moq",
			"--listen",
			"127.0.0.1:0",
			"--broadcast",
			"room/live",
			"import",
			"--echo-path",
			"viewers",
			source,
		])
		.unwrap();
		let directions = crate::Directions::of(&cli.moq, &cli.stages).unwrap();
		assert!(directions.publish);
		if source == "capture" {
			assert_eq!(
				directions.consume,
				moq_net::Prefixes::from(moq_net::Prefix::try_from("room/viewers").unwrap())
			);
		} else {
			assert!(directions.consume.is_empty());
		}
	}
}

/// The relay can deny the optional return path without losing the contribution.
#[tokio::test]
async fn capture_echo_with_a_publish_only_grant() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let mut config = moq_relay::test_config();
	config.auth.public.clear();
	config.auth.public_publish = vec![moq_auth::Prefix::all()];
	let fixture = moq_relay::TestRelay::start(config).await.unwrap();
	let origin = fixture.relay.cluster().origin.consume();
	let ready = fixture.relay.ready();
	let shutdown = fixture.relay.shutdown_trigger().clone();
	let relay = tokio::spawn(Box::pin(fixture.relay.run()));
	ready.wait().await.unwrap();
	let directory = tempfile::tempdir().unwrap();
	let video = directory.path().join("grain.y4m");
	grain(&video);
	let mut command = super::moq();
	command
		.env_remove("KIO_DENY_HOST_TIMERS")
		.env_remove("KIO_DENY_HOST_WALL");
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(name);
		}
	}
	let mut child = command
		.args([
			"--connect",
			fixture.url.as_str(),
			"--connect-tls-fingerprint",
			&fixture.fingerprint,
			"--broadcast",
			"room/live",
			"import",
			"--echo-path",
			"viewers",
			"capture",
			"--software",
			"--audio",
			"off",
			"--loop",
			"--video-file",
		])
		.arg(&video)
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	let media = async {
		let broadcast = origin
			.follow("room/live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
		let catalog = catalogs.next().await.unwrap().unwrap().value;
		assert_eq!(catalog.echo.unwrap().path.as_str(), "viewers");
		let name = catalog.video.renditions.keys().next().unwrap();
		let mut track = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
		let mut group = track.recv_group().await.unwrap().unwrap();
		assert!(group.read_frame().await.unwrap().is_some());
	};
	tokio::select! {
		result = child.wait() => panic!("capture exited: {result:?}"),
		result = kio::clock::timeout(TIMEOUT, media) => result.expect("no captured media granted"),
	}
	child.kill().await.unwrap();
	shutdown.start();
	relay.await.unwrap().unwrap();
}

/// A cap is passive. The real uplink still probes for a stopped upper rendition.
#[tokio::test]
async fn capped_simulcast_sheds_the_upper_rung() {
	use moq_mux::rate::{Grant, Policy, Target};
	use moq_net::bandwidth::{Allocator, Producer, Rate};

	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let fixture = moq_relay::test_relay().await.unwrap();
	let ready = fixture.relay.ready();
	let shutdown = fixture.relay.shutdown_trigger().clone();
	let relay = tokio::spawn(Box::pin(fixture.relay.run()));
	ready.wait().await.unwrap();
	let publisher = moq_tokio::origin::spawn();
	let route = publisher.route("room", Default::default()).unwrap();
	let track = route
		.broadcast()
		.create_track("hd", moq_net::track::Info::default())
		.unwrap();
	let _reader = track.consume();
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	let connection = config
		.init(Default::default())
		.unwrap()
		.with_publisher(publisher.consume())
		.connect(fixture.url)
		.await
		.unwrap();
	let cap = Producer::new();
	cap.set(Some(Rate::from_bps(300_000))).unwrap();
	let allocator = connection.allocator().capped(&Allocator::new(cap.consume()));
	let max = Rate::from_bps(1_500_000);
	let reservation = allocator.reserve(&track.demand(), max);
	let mut consumer = reservation.consume();
	kio::clock::timeout(TIMEOUT, async {
		while !consumer.probed() {
			consumer.changed().await.unwrap();
		}
	})
	.await
	.expect("the composed grant lost uplink probing");
	let mut policy = Policy::new(max);
	policy.lower = Some(Rate::from_bps(500_000));
	let mut grant = Grant::new(reservation.consume(), policy);
	assert_eq!(grant.next().await.unwrap(), Target::Disabled);
	shutdown.start();
	relay.await.unwrap().unwrap();
}
