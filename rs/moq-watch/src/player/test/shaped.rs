//! The receiver leg bufferbloated by `moq-shaper`, over real sockets and the server's real
//! congestion control: a two-rung ladder switches down to its lower rung within a few seconds
//! of the bottleneck narrowing, and back up once it widens, never flapping between, with the
//! latency bounded throughout.
//!
//! The renditions carry synthetic payloads at their declared bitrates and decode through
//! [`Fakes`], so the run needs no codec: what it proves is the transport, the receive estimate
//! the server reports through PROBE, and the player's claim on it.

use super::*;

/// The declared bitrates of the two rungs, the lower a quarter of the upper as
/// `moq publish --rendition sd=0.25` ladders it.
const HD: u64 = 1_000_000;
const SD: u64 = HD / 4;
const FPS: u64 = 30;

/// The bottleneck's rate: wide enough for the upper rung, then narrowed below it but above the
/// lower one, then widened again.
const WIDE: u64 = 4_000_000;
const NARROW: u64 = 400_000;
/// When the bottleneck narrows, and when it widens again.
const NARROWED: Duration = Duration::from_secs(10);
const WIDENED: Duration = Duration::from_secs(30);

/// How often the writer opens a group with a keyframe.
const KEYFRAME: Duration = Duration::from_secs(1);
/// How soon after the bottleneck narrows the lower rung must play: kuic's budget for the estimate
/// to fall (`FALL` in `rs/kuic/src/tests/probe.rs`, two cycles of BBR3's max-bw window, each
/// waiting at most 3 s to probe, plus the probe's rounds and a ProbeRTT), then a group for the
/// switch to start on.
const DOWN: Duration = Duration::from_secs(8).saturating_add(KEYFRAME);
/// How soon after the bottleneck widens the upper rung must play again: kuic's budget for the
/// estimate to rise (`RISE` in `rs/kuic/src/tests/probe.rs`), then a group for the switch to start
/// on.
const UP: Duration = Duration::from_secs(5).saturating_add(KEYFRAME);
/// How long the upper rung plays once back, so its pictures' latency counts too and any flap back
/// down is caught.
const SETTLE: Duration = Duration::from_secs(5);
/// The bottleneck's queue, which delays what it holds.
const QUEUE: Duration = Duration::from_millis(500);
/// Picture latency throughout: the auto delay's 2 s ceiling, plus the queue.
const LATENCY: Duration = Duration::from_millis(2_500);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real sockets and congestion control in real time; run by `just rs watch-shaped`"]
async fn a_bufferbloated_downlink_switches_down_and_back_up() {
	let _ = rind_rustls::default_provider().install_default();
	let publisher = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&publisher);
	let hd = video(&route, &catalog, "hd", 720, Some(HD));
	let sd = video(&route, &catalog, "sd", 360, Some(SD));

	let mut listen = moq_tokio::listen::Config::default();
	listen.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tls.generate = vec!["localhost".into()];
	let mut server = listen.init(Default::default()).unwrap().listen().await.unwrap();
	let target = server.local_addr().unwrap();
	let mut setup = moq_shaper::Setup::from(moq_shaper::Config {
		bind: "127.0.0.1:0".parse().unwrap(),
		target,
		seed: 1,
		up: Default::default(),
		down: moq_shaper::Profile {
			delay: Duration::from_millis(20),
			rate: Some(moq_shaper::Rate {
				bits_per_second: WIDE,
				burst: 1500,
				queue: QUEUE,
			}),
			..Default::default()
		},
	});
	setup.down.steps = [(NARROWED, NARROW), (WIDENED, WIDE)]
		.into_iter()
		.map(|(at, bits_per_second)| moq_shaper::Step {
			at,
			bits_per_second: Some(bits_per_second),
			..Default::default()
		})
		.collect();
	let start = Instant::now();
	let shaper = moq_shaper::Shaper::bind(setup).await.unwrap();
	let serving = publisher.clone();
	tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			let session = request.with_publisher(&serving).ok().await.unwrap();
			tokio::spawn(async move { session.closed().await });
		}
	});

	let subscriber = moq_tokio::origin::spawn();
	let mut connect = moq_tokio::connect::Config::default();
	connect.tls.insecure = Some(true);
	let client = connect
		.init(Default::default())
		.unwrap()
		.with_subscriber(subscriber.clone())
		.with_reconnect(false);
	let url: url::Url = format!("moqt://{}", shaper.addr()).parse().unwrap();
	let connection = client.connect(url).await.unwrap();

	let config = Config {
		select: moq_mux::select::Broadcast::default().video(Default::default()),
		viewers: Some(connection.viewers()),
		..Config::new(audio::Output::Pcm(Default::default()))
	};
	let (mut player, driver) =
		Player::start(subscriber.consume(), moq_net::Path::new("room").unwrap(), config, Fakes).unwrap();
	tokio::spawn(driver.run());
	let mut frames = player.frames();

	// Pictures at each rung's declared bitrate, a keyframe every second, stamped with when they
	// were written.
	let writer = tokio::spawn(async move {
		let mut ladder = [(hd, HD), (sd, SD)];
		let mut ticker = kio::clock::interval(Duration::from_secs(1) / FPS as u32);
		let group = KEYFRAME.as_secs() * FPS;
		for index in 0u64..=u64::MAX {
			ticker.tick().await;
			let timestamp = moq_net::Timestamp::from_micros(start.elapsed().as_micros() as u64).unwrap();
			for (rendition, bitrate) in &mut ladder {
				let payload = Bytes::from(vec![0xff; (*bitrate / 8 / FPS) as usize]);
				let frame = Frame::new(timestamp, payload).with_keyframe(index.is_multiple_of(group));
				rendition.write(frame).unwrap();
			}
		}
	});

	// Each rendition played and when, the first time the grant funded the upper rung after the
	// bottleneck widened, and the worst picture latency.
	let funds = (HD as f64 / crate::select::MARGIN).ceil() as u64;
	let mut switches: Vec<(Duration, String)> = Vec::new();
	let mut funded = None;
	let mut worst = Duration::ZERO;
	let mut second = 0;
	loop {
		let deadline = match switches.last() {
			Some((at, name)) if name == "hd" && *at >= WIDENED => *at + SETTLE,
			_ => WIDENED + UP,
		};
		tokio::select! {
			() = kio::clock::sleep_until(start.saturating_add(deadline)) => break,
			() = player.changed() => {
				let elapsed = start.elapsed();
				let stats = player.stats();
				if let Some(video) = stats.video.map(|video| video.rendition).filter(|video| switches.last().is_none_or(|(_, last)| last != video)) {
					println!("{elapsed:?}: plays {video} on a grant of {:?}", stats.grant);
					switches.push((elapsed, video));
				}
				if funded.is_none() && elapsed >= WIDENED && stats.grant.is_some_and(|grant| grant.as_bps() >= funds) {
					funded = Some(elapsed);
				}
			}
			Some(frame) = frames.next() => {
				let elapsed = start.elapsed();
				let written = start.saturating_add(Duration::try_from(frame.timestamp).unwrap());
				let latency = Instant::now().saturating_duration_since(written);
				worst = worst.max(latency);
				if elapsed.as_secs() != second {
					second = elapsed.as_secs();
					println!("{elapsed:?}: grant {:?}, latency {latency:?}", player.stats().grant);
				}
			}
		}
	}
	writer.abort();

	let stats = shaper.verify().unwrap();
	println!("shaper: {stats:?}");
	// The lower rung may play first, until the first grant arrives.
	let joined = switches
		.iter()
		.position(|(_, name)| name == "hd")
		.expect("never played the upper rung");
	let played: Vec<_> = switches[joined..].iter().map(|(_, name)| name.as_str()).collect();
	assert_eq!(played, ["hd", "sd", "hd"], "played {switches:?}");
	let (down, up) = (switches[joined + 1].0, switches[joined + 2].0);
	assert!(
		(NARROWED..=NARROWED + DOWN).contains(&down),
		"switched down at {down:?}, the bottleneck narrowing at {NARROWED:?}"
	);
	assert!(
		(WIDENED..=WIDENED + UP).contains(&up),
		"switched up at {up:?}, the bottleneck widening at {WIDENED:?}"
	);
	let funded = funded.expect("the grant never funded the upper rung again");
	println!(
		"the grant funded the upper rung {:?} after the bottleneck widened",
		funded - WIDENED
	);
	assert!(
		up >= funded,
		"switched up at {up:?} before the grant funded it at {funded:?}"
	);
	assert!(worst <= LATENCY, "pictures up to {worst:?} behind");
	drop((route, catalog));
}
