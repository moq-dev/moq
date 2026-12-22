//! Real media and feedback through a relay. Only the video codec is fake: each grant
//! changes the bytes sent, and the player's own source supplies the echo counters.

use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
use kio::clock::Instant;
use moq_mux::catalog::{self, CatalogFormat, hang::Wire};
use moq_mux::container::{Frame, Join, Kind};
use moq_mux::rate::{Grant, Policy, Target};
use moq_net::bandwidth::Rate;
use moq_watch::{Config, Player, Status};

const WIDE: u64 = 4_000_000;
const NARROW: u64 = 400_000;
const MAX: u64 = 1_500_000;
const HD: u64 = 1_000_000;
const NARROWED: u64 = 10;
const WIDENED: u64 = 30;
// 25 pictures and mono PCM packets per second. 64 kbps leaves room for video at the bottleneck.
const FPS: u64 = 25;
const GOP: u64 = FPS / 5;
const LATENCY: Duration = Duration::from_millis(2500);
const QUEUE: Duration = Duration::from_millis(500);
const DELAY_MS: u64 = 20;
const SAMPLE_RATE: u32 = 2_000;
const AUDIO: u64 = SAMPLE_RATE as u64 * 32;
const PATH: &str = "room/live.hang";

async fn connect(
	url: url::Url,
	publish: &moq_net::origin::Producer,
	subscribe: &moq_net::origin::Producer,
) -> moq_tokio::Connection {
	let mut connect = moq_tokio::connect::Config::default();
	connect.tls.insecure = Some(true);
	// Limit each group's outstanding data to one wide-path bandwidth-delay
	// product. Video must return credit between bursts while audio can proceed.
	let mut quic = moq_tokio::quic::Config::default();
	quic.stream_receive_window = Some(WIDE / 8 * DELAY_MS / 1000);
	connect
		.init(quic)
		.unwrap()
		.with_publisher(publish.consume())
		.with_subscriber(subscribe.clone())
		.with_reconnect(false)
		.connect(url)
		.await
		.unwrap()
}

async fn viewer(url: url::Url, name: &str) -> (Player, moq_tokio::Connection) {
	let feedback = moq_tokio::origin::spawn();
	let origin = moq_tokio::origin::spawn();
	let connection = connect(url, &feedback, &origin).await;
	let target = crate::report::EchoTarget {
		origin: feedback,
		name: name.parse().unwrap(),
		connection: Some(connection.monitor()),
		grant: None,
		recv_bandwidth: Some(connection.recv_bandwidth_weak()),
	};
	let mut format = moq_watch::audio::Format::default();
	format.sample_rate = SAMPLE_RATE;
	format.layout = moq_audio::Layout::Mono;
	let mut config = Config::new(moq_watch::audio::Output::Pcm(format));
	config.viewers = Some(connection.viewers());
	// Leave a full queue and one group for late video. Use the rest of the
	// latency budget to play through audio retransmissions after overflow.
	config.delay = moq_watch::Delay::Fixed(LATENCY - QUEUE - Duration::from_millis(GOP * 1000 / FPS));
	config.stretch = Duration::ZERO;
	let (mut player, driver) = Player::test(origin.consume(), moq_net::Path::new(PATH).unwrap(), config).unwrap();
	tokio::spawn(driver.run());
	loop {
		match player.status() {
			Status::Online(online) => {
				let mut echo = crate::report::Echo::new(target, online.source().clone(), CatalogFormat::Hang);
				tokio::spawn(async move { echo.run().await });
				return (player, connection);
			}
			status if status.is_over() => panic!("viewer stopped: {status:?}"),
			_ => player.changed().await,
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real sockets and bufferbloat; run by just rs echo-shaped"]
async fn receiver_leg() {
	row(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real sockets and bufferbloat; run by just rs echo-shaped"]
async fn fan_out() {
	row(true).await;
}

async fn row(fan_out: bool) {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let fixture = moq_relay::test_relay().await.unwrap();
	let ready = fixture.relay.ready();
	let shutdown = fixture.relay.shutdown_trigger().clone();
	let relay = tokio::spawn(Box::pin(fixture.relay.run()));
	ready.wait().await.unwrap();

	let publisher = moq_tokio::origin::spawn();
	let feedback = moq_tokio::origin::spawn();
	let uplink = connect(fixture.url.clone(), &publisher, &feedback).await;
	let route = publisher.route(PATH, moq_net::origin::RouteOptions::hidden()).unwrap();
	let mut broadcast = route.broadcast().clone();
	let mut value = catalog::hang::Catalog::<()>::default();
	value.echo = Some(hang::catalog::Echo::new(
		moq_net::path::Relative::new("viewers").unwrap(),
	));
	let catalog = catalog::Producer::new(&mut broadcast, catalog::Config::default().with_catalog(value)).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.coded_width = Some(1280);
	config.coded_height = Some(720);
	config.bitrate = Some(MAX);
	let mut video = catalog.video(track, Wire::legacy(Kind::Video), config).unwrap();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
	config.bitrate = Some(AUDIO);
	let mut audio = catalog.audio(track, Wire::legacy(Kind::Audio), config).unwrap();
	// Group packets just like capture. A stream per packet lets later audio race
	// a packet being retransmitted when the queue fills.
	let mut join = Join::default();
	let duration = moq_net::Timestamp::from_micros(1_000_000 / FPS).unwrap();
	route.announce().unwrap();

	let mut echo =
		moq_mux::echo::EchoBandwidth::new(feedback.consume(), moq_net::Path::new("room/viewers").unwrap()).unwrap();
	let allocator = uplink.allocator().capped(&echo.allocator());
	let _audio = allocator.reserve(&audio.demand(), Rate::from_bps(AUDIO));
	let reservation = allocator.reserve(&video.demand(), Rate::from_bps(MAX));
	let mut grant = Grant::new(reservation.consume(), Policy::new(Rate::from_bps(MAX)));
	let mut rate = MAX;

	let mut setup = moq_shaper::Setup::from(moq_shaper::Config {
		bind: "127.0.0.1:0".parse().unwrap(),
		target: fixture.quic,
		seed: 1,
		up: Default::default(),
		down: moq_shaper::Profile {
			delay: Duration::from_millis(DELAY_MS),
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
			at: Duration::from_secs(at),
			bits_per_second: Some(bits_per_second),
			..Default::default()
		})
		.collect();
	let start = Instant::now();
	let shaper = moq_shaper::Shaper::bind(setup).await.unwrap();
	let url = format!("moqt://{}", shaper.addr()).parse().unwrap();
	let (mut player, _connection) = kio::clock::timeout(Duration::from_secs(NARROWED), viewer(url, "one"))
		.await
		.unwrap();
	let mut frames = player.frames();
	let mut pcm = player.pcm().unwrap();
	let mut last = 0;
	let mut gap = None;
	let mut worst = Duration::ZERO;
	let mut picture = Duration::ZERO;
	let mut second = None;
	let mut joining = tokio::task::JoinSet::new();
	let mut wide = false;
	let mut narrowed = false;
	let mut funded = false;
	let mut recovered = None;
	let mut index = 0u64;
	let written = start.elapsed();
	let mut tick = kio::clock::interval(Duration::from_secs(1) / FPS as u32);
	let mut bits = 0;
	let mut driving = Box::pin(echo.run());
	loop {
		tokio::select! {
			result = &mut driving => panic!("feedback ended: {result:?}"),
			target = grant.next() => {
				let Target::Enabled(next) = target.unwrap() else { panic!("only rendition disabled") };
				rate = next.as_bps();
			}
			_ = tick.tick() => {
				let media = written + Duration::from_millis(index * 1000 / FPS);
				let timestamp = moq_net::Timestamp::from_micros(media.as_micros() as u64).unwrap();
				let payload = Bytes::from(vec![0xff; (rate / 8 / FPS) as usize]);
				bits += payload.len() as u64 * 8;
				let packet = ((index + 1) as f32 / 2048.0).to_le_bytes().repeat(SAMPLE_RATE as usize / FPS as usize);
				let frame = Frame::new(timestamp, Bytes::from(packet)).with_duration(duration).with_keyframe(audio.needs_keyframe());
				audio.write(frame).unwrap();
				if let Some(end) = join.fill(timestamp, timestamp.checked_add(duration).unwrap()) {
					audio.cut(Some(end)).unwrap();
				}
				video.write(Frame::new(timestamp, payload).with_keyframe(index.is_multiple_of(GOP))).unwrap();
				index += 1;
				if !index.is_multiple_of(FPS) { continue; }
				let t = start.elapsed().as_secs();
				let sent = std::mem::take(&mut bits);
				println!("{t}s: video {sent} bps, grant {:?}, receive {:?}, picture {picture:?}, audio {last}, worst {worst:?}", reservation.rate(), player.stats().grant);
				if (NARROWED - 2..NARROWED).contains(&t) {
					wide = true;
					assert!(sent >= HD, "wide rate {sent}");
					assert!(last > 0 && !picture.is_zero(), "media never played");
				}
				if t > NARROWED && sent <= NARROW {
					narrowed = true;
					if fan_out && t >= 15 && joining.is_empty() && second.is_none() {
						joining.spawn(viewer(fixture.url.clone(), "two"));
					}
				}
				// kuic's BBR3 FALL budget, a report interval and a full measured second.
				if t > NARROWED + 8 + crate::report::INTERVAL.as_secs() {
					assert!(wide, "missed the steady wide interval");
					assert!(narrowed, "never stepped down");
				}
				if fan_out && t >= WIDENED && recovered.is_none() {
					panic!("fan-out did not restore video before widening");
				}
				// Check the budget separately from encoder ramp-up. Even without PROBE,
				// ordinary media bursts can eventually rediscover spare capacity.
				if !fan_out && t > WIDENED {
					funded |= reservation.rate().is_some_and(|rate| rate.as_bps() >= HD);
					if t >= WIDENED + 5 + crate::report::INTERVAL.as_secs() {
						assert!(funded, "grant never recovered within kuic RISE plus one report");
					}
				}
				if (second.is_some() || t >= WIDENED) && sent >= HD {
					recovered.get_or_insert(t);
				}
				if let Some(at) = recovered {
					assert!(sent >= HD, "flapped after recovering at {at}s");
					if t >= at + 5 && t > WIDENED { break; }
				}
				// kuic RISE (5s), one report, then the 25% per second encoder ramp.
				if t >= WIDENED + 5 + 1 + 10 { assert!(recovered.is_some(), "never recovered"); }
			}
			Some(result) = joining.join_next() => {
				second = Some(result.unwrap());
			}
			Some(frame) = frames.next() => {
				picture = Duration::try_from(frame.timestamp).unwrap();
				worst = worst.max(start.elapsed().saturating_sub(picture));
			}
			Some(block) = pcm.read() => {
				for sample in block.data.iter() {
					let sequence = (sample * 2048.0).round() as u64;
					if last != 0 && sequence != last && sequence != last + 1 {
						gap.get_or_insert((last, sequence, start.elapsed()));
					}
					last = sequence;
				}
			}
			() = player.changed() => assert!(!player.status().is_over(), "{:?}", player.status()),
		}
	}
	println!("{:?}", shaper.verify().unwrap());
	if !fan_out {
		let Status::Online(online) = player.status() else {
			panic!("player offline")
		};
		let stats = online.source().stats();
		println!("player {:?}, received {stats:?}", player.stats());
		assert_eq!(gap, None, "audio gap or underrun");
		assert_eq!(stats["audio"].underruns, 0);
		assert!(
			worst <= LATENCY && start.elapsed() - picture <= LATENCY,
			"picture latency {worst:?}"
		);
		assert!(index - last <= FPS * 5 / 2, "audio stopped at {last}");
	}
	shutdown.start();
	relay.await.unwrap().unwrap();
}
