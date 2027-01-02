async fn next_frame(consumer: &mut Consumer) -> Result<Option<Frame>, Error> {
	loop {
		match consumer.read().await? {
			Some(Read::Frame(frame)) => return Ok(Some(frame)),
			Some(Read::Gap { .. } | Read::End { .. }) => {}
			None => return Ok(None),
		}
	}
}

use moq_net::Timestamp;

use super::*;
use crate::encode::{Config as EncodeConfig, Encoder, Input, Options as EncodeOptions, Producer};
use crate::{Format, Layout};

/// A gap's span, truncated to nanoseconds, resumes on the exact tick it was measured to, for
/// every scale from seconds to nanoseconds and spans that leave a fraction of a nanosecond.
#[test]
fn a_gap_resumes_on_its_exact_tick() {
	for scale in [1, 1_000, 44_100, 48_000, 90_000, 1_000_000_000] {
		let scale = moq_net::Timescale::new(scale).unwrap();
		let start = Timestamp::new(12_345, scale).unwrap();
		for ticks in [0, 1, 2, 3, 1_023, 1_024, 48_000, 90_001, 1 << 40] {
			let span = Duration::try_from(Timestamp::new(ticks, scale).unwrap()).unwrap();
			let expected = start.checked_add(Timestamp::new(ticks, scale).unwrap()).unwrap();
			assert_eq!(resume(start, span).unwrap(), expected, "{ticks} ticks at {scale:?}");
		}
	}
}

/// A broadcast with one audio track.
fn published() -> (moq_net::broadcast::Producer, moq_net::track::Producer) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	(broadcast, track)
}

/// Writes `track` in the hang `legacy` container.
fn packets(track: moq_net::track::Producer) -> moq_mux::container::Producer<moq_mux::catalog::hang::Wire> {
	moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
	)
}

fn framed(micros: u64, payload: impl Into<Bytes>) -> moq_mux::container::Frame {
	moq_mux::container::Frame::new(Timestamp::from_micros(micros).unwrap(), payload.into())
}

/// 48 kHz mono PCM, one f32 a sample.
fn pcm() -> hang::catalog::AudioConfig {
	hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1)
}

/// The stamps, in microseconds, of every frame left to read.
async fn stamps(consumer: &mut Consumer) -> Vec<u128> {
	let mut stamps = Vec::new();
	while let Some(frame) = next_frame(consumer).await.unwrap() {
		stamps.push(frame.timestamp.as_micros().unwrap());
	}
	stamps
}

fn up_to(max: Duration) -> Delay {
	Delay {
		max: Some(max),
		..Delay::default()
	}
}

async fn consume(
	broadcast: &moq_net::broadcast::Producer,
	catalog: &hang::catalog::AudioConfig,
	options: Options,
) -> Consumer {
	Consumer::new(&broadcast.consume(), catalog, "audio", options)
		.await
		.unwrap()
}

/// The staleness budget of `subscription`'s one live join.
fn live_max(subscription: &moq_net::track::Subscription) -> Option<Duration> {
	match subscription.ranges.as_slice() {
		[
			moq_net::track::Range {
				start: moq_net::track::Start::Live { max, .. },
				..
			},
		] => *max,
		ranges => panic!("expected one live join, got {ranges:?}"),
	}
}

/// The first request already covers the min delay plus the warmup and headroom: a latest
/// start waits for the live edge with its subscription open, before the container could
/// update it.
#[kio::test]
async fn the_first_subscription_covers_the_min_delay() {
	let (broadcast, mut track) = published();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(100));
	let delay = Delay {
		min: Some(Duration::from_millis(300)),
		max: Some(Duration::from_millis(500)),
	};
	let consume = broadcast.consume();
	let mut open = Box::pin(Consumer::new(
		&consume,
		&catalog,
		"audio",
		Options {
			start: Start::Latest,
			delay,
			..Default::default()
		},
	));
	// The open waits for the live edge with its subscription open, so the first aggregate
	// the publisher sees is the request itself.
	let first = tokio::select! {
		opened = &mut open => panic!("the open finished with no live edge (ok: {})", opened.is_ok()),
		first = track.subscription_changed() => first.unwrap(),
	};
	assert_eq!(
		first.map(|sub| sub.ranges),
		Some(vec![
			moq_net::track::Range::from(moq_net::track::Start::Live {
				min: None,
				max: Some(Duration::from_millis(900)),
			})
			.with_priority(hang::catalog::PRIORITY.audio)
		])
	);
}

/// The priority reaches the publisher's aggregate subscription at hang's audio default, and a
/// change moves that subscription in place, keeping the moved delay with it.
#[tokio::test(start_paused = true)]
async fn priority_reaches_the_subscription_and_moves_in_place() {
	let (broadcast, track) = published();
	let catalog = pcm();
	let mut consumer = consume(&broadcast, &catalog, Options::new()).await;
	assert_eq!(
		track.subscription().map(|sub| sub.ranges[0].priority),
		Some(hang::catalog::PRIORITY.audio)
	);

	consumer.set_priority(-20);
	assert_eq!(consumer.options().priority, -20);
	assert_eq!(track.subscription().map(|sub| sub.ranges[0].priority), Some(-20));

	// A later delay change rewrites the subscription without undoing the priority.
	consumer.set_max_delay(Duration::from_secs(2));
	let subscription = track.subscription().unwrap();
	assert_eq!(subscription.ranges[0].priority, -20);
	assert_eq!(live_max(&subscription), Some(Duration::from_secs(2)));
}

/// A moved max delay reaches the subscription, plus the warmup, clamped to the max age.
#[tokio::test(start_paused = true)]
async fn a_moved_max_delay_reaches_the_subscription() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(
			"audio",
			hang::container::track_info(hang::catalog::PRIORITY.audio).with_max_age(Duration::from_secs(5)),
		)
		.unwrap();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(100));
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_millis(500)),
			..Options::new()
		},
	)
	.await;
	assert_eq!(consumer.max_delay(), Duration::from_millis(500));

	consumer.set_max_delay(Duration::from_secs(2));
	assert_eq!(consumer.max_delay(), Duration::from_secs(2));
	assert_eq!(
		live_max(&track.subscription().unwrap()),
		Some(Duration::from_millis(2_100))
	);

	consumer.set_max_delay(Duration::from_secs(9));
	assert_eq!(consumer.max_delay(), Duration::from_secs(5));
}

/// A history subscription reads every group in order, so a moved max delay leaves it, and the
/// budget it reports, as they were.
#[tokio::test(start_paused = true)]
async fn a_history_subscription_ignores_a_moved_max_delay() {
	let (broadcast, track) = published();
	let catalog = pcm();
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			start: Start::Oldest,
			delay: Delay {
				max: None,
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await;
	let before = track.subscription().unwrap();
	let budget = consumer.max_delay();
	consumer.set_max_delay(Duration::ZERO);
	assert_eq!(consumer.options().delay.max, None);
	assert_eq!(consumer.max_delay(), budget);
	assert_eq!(track.subscription().unwrap(), before);
}

/// Every packet read counts with its payload, and lands as decoded or refused, with the newest
/// one's media time as the arrival. A refused packet is dropped, and reading goes on.
#[tokio::test(start_paused = true)]
async fn stats_count_read_decoded_and_refused_packets() {
	use std::future::Future;
	use std::task::Context;

	let (broadcast, track) = published();
	let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 8);
	let mut producer = packets(track);
	let mut consumer = consume(&broadcast, &catalog, Options::default()).await;
	assert_eq!(consumer.stats(), Stats::default());
	let mut write = |timestamp: Timestamp, bytes: usize| {
		producer
			.write(moq_mux::container::Frame::new(timestamp, vec![0; bytes]).with_keyframe(true))
			.unwrap();
	};
	// Not a whole sample frame, so the decoder refuses it, and the read waits for the next.
	write(Timestamp::ZERO, 4);
	let read = std::pin::pin!(consumer.read()).poll(&mut Context::from_waker(std::task::Waker::noop()));
	assert!(read.is_pending(), "{read:?}");
	write(Timestamp::from_millis(20).unwrap(), 960 * 8 * 4);
	let Ok(Some(Read::Frame(frame))) = consumer.read().await else {
		panic!("the refused packet ended the read");
	};
	assert_eq!(frame.timestamp.as_millis().unwrap(), 20);

	let stats = consumer.stats();
	assert_eq!((stats.frames, stats.bytes), (2, 4 + 960 * 8 * 4));
	assert_eq!((stats.decoded, stats.errors), (1, 1));
	let arrival = stats.arrival.expect("an arrival").timestamp;
	assert_eq!(arrival.as_millis().unwrap(), 20);
}

#[tokio::test(start_paused = true)]
async fn conversion_allocation_is_bounded_after_data_arrives() {
	use std::future::Future;
	use std::task::{Context, Poll};

	let mut baseline = None;
	for rate in [96_000, 4_000_000_000] {
		let (broadcast, track) = published();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, 8);
		let mut producer = packets(track);
		let mut consumer = consume(
			&broadcast,
			&catalog,
			Options {
				output: Output {
					sample_rate: Some(48_000),
					..Default::default()
				},
				..Default::default()
			},
		)
		.await;
		producer
			.write(moq_mux::container::Frame::new(Timestamp::ZERO, vec![0; 4]).with_keyframe(true))
			.unwrap();
		// The refused packet is dropped, and the read waits for the next.
		let read = std::pin::pin!(consumer.read()).poll(&mut Context::from_waker(std::task::Waker::noop()));
		assert!(read.is_pending(), "{read:?}");
		assert!(consumer.resampler.is_none(), "a refused packet allocated the resampler");
		producer
			.write(moq_mux::container::Frame::new(Timestamp::ZERO, vec![0; 960 * 8 * 4]).with_keyframe(true))
			.unwrap();
		let (read, stats) = crate::allocation::measure(|| {
			let mut read = std::pin::pin!(consumer.read());
			read.as_mut().poll(&mut Context::from_waker(std::task::Waker::noop()))
		});
		assert!(!matches!(read, Poll::Ready(Err(_))), "{read:?}");
		assert!(consumer.resampler.is_some());
		let baseline = *baseline.get_or_insert(stats.bytes);
		assert!(
			stats.bytes <= baseline,
			"{rate} Hz allocated {} bytes, baseline {baseline}",
			stats.bytes
		);
	}
}

/// How the timeline breaks between `warmup_output`'s two runs of packets.
#[derive(Clone, Copy, Debug)]
enum Break {
	/// A declared end, so a fresh encoder follows.
	Declared,
	/// A lost group: a seek opens the next without declaring the starts before it skipped.
	Lost,
	/// A timestamp jump across contiguous groups.
	Undeclared,
	/// A declared end, then a seek past the starts after it, as a wire before lite-07 delivers
	/// the run a publisher skipped across a pause.
	DeclaredGap,
}

/// Decodes `first` packets, then six more a second later, past a `cut` in the timeline. The
/// first run starts a second in, joined mid-stream.
async fn warmup_output(cut: Break, first: u64) -> (Vec<u128>, usize) {
	let (broadcast, track) = published();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(80));
	let mut producer = packets(track.clone());
	let payload = Bytes::from(vec![0; 960 * size_of::<f32>()]);
	// Joined during a pause: the reader's first group is the end marker of what came before.
	if first == 0 {
		create_after_loss(&track, Timestamp::from_micros(1_000_000).unwrap(), Bytes::new());
	}
	for epoch in 1..3 {
		// Created rather than appended, so nothing declares the starts below it skipped: the
		// run's first packet is joined mid-stream, and one after a cut follows lost groups.
		let mut created = epoch == 1 && first > 0;
		if epoch != 1 {
			match cut {
				Break::Declared => producer.discontinuity().unwrap(),
				Break::Lost => created = true,
				Break::Undeclared => {}
				Break::DeclaredGap => {
					producer.discontinuity().unwrap();
					created = true;
				}
			}
		}
		for packet in 0..if epoch == 1 { first } else { 6 } {
			let timestamp = Timestamp::from_micros(epoch * 1_000_000 + packet * 20_000).unwrap();
			if std::mem::take(&mut created) {
				create_after_loss(&track, timestamp, payload.clone());
				continue;
			}
			producer
				.write(moq_mux::container::Frame::new(timestamp, payload.clone()).with_keyframe(true))
				.unwrap();
			producer.cut(None).unwrap();
		}
	}
	let _finished = producer.finish().unwrap();
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(10)),
			..Options::new()
		},
	)
	.await;
	let mut stamps = Vec::new();
	let mut frames = 0;
	while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
		stamps.push(frame.timestamp.as_micros().unwrap());
		frames += frame.data.len() / size_of::<f32>();
	}
	(stamps, frames)
}

/// Publish one Legacy audio packet as its own group, naming the starts since the track's
/// newest group lost: a reader joins it mid-stream, or reads what lies between as lost. An
/// empty `payload` is an end marker.
fn create_packet(track: &moq_net::track::Producer, timestamp: Timestamp, payload: Bytes) {
	let from = track.largest().map_or(0, |largest| largest.group + 1);
	let writer = track.requests();
	let group = writer.create_group(legacy(timestamp, payload)).unwrap();
	writer.drop_groups(from..group.start).unwrap();
	group.finish().unwrap();
}

/// [`create_packet`] for a track that appends after it: the source loses a group produced
/// just past the newest one.
fn create_after_loss(track: &moq_net::track::Producer, timestamp: Timestamp, payload: Bytes) {
	let from = track.largest().map_or(0, |largest| largest.group + 1);
	let writer = track.requests();
	let lost = Timestamp::from_micros(from).unwrap();
	let lost = writer
		.create_group(moq_net::frame::Frame::new(lost, Bytes::new()))
		.unwrap();
	writer.drop_groups(lost.start..lost.start + 1).unwrap();
	writer
		.create_group(legacy(timestamp, payload))
		.unwrap()
		.finish()
		.unwrap();
}

/// `payload` at `timestamp` in the hang `legacy` container.
fn legacy(timestamp: Timestamp, payload: Bytes) -> moq_net::frame::Frame {
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame { timestamp, payload }.encode(&mut buf).unwrap();
	moq_net::frame::Frame::new(timestamp, buf.freeze())
}

/// A 20 ms packet at `micros`, created through `writer`, saying no group starts between it
/// and the packet before it when `follows`, so only a packet that never arrives is a hole,
/// owed while `writer` lives.
pub(crate) fn create_spaced(writer: &moq_net::track::Requests, micros: u64, follows: bool, payload: Bytes) {
	if follows {
		writer.skip_groups(micros - 19_999..micros);
	}
	let timestamp = Timestamp::from_micros(micros).unwrap();
	writer
		.create_group(legacy(timestamp, payload))
		.unwrap()
		.finish()
		.unwrap();
}

/// An origin, its driver spawned.
pub(crate) fn origin() -> moq_net::origin::Producer {
	let config = moq_net::origin::Config::default();
	let (producer, driver) = moq_net::origin::Producer::new(config);
	tokio::spawn(moq_net::clock::run(driver));
	producer
}

/// A lite-07 session over memory carrying `from`'s broadcasts into `to`, open while held.
pub(crate) async fn link(
	from: &moq_net::origin::Producer,
	to: &moq_net::origin::Producer,
) -> (moq_net::Session, moq_net::Session) {
	use moq_net::transport::memory;

	let version: moq_net::Version = "moq-lite-07".parse().unwrap();
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (client_transport, server_transport) = memory::pair(config);
	let client = moq_net::Client::new()
		.with_versions(version.into())
		.with_publisher(from.consume());
	let server = moq_net::Server::new()
		.with_versions(version.into())
		.with_subscriber(to.clone());
	tokio::join!(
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
	)
}

/// A relay copy whose upstream subscription went idle keeps the groups it cached. A
/// latest start waits for the copy to go live and joins at its live edge less the playout
/// delay, rather than replaying that backlog.
#[tokio::test(start_paused = true)]
async fn latest_skips_a_warm_copys_backlog() {
	let publisher = origin();
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast
		.broadcast()
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	broadcast.announce().unwrap();
	let mut demand = track.demand();
	let mut producer = packets(track);
	let mut write = |packet: u64| {
		producer
			.write(framed(packet * 20_000, vec![0; 960 * size_of::<f32>()]).with_keyframe(true))
			.unwrap();
		producer.cut(None).unwrap();
	};
	for packet in 0..4 {
		write(packet);
	}

	let relay = origin();
	let _link = link(&publisher, &relay).await;
	let consumer = relay.consume();
	let remote = consumer
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();

	// A first reader warms the relay's copy with every group.
	{
		let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(Duration::from_secs(10)),
			},
		)]);
		let mut warm = remote.track("audio").unwrap().subscribe(subscription).await.unwrap();
		let mut groups = 0;
		while groups < 4 {
			warm.recv_group().await.unwrap().unwrap();
			groups += 1;
		}
	}
	// The relay cancels the unread upstream subscription; its copy keeps the groups.
	while demand.wanted_changed().await.unwrap() {}
	write(4);

	let catalog = pcm();
	let mut consumer = Consumer::new(
		&remote,
		&catalog,
		"audio",
		Options {
			start: Start::Latest,
			delay: up_to(Duration::from_secs(10)),
			// No playout delay to reach back by, so the start is the live edge's group.
			estimate: false,
			..Options::new()
		},
	)
	.await
	.unwrap();
	let frame = next_frame(&mut consumer).await.unwrap().unwrap();
	assert_eq!(frame.timestamp.as_micros().unwrap(), 80_000, "the backlog was replayed");
}

/// A latest join on a paused track reads its end and none of the stopped encoder's media,
/// though the reach covers it in media time.
#[tokio::test(start_paused = true)]
async fn latest_on_a_paused_track_replays_nothing_before_the_end() {
	let (broadcast, track) = published();
	let mut producer = packets(track.clone());
	for packet in 0..10u64 {
		producer
			.write(framed(1_000_000 + packet * 20_000, vec![0; 960 * size_of::<f32>()]).with_keyframe(true))
			.unwrap();
		producer.cut(None).unwrap();
	}
	// Paused a minute ago.
	producer.discontinuity().unwrap();
	kio::clock::sleep(Duration::from_secs(60)).await;
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(80));
	let options = Options {
		start: Start::Latest,
		..Options::new()
	};
	let mut consumer = consume(&broadcast, &catalog, options).await;
	let read = kio::clock::timeout(Duration::from_secs(1), consumer.read()).await;
	assert!(
		matches!(read, Ok(Ok(Some(Read::End { .. })))),
		"expected the end, got {read:?}"
	);
	let read = kio::clock::timeout(Duration::from_secs(1), consumer.read()).await;
	assert!(read.is_err(), "nothing plays until media resumes, got {read:?}");
}

/// A cold latest join over the network starts at the group covering the live edge less the
/// playout delay and the warmup, two groups back here, and decodes from there with the warmup
/// trimmed. With neither, it starts at the live edge's group.
#[tokio::test(start_paused = true)]
async fn latest_reaches_back_by_the_min_delay_plus_the_warmup() {
	for (min, warmup, first) in [
		(Duration::from_millis(150), Duration::from_millis(80), 1_380_000),
		(Duration::ZERO, Duration::ZERO, 1_500_000),
	] {
		let publisher = origin();
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		broadcast.announce().unwrap();
		let mut producer = packets(track.clone());
		// Six groups of five contiguous 20 ms packets, 100 ms each, from a second in. The live
		// edge is the newest packet at 1.58 s, so a 230 ms reach lands in the group starting at
		// 1.3 s, and the warmup trims its first 80 ms.
		for group in 0..6u64 {
			for packet in 0..5u64 {
				producer
					.write(
						framed(
							1_000_000 + group * 100_000 + packet * 20_000,
							vec![0; 960 * size_of::<f32>()],
						)
						.with_keyframe(packet == 0),
					)
					.unwrap();
			}
			producer.cut(None).unwrap();
		}

		let subscriber = origin();
		let _link = link(&publisher, &subscriber).await;
		let remote = subscriber
			.consume()
			.follow("bcast", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();

		let mut catalog = pcm();
		catalog.warmup = Some(warmup);
		let mut consumer = Consumer::new(
			&remote,
			&catalog,
			"audio",
			Options {
				start: Start::Latest,
				delay: Delay {
					min: Some(min),
					max: Some(Duration::from_secs(1)),
				},
				estimate: false,
				..Options::new()
			},
		)
		.await
		.unwrap();
		let _finished = producer.finish().unwrap();

		let mut stamps = Vec::new();
		while let Some(read) = consumer.read().await.unwrap() {
			match read {
				Read::Frame(frame) => stamps.push(frame.timestamp.as_micros().unwrap()),
				Read::Gap { timestamp, duration } => panic!("a gap of {duration:?} after {timestamp:?}"),
				Read::End { .. } => {}
			}
		}
		let expected: Vec<u128> = (first..1_600_000).step_by(20_000).collect();
		assert_eq!(stamps, expected, "min {min:?}, warmup {warmup:?}");
	}
}

/// A latest join with a warmup loses no group the publisher bursts before its first
/// frame decodes. A join that put only the warmup on the wire, widening it once the
/// first packet was read, let the publisher skip every group of such a burst a warmup
/// behind its newest, a gap no later update recovers.
#[tokio::test(start_paused = true)]
async fn latest_loses_no_group_the_publisher_bursts_before_its_first_frame() {
	let publisher = origin();
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast
		.broadcast()
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	broadcast.announce().unwrap();
	let mut producer = packets(track.clone());
	// One 20 ms packet per group, a second in.
	let at = |packet: u64| Timestamp::from_micros(1_000_000 + packet * 20_000).unwrap();
	let payload = Bytes::from(vec![0; 960 * size_of::<f32>()]);
	// Joined mid-stream: created rather than appended, so it isn't the track's first packet,
	// which needs no warmup.
	create_packet(&track, at(0), payload.clone());
	let mut write = |packet: u64| {
		producer
			.write(moq_mux::container::Frame::new(at(packet), payload.clone()).with_keyframe(true))
			.unwrap();
		producer.cut(None).unwrap();
	};

	let subscriber = origin();
	let _link = link(&publisher, &subscriber).await;
	let consumer = subscriber.consume();
	let remote = consumer
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();

	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(80));
	let mut consumer = Consumer::new(
		&remote,
		&catalog,
		"audio",
		Options {
			start: Start::Latest,
			delay: up_to(Duration::from_secs(1)),
			..Options::new()
		},
	)
	.await
	.unwrap();

	// Written in one pass, before the publisher's session runs again.
	for packet in 1..=20 {
		write(packet);
	}
	let _finished = producer.finish().unwrap();

	let mut stamps = Vec::new();
	while let Some(read) = consumer.read().await.unwrap() {
		match read {
			Read::Frame(frame) => stamps.push(frame.timestamp.as_micros().unwrap()),
			Read::Gap { timestamp, duration } => panic!("a gap of {duration:?} after {timestamp:?}"),
			Read::End { .. } => {}
		}
	}
	let expected: Vec<u128> = (4..=20).map(|packet| 1_000_000 + packet * 20_000).collect();
	assert_eq!(stamps, expected, "the burst reached the decoder whole");
}

#[tokio::test(start_paused = true)]
async fn the_join_trim_stops_at_the_warmup_ceiling() {
	let (broadcast, track) = published();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_secs(3600));
	let mut producer = packets(track.clone());
	let ceiling = moq_mux::container::DELAY_MAX.as_micros() as u64;
	let payload = Bytes::from(vec![0; 960 * size_of::<f32>()]);
	// Joined mid-stream, a second in, then contiguous, so no gap re-arms the warmup.
	create_after_loss(&track, Timestamp::from_micros(1_000_000).unwrap(), payload.clone());
	for micros in (20_000..=ceiling).step_by(20_000) {
		producer
			.write(framed(1_000_000 + micros, payload.clone()).with_keyframe(true))
			.unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();
	let options = Options {
		delay: up_to(moq_mux::container::DELAY_MAX),
		..Options::new()
	};
	let mut consumer = consume(&broadcast, &catalog, options).await;
	let stamps = stamps(&mut consumer).await;
	assert_eq!(
		stamps,
		[1_000_000 + ceiling as u128],
		"an hour of warmup trims only up to the ceiling"
	);
}

#[tokio::test(start_paused = true)]
async fn warmup_primes_the_resampler_before_presenting_samples() {
	let (broadcast, track) = published();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(80));
	// Joined mid-stream: the track's first packet needs no warmup.
	create_packet(
		&track,
		Timestamp::from_micros(1_000_000).unwrap(),
		[0, 0, 0x80, 0x3e].repeat(7680).into(),
	);
	let _finished = track.finish().unwrap();
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(1)),
			output: Output {
				sample_rate: Some(44_100),
				..Output::default()
			},
			..Options::new()
		},
	)
	.await;
	let frame = next_frame(&mut consumer).await.unwrap().unwrap();
	assert!(frame.timestamp.as_micros().unwrap() >= 1_080_000);
	let first = f32::from_le_bytes(frame.data[..4].try_into().unwrap());
	assert!(
		(first - 0.25).abs() < 0.0001,
		"the resampler must be converged too: {first}"
	);
}

/// A resampled join's first frame reports the arrival of the packet it begins in once the
/// warmup is trimmed, not of an earlier packet the resampler's held samples came from.
#[tokio::test(start_paused = true)]
async fn a_trimmed_join_reports_the_packet_its_frame_begins_in() {
	let (broadcast, track) = published();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(80));
	// 20 ms packets landing 20 ms apart, so each has its own arrival.
	let mut arrivals = Vec::new();
	for packet in 0..8u64 {
		create_packet(
			&track,
			Timestamp::from_micros(1_000_000 + packet * 20_000).unwrap(),
			[0, 0, 0x80, 0x3e].repeat(960).into(),
		);
		arrivals.push(kio::clock::now());
		tokio::time::advance(Duration::from_millis(20)).await;
	}
	let _finished = track.finish().unwrap();
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(1)),
			output: Output {
				sample_rate: Some(44_100),
				..Output::default()
			},
			..Options::new()
		},
	)
	.await;
	let frame = next_frame(&mut consumer).await.unwrap().unwrap();
	let start = frame.timestamp.as_micros().unwrap();
	assert!(start >= 1_080_000, "the warmup was trimmed: {start}");
	let packet = ((start - 1_000_000) / 20_000) as usize;
	assert_eq!(
		consumer.arrival(),
		Some(arrivals[packet]),
		"the frame starts at {start}"
	);
}

/// Resampled output trimmed away whole as warmup still drops the source spans it
/// passed, so a long warmup of small packets keeps no more than a chunk's worth.
#[tokio::test(start_paused = true)]
async fn trimmed_warmup_drops_its_source_spans() {
	let (broadcast, track) = published();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(500));
	// 25 packets of 10 ms, all inside the warmup.
	for packet in 0..25u64 {
		create_packet(
			&track,
			Timestamp::from_micros(1_000_000 + packet * 10_000).unwrap(),
			[0, 0, 0x80, 0x3e].repeat(480).into(),
		);
	}
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(1)),
			output: Output {
				sample_rate: Some(44_100),
				..Output::default()
			},
			..Options::new()
		},
	)
	.await;
	// Everything read is warmup, so no frame comes.
	assert!(
		kio::clock::timeout(Duration::from_secs(5), consumer.read())
			.await
			.is_err()
	);
	assert!(consumer.spans.len() <= 2, "{} spans kept", consumer.spans.len());
}

/// Decodes a finished track of `packets` 20 ms Opus packets in one group, from the track's
/// start or `joined` mid-stream a second in, keeping the encoder's declared warmup, and
/// returns the first frame's stamp and the frames decoded.
async fn opus_track_output(joined: bool, packets: u64) -> (Option<u128>, usize) {
	let mut encoder = Encoder::new(&EncodeConfig::new(48_000, Layout::Mono)).unwrap();
	let catalog = encoder.catalog();
	assert_eq!(catalog.warmup, Some(Duration::from_millis(80)));

	let (broadcast, track) = published();
	let pcm = vec![0.25f32; encoder.frame_size()];
	let base = if joined { 48_000 } else { 0 };
	let mut group: Option<moq_net::group::Producer> = None;
	for packet in 0..packets {
		let frame = hang::container::Frame {
			timestamp: Timestamp::from_scale(base + packet * encoder.frame_size() as u64, 48_000).unwrap(),
			payload: crate::single(encoder.encode_all(&pcm).unwrap()).payload,
		};
		match group.as_mut() {
			Some(group) => frame.write_to(group).unwrap(),
			None => {
				let mut buf = bytes::BytesMut::new();
				frame.encode(&mut buf).unwrap();
				// Appending skips the starts below it, the track's start; a join names them lost.
				group = Some(match joined {
					true => {
						// The history below a join is lost to this reader.
						let writer = track.requests();
						let group = writer
							.create_group(moq_net::frame::Frame::new(frame.timestamp, buf.freeze()))
							.unwrap();
						writer.drop_groups(0..group.start).unwrap();
						group
					}
					false => track
						.append_group(moq_net::frame::Frame::new(frame.timestamp, buf.freeze()))
						.unwrap(),
				});
			}
		}
	}
	group.unwrap().finish().unwrap();
	let _finished = track.finish().unwrap();

	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(10)),
			..Options::new()
		},
	)
	.await;
	let (mut first, mut frames) = (None, 0);
	while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
		first.get_or_insert(frame.timestamp.as_micros().unwrap());
		frames += frame.data.len() / size_of::<f32>();
	}
	(first, frames)
}

/// When the publisher's skip of every group below the first arrives.
#[derive(Clone, Copy, Debug)]
enum Skip {
	/// Once the first packet is read, while the codec or resampler still holds its output.
	Held,
	/// Once some of the first packet's output was trimmed.
	Trimmed,
	/// Never: the join is mid-stream.
	Never,
}

/// Reads eight 10 ms packets of a track with a 40 ms warmup, whose first group arrives ahead of
/// `skip`, returning the first frame's stamp and the frames decoded.
async fn late_skip(lag: bool, sample_rate: u32, skip: Skip) -> (Option<u128>, usize) {
	super::super::backend::lag::set(Some(lag));
	let (broadcast, track) = published();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(40));
	// Held throughout: appending, or dropping the last handle, declares the groups below skipped.
	let requests = track.requests();
	let write = |packet: u64| {
		let timestamp = Timestamp::from_micros(1_000_000 + packet * 10_000).unwrap();
		let mut buf = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp,
			payload: vec![0u8; 480 * size_of::<f32>()].into(),
		}
		.encode(&mut buf)
		.unwrap();
		let frame = moq_net::frame::Frame::new(timestamp, buf.freeze());
		let group = requests.create_group(frame).unwrap();
		let start = group.start;
		group.finish().unwrap();
		// Nothing lies between two packets, whatever is known below the first.
		if packet > 0 {
			requests.skip_groups(start - 9_999..start);
		}
		start
	};
	let options = Options {
		delay: up_to(Duration::from_secs(10)),
		output: Output {
			sample_rate: Some(sample_rate),
			..Output::default()
		},
		..Options::new()
	};
	let start = write(0);
	// Until the skip arrives, the reader only knows it won't get the groups below.
	requests.drop_groups(0..start).unwrap();
	let mut consumer = consume(&broadcast, &catalog, options).await;
	let mut next = 1;
	if matches!(skip, Skip::Trimmed) {
		write(1);
		write(2);
		next = 3;
	}
	let early = kio::clock::timeout(Duration::from_millis(1), consumer.read()).await;
	assert!(
		early.is_err(),
		"nothing plays yet: {lag} {sample_rate} {skip:?} {early:?}"
	);
	assert!(consumer.started, "the first packet was read");
	assert!(!consumer.track.is_skipped(0..start), "the skip is still to come");
	if !matches!(skip, Skip::Never) {
		requests.skip_groups(0..start);
		assert!(consumer.track.is_skipped(0..start));
	}
	for packet in next..8 {
		write(packet);
	}
	drop(requests);
	let _finished = track.finish().unwrap();
	let (mut first, mut frames) = (None, 0);
	while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
		first.get_or_insert(frame.timestamp.as_micros().unwrap());
		frames += frame.data.len() / size_of::<f32>();
	}
	super::super::backend::lag::set(None);
	(first, frames)
}

/// The first group can beat the skip that proves it the track's first. While the codec or the
/// resampler still holds its output, the skip drops the warmup; after some was trimmed, or with
/// no skip, the warmup stands.
#[tokio::test(start_paused = true)]
async fn a_late_skip_drops_only_an_untrimmed_warmup() {
	for (lag, rate) in [(true, 48_000), (false, 44_100), (true, 44_100)] {
		let whole = late_skip(lag, rate, Skip::Held).await;
		assert_eq!(whole, (Some(1_000_000), rate as usize * 80 / 1000), "{lag} {rate}");
		for skip in [Skip::Trimmed, Skip::Never] {
			let (first, frames) = late_skip(lag, rate, skip).await;
			let first = first.unwrap();
			assert!(
				(1_040_000..1_040_050).contains(&first),
				"{lag} {rate} {skip:?}: {first}"
			);
			assert!(
				frames.abs_diff(rate as usize * 40 / 1000) <= 1,
				"{lag} {rate} {skip:?}: {frames}"
			);
		}
	}
}

/// A join drops its warmup, and a gap only the warmup its history falls short of. Whatever follows
/// a declared end is a fresh encoder's first packet, which needs none, past a gap or not.
#[tokio::test(start_paused = true)]
async fn warmup_trims_only_what_a_join_or_gap_leaves_unprimed() {
	for (cut, first, trimmed) in [
		(Break::Declared, 6, 0),
		(Break::Declared, 0, 0),
		(Break::DeclaredGap, 0, 0),
		(Break::Lost, 2, 2),
		(Break::Undeclared, 2, 2),
		(Break::Lost, 6, 0),
		(Break::Undeclared, 6, 0),
	] {
		let joined = (4..first as u128).map(|packet| 1_000_000 + packet * 20_000);
		let resumed = (trimmed..6).map(|packet| 2_000_000 + packet * 20_000);
		let expected: Vec<u128> = joined.chain(resumed).collect();
		let samples = expected.len() * 960;
		assert_eq!(
			warmup_output(cut, first).await,
			(expected, samples),
			"{cut:?} after {first}"
		);
	}
}

/// The encoder starts at the track's first packet, so only the codec's pre-skip is dropped there,
/// however short the track. A join past it drops its warmup too.
#[tokio::test(start_paused = true)]
async fn opus_trims_pre_skip_at_the_start_and_warmup_past_it() {
	assert_eq!(opus_track_output(false, 2).await, (Some(0), 2 * 960 - 312));
	assert_eq!(
		opus_track_output(true, 6).await,
		(Some(1_080_000), 6 * 960 - 312 - 3_840)
	);
}

/// A lost group leaves the same encoder running, so its pre-skip is not trimmed again. Past a
/// declared end the next packet is a fresh encoder's, which trims its pre-skip and no warmup:
/// before lite-07 the run skipped across every pause arrives as a drop.
#[tokio::test(start_paused = true)]
async fn only_a_fresh_encoder_trims_pre_skip_again() {
	let warmup = Some(Duration::from_millis(10));
	for (declared, warmup, frames) in [(false, None, 960), (true, None, 960 - 312), (true, warmup, 960 - 312)] {
		assert_eq!(
			after_loss(declared, warmup).await[0],
			(1_000_000, frames),
			"{declared} {warmup:?}"
		);
	}
}

/// How [`opus_loss`] loses its packets.
#[derive(Clone, Copy, Debug)]
enum Loss {
	/// Their groups never arrive.
	Groups,
	/// Their groups are skipped from the sequence, so only the stamps jump.
	Stamps,
	/// The publisher declares an end first, then its groups never arrive.
	Declared,
}

/// Runs `scenario` with a decoder that readies each packet at once and with one
/// that holds it until the next packet or the flush, concealing nothing either
/// way, and checks both read the same.
async fn holding_matches<T, F>(scenario: impl Fn() -> F)
where
	T: PartialEq + std::fmt::Debug,
	F: std::future::Future<Output = T>,
{
	super::super::backend::lag::set(Some(false));
	let ready = scenario().await;
	super::super::backend::lag::set(Some(true));
	let held = scenario().await;
	super::super::backend::lag::set(None);
	assert_eq!(held, ready);
}

/// A codec that holds output (Media Foundation) is placed where one that readies
/// it at once is: across holes, losses, declared ends, warmups, and resampling.
#[tokio::test(start_paused = true)]
async fn held_output_lands_where_ready_output_does() {
	for loss in [Loss::Groups, Loss::Stamps, Loss::Declared] {
		holding_matches(|| opus_loss(EncodeConfig::new(48_000, Layout::Mono), 5..7, loss)).await;
	}
	for cut in [Break::Declared, Break::Lost, Break::Undeclared, Break::DeclaredGap] {
		for first in [0, 2, 6] {
			holding_matches(|| warmup_output(cut, first)).await;
		}
	}
	for joined in [false, true] {
		holding_matches(|| opus_track_output(joined, 6)).await;
	}
	for declared in [false, true] {
		holding_matches(|| after_loss(declared, None)).await;
	}
	let stamps: Vec<Timestamp> = [0, 20_000, 40_000, 90_000, 110_000, 130_400, 150_000]
		.into_iter()
		.map(|micros| Timestamp::from_micros(micros).unwrap())
		.collect();
	holding_matches(|| pcm_gaps(44_100, 48_000, 882, &stamps)).await;
	holding_matches(|| pcm_gaps(48_000, 48_000, 960, &stamps)).await;
}

/// What a consumer at `sample_rate` hands over from a codec that holds output, ahead of
/// a track failure's error: each frame's stamp and the samples in all of them.
async fn read_before_a_track_failure(sample_rate: Option<u32>) -> (Vec<u128>, usize) {
	super::super::backend::lag::set(Some(true));
	let (broadcast, track) = published();
	let catalog = pcm();
	let mut producer = packets(track);
	let options = Options {
		delay: up_to(Duration::from_secs(10)),
		output: Output {
			sample_rate,
			..Output::default()
		},
		..Options::new()
	};
	let mut consumer = consume(&broadcast, &catalog, options).await;
	// The third packet opens a group that closes the second, and is lost with it open.
	for index in 0..3 {
		producer
			.write(framed(index * 20_000, vec![0u8; 960 * size_of::<f32>()]).with_keyframe(true))
			.unwrap();
	}
	// Dropped unfinished, so the track fails rather than ends, losing the open group.
	drop(producer);

	let (mut stamps, mut samples) = (Vec::new(), 0);
	loop {
		match consumer.read().await {
			Ok(Some(Read::Frame(frame))) => {
				stamps.push(frame.timestamp.as_micros().unwrap());
				samples += frame.data.len() / size_of::<f32>();
			}
			Ok(read) => panic!("unexpected {read:?}"),
			Err(err) => {
				assert!(
					!matches!(err, Error::Codec(_) | Error::Decode(_)),
					"the track's error, not a codec one: {err:?}"
				);
				break;
			}
		}
	}
	super::super::backend::lag::set(None);
	(stamps, samples)
}

/// A codec that holds output hands over what it holds before a track failure's error.
#[tokio::test(start_paused = true)]
async fn held_output_flushes_before_a_track_failure() {
	assert_eq!(read_before_a_track_failure(None).await, (vec![0, 20_000], 2 * 960));
}

/// The resampler's tail goes out ahead of a track failure's error too, so the two
/// packets read come out whole at the output rate.
#[tokio::test(start_paused = true)]
async fn resampled_tail_flushes_before_a_track_failure() {
	let (_, samples) = read_before_a_track_failure(Some(44_100)).await;
	assert_eq!(samples, 2 * 882);
}

/// A codec that holds output hands over the last packet before an end at once while
/// the gate holds the resumed packet past it, rather than when the gate admits that one.
#[tokio::test(start_paused = true)]
async fn held_output_flushes_before_a_gated_packet_past_an_end() {
	super::super::backend::lag::set(Some(true));
	let (broadcast, track) = published();
	let catalog = pcm();
	let mut producer = packets(track);
	let options = Options {
		delay: up_to(Duration::from_secs(10)),
		..Options::new()
	};
	let mut consumer = consume(&broadcast, &catalog, options).await;
	let backpressure = consumer.backpressure();
	backpressure.set_latency(Duration::from_millis(100), Duration::from_secs(60));
	let write = |producer: &mut moq_mux::container::Producer<_>, micros: u64| {
		producer
			.write(framed(micros, vec![0u8; 960 * size_of::<f32>()]).with_keyframe(true))
			.unwrap();
	};
	write(&mut producer, 0);
	write(&mut producer, 20_000);
	producer.discontinuity().unwrap();
	// The resumed packet waits out the gate's hold: nothing queued behind it covers it.
	write(&mut producer, 1_000_000);

	let mut stamps = Vec::new();
	loop {
		let read = kio::clock::timeout(Duration::from_secs(1), consumer.read())
			.await
			.unwrap_or_else(|_| panic!("held output waited on the gate after {stamps:?}"))
			.unwrap()
			.unwrap();
		match read {
			Read::Frame(frame) => stamps.push(frame.timestamp.as_micros().unwrap()),
			Read::End { .. } => break,
			read => panic!("unexpected {read:?}"),
		}
	}
	super::super::backend::lag::set(None);
	assert_eq!(stamps, [0, 20_000]);
}

/// What [`opus_loss`] reads: frames as (start, samples, RMS, last sample) and gaps as (start, duration), in µs.
#[derive(Debug, PartialEq)]
enum Event {
	Frame(u128, usize, f32, f32),
	Gap(u128, u128),
	End(u128),
}

/// Publishes 20 packets of a 20 ms Opus sine, each its own group, losing the `lost`
/// packets, and reads the track from its first packet, with the stats once it ends.
async fn opus_loss(config: EncodeConfig, lost: std::ops::Range<u64>, loss: Loss) -> (Vec<Event>, Stats) {
	let mut encoder = Encoder::new(&config).unwrap();
	let catalog = encoder.catalog();
	let (broadcast, track) = published();
	let mut producer = packets(track.clone());
	let frames = encoder.frame_size() as u64;
	for packet in 0..20 {
		let pcm: Vec<f32> = (packet * frames..(packet + 1) * frames)
			.map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5)
			.collect();
		let payload = crate::single(encoder.encode_all(&pcm).unwrap()).payload;
		let timestamp = Timestamp::from_scale(packet * frames, 48_000).unwrap();
		// The end marker a unit before the live edge, as the producer's discontinuity places it.
		if matches!(loss, Loss::Declared) && packet == lost.start {
			let edge = timestamp.convert(hang::container::TIMESCALE).unwrap().value();
			create_packet(&track, Timestamp::from_micros(edge - 1).unwrap(), Bytes::new());
		}
		if lost.contains(&packet) {
			continue;
		}
		// Created rather than appended, so nothing declares the lost starts skipped.
		if !matches!(loss, Loss::Stamps) {
			create_packet(&track, timestamp, payload);
			continue;
		}
		producer
			.write(
				moq_mux::container::Frame::new(Timestamp::from_scale(packet * frames, 48_000).unwrap(), payload)
					.with_keyframe(true),
			)
			.unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();

	let options = Options {
		delay: up_to(Duration::from_secs(10)),
		..Options::new()
	};
	let mut consumer = consume(&broadcast, &catalog, options).await;
	let mut events = Vec::new();
	while let Some(read) = consumer.read().await.unwrap() {
		events.push(match read {
			Read::Frame(frame) => {
				let pcm: Vec<f32> = frame
					.data
					.as_chunks::<4>()
					.0
					.iter()
					.map(|b| f32::from_le_bytes(*b))
					.collect();
				let rms = (pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32).sqrt();
				Event::Frame(
					frame.timestamp.as_micros().unwrap(),
					pcm.len(),
					rms,
					*pcm.last().unwrap(),
				)
			}
			Read::Gap { timestamp, duration } => Event::Gap(timestamp.as_micros().unwrap(), duration.as_micros()),
			Read::End { end } => Event::End(end.as_micros().unwrap()),
		});
	}
	(events, consumer.stats())
}

fn gaps(events: &[Event]) -> Vec<(u128, u128)> {
	events
		.iter()
		.filter_map(|event| match event {
			Event::Gap(at, duration) => Some((*at, *duration)),
			_ => None,
		})
		.collect()
}

/// Each frame starts where the one before it ended, up to a microsecond of rounding.
fn contiguous(events: &[Event]) -> bool {
	let frames: Vec<(u128, usize)> = events
		.iter()
		.filter_map(|event| match event {
			Event::Frame(at, len, _, _) => Some((*at, *len)),
			_ => None,
		})
		.collect();
	frames
		.windows(2)
		.all(|pair| (pair[0].0 + pair[0].1 as u128 * 1_000_000 / 48_000).abs_diff(pair[1].0) <= 1)
}

/// The samples read in total, and how loud those starting in `range` (µs) are at their quietest.
fn heard(events: &[Event], range: std::ops::Range<u128>) -> (usize, f32) {
	let mut total = 0;
	let mut quietest = f32::MAX;
	for event in events {
		if let Event::Frame(at, len, rms, _) = event {
			total += len;
			if range.contains(at) {
				quietest = quietest.min(*rms);
			}
		}
	}
	(total, quietest)
}

/// Opus conceals a loss sample-exactly for up to [`CONCEAL_MAX`], reads the rest as a gap, and
/// primes no warmup with it. A declared end is silence, never concealed.
#[tokio::test(start_paused = true)]
async fn opus_conceals_only_the_start_of_an_undeclared_loss() {
	let packet = |micros| EncodeConfig {
		frame_duration: Duration::from_micros(micros),
		..EncodeConfig::new(48_000, Layout::Mono)
	};
	for (micros, lost, loss, gap, total) in [
		(20_000, 5..7, Loss::Groups, None, 20 * 960 - 312),
		(20_000, 5..7, Loss::Stamps, None, 20 * 960 - 312),
		(2_500, 5..9, Loss::Groups, None, 20 * 120 - 312),
		(20_000, 5..15, Loss::Groups, Some((200_000, 100_000)), 15 * 960 - 312),
		(20_000, 5..15, Loss::Stamps, Some((200_000, 100_000)), 15 * 960 - 312),
		// The two packets before the loss leave 40 ms of the 80 ms warmup to trim after it.
		(
			20_000,
			2..12,
			Loss::Groups,
			Some((140_000, 100_000)),
			15 * 960 - 312 - 1_920,
		),
		// The fresh encoder after the silence trims its own pre-skip.
		(
			20_000,
			5..7,
			Loss::Declared,
			Some((100_000, 40_000)),
			18 * 960 - 2 * 312,
		),
	] {
		let context = format!("{micros} us {lost:?} {loss:?}");
		let (events, _) = opus_loss(packet(micros), lost, loss).await;
		assert_eq!(gaps(&events), Vec::from_iter(gap), "{context}");
		assert_eq!(gap.is_none(), contiguous(&events), "{context}: {events:?}");
		let (heard, quietest) = heard(&events, 93_000..133_000);
		assert_eq!(heard, total, "{context}");
		// The sine runs at 0.35 RMS; silence would be zero.
		assert!(micros < 20_000 || quietest > 0.1, "{context}: concealed at {quietest}");
		let declared = events.iter().any(|event| matches!(event, Event::End(_)));
		assert_eq!(declared, matches!(loss, Loss::Declared), "{context}");
	}
}

#[tokio::test(start_paused = true)]
async fn only_fade_concealment_into_a_remaining_gap() {
	for (ms, lost, fades) in [(20, 5..10, false), (20, 5..11, true), (60, 5..7, true)] {
		let config = EncodeConfig {
			frame_duration: Duration::from_millis(ms),
			..EncodeConfig::new(48_000, Layout::Mono)
		};
		let (events, _) = opus_loss(config, lost, Loss::Stamps).await;
		let Event::Frame(_, _, _, last) = events[5 + (100 / ms) as usize - 1] else {
			panic!("{events:?}");
		};
		assert_eq!(last == 0.0, fades, "{events:?}");
	}
}

/// SILK and hybrid Opus conceal a short loss whole too, fading the audio rather than
/// playing it at full scale.
#[tokio::test(start_paused = true)]
async fn opus_conceals_a_short_silk_and_hybrid_loss() {
	// 12 kbps codes SILK, 32 kbps hybrid, as `decoder::opus_conceals_silk_and_hybrid` checks.
	for bitrate in [12_000, 32_000] {
		let config = EncodeConfig {
			kind: Some(crate::encode::Kind::Voice),
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(bitrate)),
			..EncodeConfig::new(48_000, Layout::Mono)
		};
		let (events, _) = opus_loss(config, 5..7, Loss::Groups).await;
		assert_eq!(gaps(&events), [], "{bitrate}");
		assert!(contiguous(&events), "{bitrate}: {events:?}");
		let (total, quietest) = heard(&events, 100_000..140_000);
		assert_eq!(total, 20 * 960 - 312, "{bitrate}");
		assert!(quietest > 0.02, "{bitrate}: concealed at {quietest}");
		// The sine runs at 0.35 RMS; saturated concealment reads about 1.0.
		let loudest = events
			.iter()
			.filter_map(|event| match event {
				Event::Frame(at, _, rms, _) if (100_000..140_000).contains(at) => Some(*rms),
				_ => None,
			})
			.fold(0f32, f32::max);
		assert!(loudest < 0.5, "{bitrate}: concealed at {loudest}");
	}
}

/// Every lost packet concealed counts once, up to [`CONCEAL_MAX`] of them, and never as decoded.
#[tokio::test(start_paused = true)]
async fn stats_count_concealed_packets() {
	// (packet ms, lost packets, concealed, whether a gap remains)
	for (ms, lost, concealed, gap) in [
		(20, 5..5, 0, false),
		(20, 5..6, 1, false),
		(20, 5..8, 3, false),
		(20, 5..10, 5, false),
		(20, 5..11, 5, true),
		(20, 5..15, 5, true),
		(10, 5..7, 2, false),
		(10, 5..17, 10, true),
		(60, 5..7, 1, true),
	] {
		let config = EncodeConfig {
			frame_duration: Duration::from_millis(ms),
			..EncodeConfig::new(48_000, Layout::Mono)
		};
		let context = format!("{ms} ms {lost:?}");
		let received = 20 - (lost.end - lost.start);
		let (events, stats) = opus_loss(config, lost, Loss::Groups).await;
		assert_eq!(stats.concealed, concealed, "{context}");
		assert_eq!((stats.frames, stats.decoded), (received, received), "{context}");
		assert_eq!(stats.errors, 0, "{context}");
		assert_eq!(!gaps(&events).is_empty(), gap, "{context}: {events:?}");
	}
}

/// Publishes `sent` as (ms, payload) packets, reads them all, and returns the gaps and stats.
async fn read_sent(
	catalog: &hang::catalog::AudioConfig,
	decoder: Option<Decoder>,
	sent: Vec<(u64, Bytes)>,
) -> (usize, Stats) {
	let (broadcast, track) = published();
	let mut producer = packets(track);
	for (ms, payload) in sent {
		producer.write(framed(ms * 1_000, payload).with_keyframe(true)).unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();
	let options = Options {
		delay: up_to(Duration::from_secs(10)),
		..Options::new()
	};
	let mut consumer = consume(&broadcast, catalog, options).await;
	if let Some(decoder) = decoder {
		consumer.decoder = decoder;
	}
	let mut gaps = 0;
	while let Some(read) = consumer.read().await.unwrap() {
		gaps += usize::from(matches!(read, Read::Gap { .. }));
	}
	(gaps, consumer.stats())
}

/// One Opus packet of `ms` milliseconds.
fn opus_packet(ms: u64) -> Bytes {
	let config = EncodeConfig {
		frame_duration: Duration::from_millis(ms),
		..EncodeConfig::new(48_000, Layout::Mono)
	};
	let mut encoder = Encoder::new(&config).unwrap();
	let pcm = vec![0.25f32; encoder.frame_size()];
	crate::single(encoder.encode_all(&pcm).unwrap()).payload
}

fn opus_catalog() -> hang::catalog::AudioConfig {
	Encoder::new(&EncodeConfig::new(48_000, Layout::Mono))
		.unwrap()
		.catalog()
}

/// A stream that changes packet duration conceals each hole in packets as long as the last decoded.
#[tokio::test(start_paused = true)]
async fn stats_count_concealed_packets_at_the_last_duration() {
	let (long, short) = (opus_packet(20), opus_packet(10));
	let sent = vec![
		(0, long.clone()),
		// 40 ms lost after a 20 ms packet: two.
		(60, short.clone()),
		// 40 ms lost after a 10 ms packet: four.
		(110, long),
		(130, short),
	];
	let (gaps, stats) = read_sent(&opus_catalog(), None, sent).await;
	assert_eq!((gaps, stats.decoded, stats.concealed), (0, 4, 2 + 4));
}

/// A corrupt packet counts as refused, and the hole it leaves as concealed like any lost packet's.
#[tokio::test(start_paused = true)]
async fn stats_count_a_refused_packet_concealed() {
	let packet = opus_packet(20);
	// A TOC byte declaring a frame count that never follows.
	let corrupt = Bytes::from_static(&[0xff]);
	let sent = vec![
		// Nothing decoded yet, so there is nothing to conceal from.
		(0, corrupt.clone()),
		(20, packet.clone()),
		(40, corrupt),
		(60, packet.clone()),
		// 80 ms is lost.
		(100, packet),
	];
	let (gaps, stats) = read_sent(&opus_catalog(), None, sent).await;
	assert_eq!((stats.frames, stats.decoded, stats.errors), (5, 3, 2));
	assert_eq!((gaps, stats.concealed), (0, 2));
}

/// A codec that cannot conceal leaves every loss a gap.
#[tokio::test(start_paused = true)]
async fn stats_count_nothing_concealed_without_plc() {
	let packet = Bytes::from(vec![0; 960 * size_of::<f32>()]);
	let sent = vec![(0, packet.clone()), (40, packet.clone()), (60, packet)];
	let (gaps, stats) = read_sent(&pcm(), None, sent).await;
	assert_eq!((gaps, stats.decoded, stats.concealed), (1, 3, 0));
}

/// Conceals with 20 ms of silence, except for the `refuse`th lost packet.
struct Refusing {
	refuse: usize,
	lost: usize,
	ready: VecDeque<crate::decode::Decoded>,
}

impl crate::decode::backend::Backend for Refusing {
	fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error> {
		if packet.is_empty() {
			self.lost += 1;
			if self.lost - 1 == self.refuse {
				return Ok(Err(Rejected::decode("refused to conceal")));
			}
		}
		self.ready.push_back(crate::decode::Decoded {
			samples: vec![0.0; 960],
			activity: Activity::Active,
		});
		Ok(Ok(()))
	}

	fn receive(&mut self) -> Result<Option<crate::decode::Decoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		Ok(())
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.ready.clear();
		Ok(())
	}

	fn sample_rate(&self) -> u32 {
		48_000
	}

	fn layout(&self) -> Layout {
		Layout::Mono
	}

	fn conceals(&self) -> bool {
		true
	}

	fn name(&self) -> &str {
		"refusing"
	}
}

/// A lost packet the codec refuses to conceal does not count, nor any after it in the same
/// loss, and the next loss counts again.
#[tokio::test(start_paused = true)]
async fn stats_skip_refused_concealment() {
	for refuse in 0..3 {
		let decoder = Decoder::from_backend(Box::new(Refusing {
			refuse,
			lost: 0,
			ready: VecDeque::new(),
		}));
		let packet = Bytes::from_static(&[1]);
		// Three packets lost, then one.
		let sent = vec![(0, packet.clone()), (80, packet.clone()), (120, packet)];
		let (gaps, stats) = read_sent(&pcm(), Some(decoder), sent).await;
		assert_eq!(stats.concealed, refuse as u64 + 1, "refusing {refuse}");
		assert_eq!((gaps, stats.decoded, stats.errors), (1, 3, 0), "refusing {refuse}");
	}
}

/// A refused packet primed nothing, so the window starts at the first one that decodes.
#[tokio::test(start_paused = true)]
async fn warmup_starts_at_the_first_decoded_packet() {
	let (broadcast, track) = published();
	let mut catalog = pcm();
	catalog.warmup = Some(Duration::from_millis(80));
	let mut producer = packets(track);
	for packet in 0..7 {
		let payload = if packet == 0 {
			vec![0; 3]
		} else {
			vec![0; 960 * size_of::<f32>()]
		};
		producer
			.write(framed(packet * 20_000, payload).with_keyframe(true))
			.unwrap();
	}
	let _finished = producer.finish().unwrap();
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(10)),
			..Options::new()
		},
	)
	.await;
	let stamps = stamps(&mut consumer).await;
	assert_eq!(stamps, [100_000, 120_000]);
}

#[kio::test]
async fn remixes_mono_stream_to_stereo_output() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let input = Input {
		format: Format::F32,
		sample_rate: 48_000,
		layout: Layout::Mono,
	};
	let options = EncodeOptions {
		track: Some("audio".to_string()),
		config: EncodeConfig::new(48_000, Layout::Mono),
		..EncodeOptions::default()
	};
	let mut producer = Producer::new(&broadcast, catalog, input.clone(), &options).unwrap();
	let mut catalog = Encoder::new(&EncodeConfig::new(input.sample_rate, input.layout))
		.unwrap()
		.catalog();
	// Every packet counts here; the warmup tests cover trimming.
	catalog.warmup = None;
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			output: Output {
				layout: Some(Layout::Stereo),
				..Output::default()
			},
			..Options::new()
		},
	)
	.await;

	let samples = vec![0.1f32; 960];
	let mut data = Vec::with_capacity(samples.len() * size_of::<f32>());
	for sample in samples {
		data.extend_from_slice(&sample.to_le_bytes());
	}
	producer.write(&Frame::new(Timestamp::ZERO, data.into())).unwrap();

	let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
	let samples = Format::F32.as_interleaved_f32(&frame.data, 2).unwrap();
	assert_eq!(samples.len(), (960 - 312) * 2);
	for pair in samples.as_chunks::<2>().0.iter() {
		assert_eq!(pair[0], pair[1]);
	}
}

/// An imported 44.1 kHz Opus stream decodes on the 48 kHz clock: the pre-skip
/// is trimmed once as padding before the first packet, and every later frame
/// is stamped where its samples fall.
#[kio::test]
async fn opus_timestamps_follow_the_48k_clock() {
	use crate::decode::decoder::tests::{opus_catalog, opus_packets};

	let (broadcast, track) = published();
	let catalog = opus_catalog(moq_mux::codec::opus::Config::new(44_100, 1).with_pre_skip(312));
	let mut producer = packets(track);
	let mut consumer = consume(&broadcast, &catalog, Options::new()).await;
	assert_eq!(consumer.sample_rate(), 48_000);

	for (packet, payload) in opus_packets(3).into_iter().enumerate() {
		producer
			.write(framed(packet as u64 * 20_000, payload).with_keyframe(packet == 0))
			.unwrap();
	}

	// 312 samples at 48 kHz is 6.5 ms.
	for (micros, frames) in [(0, 960 - 312), (13_500, 960), (33_500, 960)] {
		let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		assert_eq!(frame.timestamp.as_micros().unwrap(), micros);
		assert_eq!(frame.data.len() / size_of::<f32>(), frames);
	}
}

/// What the resampler holds at a marker comes out after the end, starting before it,
/// and ahead of the fresh encoder's first frame at or past it.
#[tokio::test]
async fn a_resampler_tail_after_an_end_starts_before_it() {
	tokio::time::pause();
	let (broadcast, track) = published();
	let mut producer = packets(track);
	let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 44_100, 1);
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			output: Output {
				sample_rate: Some(48_000),
				..Output::default()
			},
			delay: up_to(Duration::from_secs(1)),
			..Options::new()
		},
	)
	.await;
	for (micros, sample) in [(0, 0.25f32), (30_000, 0.5)] {
		producer
			.write(
				framed(micros, (0..1024).flat_map(|_| sample.to_le_bytes()).collect::<Vec<_>>())
					.with_keyframe(true)
					.with_duration(Some(Timestamp::from_scale(1024, 44_100).unwrap())),
			)
			.unwrap();
		if micros == 0 {
			producer.discontinuity().unwrap();
		}
	}
	let _finished = producer.finish().unwrap();
	let mut before = Vec::new();
	let mut ended = None;
	let mut after = Vec::new();
	while let Some(event) = consumer.read().await.unwrap() {
		match event {
			Read::Frame(frame) if ended.is_none() => before.push(frame.timestamp),
			Read::Frame(frame) => after.push(frame.timestamp),
			Read::End { end } => ended = Some(end),
			Read::Gap { .. } => panic!("nothing was lost"),
		}
	}
	let end = ended.expect("the marker reads as an end");
	assert!(
		before.iter().all(|timestamp| *timestamp < end),
		"{before:?} past {end:?}"
	);
	let tail = after.iter().take_while(|timestamp| **timestamp < end).count();
	assert_eq!(tail, 1, "the stopped encoder's resampler tail leads: {after:?}");
	assert!(after.len() > tail, "a later group opens a fresh decoded timeline");
	assert!(
		after[tail..].iter().all(|timestamp| *timestamp >= end),
		"{after:?} before {end:?}"
	);
}

#[kio::test]
async fn resampling_keeps_the_activity_boundary_on_its_source() {
	let mut encoder = Encoder::new(&EncodeConfig {
		kind: Some(crate::encode::Kind::Voice),
		bitrate: Some(moq_net::bandwidth::Rate::from_bps(24_000)),
		frame_duration: Duration::from_millis(10),
		..EncodeConfig::new(48_000, Layout::Mono)
	})
	.unwrap();
	let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 1);

	let (broadcast, track) = published();
	let mut producer = packets(track);
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			output: Output {
				sample_rate: Some(44_100),
				..Output::default()
			},
			delay: up_to(Duration::from_secs(1)),
			..Options::new()
		},
	)
	.await;

	let active = vec![0.5; encoder.frame_size()];
	let silence = vec![0.0; encoder.frame_size()];
	let mut first_dtx = None;
	for index in 0..40u64 {
		let packet = crate::single(encoder.encode_all(if index == 0 { &active } else { &silence }).unwrap());
		let timestamp = Timestamp::from_scale(index * encoder.frame_size() as u64, 48_000).unwrap();
		if first_dtx.is_none() && packet.activity.is_dtx() {
			first_dtx = Some(timestamp);
		}
		producer
			.write(moq_mux::container::Frame::new(timestamp, packet.payload).with_keyframe(true))
			.unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();

	let expected = first_dtx.expect("silence should enter Opus DTX");
	let mut actual = None;
	while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
		// 10 ms packets do not fill the 20 ms chunk, so the resampler hands back
		// nothing every other packet. Those must not surface as frames: a frame
		// with no samples reads as audio arriving, and carries an activity
		// describing samples that are not there.
		assert!(!frame.data.is_empty(), "read returned a frame with no samples");
		if frame.activity.is_dtx() {
			actual = Some(frame.timestamp);
			break;
		}
	}
	let actual = actual.expect("consumer should report Opus DTX");

	// Each frame carries the activity its first sample came from, so the label
	// can lag its source by up to the frame it lands in, but it must never lead
	// it: leading means samples that are still active got labelled DTX. That is
	// what labelling by the packet most recently submitted does, since the
	// resampler is handing back audio from before that packet. It puts the
	// boundary a chunk early instead of a fraction of a chunk late.
	let delay = actual.as_micros().unwrap() as i128 - expected.as_micros().unwrap() as i128;
	let chunk_us = 20_000i128;
	assert!(
		(0..chunk_us).contains(&delay),
		"DTX label landed {delay} us from its source, outside [0, {chunk_us})"
	);
}

/// Publish PCM packets of `frames` samples each at the given stamps, and read
/// back every decoded frame as `(microseconds, output frames)`.
async fn pcm_gaps(rate: u32, out_rate: u32, frames: usize, stamps: &[Timestamp]) -> Vec<(u128, usize)> {
	let (broadcast, track) = published();
	let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, 1);
	let mut producer = packets(track);
	let mut consumer = consume(
		&broadcast,
		&catalog,
		// These tests publish a whole track up front and read it back afterwards,
		// so every packet but the last is already old by the time the consumer
		// looks. The default budget is zero, which sheds all of them.
		Options {
			output: Output {
				sample_rate: Some(out_rate),
				..Output::default()
			},
			delay: up_to(Duration::from_secs(1)),
			..Options::new()
		},
	)
	.await;

	let payload: Bytes = vec![0u8; frames * size_of::<f32>()].into();
	for stamp in stamps {
		producer
			.write(moq_mux::container::Frame::new(*stamp, payload.clone()).with_keyframe(true))
			.unwrap();
	}
	let _finished = producer.finish().unwrap();

	let mut read = Vec::new();
	while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
		read.push((
			frame.timestamp.as_micros().unwrap(),
			frame.data.len() / size_of::<f32>(),
		));
	}
	read
}

/// Backpressure holds packets encoded while still reading and timing every one:
/// stalled, a packet decodes once the media behind it covers the hold, with a
/// playhead, once that is within the floor of where the packet ends, and either
/// way once it has waited the hold, whatever its timestamp says.
#[tokio::test(start_paused = true)]
async fn backpressure_holds_packets_encoded_until_the_ring_has_room() {
	const PACKET: Duration = Duration::from_millis(20);
	let (broadcast, track) = published();
	let catalog = pcm();
	let mut producer = packets(track);
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(1)),
			..Options::new()
		},
	)
	.await;
	let backpressure = consumer.backpressure();
	backpressure.set_latency(Duration::from_millis(100), Duration::from_secs(2));

	let payload: Bytes = vec![0u8; 960 * size_of::<f32>()].into();
	let mut write = |index: u32| {
		producer
			.write(
				moq_mux::container::Frame::new(Timestamp::try_from(PACKET * index).unwrap(), payload.clone())
					.with_keyframe(true),
			)
			.unwrap();
	};
	let read = async |consumer: &mut Consumer, wait: Duration| {
		kio::clock::timeout(wait, next_frame(consumer))
			.await
			.ok()
			.map(|frame| Duration::try_from(frame.unwrap().unwrap().timestamp).unwrap())
	};

	// Ten packets cover 180 ms behind the first, short of the hold.
	for index in 0..10 {
		write(index);
	}
	assert_eq!(read(&mut consumer, Duration::from_secs(1)).await, None);
	assert_eq!(consumer.pending.len(), 10, "every packet is read and held encoded");
	let stats = consumer.stats();
	assert_eq!(
		(stats.frames, stats.decoded),
		(10, 0),
		"a held packet counts as read, not decoded"
	);
	let arrival = stats.arrival.expect("the newest read packet's arrival").timestamp;
	assert_eq!(Duration::try_from(arrival).unwrap(), PACKET * 9);
	write(100);
	assert_eq!(read(&mut consumer, Duration::ZERO).await, Some(Duration::ZERO));

	// The first packet ends sounding in half a second, so the next one, ending
	// 20 ms later, is within the 100 ms floor of the playhead 80 ms before that.
	let sounds = kio::clock::Instant::now()
		.checked_add(Duration::from_millis(500))
		.unwrap();
	backpressure.observe(Timestamp::try_from(PACKET).unwrap(), sounds);
	assert_eq!(read(&mut consumer, Duration::from_millis(419)).await, None);
	assert_eq!(read(&mut consumer, Duration::from_millis(1)).await, Some(PACKET));

	// With the playhead far off, the next packet waits out the hold from its arrival.
	let far = kio::clock::Instant::now().checked_add(Duration::from_secs(10)).unwrap();
	backpressure.observe(Timestamp::try_from(PACKET * 2).unwrap(), far);
	assert_eq!(read(&mut consumer, Duration::from_millis(579)).await, None);
	assert_eq!(read(&mut consumer, Duration::from_millis(1)).await, Some(PACKET * 2));

	// The track's end leaves nothing to wait for.
	let _finished = producer.finish().unwrap();
	let mut rest = 0;
	while next_frame(&mut consumer).await.unwrap().is_some() {
		rest += 1;
	}
	assert_eq!(rest, 8);
}

/// The tolerance can't come from a frame duration. Opus packets run from 2.5 ms
/// to 60 ms with nothing in the catalog to say which, so a rule read off the
/// 20 ms packet before it would splice straight across a lost 2.5 ms one.
#[kio::test]
async fn a_lost_opus_packet_shorter_than_its_neighbour_is_a_gap() {
	let input = Input {
		format: Format::F32,
		sample_rate: 48_000,
		layout: Layout::Mono,
	};
	let mut encoder = Encoder::new(&EncodeConfig::new(input.sample_rate, input.layout)).unwrap();
	let mut catalog = encoder.catalog();
	// Every packet counts here; the warmup tests cover trimming.
	catalog.warmup = None;

	let (broadcast, track) = published();
	let mut producer = packets(track);
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(1)),
			..Options::new()
		},
	)
	.await;

	// A 20 ms packet at 0, then the next one at 22.5 ms: the 2.5 ms packet
	// between them was lost.
	let pcm = vec![0.25f32; encoder.frame_size()];
	for timestamp in [
		Timestamp::from_micros(0).unwrap(),
		Timestamp::from_micros(22_500).unwrap(),
		Timestamp::from_micros(42_500).unwrap(),
	] {
		producer
			.write(
				moq_mux::container::Frame::new(timestamp, crate::single(encoder.encode_all(&pcm).unwrap()).payload)
					.with_keyframe(true),
			)
			.unwrap();
		producer.cut(None).unwrap();
	}

	// The pre-skip is trimmed off the first packet, so it decodes short. That
	// shortfall is codec delay, not a hole: without counting it the packet after
	// every stream start would read as a gap.
	let first = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
	let frames = first.data.len() / size_of::<f32>();
	assert!(frames < 960, "the pre-skip should be trimmed, got {frames} frames");

	// The hole is real, but stream-level pre-skip does not start over. The audio is
	// stamped where the packet says rather than 2.5 ms early.
	let second = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
	assert_eq!(second.timestamp.as_micros().unwrap(), 22_500);
	assert_eq!(second.data.len() / size_of::<f32>(), 960, "pre-skip was reapplied");

	let third = next_frame(&mut consumer)
		.await
		.unwrap()
		.expect("decoded frame after gap");
	let second_frames = second.data.len() / size_of::<f32>();
	assert_eq!(
		third.timestamp,
		advance(second.timestamp, second_frames, 48_000).unwrap()
	);
}

/// Decodes two Opus packets, then, past lost groups and a declared end if `declared`, one
/// more a second later, returning the stamp and length of each frame after the loss.
async fn after_loss(declared: bool, warmup: Option<Duration>) -> Vec<(u128, usize)> {
	let input = Input {
		format: Format::F32,
		sample_rate: 48_000,
		layout: Layout::Mono,
	};
	let config = EncodeConfig::new(input.sample_rate, input.layout);
	let mut encoder = Encoder::new(&config).unwrap();
	let mut catalog = encoder.catalog();
	catalog.warmup = warmup;

	let (broadcast, track) = published();
	let mut producer = packets(track.clone());
	let pcm = vec![0.25f32; encoder.frame_size()];
	for packet in 0..2 {
		producer
			.write(
				framed(
					packet * 20_000,
					crate::single(encoder.encode_all(&pcm).unwrap()).payload,
				)
				.with_keyframe(true),
			)
			.unwrap();
		producer.cut(None).unwrap();
	}
	if declared {
		producer.discontinuity().unwrap();
		encoder = Encoder::new(&config).unwrap();
	}
	// Created rather than appended, so nothing declares the starts before it skipped.
	let payload = crate::single(encoder.encode_all(&pcm).unwrap()).payload;
	create_packet(&track, Timestamp::from_micros(1_000_000).unwrap(), payload);
	let _finished = producer.finish().unwrap();
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(Duration::from_secs(10)),
			..Options::new()
		},
	)
	.await;

	let mut lost = false;
	let mut after = Vec::new();
	while let Some(read) = consumer.read().await.unwrap() {
		match read {
			Read::Gap { .. } => lost = true,
			Read::Frame(frame) if lost => after.push((
				frame.timestamp.as_micros().unwrap(),
				frame.data.len() / size_of::<f32>(),
			)),
			Read::Frame(_) | Read::End { .. } => {}
		}
	}
	assert!(!after.is_empty(), "no frame after the loss");
	after
}

/// Replay a corpus trace through the whole decode path, one PCM packet per group
/// written at its recorded arrival and read straight back, and return the
/// consumer's delay after each packet in milliseconds.
///
/// PCM rather than Opus only for speed: the frame term comes from the decoded
/// sample count either way, and an unoptimized Opus codec takes minutes over
/// the whole corpus. [`opus_states_its_own_frame_duration`] covers Opus. The
/// lowest common rate keeps each packet small, since only its duration counts.
/// With `hole`, the publisher leaves the starts between each end marker and what resumes
/// undeclared, so whatever lay there may have been lost: a group after the marker that never
/// arrived.
async fn replay(case: &crate::jitter::tests::Case, hole: bool) -> Vec<f64> {
	use crate::jitter::tests::duration;

	let rate = 8_000;
	let samples = (case.frame * rate as f64 / 1000.0) as usize;
	let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, 1);
	catalog.jitter = case.advertised.map(duration);

	let (broadcast, track) = published();
	let mut producer = packets(track.clone());

	let origin = Instant::now();
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: Delay {
				min: Some(case.delay.map_or(Duration::ZERO, duration)),
				..Delay::default()
			},
			estimate: case.delay.is_none(),
			..Options::new()
		},
	)
	.await;

	let payload: Bytes = vec![0u8; samples * size_of::<f32>()].into();
	let mut series = Vec::with_capacity(case.arrival.len());
	for (index, (&arrival, &media)) in case.arrival.iter().zip(&case.media).enumerate() {
		// The track's timescale is microseconds, so this is also the packet group's start.
		let micros = media as u64 * 1000;
		// The marker goes out as the utterance stops, so it is read during the silence
		// rather than alongside what resumes it.
		if case.ends.contains(&index) {
			producer.discontinuity().unwrap();
			match consumer.read().await.unwrap() {
				Some(Read::End { .. }) => {}
				other => panic!("packet {index} is preceded by {other:?}, not its end"),
			}
		}
		// On tokio's paused clock, which moq-net's landing times follow.
		tokio::time::advance(duration(arrival).saturating_sub(origin.elapsed())).await;
		let timestamp = Timestamp::from_micros(micros).unwrap();
		if hole && case.ends.contains(&index) {
			// Created rather than appended, so nothing declares the starts before it skipped.
			create_packet(&track, timestamp, payload.clone());
		} else {
			producer
				.write(moq_mux::container::Frame::new(timestamp, payload.clone()).with_keyframe(true))
				.unwrap();
			producer.cut(None).unwrap();
		}

		next_frame(&mut consumer)
			.await
			.unwrap()
			.expect("one decoded frame per packet");
		series.push(crate::jitter::millis(consumer.delay()));
	}
	series
}

/// The decode path measures what the corpus says it should: arrival when the
/// container hands a packet over, media from its timestamp, and the frame term
/// from what the codec decoded. `reorder` and `backlog` are left to the
/// estimator's own test, since the container refuses a timestamp that runs
/// backwards. `silence` publishes a discontinuity marker ahead of each frame its
/// `ends` lists, so the consumer has to find the declared end on its own.
#[tokio::test(start_paused = true)]
async fn the_decode_path_conforms_to_the_corpus() {
	for name in [
		"advertised",
		"buildup",
		"fixed",
		"flush",
		"idle",
		"paced",
		"silence",
		"spike",
		"tunein",
	] {
		let case = crate::jitter::tests::case(name);
		let expected = case.series();
		for (index, actual) in replay(&case, false).await.into_iter().enumerate() {
			// A Duration is whole nanoseconds, so the round trip through one costs up
			// to a nanosecond on top of the corpus tolerance.
			assert!(
				(actual - expected[index]).abs() <= 1e-5,
				"{name}: packet {index} delays {actual} ms, expected {}",
				expected[index]
			);
		}
	}
}

/// Paced packets for the first minute of `budget`'s trace: long enough to spend the
/// prior and settle the target at its floor.
const PACED: usize = 3000;

/// `@moq/watch`'s `playout.test.ts` "subscription budget" trace, `(arrival, media)` in ms
/// per packet: a minute of 20 ms packets over a 50 ms path, then six seconds of them
/// flushed six at a time.
fn flushes() -> Vec<(u64, u64)> {
	let base = 20 * PACED as u64;
	(0..PACED as u64)
		.map(|i| (50 + 20 * i, 20 * i))
		.chain((0..300).map(|i| (base + 50 + 20 * (i / 6 * 6 + 5), base + 20 * i)))
		.collect()
}

/// [`flushes`] through the whole decode path, one PCM packet per group. Every packet
/// sharing an arrival lands before any is read, so the oldest of a flush trails the newest by
/// 100 ms. After each arrival, `budget` turns the consumer's delay into its max delay.
/// Returns the delay after each arrival in milliseconds, and how many packets were decoded
/// rather than skipped.
async fn budget(budget: impl Fn(Duration) -> Duration, skip: Option<Duration>) -> (Vec<f64>, usize) {
	use moq_mux::container::Container as _;

	let events = flushes();
	let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 8_000, 1);
	let (broadcast, track) = published();
	let options = Options {
		delay: up_to(budget(Duration::ZERO)),
		estimate: true,
		..Options::new()
	};
	let mut consumer = consume(&broadcast, &catalog, options).await;

	if let Some(skip) = skip {
		consumer.skip_after(skip);
	}
	let container = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio);
	let payload: Bytes = vec![0u8; 160 * size_of::<f32>()].into();
	let start = kio::clock::now();
	let mut series = Vec::new();
	let mut delivered = 0;
	let mut next = 0;
	while next < events.len() {
		let at = events[next].0;
		tokio::time::advance(Duration::from_millis(at).saturating_sub(start.elapsed())).await;
		let mut newest = 0;
		for (sequence, &(_, media)) in events.iter().enumerate().skip(next) {
			if events[sequence].0 != at {
				break;
			}
			let mut group = None;
			let frame = framed(media * 1000, payload.clone()).with_keyframe(true);
			container
				.write(&mut moq_mux::container::Writer::new(&track, &mut group), &[frame])
				.unwrap();
			group.unwrap().finish().unwrap();
			newest = media;
			next = sequence + 1;
		}
		// Read through the newest packet, which the max delay never gives up; what it gives
		// up below that reads as a gap.
		loop {
			let frame = next_frame(&mut consumer).await.unwrap().expect("one frame per packet");
			delivered += 1;
			if frame.timestamp == Timestamp::from_micros(newest * 1000).unwrap() {
				break;
			}
		}
		series.push(crate::jitter::millis(consumer.delay()));
		consumer.set_max_delay(budget(consumer.delay()));
	}
	(series, delivered)
}

/// The targets across the first twenty flushes, 2.4 s of them.
fn onset(series: &[f64]) -> f64 {
	series[PACED..PACED + 20].iter().copied().fold(f64::MIN, f64::max)
}

/// `moq play`'s subscription reaches the estimator's 2 s ceiling past its delay, never below
/// the 2 s it opened with (`playout`'s `REACH`, here with audio's delay as the
/// shared one), so a flush that starts after the target settled at its floor still lands
/// whole and moves it, as the browser's does.
#[tokio::test(start_paused = true)]
async fn the_subscription_reaches_a_flush_that_starts_after_the_target_settled() {
	let reach = Duration::from_secs(2);
	let (series, delivered) = budget(|delay| (delay + reach).max(reach), None).await;
	assert_eq!(series[PACED - 1], 40.0);
	assert_eq!(delivered, PACED + 300);

	// Every packet observed: the estimator fed the same arrivals directly, after each one.
	let mut target = Target::new(Mode::Auto(Duration::ZERO), None);
	target.set_frame(Duration::from_millis(20));
	let mut direct = Vec::new();
	let events = flushes();
	for (index, &(at, media)) in events.iter().enumerate() {
		target.observe(
			Instant::ZERO.saturating_add(Duration::from_millis(at)),
			Duration::from_millis(media),
		);
		if events.get(index + 1).is_none_or(|next| next.0 != at) {
			direct.push(crate::jitter::millis(target.delay()));
		}
	}
	assert_eq!(series, direct);
	// Ordered playback drops packets older than its budget, but their
	// arrivals must still drive exactly the same measured delay.
	let (observed, played) = budget(|delay| delay + reach, Some(Duration::from_millis(40))).await;
	assert!(played < delivered);
	assert_eq!(observed, direct);
	// Every flush lands whole, so its 100 ms reaches the 95th percentile within a few intervals.
	assert!(onset(&series) >= 120.0, "{:?}", &series[PACED..PACED + 20]);
}

/// Write `events`, `(arrival, group, media)` in ms in arrival order, through the whole
/// decode path, one PCM packet per group, reading each one `read` admits as it lands.
/// The publisher answers that its feed starts at the first event's group, as a session's
/// does. Returns the delay once they have all landed, and whether the container reported a
/// backlog.
async fn play(events: &[(u64, u64, u64)], read: impl Fn(u64) -> bool) -> (f64, bool) {
	let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 8_000, 1);
	let (broadcast, track) = published();
	// Held, so the late groups below the newest may still be created. Nothing serves one
	// before it lands, so a reader that reaches it first passes it as lost.
	let writer = track.requests();
	let handler = writer.clone();
	tokio::spawn(async move {
		while let Ok(Some(fill)) = handler.requested_fill().await {
			fill.drop_groups(fill.start().group..fill.end());
		}
	});
	// The estimate's 2 s ceiling past the delay, as `moq play` subscribes.
	let options = Options {
		delay: up_to(Duration::from_secs(2)),
		estimate: true,
		..Options::new()
	};
	let mut consumer = consume(&broadcast, &catalog, options).await;

	let payload: Bytes = vec![0u8; 160 * size_of::<f32>()].into();
	let start = kio::clock::now();
	let first = events.iter().map(|&(_, _, media)| media).min();
	for &(at, sequence, media) in events {
		tokio::time::advance(Duration::from_millis(at).saturating_sub(start.elapsed())).await;
		create_spaced(&writer, media * 1000, Some(media) != first, payload.clone());
		if read(sequence) {
			next_frame(&mut consumer).await.unwrap().expect("one frame per packet");
		}
	}
	(
		crate::jitter::millis(consumer.delay()),
		consumer.track.backlog().is_some(),
	)
}

/// The live edge, group 200 onward, a packet every 20 ms over a 40 ms path, its arrivals
/// moved by `delay`, which never lets one overtake another.
fn live(delay: impl Fn(u64) -> u64) -> Vec<(u64, u64, u64)> {
	let mut last = 0;
	(0..300)
		.map(|k| {
			let at = delay(20 * k).max(last);
			last = at;
			(at, 200 + k, 100_000 + 20 * k)
		})
		.collect()
}

/// A path that delivers every fifth packet 300 ms late from the start: each lands after
/// the cursor passed it and is dropped unread, but was produced after the subscription
/// began, so it is no backlog and holds no join open. The estimator measures the path
/// from what it observes, as if the late packets never arrived.
#[tokio::test(start_paused = true)]
async fn late_groups_dropped_from_the_start_hold_no_join_open() {
	let late = |sequence: u64| sequence > 200 && sequence.is_multiple_of(5);
	let mut events: Vec<_> = live(|produced| produced + 40)
		.into_iter()
		.map(|(at, sequence, media)| (at + if late(sequence) { 300 } else { 0 }, sequence, media))
		.collect();
	events.sort_by_key(|&(at, sequence, _)| (at, sequence));
	let (dropped, backlog) = play(&events, |sequence| !late(sequence)).await;
	assert!(!backlog);
	let never: Vec<_> = events
		.iter()
		.copied()
		.filter(|&(_, sequence, _)| !late(sequence))
		.collect();
	let (lost, _) = play(&never, |_| true).await;
	assert_eq!(dropped, lost);
}

/// A hole the container waits out up to the max delay holds the packets behind it, which
/// landed on time: the estimate and [`Consumer::arrival`] use when they landed, not when
/// they were read, so the wait reads as no jitter.
#[tokio::test(start_paused = true)]
async fn a_hole_waited_out_to_the_max_delay_leaves_the_estimate() {
	let publisher = origin();
	let route = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = route
		.broadcast()
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	// Held, so a packet that never arrives stays owed: a hole waited out to the max delay.
	let writer = track.requests();
	route.announce().unwrap();
	let payload: Bytes = vec![0u8; 160 * size_of::<f32>()].into();
	let write = |sequence: u64| create_spaced(&writer, sequence * 20_000, sequence > 0, payload.clone());

	// A received copy: its feed owes the missing group, so the reader waits for it.
	let relay = origin();
	let _link = link(&publisher, &relay).await;
	let remote = relay
		.consume()
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 8_000, 1);
	let max = Duration::from_secs(2);
	let options = Options {
		delay: up_to(max),
		estimate: true,
		..Options::new()
	};
	let mut consumer = Consumer::new(&remote, &catalog, "audio", options).await.unwrap();

	write(0);
	next_frame(&mut consumer).await.unwrap().expect("the first packet");
	let estimate = consumer.delay();

	// Packet 1 never arrives; the ones after it land on time, 20 ms apart.
	for sequence in 2..6 {
		tokio::time::advance(Duration::from_millis(if sequence == 2 { 40 } else { 20 })).await;
		write(sequence);
	}
	let since = kio::clock::now();
	assert!(matches!(consumer.read().await.unwrap(), Some(Read::Gap { .. })));
	assert!(
		since.elapsed() >= max / 2,
		"the hole was not waited: {:?}",
		since.elapsed()
	);
	for _ in 2..6 {
		next_frame(&mut consumer)
			.await
			.unwrap()
			.expect("a packet past the hole");
	}
	// They report when they landed too, which a gate's hold counts from.
	assert!(
		consumer.arrival().is_some_and(|arrived| arrived <= since),
		"a packet past the hole reports when it was read: {:?}, read from {since:?}",
		consumer.arrival()
	);
	// Steady arrivals after it, read as they land, close the interval that measured the wait.
	let resumed = 6 + (since.elapsed().as_millis() / 20) as u64;
	for sequence in resumed..resumed + 100 {
		write(sequence);
		next_frame(&mut consumer).await.unwrap().expect("a steady packet");
		tokio::time::advance(Duration::from_millis(20)).await;
	}
	assert!(
		consumer.delay() <= estimate,
		"the wait read as jitter: {:?} after, {estimate:?} before",
		consumer.delay()
	);
}

/// A group lost between a declared end and what resumes leaves the end declared, as the
/// browser's consumer does: the estimator measures the same as when nothing was lost.
#[tokio::test(start_paused = true)]
async fn a_declared_end_survives_a_lost_group() {
	let case = crate::jitter::tests::case("silence");
	assert!(!case.ends.is_empty());
	assert_eq!(replay(&case, true).await, replay(&case, false).await);
}

/// The frame term is the packet's full duration, pre-skip included: Opus trims
/// codec delay off the first packet, and reading the frame off what came out
/// would shrink the term by exactly that much.
#[kio::test]
async fn opus_states_its_own_frame_duration() {
	let mut encoder = Encoder::new(&EncodeConfig::new(48_000, Layout::Mono)).unwrap();
	let mut catalog = encoder.catalog();
	// Every packet counts here; the warmup tests cover trimming.
	catalog.warmup = None;

	let (broadcast, track) = published();
	let mut producer = packets(track);
	let mut consumer = consume(&broadcast, &catalog, Options::new()).await;

	producer
		.write(
			framed(
				0,
				crate::single(encoder.encode_all(&vec![0.25f32; encoder.frame_size()]).unwrap()).payload,
			)
			.with_keyframe(true),
		)
		.unwrap();
	producer.cut(None).unwrap();

	let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
	assert!(
		frame.data.len() / size_of::<f32>() < encoder.frame_size(),
		"pre-skip is trimmed"
	);
	// The cold start reads 40 ms, plus one 20 ms packet.
	assert_eq!(consumer.delay(), Duration::from_millis(60));
}

#[kio::test]
async fn a_delay_beyond_max_age_is_refused() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = hang::container::track_info(hang::catalog::PRIORITY.audio).with_max_age(Duration::from_millis(100));
	let _track = broadcast.create_track("audio", info).unwrap();
	let catalog = pcm();

	let options = |delay| Options {
		delay: Delay {
			min: Some(Duration::from_millis(delay)),
			..Delay::default()
		},
		estimate: false,
		..Options::new()
	};
	let err = Consumer::new(&broadcast.consume(), &catalog, "audio", options(101))
		.await
		.err()
		.expect("a delay the publisher cannot hold");
	assert!(matches!(err, Error::Unsupported(_)), "{err}");

	let consumer = consume(&broadcast, &catalog, options(100)).await;
	assert_eq!(consumer.delay(), Duration::from_millis(100));

	// A longer budget is only an offer, so it is clamped instead.
	let options = Options {
		delay: up_to(Duration::from_millis(500)),
		..Options::new()
	};
	let consumer = consume(&broadcast, &catalog, options).await;
	assert_eq!(consumer.max_delay(), Duration::from_millis(100));
}

#[kio::test]
async fn reads_the_container_the_catalog_declares() {
	let (broadcast, track) = published();
	let observed = track.clone();
	let mut catalog = pcm();
	catalog.container = hang::catalog::Container::Loc;

	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::loc(moq_mux::container::Kind::Audio),
	);
	let max_delay = Duration::from_millis(250);
	let mut consumer = consume(
		&broadcast,
		&catalog,
		Options {
			delay: up_to(max_delay),
			..Options::new()
		},
	)
	.await;
	assert_eq!(live_max(&observed.subscription().unwrap()), Some(max_delay));

	let samples = [0.25f32, -0.5, 0.75, -1.0];
	let payload: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
	producer
		.write(moq_mux::container::Frame::new(Timestamp::ZERO, payload).with_keyframe(true))
		.unwrap();

	let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
	assert_eq!(
		Format::F32.as_interleaved_f32(&frame.data, 1).unwrap().as_ref(),
		samples
	);
}

/// The catalog picks the framing, not this crate. Hardcoding the legacy wire
/// read a CMAF fragment as a varint timestamp plus a payload, which handed the
/// codec garbage instead of failing, so anything published by `moq import
/// fmp4` was undecodable.
#[kio::test]
async fn decodes_a_cmaf_framed_track() {
	let input = Input {
		format: Format::F32,
		sample_rate: 48_000,
		layout: Layout::Stereo,
	};

	// One real Opus packet, so a mis-framed read can't accidentally decode.
	let mut encoder = Encoder::new(&EncodeConfig::new(input.sample_rate, input.layout)).unwrap();
	let mut catalog = encoder.catalog();
	// Every packet counts here; the warmup tests cover trimming.
	catalog.warmup = None;
	let pcm = vec![0.0f32; encoder.frame_size() * encoder.codec_channels() as usize];
	let packet = crate::single(encoder.encode_all(&pcm).unwrap());

	// Re-describe the same rendition as CMAF and publish it that way.
	let muxer = moq_mux::container::fmp4::Muxer::audio(&catalog).unwrap();
	let init = muxer.init().unwrap().expect("an out-of-band codec has an init segment");
	catalog.container = hang::catalog::Container::Cmaf { init };

	let broadcast = moq_net::broadcast::Info::new().produce();
	// A CMAF track counts in its init's ticks.
	let info = hang::container::track_info(hang::catalog::PRIORITY.audio).with_timescale(muxer.timescale());
	let track = broadcast.create_track("audio", info).unwrap();
	let container = moq_mux::catalog::hang::Wire::try_from(&catalog).unwrap();
	let mut producer = moq_mux::container::Producer::new(track, container);

	let mut consumer = consume(&broadcast, &catalog, Options::new()).await;

	producer
		.write(moq_mux::container::Frame::new(Timestamp::ZERO, packet.payload).with_keyframe(true))
		.unwrap();
	producer.cut(None).unwrap();

	// The whole packet decodes: one 20 ms Opus frame at 48 kHz, less the pre-skip
	// trimmed off the first packet. Reading the fragment as legacy hands the codec
	// a slice of the moof instead, which still decodes, just to a shorter buffer.
	let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
	// `as_micros`, not `==`: the CMAF path carries the fmp4 timescale and
	// `Timestamp`'s equality is structural, so the scales would have to match too.
	assert_eq!(frame.timestamp.as_micros().unwrap(), 0);
	let samples = Format::F32.as_interleaved_f32(&frame.data, 2).unwrap();
	assert_eq!(samples.len(), (960 - 312) * 2);
}

/// Decoded samples stay where the source put them, whatever chunk the resampler holds them in:
/// the PCM is a ramp whose value is its own time, so every output sample says where it belongs.
/// Packets that don't fill a chunk, stamps rounded to a millisecond, holes, and the end of the
/// track neither move, drop, nor splice any of it.
#[tokio::test(start_paused = true)]
async fn resampled_samples_keep_their_place_on_the_timeline() {
	for seed in 0..32 {
		let mut random = crate::ring::test::Random::new(seed);
		let (rate, out_rate) = random.pick(&[(44_100, 48_000), (48_000, 44_100), (48_000, 48_000), (16_000, 48_000)]);
		let samples = random.pick(&[441, 882, 960, 1024]);
		let millis = random.below(2) == 0;
		let (broadcast, track) = published();
		let mut producer = packets(track);
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, 1);
		let options = Options {
			output: Output {
				sample_rate: Some(out_rate),
				..Output::default()
			},
			delay: up_to(Duration::from_secs(20)),
			..Options::new()
		};
		let mut consumer = consume(&broadcast, &catalog, options).await;

		// Each run of contiguous packets, in seconds.
		let mut runs: Vec<(f64, f64)> = Vec::new();
		let mut at = 0u64;
		for index in 0..40 {
			let hole = index > 0 && random.below(8) == 0;
			if hole {
				at += u64::from(rate) * (30 + random.below(170) as u64) / 1000;
			}
			let time = |sample: u64| sample as f64 / f64::from(rate);
			let end = at + samples as u64;
			match runs.last_mut() {
				Some(run) if !hole => run.1 = time(end),
				_ => runs.push((time(at), time(end))),
			}
			let ramp: Vec<u8> = (at..end)
				.flat_map(|i| ((time(i) / 16.0) as f32).to_le_bytes())
				.collect();
			let stamp = match millis {
				true => Timestamp::from_millis(at * 1000 / u64::from(rate)).unwrap(),
				false => Timestamp::from_scale(at, rate.into()).unwrap(),
			};
			producer
				.write(moq_mux::container::Frame::new(stamp, ramp).with_keyframe(true))
				.unwrap();
			at = end;
		}
		let _finished = producer.finish().unwrap();

		let context = format!("seed {seed} {rate}->{out_rate} by {samples}");
		let slack = if millis { 0.0011 } else { 0.0001 };
		let mut heard = vec![0; runs.len()];
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			let start = frame.timestamp.as_micros().unwrap() as f64 / 1e6;
			let run = runs.iter().position(|run| start < run.1).expect("a frame past the end");
			let (from, to) = runs[run];
			assert!(start >= from - slack, "{context}: a frame at {start} in no run");
			let pcm = Format::F32.as_interleaved_f32(&frame.data, 1).unwrap();
			heard[run] += pcm.len();
			for (index, sample) in pcm.iter().enumerate() {
				let time = start + index as f64 / f64::from(out_rate);
				// The filter reaches across a run's edges into silence.
				if time > from + 0.01 && time < to - 0.01 {
					let source = f64::from(*sample) * 16.0;
					assert!((source - time).abs() <= slack, "{context}: {source} played at {time}");
				}
			}
		}
		for (run, heard) in runs.iter().zip(heard) {
			let whole = (run.1 - run.0) * f64::from(out_rate);
			assert!(
				(heard as f64 - whole).abs() <= 8.0,
				"{context}: {heard} frames of {whole}"
			);
		}
	}
}

/// How late a voice track plays past an outage when each frame sounds as it is read, or once
/// everything before it has: 4 s of 20 ms Opus packets in 100 ms groups, where everything
/// captured from 2 s on lands at once `outage` after that. Also returns whether any of it was a gap.
async fn late_after(outage: Duration, max: Duration) -> (Duration, bool) {
	let mut encoder = Encoder::new(&EncodeConfig {
		kind: Some(crate::encode::Kind::Voice),
		..EncodeConfig::new(48_000, Layout::Mono)
	})
	.unwrap();
	let catalog = encoder.catalog();
	assert!(catalog.warmup.is_some(), "the warmup must not add to the delay");
	let (broadcast, track) = published();
	let options = Options {
		delay: up_to(max),
		..Options::new()
	};
	let mut consumer = consume(&broadcast, &catalog, options).await;

	let tick = Duration::from_millis(20);
	let down = Duration::from_secs(2);
	let start = kio::clock::now();
	tokio::spawn(async move {
		let mut producer = packets(track);
		for packet in 0..200u32 {
			let pcm: Vec<f32> = (packet * 960..(packet + 1) * 960)
				.map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5)
				.collect();
			let payload = crate::single(encoder.encode_all(&pcm).unwrap()).payload;
			let at = tick * packet;
			let lands = start.saturating_add(if at < down { at } else { at.max(down + outage) });
			// The backlog lands in one go, with no yield for the reader to start on its oldest group.
			if lands > kio::clock::now() {
				kio::clock::sleep_until(lands).await;
			}
			let micros = at.as_micros() as u64;
			producer
				.write(framed(micros, payload).with_keyframe(packet % 5 == 0))
				.unwrap();
			if packet % 5 == 4 {
				let end = Timestamp::from_micros(micros + 20_000).unwrap();
				producer.cut(Some(end)).unwrap();
			}
		}
		let _finished = producer.finish().unwrap();
	});

	let mut sounded = Duration::ZERO;
	let (mut late, mut gap) = (Duration::ZERO, false);
	while let Some(read) = consumer.read().await.unwrap() {
		let Read::Frame(frame) = read else {
			gap |= matches!(read, Read::Gap { .. });
			continue;
		};
		let begins = sounded.max(kio::clock::now().saturating_duration_since(start));
		late = begins.saturating_sub(Duration::try_from(frame.timestamp).unwrap());
		let samples = frame.data.len() / size_of::<f32>();
		sounded = begins + Duration::from_secs_f64(samples as f64 / 48_000.0);
	}
	if gap {
		assert_eq!(consumer.stats().concealed, 0, "outage {outage:?} at {max:?}");
	}
	(late, gap)
}

/// Speech resumes from an outage longer than the max delay at the oldest group still within it, so
/// at most that group's 100 ms later. Neither the warmup, read long before, nor audio concealing the
/// outage adds to that.
#[tokio::test(start_paused = true)]
async fn an_outage_leaves_speech_within_the_max_delay() {
	for max in [150, 350, 750] {
		// Every phase of the outage's end against the groups.
		for outage in [500, 1500, 1520, 1540, 1560, 1580] {
			let (late, gap) = late_after(Duration::from_millis(outage), Duration::from_millis(max)).await;
			let context = format!("{late:?} late after {outage} ms at max {max}");
			// Losing at most one group, which is concealed whole, everything plays on with no gap.
			assert_eq!(gap, outage > max + 200, "{context}");
			let bound = match gap {
				true => Duration::from_millis(max + 100),
				// As late as the outage left it, and the codec's 6.5 ms of priming that never played.
				false => Duration::from_micros(outage * 1000 + 6_500),
			};
			assert!(late <= bound, "{context}");
		}
	}
}
