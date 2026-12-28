//! A `--listen` publisher encodes for its best viewer: behind a downlink that narrows to a
//! bufferbloated bottleneck and then widens again, its encoder lowers its bitrate and recovers,
//! rather than encoding at one fixed rate into the queue. A slow viewer beside a faster one
//! affects only itself. With `--connect` too, it encodes for the uplink while the relay reads.
#![cfg(any(feature = "openh264", feature = "kodecs-h264-encode"))]

use std::process::Stdio;
use std::time::Duration;

use kio::clock::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::y4m;

const TIMEOUT: Duration = Duration::from_secs(30);
/// How long the encoder has to open up, lower and recover, inside the minute nextest allows, so a
/// failure still says which it never did.
const ADAPTS: Duration = Duration::from_secs(45);
const WIDTH: u32 = 128;
const HEIGHT: u32 = 72;
const FPS: u32 = 30;
/// What the encoder runs at unconstrained.
const BITRATE: u64 = 1_000_000;
/// The downlink while open, far above the encoder's rate.
const OPEN: u64 = 50_000_000;
/// The bottleneck, well under the encoder's rate.
const NARROW: u64 = 200_000;
/// What the frames are measured over: one group, so a keyframe never skews it.
const WINDOW: Duration = Duration::from_secs(2);
/// The mean frame size that shows the encoder at its open rate: two thirds of its share of
/// [`BITRATE`], as it spends about three quarters.
const FULL: usize = (BITRATE / 8 / FPS as u64 * 2 / 3) as usize;
/// The bytes received in a [`WINDOW`] once the encoder recovers: twice what the bottleneck
/// carries, so only a wider downlink delivers them.
const RECOVERED: usize = (2 * NARROW / 8 * WINDOW.as_secs()) as usize;

/// Two seconds of a scrolling gradient under grain: detailed enough that the encoder spends
/// whatever it is given, yet compressible enough that a lower rate shrinks every picture.
pub(super) fn grain(path: &std::path::Path) {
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

/// The mean frame size of a [`WINDOW`], or `None` if fewer than half its frames arrived, as when
/// they are too big for the bottleneck.
fn mean(window: &[usize]) -> Option<usize> {
	(window.len() as u64 * 2 >= u64::from(FPS) * WINDOW.as_secs()).then(|| window.iter().sum::<usize>() / window.len())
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
	/// Killed on drop.
	_child: tokio::process::Child,
	addr: std::net::SocketAddr,
	/// Everything it has logged.
	log: tokio::sync::watch::Receiver<String>,
	_directory: tempfile::TempDir,
}

impl Publisher {
	/// Publish a `low` rendition and [`noise`] beside the video when `ladder`, and to the relay at
	/// `connect` (its URL and certificate fingerprint) too.
	async fn spawn(ladder: bool, connect: Option<(&str, &str)>) -> Self {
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
			command.args(["--connect", url, "--connect-tls-fingerprint", fingerprint]);
		}
		command.args([
			"import",
			"--report",
			"raw",
			"--software",
			"--bitrate",
			&BITRATE.to_string(),
		]);
		if ladder {
			let path = directory.path().join("noise.wav");
			noise(&path);
			command.args(["--rendition", "low=0.25", "--audio-file"]).arg(path);
		}
		let mut child = command
			.args(["--loop", "--video-file"])
			.arg(&video)
			.env(
				"RUST_LOG",
				"info,moq_net::model::bandwidth=trace,moq_video::encode::producer=debug",
			)
			.env("NO_COLOR", "1")
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.unwrap();
		let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
		let (logged, log) = tokio::sync::watch::channel(String::new());
		tokio::spawn(async move {
			while let Some(line) = lines.next_line().await.unwrap() {
				logged.send_modify(|log| log.extend([line.as_str(), "\n"]));
			}
		});
		let mut listening = log.clone();
		let listening = listening.wait_for(|log| listening_on(log).is_some());
		let addr = match kio::clock::timeout(TIMEOUT, listening).await {
			Ok(Ok(log)) => listening_on(&log).unwrap(),
			_ => panic!("moq never listened: {}", *log.borrow()),
		};
		Self {
			_child: child,
			addr,
			log,
			_directory: directory,
		}
	}

	/// Wait until some session's send estimate is below `rate`, so it has found a bottleneck.
	async fn congested(&self, rate: u64) {
		self.logs("an estimate finding the bottleneck", |log| {
			(log.lines())
				.filter_map(|line| line.split_once("adopted send estimate")?.1.split_once("Some(Rate("))
				.any(|(_, estimate)| {
					let digits: String = estimate.chars().take_while(char::is_ascii_digit).collect();
					digits.parse::<u64>().unwrap() < rate
				})
		})
		.await;
	}

	/// Wait until its log shows `what`.
	async fn logs(&self, what: &str, shown: impl Fn(&str) -> bool) {
		let mut log = self.log.clone();
		let shown = log.wait_for(|log| shown(log));
		if !matches!(kio::clock::timeout(TIMEOUT, shown).await, Ok(Ok(_))) {
			panic!("never logged {what}: {}", self.decisions());
		}
	}

	/// The lines of its log about what it estimated and encoded at.
	fn decisions(&self) -> String {
		(self.log.borrow().lines())
			.filter(|line| line.contains("estimate") || line.contains("grant"))
			.flat_map(|line| [line, "\n"])
			.collect()
	}
}

/// The address a log says the publisher listens on.
fn listening_on(log: &str) -> Option<std::net::SocketAddr> {
	let line = log.lines().find(|line| line.contains(" listening"))?;
	let port = line.split_once("127.0.0.1:")?.1;
	let port: String = port.chars().take_while(char::is_ascii_digit).collect();
	Some(([127, 0, 0, 1], port.parse().unwrap()).into())
}

/// A link's rate that passes `burst` bytes at once, with a deep queue: a bottleneck delays
/// before it drops.
fn limit(bits_per_second: u64, burst: u64) -> moq_shaper::Profile {
	moq_shaper::Profile {
		rate: Some(moq_shaper::Rate {
			bits_per_second,
			burst,
			queue: Duration::from_millis(200),
		}),
		..Default::default()
	}
}

/// A proxy to `target`, unshaped until given a [`limit`].
fn link(target: std::net::SocketAddr) -> moq_shaper::Setup {
	moq_shaper::Setup {
		config: moq_shaper::Config {
			bind: "127.0.0.1:0".parse().unwrap(),
			target,
			seed: 1,
			up: Default::default(),
			down: Default::default(),
		},
		shared: false,
		up: Default::default(),
		down: Default::default(),
	}
}

/// A [`NARROW`] downlink from `target`, one per viewer unless `shared`. It passes no bursts, which
/// a light sender's estimate would take for a wide link: https://github.com/moq-dev/moq/issues/13085.
async fn bottleneck(target: std::net::SocketAddr, shared: bool) -> moq_shaper::Shaper {
	let mut setup = link(target);
	setup.config.down = limit(NARROW, 1);
	setup.shared = shared;
	moq_shaper::Shaper::bind(setup).await.unwrap()
}

/// One subscriber's session.
struct Viewer {
	broadcast: moq_net::broadcast::Consumer,
	catalogs: hang::catalog::Consumer<()>,
	/// The latest catalog read.
	catalog: hang::catalog::Catalog<()>,
	_connection: moq_tokio::Connection,
}

impl Viewer {
	async fn connect(addr: std::net::SocketAddr) -> Self {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let connecting = async {
			let connection = connect(addr, origin).await.expect("subscriber connects");
			// Announced, since a relay may hear of it only after its audience connects.
			let broadcast = (consumer.follow("demo", None).unwrap().available().await)
				.expect("the broadcast resolves")
				.expect("the origin stays open");
			let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
			let catalog = catalogs.next().await.unwrap().unwrap().value;
			Self {
				broadcast,
				catalogs,
				catalog,
				_connection: connection,
			}
		};
		kio::clock::timeout(TIMEOUT, connecting)
			.await
			.expect("the broadcast never resolved")
	}

	async fn read(&self, name: &str) -> Frames {
		Frames::read(self.broadcast.track(name).unwrap().subscribe(None).await.unwrap())
	}

	/// The full-size video, whether or not it is offered.
	async fn video(&self) -> Frames {
		self.read(self.top().0).await
	}

	/// The smaller rendition, always offered, which a player starts on while the full-size one is not.
	async fn low(&self) -> Frames {
		let mut names = self.catalog.video.renditions.keys();
		self.read(names.find(|name| *name != self.top().0).unwrap()).await
	}

	async fn audio(&self) -> Frames {
		self.read(self.catalog.audio.renditions.keys().next().unwrap()).await
	}

	/// The full-size rendition's name, and whether it is offered.
	fn top(&self) -> (&String, bool) {
		let renditions = self.catalog.video.renditions.iter();
		let (name, config) = renditions.max_by_key(|(_, config)| config.coded_width).unwrap();
		(name, config.enabled)
	}

	/// Wait until the full-size rendition is `offered` or not.
	async fn until_top(&mut self, offered: bool) -> Result<(), String> {
		let changing = async {
			while self.top().1 != offered {
				self.catalog = self.catalogs.next().await.unwrap().unwrap().value;
			}
		};
		(kio::clock::timeout(TIMEOUT, changing).await).map_err(|_| format!("the top never became offered={offered}"))
	}

	/// Read `frames` of `track`, failing if the full-size rendition is offered or withdrawn meanwhile.
	async fn steady(&mut self, track: &mut Frames, frames: usize) -> Result<(), String> {
		let top = self.top().1;
		let count = track.seen.len() + frames;
		tokio::select! {
			read = track.until(TIMEOUT, |seen, _| seen.len() >= count) => match read {
				true => Ok(()),
				false => Err(format!("only {} of {count} frames arrived", track.seen.len())),
			},
			flapped = async {
				while self.top().1 == top {
					self.catalog = self.catalogs.next().await.unwrap().unwrap().value;
				}
			} => Err(format!("the top flapped from offered={top}: {flapped:?}")),
		}
	}
}

/// When each frame of a track arrived and its size, unsubscribing on drop.
struct Frames {
	seen: Vec<(Instant, usize)>,
	arrivals: tokio::sync::mpsc::UnboundedReceiver<(Instant, usize)>,
	_reading: tokio::task::JoinSet<()>,
}

impl Frames {
	/// Every group is read at once, so a stale group queued behind a bottleneck never holds up
	/// the newer ones the publisher sends first.
	fn read(mut track: moq_net::track::Subscriber) -> Self {
		let (arrived, arrivals) = tokio::sync::mpsc::unbounded_channel();
		let mut reading = tokio::task::JoinSet::new();
		reading.spawn(async move {
			let mut groups = tokio::task::JoinSet::new();
			while let Ok(Some(mut group)) = track.recv_group().await {
				let arrived = arrived.clone();
				groups.spawn(async move {
					// A newer group supersedes one stalled behind the bottleneck, ending its read early.
					while let Ok(Some(frame)) = group.read_frame().await {
						let _ = arrived.send((Instant::now(), frame.payload.len()));
					}
				});
				while groups.try_join_next().is_some() {}
			}
		});
		Self {
			seen: Vec::new(),
			arrivals,
			_reading: reading,
		}
	}

	/// Take frames until `done` accepts the ones so far, given when the last arrived, returning
	/// whether it did within `timeout`.
	async fn until(&mut self, timeout: Duration, mut done: impl FnMut(&[(Instant, usize)], Instant) -> bool) -> bool {
		let reading = async {
			loop {
				let frame = self.arrivals.recv().await.expect("the looping media ended");
				self.seen.push(frame);
				if done(&self.seen, frame.0) {
					return;
				}
			}
		};
		kio::clock::timeout(timeout, reading).await.is_ok()
	}

	/// Wait for a [`WINDOW`] ending with a frame, all of it after `since`, that `accept` returns
	/// something for, or `None` if none is within `timeout`.
	async fn window<T>(
		&mut self,
		since: Instant,
		timeout: Duration,
		accept: impl Fn(&[usize]) -> Option<T>,
	) -> Option<T> {
		let mut accepted = None;
		self.until(timeout, |frames, end| {
			if end.saturating_duration_since(since) >= WINDOW {
				let window: Vec<_> = frames
					.iter()
					.rev()
					.take_while(|(at, _)| end.saturating_duration_since(*at) < WINDOW)
					.map(|(_, size)| *size)
					.collect();
				accepted = accept(&window);
			}
			accepted.is_some()
		})
		.await;
		accepted
	}

	/// The [`mean`] frame size once `settled` accepts one measured from now on.
	async fn settle(&mut self, settled: impl Fn(usize) -> bool) -> Result<usize, String> {
		let accept = |window: &[usize]| mean(window).filter(|&size| settled(size));
		(self.window(Instant::now(), TIMEOUT, accept).await).ok_or_else(|| "never settled".to_string())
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
	let mut setup = link(publisher.addr);
	setup.config.down = limit(OPEN, 16 * 1024);
	let shaper = moq_shaper::Shaper::bind(setup).await.unwrap();
	let viewer = Viewer::connect(shaper.addr()).await;
	let mut video = viewer.video().await;
	let subscribed = Instant::now();
	let deadline = subscribed.saturating_add(ADAPTS);

	// The rate each of the publisher's reports carries.
	let stats = viewer.catalog.stats.as_ref().expect("--report names its track");
	let stats = viewer.broadcast.track(&stats.track).unwrap();
	let (report, mut reported) = tokio::sync::mpsc::unbounded_channel();
	let mut reporting = tokio::task::JoinSet::new();
	reporting.spawn(async move {
		let mut reports = moq_json::snapshot::Consumer::<hang::stats::Snapshot>::new(
			stats,
			moq_json::snapshot::consumer::Config::default(),
		);
		// The publisher is killed rather than ended.
		while let Ok(Some(next)) = reports.next().await {
			let _ = report.send(next.value.transport.rate);
		}
	});

	let rerate = |bits_per_second| {
		shaper
			.rerate(moq_shaper::ingress::Direction::Down, bits_per_second)
			.unwrap();
		Instant::now()
	};
	let left = || deadline.saturating_duration_since(Instant::now());
	// Each change of the link waits for the frames to show the encoder settled at the last one,
	// however long a slow publisher or its estimate takes: a low sample sends the grant back to
	// its floor, from where it ramps in again.
	let open = |window: &[usize]| mean(window).filter(|&open| open >= FULL);
	let open = check(
		&publisher,
		"the encoder reaches its open rate",
		video.window(subscribed, left(), open).await.ok_or("never"),
	);
	// A fixed-rate encoder keeps one frame size throughout; an adapting one spends what fits.
	let narrowed = rerate(NARROW);
	let narrow = |window: &[usize]| mean(window).filter(|narrow| narrow * 2 < open);
	check(
		&publisher,
		"the encoder lowers",
		video.window(narrowed, left(), narrow).await.ok_or("never"),
	);
	let widened = rerate(OPEN);
	let recovered = |window: &[usize]| (window.iter().sum::<usize>() > RECOVERED).then_some(());
	check(
		&publisher,
		"the encoder recovers",
		video.window(widened, left(), recovered).await.ok_or("never"),
	);

	// With nothing dialed, a report's rate is one its viewer's session estimated. The dip can
	// pass between two reports, so they need not show it.
	let mut rates = Vec::new();
	while let Ok(rate) = reported.try_recv() {
		rates.extend(rate);
	}
	assert!(
		!rates.is_empty(),
		"no report carried a rate:\n{}",
		publisher.decisions()
	);
	for rate in rates {
		assert!(
			publisher.log.borrow().contains(&format!("Rate({rate})")),
			"reported {rate}, which no session estimated:\n{}",
			publisher.decisions()
		);
	}
}

/// Fail with what the publisher estimated and encoded at.
fn check<T>(publisher: &Publisher, stage: &str, result: Result<T, impl std::fmt::Debug>) -> T {
	result.unwrap_or_else(|err| panic!("{stage}: {err:?}\n{}", publisher.decisions()))
}

/// Two viewers of the same video, one on a slow link: the other keeps full quality.
#[tokio::test]
async fn a_slow_viewer_leaves_a_fast_one_at_full_quality() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let publisher = Publisher::spawn(false, None).await;
	let fast = Viewer::connect(publisher.addr).await;
	let mut video = fast.video().await;
	let bottleneck = bottleneck(publisher.addr, false).await;
	let slow = Viewer::connect(bottleneck.addr()).await;
	let _slow_video = slow.video().await;

	publisher.congested(NARROW * 2).await;
	check(
		&publisher,
		"the slow viewer lowered the video",
		video.settle(|size| size > FULL).await,
	);
}

/// Every viewer behind one upload that narrows: the encoder backs off, though one is paused.
#[tokio::test]
async fn a_slow_upload_lowers_the_video() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let publisher = Publisher::spawn(false, None).await;
	let mut setup = link(publisher.addr);
	setup.shared = true;
	setup.config.down = limit(OPEN, 1);
	let upload = moq_shaper::Shaper::bind(setup).await.unwrap();
	let _paused = Viewer::connect(upload.addr()).await;
	let viewer = Viewer::connect(upload.addr()).await;
	let mut video = viewer.video().await;
	check(
		&publisher,
		"the video started low",
		video.settle(|size| size > FULL).await,
	);
	upload.rerate(moq_shaper::ingress::Direction::Down, NARROW).unwrap();
	check(
		&publisher,
		"the encoder never lowered",
		video.settle(|size| size * 2 < FULL).await,
	);
}

/// A viewer that is slow while playing only the audio, or paused, never keeps the full-size
/// rendition from a fast one.
#[tokio::test]
async fn a_slow_viewer_beside_the_video_leaves_the_top_offered() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let publisher = Publisher::spawn(true, None).await;
	let bottleneck = bottleneck(publisher.addr, false).await;
	let mut slow = Viewer::connect(bottleneck.addr()).await;
	let audio = slow.audio().await;
	// Alone, it is the best viewer there is.
	check(&publisher, "alone, playing audio", slow.until_top(false).await);

	let mut fast = Viewer::connect(publisher.addr).await;
	let low = fast.low().await;
	check(&publisher, "beside an audio viewer", fast.until_top(true).await);
	drop((low, fast));
	check(&publisher, "alone again", slow.until_top(false).await);
	drop(audio);
	let mut fast = Viewer::connect(publisher.addr).await;
	let _low = fast.low().await;
	check(&publisher, "beside a paused viewer", fast.until_top(true).await);
	let mut video = fast.video().await;
	check(
		&publisher,
		"the video stayed low",
		video.settle(|size| size > FULL).await,
	);
}

/// A slow viewer that subscribes to the full-size rendition whenever it is offered never makes it
/// flap for a fast one, which gets it back after a pause.
#[tokio::test]
async fn a_viewer_pinned_to_the_top_never_flaps_it() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let publisher = Publisher::spawn(true, None).await;
	let bottleneck = bottleneck(publisher.addr, false).await;
	let mut pinned = Viewer::connect(bottleneck.addr()).await;
	let pinned = tokio::spawn(async move {
		loop {
			let _ = pinned.until_top(true).await;
			let video = pinned.video().await;
			let _ = pinned.until_top(false).await;
			drop(video);
		}
	});
	// Alone it is the best viewer, so the top goes. Only then does the fast one join, or it would
	// take that for a flap.
	publisher
		.logs("the top withdrawn", |log| log.contains("target=Disabled"))
		.await;
	let mut fast = Viewer::connect(publisher.addr).await;
	let low = fast.low().await;
	check(&publisher, "beside a pinned viewer", fast.until_top(true).await);
	let mut video = fast.video().await;
	check(&publisher, "beside a pinned viewer", fast.steady(&mut video, 90).await);

	// A paused viewer's estimate is no longer measured, so it stops counting until it reads again.
	drop((low, video));
	check(&publisher, "beside a paused viewer", fast.until_top(false).await);
	let _low = fast.low().await;
	check(&publisher, "once it resumed", fast.until_top(true).await);
	pinned.abort();
}

/// Publishing to a relay too, a slow direct viewer never lowers what the relay's audience gets.
#[tokio::test]
async fn a_slow_direct_viewer_leaves_a_relay_at_full_quality() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let relay = moq_relay::test_relay().await.unwrap();
	let (quic, url, fingerprint) = (relay.quic, relay.url, relay.fingerprint);
	let mut serving = tokio::task::JoinSet::new();
	serving.spawn(Box::pin(relay.relay.run()));
	let publisher = Publisher::spawn(false, Some((url.as_str(), &fingerprint))).await;
	let audience = Viewer::connect(quic).await;
	let mut video = audience.video().await;
	let bottleneck = bottleneck(publisher.addr, false).await;
	let slow = Viewer::connect(bottleneck.addr()).await;
	let mut slow_video = slow.video().await;

	// Seconds of the bottleneck's capacity, by when its session has long measured it.
	let measured = (NARROW / 8 * 3) as usize;
	let bytes = |seen: &[(Instant, usize)]| seen.iter().map(|(_, size)| size).sum::<usize>();
	assert!(
		slow_video.until(TIMEOUT, |seen, _| bytes(seen) > measured).await,
		"the slow viewer starved"
	);
	check(
		&publisher,
		"the slow viewer lowered the video",
		video.settle(|size| size > FULL).await,
	);
}

/// Publishing to a relay over a slow uplink, a fast direct viewer never raises the video past what
/// the uplink carries.
#[tokio::test]
async fn a_fast_direct_viewer_leaves_a_slow_uplink_in_charge() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let relay = moq_relay::test_relay().await.unwrap();
	let (quic, fingerprint) = (relay.quic, relay.fingerprint);
	let mut serving = tokio::task::JoinSet::new();
	serving.spawn(Box::pin(relay.relay.run()));
	let mut uplink = link(quic);
	uplink.config.up = limit(NARROW, 1);
	let uplink = moq_shaper::Shaper::bind(uplink).await.unwrap();
	let url = format!("https://{}/", uplink.addr());
	let publisher = Publisher::spawn(false, Some((&url, &fingerprint))).await;
	let audience = Viewer::connect(quic).await;
	let _relayed = audience.video().await;
	let fast = Viewer::connect(publisher.addr).await;
	let mut video = fast.video().await;

	check(
		&publisher,
		"the fast viewer raised the video",
		video.settle(|size| size * 2 < FULL).await,
	);
}

/// Publishing to a relay nobody watches through, over a slow uplink, the direct viewers set the
/// video, as they do beside a relay that cannot be reached.
#[tokio::test]
async fn an_idle_relay_leaves_the_direct_viewers_in_charge() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let relay = moq_relay::test_relay().await.unwrap();
	let (quic, fingerprint) = (relay.quic, relay.fingerprint);
	let mut serving = tokio::task::JoinSet::new();
	serving.spawn(Box::pin(relay.relay.run()));
	let mut uplink = link(quic);
	uplink.config.up = limit(NARROW, 1);
	let uplink = moq_shaper::Shaper::bind(uplink).await.unwrap();
	let url = format!("https://{}/", uplink.addr());
	let publisher = Publisher::spawn(false, Some((&url, &fingerprint))).await;
	// The uplink measures its bottleneck, then its audience leaves.
	let audience = Viewer::connect(quic).await;
	let relayed = audience.video().await;
	publisher.congested(NARROW * 2).await;
	drop((relayed, audience));

	let fast = Viewer::connect(publisher.addr).await;
	let mut video = fast.video().await;
	check(
		&publisher,
		"the idle uplink held the video down",
		video.settle(|size| size > FULL).await,
	);
}

/// Publishing to a relay that cannot be reached, the encoder still backs off for its viewers.
#[tokio::test]
async fn an_unreachable_relay_leaves_the_direct_viewers_in_charge() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	// Bound and never answered, so the dial goes nowhere and nothing else takes the port.
	let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let url = format!("https://{}/", silent.local_addr().unwrap());
	let publisher = Publisher::spawn(false, Some((&url, &"00".repeat(32)))).await;
	let mut setup = link(publisher.addr);
	setup.config.down = limit(OPEN, 1);
	let downlink = moq_shaper::Shaper::bind(setup).await.unwrap();
	let viewer = Viewer::connect(downlink.addr()).await;
	let mut video = viewer.video().await;
	check(
		&publisher,
		"the video started low",
		video.settle(|size| size > FULL).await,
	);
	downlink.rerate(moq_shaper::ingress::Direction::Down, NARROW).unwrap();
	check(
		&publisher,
		"the encoder never lowered",
		video.settle(|size| size * 2 < FULL).await,
	);
}
