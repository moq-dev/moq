//! A `--listen` publisher encodes for the session it publishes to: behind a downlink that
//! narrows to a bufferbloated bottleneck and then widens again, its encoder lowers its bitrate
//! and recovers, rather than encoding at one fixed rate into the queue.
#![cfg(any(feature = "openh264", feature = "kodecs-h264-encode"))]

use std::process::Stdio;
use std::time::Duration;

use kio::clock::Instant;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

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
const UNCONSTRAINED: usize = (BITRATE / 8 / FPS as u64 * 2 / 3) as usize;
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

/// The frames received so far, as they arrive.
struct Frames {
	arrivals: tokio::sync::mpsc::UnboundedReceiver<(Instant, usize)>,
	received: Vec<(Instant, usize)>,
	deadline: Instant,
}

impl Frames {
	/// Wait for a [`WINDOW`] ending with a frame, all of it after `since`, that `accept` returns
	/// something for, or `None` once the deadline passes without one.
	async fn window<T>(&mut self, since: Instant, accept: impl Fn(&[usize]) -> Option<T>) -> Option<T> {
		let accepted = async {
			loop {
				let frame = self.arrivals.recv().await.expect("the reader outlives the test");
				self.received.push(frame);
				let end = frame.0;
				if end.saturating_duration_since(since) < WINDOW {
					continue;
				}
				let window: Vec<_> = self
					.received
					.iter()
					.filter(|(at, _)| end.saturating_duration_since(*at) < WINDOW)
					.map(|(_, size)| *size)
					.collect();
				if let Some(accepted) = accept(&window) {
					return accepted;
				}
			}
		};
		kio::clock::timeout_at(self.deadline, accepted).await.ok()
	}
}

/// The mean frame size of a [`WINDOW`], or `None` if fewer than half its frames arrived, as when
/// they are too big for the bottleneck.
fn mean(window: &[usize]) -> Option<usize> {
	(window.len() as u64 * 2 >= u64::from(FPS) * WINDOW.as_secs()).then(|| window.iter().sum::<usize>() / window.len())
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
	let mut publisher = command
		.args([
			"--listen",
			"127.0.0.1:0",
			"--listen-tls-generate",
			"localhost",
			"--auth-public",
			"",
			"--broadcast",
			"demo",
			"import",
			"--report",
			"raw",
			"--software",
			"--bitrate",
			&BITRATE.to_string(),
			"--loop",
			"--video-file",
		])
		.arg(&video)
		.env("RUST_LOG", "info,moq::inbound=trace,moq_video::encode::producer=debug")
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	let mut lines = BufReader::new(publisher.stderr.take().unwrap());
	let mut log = String::new();
	let addr: std::net::SocketAddr = kio::clock::timeout(TIMEOUT, async {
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
	let published = tokio::spawn(async move {
		lines.read_to_string(&mut log).await.unwrap();
		log
	});

	let rate = |bits_per_second| moq_shaper::Rate {
		bits_per_second,
		burst: 16 * 1024,
		// A deep queue: the bottleneck delays before it drops.
		queue: Duration::from_millis(200),
	};
	let shaper = moq_shaper::Shaper::bind(moq_shaper::Setup {
		config: moq_shaper::Config {
			bind: "127.0.0.1:0".parse().unwrap(),
			target: addr,
			seed: 1,
			up: moq_shaper::Profile::default(),
			down: moq_shaper::Profile {
				rate: Some(rate(OPEN)),
				..Default::default()
			},
		},
		shared: false,
		up: Default::default(),
		down: Default::default(),
	})
	.await
	.unwrap();
	let start = Instant::now();

	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let _connection = kio::clock::timeout(TIMEOUT, connect(shaper.addr(), origin))
		.await
		.expect("connecting timed out")
		.expect("subscriber connects");
	let broadcast = kio::clock::timeout(TIMEOUT, consumer.request("demo", None))
		.await
		.expect("the broadcast never resolved")
		.expect("the broadcast resolves");
	let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalogs.next())
		.await
		.expect("no catalog")
		.unwrap()
		.unwrap()
		.value;
	let name = catalog.video.renditions.keys().next().unwrap().clone();
	let mut track = broadcast.track(&name).unwrap().subscribe(None).await.unwrap();
	let subscribed = Instant::now();

	// The rate each of the publisher's reports carries.
	let stats = catalog.stats.expect("--report names its track").track;
	let stats = broadcast.track(&stats).unwrap();
	let reported = tokio::spawn(async move {
		let mut reports = moq_json::snapshot::Consumer::<hang::stats::Snapshot>::new(
			stats,
			moq_json::snapshot::consumer::Config::default(),
		);
		let mut rates = Vec::new();
		// The publisher is killed rather than ended.
		while let Ok(Some(report)) = reports.next().await {
			rates.extend(report.value.transport.rate);
		}
		rates
	});

	// Every group read at once, so a stale group queued behind the bottleneck never holds up
	// the newer ones the publisher sends first.
	let (arrived, arrivals) = tokio::sync::mpsc::unbounded_channel();
	let reading = async {
		let mut groups = tokio::task::JoinSet::new();
		while let Some(mut group) = track.recv_group().await.expect("video group") {
			let arrived = arrived.clone();
			groups.spawn(async move {
				// A newer group supersedes one stalled behind the bottleneck, ending its read early.
				while let Ok(Some(frame)) = group.read_frame().await {
					let _ = arrived.send((Instant::now(), frame.payload.len()));
				}
			});
			while groups.try_join_next().is_some() {}
		}
		panic!("the looping video ended");
	};
	let mut frames = Frames {
		arrivals,
		received: Vec::new(),
		deadline: subscribed.saturating_add(ADAPTS),
	};
	let rerate = |bits_per_second| {
		shaper
			.rerate(moq_shaper::ingress::Direction::Down, bits_per_second)
			.unwrap();
		Instant::now()
	};
	// Each change of the link waits for the frames to show the encoder settled at the last one,
	// however long a slow publisher or its estimate takes: a low sample sends the grant back to
	// its floor, from where it ramps in again.
	let adapting = async {
		let open = frames
			.window(subscribed, |window| mean(window).filter(|&open| open >= UNCONSTRAINED))
			.await
			.ok_or("the encoder never reached its open rate")?;
		// A fixed-rate encoder keeps one frame size throughout; an adapting one spends what fits.
		let narrowed = rerate(NARROW);
		frames
			.window(narrowed, |window| mean(window).filter(|narrow| narrow * 2 < open))
			.await
			.ok_or("the encoder never lowered")?;
		let widened = rerate(OPEN);
		frames
			.window(widened, |window| {
				(window.iter().sum::<usize>() > RECOVERED).then_some(())
			})
			.await
			.ok_or("the encoder never recovered")
	};
	let adapted = tokio::select! {
		never = reading => never,
		adapted = adapting => adapted,
	};
	publisher.kill().await.unwrap();
	let published = published.await.unwrap();
	let reported = kio::clock::timeout(TIMEOUT, reported)
		.await
		.expect("the reports never ended")
		.unwrap();

	// What arrived each second, and what the publisher estimated and encoded at, for a failure.
	let mut timeline = String::new();
	let frames = frames.received;
	let last = frames.last().map(|(at, _)| at.saturating_duration_since(start));
	for second in 0..=last.unwrap_or_default().as_secs() {
		let from = Duration::from_secs(second);
		let window: Vec<_> = frames
			.iter()
			.filter(|(at, _)| (from..from + Duration::from_secs(1)).contains(&at.saturating_duration_since(start)))
			.map(|(_, size)| *size)
			.collect();
		let bytes = window.iter().sum::<usize>();
		timeline.push_str(&format!("{second}s: {} frames, {bytes} bytes\n", window.len()));
	}
	for line in published
		.lines()
		.filter(|line| line.contains("estimate") || line.contains("grant"))
	{
		timeline.push_str(line);
		timeline.push('\n');
	}
	if let Err(failure) = adapted {
		panic!("{failure}:\n{timeline}");
	}
	// With nothing dialed, a report's rate is one its subscriber's session estimated. The dip can
	// pass between two reports, so they need not show it.
	assert!(!reported.is_empty(), "no report carried a rate:\n{timeline}");
	for rate in reported {
		assert!(
			published.contains(&format!("Rate({rate})")),
			"reported {rate}, which no session estimated:\n{timeline}"
		);
	}
}
