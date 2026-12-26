async fn decoded_frame(consumer: &mut crate::decode::Consumer) -> Result<Option<Frame>, Error> {
	loop {
		match consumer.read().await? {
			Some(crate::decode::Read::Frame(frame)) => return Ok(Some(frame)),
			Some(crate::decode::Read::Gap { .. } | crate::decode::Read::End { .. }) => {}
			None => return Ok(None),
		}
	}
}

use std::task::Poll;
use std::time::Duration;

use super::*;
use crate::decode::{Consumer as AudioConsumer, Options as DecodeOptions};
use crate::{Activity, Format, Layout};

/// The next published packet, passing over gaps and ends.
async fn packet<F: moq_mux::container::Container>(reader: &mut moq_mux::container::Consumer<F>) -> Option<MuxFrame>
where
	F::Error: std::fmt::Debug,
{
	loop {
		if let moq_mux::container::Read::Frame { frame, .. } = reader.read().await.unwrap()? {
			return Some(frame);
		}
	}
}

/// A track asked for again after its producer dropped while read is served by a producer on
/// the request, published with the same options, and its reader reads on.
#[tokio::test(start_paused = true)]
async fn a_requested_producer_serves_a_renewal() {
	let options = Options { track: None, ..pcm() };
	let (broadcast, catalog) = publication();
	let mut requests = broadcast.requests();
	// Only a track a handler served is asked for again, so the first producer serves one too.
	let name = "audio";
	let track = broadcast.consume().track(name).unwrap().subscribe(None);
	let request = requests.requested_track().await.unwrap();
	let mut producer = Producer::requested(request, catalog.clone(), Input::default(), &options).unwrap();
	let track = track.await.unwrap();
	let mut reader =
		moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));
	producer.write(&pcm_frame(&[0.5; 1920], 0)).unwrap();
	assert_eq!(
		packet(&mut reader).await.unwrap().timestamp,
		Timestamp::from_micros(0).unwrap()
	);
	drop(producer);

	let request = requests.requested_track().await.unwrap();
	assert_eq!(request.name(), name);
	assert!(!catalog.snapshot().audio.renditions.contains_key(name));
	let mut next = Producer::requested(request, catalog.clone(), Input::default(), &options).unwrap();
	assert!(catalog.snapshot().audio.renditions.contains_key(name));
	next.write(&pcm_frame(&[0.25; 1920], 20_000)).unwrap();
	assert_eq!(
		packet(&mut reader).await.unwrap().timestamp,
		Timestamp::from_micros(20_000).unwrap()
	);
}

/// The clock is an option, so a requested producer follows capture stamps as a new one does:
/// stamps that jump forward and stay there for a window move its PTS with them, where
/// [`Clock::Samples`] counts on from the first frame.
#[kio::test]
async fn a_requested_producer_follows_the_clock_it_is_given() {
	let last_pts = |clock: Clock| async move {
		let input = Input::default();
		let options = Options {
			config: Config::from_input(super::super::Codec::Pcm, &input),
			clock: Some(clock),
			..Options::default()
		};
		let (broadcast, catalog) = publication();
		let mut requests = broadcast.requests();
		let track = broadcast.consume().track("audio").unwrap().subscribe(None);
		let request = requests.requested_track().await.unwrap();
		let mut producer = Producer::requested(request, catalog, input, &options).unwrap();
		let mut reader = moq_mux::container::Consumer::new(
			track.await.unwrap(),
			moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
		);
		let mut last = 0;
		// 20 ms frames, 4 s in all, whose stamps jump 10 s forward after the first 2 s.
		for index in 0..200_u64 {
			let jump = if index >= 100 { 10_000_000 } else { 0 };
			producer.write(&pcm_frame(&[0.5; 1920], index * 20_000 + jump)).unwrap();
			while let Some(Some(packet)) = now_or_never(packet(&mut reader)) {
				last = packet.timestamp.as_micros().unwrap();
			}
			kio::clock::sim::yield_now().await;
		}
		last
	};
	assert!(last_pts(Clock::Samples).await < 5_000_000);
	assert!(last_pts(Clock::Host).await > 10_000_000);
}

/// A packet that fails to publish drops the track and releases its catalog rendition while the
/// producer is still held, and every later call reports the same cause.
#[tokio::test(start_paused = true)]
async fn a_failed_publish_releases_the_rendition() {
	let (broadcast, catalog) = publication();
	let mut producer = publish(&broadcast, catalog.clone(), &pcm());
	let name = producer.track_name().to_owned();
	assert!(catalog.snapshot().audio.renditions.contains_key(&name));

	// Another handle ends the track, so the next packet has nowhere to go.
	drop(producer.track().unwrap().clone().finish().unwrap());
	let err = producer.write(&pcm_frame(&[0.5; 1920], 0)).unwrap_err();
	assert!(!catalog.snapshot().audio.renditions.contains_key(&name));
	let again = producer.write(&pcm_frame(&[0.5; 1920], 20_000)).unwrap_err();
	assert_eq!(again.to_string(), err.to_string());
	assert_eq!(producer.track_name(), name);
	assert!(producer.finish().is_err());
}

/// A renewal served with options that change its track info ends the track with
/// `MalformedTrack`, so the producer fails rather than advertise a rendition nothing will carry.
#[tokio::test(start_paused = true)]
async fn a_requested_producer_refuses_a_renewal_it_would_change() {
	let options = Options { track: None, ..pcm() };
	let (broadcast, catalog) = publication();
	let mut requests = broadcast.requests();
	let reader = broadcast.consume().track("audio").unwrap().subscribe(None);
	let track = requests
		.requested_track()
		.await
		.unwrap()
		.accept(catalog.track_info(hang::catalog::PRIORITY.audio - 1));
	let mut reader = reader.await.unwrap();
	drop(track);

	let request = requests.requested_track().await.unwrap();
	let refused = Producer::requested(request, catalog.clone(), Input::default(), &options);
	assert!(matches!(refused, Err(Error::Net(moq_net::Error::MalformedTrack))));
	assert!(!catalog.snapshot().audio.renditions.contains_key("audio"));
	assert!(matches!(reader.recv_group().await, Err(moq_net::Error::MalformedTrack)));
}

/// A name the catalog already gives another producer is refused before the request is
/// accepted, rejecting it with `NotFound` rather than a drop its reader would ask again for.
#[tokio::test(start_paused = true)]
async fn a_requested_producer_rejects_a_name_the_catalog_refuses() {
	let options = Options { track: None, ..pcm() };
	let (broadcast, catalog) = publication();
	let mut requests = broadcast.requests();
	let other = moq_net::broadcast::Info::new().produce();
	let claimed = Options {
		track: Some("audio".into()),
		..options.clone()
	};
	let _claim = Producer::new(&other, catalog.clone(), Input::default(), &claimed).unwrap();

	let reader = broadcast.consume().track("audio").unwrap().subscribe(None);
	let request = requests.requested_track().await.unwrap();
	let refused = Producer::requested(request, catalog, Input::default(), &options);
	assert!(matches!(refused, Err(Error::Hang(hang::Error::Duplicate(_)))));
	assert!(matches!(
		reader.await,
		Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
	));
}

/// A request names its track, so a requested producer given a name of its own fails and
/// rejects the request, ending the subscriber waiting on it.
#[tokio::test(start_paused = true)]
async fn a_requested_producer_refuses_another_name() {
	let (broadcast, catalog) = publication();
	let mut requests = broadcast.requests();
	let pending = broadcast.consume().track("audio").unwrap().subscribe(None);
	let request = requests.requested_track().await.unwrap();
	let options = Options {
		track: Some("other".into()),
		..Options::default()
	};
	assert!(Producer::requested(request, catalog, Input::default(), &options).is_err());
	assert!(matches!(
		pending.await,
		Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
	));
}

#[cfg(feature = "capture")]
mod capture;
mod interval;

/// A broadcast and its catalog, to publish on.
fn publication() -> (moq_net::broadcast::Producer, moq_mux::catalog::Producer) {
	configured(moq_mux::catalog::Config::default())
}

/// A [`publication`] that retains audio for `max_age`.
fn retaining(max_age: Duration) -> (moq_net::broadcast::Producer, moq_mux::catalog::Producer) {
	configured(moq_mux::catalog::Config::default().with_max_age(max_age))
}

fn configured(config: moq_mux::catalog::Config) -> (moq_net::broadcast::Producer, moq_mux::catalog::Producer) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
	(broadcast, catalog)
}

/// Options encoding `config` onto the track [`read`] subscribes to.
fn audio(config: Config) -> Options {
	Options {
		track: Some("audio".into()),
		config,
		..Options::default()
	}
}

/// Uncompressed audio at the default input's own format, so payloads are the samples written.
fn pcm() -> Options {
	audio(Config::from_input(super::super::Codec::Pcm, &Input::default()))
}

/// AAC from mono 48 kHz input: 1024-frame packets behind 2112 frames of priming.
fn aac_config() -> Config {
	Config::from_input(super::super::Codec::Aac, &Input::new(48_000, Layout::Mono))
}

fn publish(
	broadcast: &moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
	options: &Options,
) -> Producer {
	Producer::new(broadcast, catalog, Input::default(), options).unwrap()
}

/// A producer of [`aac_config`] on the stub codec.
fn aac(broadcast: &moq_net::broadcast::Producer, catalog: moq_mux::catalog::Producer, options: &Options) -> Producer {
	let _stub = crate::encode::backend::stub::install();
	Producer::new(broadcast, catalog, Input::new(48_000, Layout::Mono), options).unwrap()
}

type Reader = moq_mux::container::Consumer<moq_mux::container::legacy::Wire>;

/// Reads the published track, keeping everything written before each read.
async fn read(broadcast: &moq_net::broadcast::Producer) -> Reader {
	read_back(broadcast, Some(Duration::from_secs(60))).await
}

/// Reads the published track, joining up to `max` behind live, or with no bound.
async fn read_back(broadcast: &moq_net::broadcast::Producer, max: Option<Duration>) -> Reader {
	let live = moq_net::track::Start::Live { min: None, max };
	subscribe(
		broadcast,
		moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(live)]),
	)
	.await
}

async fn subscribe(broadcast: &moq_net::broadcast::Producer, subscription: moq_net::track::Subscription) -> Reader {
	let track = broadcast.consume().track("audio").unwrap();
	let track = track.subscribe(subscription).await.unwrap();
	moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio))
}

/// When the 20 ms frame `index` starts, on a timeline from one second.
fn at(index: u64) -> Timestamp {
	Timestamp::from_micros(1_000_000 + index * 20_000).unwrap()
}

/// The 20 ms stereo frame [`at`] `index`, every sample `sample`.
fn frame_at(index: u64, sample: f32) -> Frame {
	pcm_frame(&[sample; 1920], micros(at(index)))
}

/// The stamp and payload of every packet left on a finished track.
async fn packets(reader: &mut Reader) -> Vec<(u64, Bytes)> {
	let mut packets = Vec::new();
	while let Some(frame) = packet(reader).await {
		packets.push((micros(frame.timestamp), frame.payload));
	}
	packets
}

#[tokio::test]
#[ignore = "measures real codec CPU; release benchmark, run by nightly"]
async fn benchmark_raw_audio() {
	println!("tracks,retention_secs,always_on,idle_ms,catchup_ms");
	for tracks in [1, 8] {
		for seconds in [1, 30] {
			for active in [true, false] {
				let (broadcast, catalog) = retaining(Duration::from_secs(seconds));
				let mut producers: Vec<_> = (0..tracks)
					.map(|_| Producer::new(&broadcast, catalog.clone(), Input::default(), &Options::default()).unwrap())
					.collect();
				for producer in &mut producers {
					producer.set_active(active, Timestamp::ZERO).unwrap();
				}
				let pcm: Vec<_> = (0..1920).map(|index| (index as f32 * 0.1).sin() * 0.1).collect();
				let start = kio::clock::now();
				for index in 0..3000 {
					let frame = pcm_frame(&pcm, index * 20_000);
					for producer in &mut producers {
						producer.write(&frame).unwrap();
					}
				}
				let idle = start.elapsed();
				let start = kio::clock::now();
				for producer in &mut producers {
					loop {
						producer
							.set_active(true, Timestamp::from_micros(60_000_000).unwrap())
							.unwrap();
						if !producer.backlog_ready() {
							break;
						}
					}
				}
				let catchup = start.elapsed();
				println!(
					"{tracks},{seconds},{active},{:.3},{:.3}",
					idle.as_secs_f64() * 1e3,
					catchup.as_secs_f64() * 1e3
				);
				let _finished: Vec<_> = producers
					.into_iter()
					.map(|producer| producer.finish().unwrap())
					.collect();
			}
		}
	}
}

#[tokio::test(start_paused = true)]
async fn raw_history_keeps_codec_boundaries_capture_time_and_the_live_edge() {
	let (broadcast, catalog) = retaining(Duration::from_secs(1));
	let mut producer = publish(&broadcast, catalog, &pcm());
	producer.set_active(false, at(0)).unwrap();
	for index in 0..150 {
		// Capture buffers need not coincide with a codec frame, even across a demand gap.
		producer
			.write(&pcm_frame(&vec![index as f32; 274], micros(at(index))))
			.unwrap();
		producer
			.write(&pcm_frame(&vec![index as f32; 1646], micros(at(index)) + 2854))
			.unwrap();
	}
	assert!(!producer.encoder.started(), "no codec work without demand");
	let mut reader = read(&broadcast).await;
	loop {
		producer.set_active(true, at(150)).unwrap();
		if !producer.backlog_ready() {
			break;
		}
	}
	// History expiring before anything was published leaves no epoch to end with a marker.
	let first = reader.read().await.unwrap().unwrap();
	assert!(
		matches!(&first, moq_mux::container::Read::Frame { frame, .. } if frame.timestamp == at(100)),
		"{first:?}"
	);
	for index in 101..150 {
		let frame = packet(&mut reader).await.unwrap();
		assert_eq!(frame.timestamp, at(index));
		assert_eq!(frame.payload.len(), 1920 * 4);
		assert_eq!(f32::from_le_bytes(frame.payload[..4].try_into().unwrap()), index as f32);
	}
	producer.set_active(false, at(150)).unwrap();
	producer.write(&frame_at(150, 0.5)).unwrap();
	producer.set_active(true, at(151)).unwrap();
	assert_eq!(packet(&mut reader).await.unwrap().timestamp, at(150));
	producer.write(&frame_at(151, 0.5)).unwrap();
	assert_eq!(packet(&mut reader).await.unwrap().timestamp, at(151));
	drop(producer.finish().unwrap());
}

/// A group the join left open when encoding stops ends where its last packet does, so a reader
/// of it, such as a fetch, finishes while the audio is retained rather than waiting for a
/// subscriber to return. The replay that follows opens the next group with no marker.
#[tokio::test(start_paused = true)]
async fn stopping_ends_the_open_group() {
	let (broadcast, catalog) = retaining(Duration::from_secs(30));
	let mut producer = publish(&broadcast, catalog, &pcm());
	producer.set_active(true, at(0)).unwrap();
	producer.write(&frame_at(0, 0.5)).unwrap();
	let open = producer.track().unwrap().largest().expect("a group opened").group;
	producer.set_active(false, at(1)).unwrap();
	producer.write(&frame_at(1, 0.5)).unwrap();

	let mut group = broadcast
		.consume()
		.track("audio")
		.unwrap()
		.fetch_group(open, None)
		.await
		.unwrap();
	assert!(group.read_frame().await.unwrap().is_some());
	let end = now_or_never(group.read_frame()).expect("the open group ended");
	assert!(end.unwrap().is_none());

	producer.set_active(true, at(2)).unwrap();
	assert_eq!(producer.track().unwrap().largest().unwrap().group, micros(at(1)));
	drop(producer.finish().unwrap());
}

/// Stopping partway through a replay ends the open group where its last published packet does,
/// not where the newest retained frame does, so the next replayed frame opens the next group at
/// its own timestamp.
#[tokio::test(start_paused = true)]
async fn stopping_mid_replay_ends_the_group_at_its_last_packet() {
	let (broadcast, catalog) = retaining(Duration::from_secs(30));
	let mut producer = publish(&broadcast, catalog, &pcm());
	producer.set_active(false, at(0)).unwrap();
	for index in 0..3 {
		producer.write(&frame_at(index, 0.5)).unwrap();
	}
	// Each turn replays one retained frame.
	producer.set_active(true, at(3)).unwrap();
	assert_eq!(producer.track().unwrap().largest().unwrap().group, micros(at(0)));
	producer.set_active(false, at(3)).unwrap();
	producer.set_active(true, at(3)).unwrap();
	assert_eq!(producer.track().unwrap().largest().unwrap().group, micros(at(1)));
	drop(producer.finish().unwrap());
}

/// Replay catches up behind the live edge another track already reached; advertising that as
/// delay would buffer playback by the replayed history for the rest of the broadcast.
#[tokio::test(start_paused = true)]
async fn replayed_history_raises_no_catalog_delay() {
	let (broadcast, catalog) = publication();
	let options = |track: &str| Options {
		track: Some(track.into()),
		..Options::default()
	};
	let mut producer = Producer::new(&broadcast, catalog.clone(), Input::default(), &options("audio")).unwrap();
	let mut other = Producer::new(&broadcast, catalog, Input::default(), &options("other")).unwrap();
	producer.set_active(false, at(0)).unwrap();
	for index in 0..50 {
		producer.write(&frame_at(index, 0.1)).unwrap();
	}
	// Another track already reached the live edge.
	for index in 45..50 {
		other.write(&pcm_frame(&vec![0.1; 1920], micros(at(index)))).unwrap();
	}
	loop {
		producer.set_active(true, at(50)).unwrap();
		if !producer.backlog_ready() {
			break;
		}
	}
	for index in 50..55 {
		producer.write(&frame_at(index, 0.1)).unwrap();
	}
	let producer = producer.finish().unwrap();
	let delay = producer.track.estimate().delay;
	assert!(
		delay.is_none_or(|delay| delay < Duration::from_millis(100)),
		"{delay:?}"
	);
	let _finished = other.finish().unwrap();
}

/// History expiring right before capture ends still marks the gap before the final partial frame.
#[tokio::test(start_paused = true)]
async fn finish_marks_a_gap_no_full_frame_carried() {
	let (broadcast, catalog) = publication();
	let mut producer = publish(&broadcast, catalog, &pcm());
	let mut reader = read(&broadcast).await;
	producer.write(&pcm_frame(&vec![0.1; 1920], 1_000_000)).unwrap();
	producer
		.set_active(false, Timestamp::from_micros(1_020_000).unwrap())
		.unwrap();
	producer.write(&pcm_frame(&vec![0.1; 1920], 1_020_000)).unwrap();
	// Half a codec frame stays pending, then the retention expires the backlog as capture stops.
	producer.write(&pcm_frame(&vec![0.1; 960], 1_040_000)).unwrap();
	// The full frames' retention ended at 31.04 s; the partial one's runs to 31.05 s.
	producer
		.set_active(false, Timestamp::from_micros(31_045_000).unwrap())
		.unwrap();
	drop(producer.finish().unwrap());

	let first = reader.read().await.unwrap().unwrap();
	assert!(matches!(first, moq_mux::container::Read::Frame { .. }), "{first:?}");
	// The terminal packet carries its own end; the marker ends the epoch before the gap, ahead of it.
	let next = reader.read().await.unwrap().unwrap();
	assert!(
		matches!(next, moq_mux::container::Read::End { end, .. } if end.as_micros().unwrap() < 1_040_000),
		"the final partial frame joined the epoch before the gap: {next:?}"
	);
}

#[kio::test]
async fn the_partial_frame_expires_with_the_history_before_it() {
	let (broadcast, catalog) = publication();
	let mut producer = publish(&broadcast, catalog, &pcm());
	let mut reader = read(&broadcast).await;
	producer.write(&pcm_frame(&vec![0.1; 1920], 1_000_000)).unwrap();
	producer
		.set_active(false, Timestamp::from_micros(1_020_000).unwrap())
		.unwrap();
	// A full retained frame, then half of one.
	producer.write(&pcm_frame(&vec![0.1; 2880], 1_020_000)).unwrap();
	// Past the partial frame's retention too.
	producer
		.set_active(false, Timestamp::from_micros(31_100_000).unwrap())
		.unwrap();
	drop(producer.finish().unwrap());

	let first = reader.read().await.unwrap().unwrap();
	assert!(
		matches!(first, moq_mux::container::Read::Frame { ref frame, .. } if frame.timestamp.as_micros().unwrap() == 1_000_000),
		"{first:?}"
	);
	// Nothing retained reaches the track after it expired.
	loop {
		match reader.read().await.unwrap() {
			Some(moq_mux::container::Read::Frame { frame, .. }) => {
				panic!("expired audio at {:?} reached the track", frame.timestamp)
			}
			Some(_) => {}
			None => break,
		}
	}
}

/// A replay that published the audio before a break, then lost the frame carrying the break to
/// expiry, still declares the end right away: a muted capture writes nothing that would.
#[tokio::test(start_paused = true)]
async fn an_expired_end_still_follows_the_replayed_audio() {
	let (broadcast, catalog) = publication();
	let mut producer = publish(&broadcast, catalog, &pcm());
	let mut reader = read(&broadcast).await;
	producer
		.set_active(false, Timestamp::from_micros(1_000_000).unwrap())
		.unwrap();
	producer.write(&pcm_frame(&vec![0.1; 1920], 1_000_000)).unwrap();
	producer.write(&pcm_frame(&vec![0.2; 1920], 1_020_000)).unwrap();
	// The mute marks the newest retained frame.
	producer.discontinuity().unwrap();
	// One replay turn publishes the first frame, then the second expires before the next turn.
	producer
		.set_active(true, Timestamp::from_micros(1_040_000).unwrap())
		.unwrap();
	producer
		.set_active(true, Timestamp::from_micros(31_040_000).unwrap())
		.unwrap();

	let first = reader.read().await.unwrap().unwrap();
	assert!(
		matches!(&first, moq_mux::container::Read::Frame { frame, .. } if frame.timestamp.as_micros().unwrap() == 1_000_000),
		"{first:?}"
	);
	let next = now_or_never(reader.read()).expect("the end follows the replayed audio");
	assert!(
		matches!(next, Ok(Some(moq_mux::container::Read::End { .. }))),
		"{next:?}"
	);
	drop(producer.finish().unwrap());
}

#[tokio::test(start_paused = true)]
async fn demand_follows_subscribers_and_closes_with_the_producer() {
	let (broadcast, catalog) = publication();
	let options = audio(Config::default());
	let producer = publish(&broadcast, catalog, &options);
	let mut demand = producer.demand();

	assert_eq!(demand.name(), "audio");
	assert!(!demand.wanted());
	let subscriber = broadcast
		.consume()
		.track("audio")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let wanted = async {
		while !demand.wanted_changed().await? {}
		moq_net::Result::Ok(())
	};
	kio::clock::timeout(Duration::from_secs(1), wanted)
		.await
		.expect("subscription demand")
		.unwrap();
	assert!(demand.wanted());

	drop(subscriber);
	let unwanted = async {
		while demand.wanted_changed().await? {}
		moq_net::Result::Ok(())
	};
	kio::clock::timeout(Duration::from_secs(1), unwanted)
		.await
		.expect("subscription released")
		.unwrap();
	assert!(!demand.wanted());

	drop(producer.finish().unwrap());
	let closed = kio::clock::timeout(Duration::from_secs(1), demand.closed())
		.await
		.expect("producer closed");
	assert!(closed.is_ok(), "{closed:?}");
}

/// A finished publication may live as long as its broadcast; the codec and input
/// allocation count must stay flat as more tracks retire on it.
#[tokio::test(start_paused = true)]
async fn finished_publications_release_encoding_resources() {
	let backend = crate::encode::backend::stub::install();
	let (broadcast, catalog) = publication();
	let mut retired = Vec::new();
	for index in 0..16 {
		let input = Input {
			format: Format::F32,
			sample_rate: 44_100,
			layout: Layout::Stereo,
		};
		let options = Options {
			track: Some(format!("audio-{index}")),
			config: Config::from_input(crate::encode::Codec::Aac, &Input::new(48_000, Layout::Mono)),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();
		assert_eq!(backend.resources(), 1);
		producer.write(&pcm_frame(&vec![0.1; 4096], 0)).unwrap();
		assert!(producer.pending.capacity() > 0);
		assert!(producer.remix.is_some());
		retired.push(producer.finish().unwrap());
		assert_eq!(backend.resources(), 0, "retired {index} codecs");

		// Retention still owns both the published track and its catalog rendition.
		let mut reader = broadcast
			.consume()
			.track(&format!("audio-{index}"))
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		let mut frames = 0;
		while let Some(mut group) = reader.recv_group().await.unwrap() {
			while group.read_frame().await.unwrap().is_some() {
				frames += 1;
			}
		}
		assert!(frames > 0);
		assert_eq!(catalog.snapshot().audio.renditions.len(), index + 1);
	}
	assert_eq!(backend.resources(), 0);
	assert_eq!(retired.len(), 16);
}

/// A clip that ends while the source stays live is heard whole: `discontinuity` publishes its
/// partial last frame and the codec's lookahead, and the clip after it decodes on its own.
#[kio::test]
async fn discontinuity_publishes_the_clip_tail() {
	for (codec, rate) in [(super::super::Codec::Opus, 48_000), (super::super::Codec::Pcm, 44_100)] {
		let options = audio(Config { codec, ..mono(None) });
		let mut decoder_config = Encoder::new(&options.config).unwrap().catalog();
		decoder_config.warmup = None;
		let (broadcast, catalog) = publication();
		let input = Input::new(rate, Layout::Mono);
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let mut audio = AudioConsumer::new(
			&broadcast.consume(),
			&decoder_config,
			"audio",
			DecodeOptions {
				delay: crate::decode::Delay::default().with_max(Duration::from_secs(60)),
				..DecodeOptions::new()
			},
		)
		.await
		.unwrap();

		// Not a whole number of codec frames, with an impulse in the partial last one.
		let frames = rate as usize / 10 + 123;
		let mut clip = vec![0.0f32; frames];
		clip[frames - 50] = 1.0;
		producer.write(&pcm_frame(&clip, 0)).unwrap();
		producer.discontinuity().unwrap();
		producer.write(&pcm_frame(&tone(), 50_000)).unwrap();
		drop(producer.finish().unwrap());

		// The clip's padded tail decodes after the End that bounds it, so its frames are told apart
		// from the next clip's by where they start.
		let clip_end = frames as u64 * 1_000_000 / u64::from(rate);
		let (mut first, mut second, mut ends) = (Vec::new(), Vec::new(), 0);
		let mut resumed_at = None;
		while let Some(read) = audio.read().await.unwrap() {
			match read {
				crate::decode::Read::Frame(frame) => {
					let pcm = Format::F32.as_interleaved_f32(&frame.data, 1).unwrap().into_owned();
					if micros(frame.timestamp) < clip_end {
						first.extend(pcm);
					} else {
						resumed_at.get_or_insert(micros(frame.timestamp));
						second.extend(pcm);
					}
				}
				crate::decode::Read::End { .. } => ends += 1,
				crate::decode::Read::Gap { .. } => panic!("{codec:?}: the flush read as lost media"),
			}
		}
		let output = audio.sample_rate() as usize;
		let expected = frames * output / rate as usize;
		assert!(
			first.len().abs_diff(expected) <= 1,
			"{codec:?}: the clip decoded {} of {expected} samples",
			first.len()
		);
		let peak = first[first.len() - 200..]
			.iter()
			.fold(0.0f32, |peak, sample| peak.max(sample.abs()));
		assert!(peak > 0.1, "{codec:?}: the clip's tail lost its impulse: peak {peak}");
		assert!(!second.is_empty(), "{codec:?}: nothing decoded after the discontinuity");
		// The next clip was stamped inside the flushed one, so it starts right where that ends.
		let resumed_at = resumed_at.unwrap();
		assert!(
			(clip_end..clip_end + 1_000).contains(&resumed_at),
			"{codec:?}: resumed at {resumed_at} after a clip ending at {clip_end}"
		);
		// The clip's tail and the marker each end it, then the track's own finish does.
		assert_eq!(ends, 3, "{codec:?}");
	}
}

/// Batching cannot change what is published: every packet, timestamp, group boundary
/// and the flushed tail match whether PCM arrives a frame at a time or in one burst,
/// with or without resampling.
#[kio::test]
async fn batch_size_does_not_change_the_published_track() {
	for input_rate in [48_000u32, 44_100] {
		let input = Input::new(input_rate, Layout::Stereo);
		// Not a whole number of codec frames, so finish flushes a partial tail.
		let frames = input_rate as usize + 123;
		let samples: Vec<f32> = (0..frames * 2)
			.map(|index| (index as f32 * 0.01).sin() * 0.25)
			.collect();
		let mut reference = None;
		for batch in [1, 7, 959, 961, 1921, 4410, frames] {
			let (broadcast, catalog) = publication();
			let mut options = Options {
				track: Some("audio".to_string()),
				config: Config::from_input(super::super::Codec::Pcm, &input),
				..Options::default()
			};
			options.config.sample_rate = 48_000;
			let mut producer = Producer::new(&broadcast, catalog, input.clone(), &options).unwrap();
			let mut reader = read(&broadcast).await;

			for (index, chunk) in samples.chunks(batch * 2).enumerate() {
				let at = (index * batch) as u64 * 1_000_000 / input_rate as u64;
				producer.write(&pcm_frame(chunk, 1_000_000 + at)).unwrap();
			}
			drop(producer.finish().unwrap());

			let mut published = Vec::new();
			while let Some(read) = reader.read().await.unwrap() {
				published.push(match read {
					moq_mux::container::Read::Frame { group, frame, .. } => (
						format!("{group} {:?} {}", frame.timestamp, frame.keyframe),
						frame.payload,
					),
					other => (format!("{other:?}"), Bytes::new()),
				});
			}
			if input_rate == 48_000 {
				// PCM at the codec rate publishes exactly the input, its final frame zero-padded.
				let payload: Vec<u8> = published.iter().flat_map(|(_, payload)| payload.to_vec()).collect();
				let expected: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
				assert_eq!(
					payload.len(),
					expected.len().next_multiple_of(1920 * 4),
					"batch={batch}"
				);
				assert_eq!(payload[..expected.len()], expected[..], "batch={batch}");
				assert!(payload[expected.len()..].iter().all(|&byte| byte == 0), "batch={batch}");
			}
			assert_eq!(
				&published,
				reference.get_or_insert_with(|| published.clone()),
				"{input_rate} Hz, batch={batch}"
			);
		}
	}
}

/// A 20 ms frame of a tone libopus codes as speech.
fn tone() -> Vec<f32> {
	(0..960)
		.map(|sample| (sample as f32 * 440.0 * 2.0 * std::f32::consts::PI / 48_000.0).sin() * 0.5)
		.collect()
}

/// One second of tone, two of silence, one of tone, and one of silence, in 20 ms frames.
fn talk() -> Vec<Vec<f32>> {
	let (tone, silence) = (tone(), vec![0.0; 960]);
	[(50, &tone), (100, &silence), (50, &tone), (50, &silence)]
		.into_iter()
		.flat_map(|(count, frame)| std::iter::repeat_n(frame.clone(), count))
		.collect()
}

fn micros(timestamp: Timestamp) -> u64 {
	timestamp.as_micros().unwrap() as u64
}

fn mono(kind: Option<super::super::Kind>) -> Config {
	Config {
		kind,
		..Config::new(48_000, Layout::Mono)
	}
}

/// What a mono 48 kHz producer of `kind` publishes for `frames`, 20 ms each from zero, then a
/// 10 ms partial frame of silence before it finishes, with the activity it reported after
/// each frame.
async fn gated(
	kind: Option<super::super::Kind>,
	join: Duration,
	frames: &[Vec<f32>],
) -> (Vec<moq_mux::container::Read>, Vec<Activity>) {
	let input = Input::new(48_000, Layout::Mono);
	let options = Options {
		track: Some("audio".to_string()),
		config: mono(kind),
		join,
		..Options::default()
	};
	let (broadcast, catalog) = publication();
	let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
	let mut reader = read(&broadcast).await;

	let mut activity = Vec::new();
	for (index, frame) in frames.iter().enumerate() {
		producer.write(&pcm_frame(frame, index as u64 * 20_000)).unwrap();
		activity.push(producer.activity());
	}
	producer
		.write(&pcm_frame(&[0.0; 480], frames.len() as u64 * 20_000))
		.unwrap();
	drop(producer.finish().unwrap());

	let mut read = Vec::new();
	while let Some(item) = reader.read().await.unwrap() {
		read.push(item);
	}
	(read, activity)
}

/// A voice encode publishes push-to-talk's wire shape: libopus's hangover, an end where its
/// discontinuous transmission starts, nothing for the rest of the silence, and resumed speech
/// in a new group on the same timeline. Every join bounds the group speech ended in.
#[tokio::test(start_paused = true)]
async fn voice_sends_nothing_while_its_talker_is_silent() {
	use moq_mux::container::Read;

	let frames = talk();
	// The bare encoder returns libopus's keep-alives, coded frames amid the no-transmit ones,
	// so the producer has some to drop.
	let mut encoder = Encoder::new(&mono(Some(super::super::Kind::Voice))).unwrap();
	let raw: Vec<Encoded> = frames
		.iter()
		.map(|frame| crate::single(encoder.encode_all(frame).unwrap()))
		.collect();
	let first_dtx = raw.iter().position(|packet| packet.activity.is_dtx()).unwrap();
	assert!(
		raw[first_dtx..150].iter().any(|packet| packet.activity.is_active()),
		"no keep-alive in two seconds of silence"
	);
	let paused = first_dtx as u64 * 20_000;
	let second_dtx = 150 + raw[150..].iter().position(|packet| packet.activity.is_dtx()).unwrap();

	for join in [Duration::from_millis(20), Duration::from_millis(100)] {
		let (read, activity) = gated(Some(super::super::Kind::Voice), join, &frames).await;
		let ends: Vec<(usize, u64)> = (read.iter().enumerate())
			.filter_map(|(index, item)| match item {
				Read::End { end, .. } => Some((index, micros(*end))),
				_ => None,
			})
			.collect();
		assert_eq!(ends.len(), 2, "one end per pause: {read:?}");

		// The end is where libopus stopped transmitting, after its hangover.
		let (first, end) = ends[0];
		assert!(
			(paused - 20_000..=paused).contains(&end),
			"end at {end} us, transmission stopped at {paused} us"
		);
		let frame = |index: usize| match &read[index] {
			Read::Frame { group, frame, .. } => Some((*group, micros(frame.timestamp))),
			_ => None,
		};
		let (_, last) = frame(first - 1).expect("a frame before the end");
		assert_eq!(last, paused - 20_000, "the hangover is published whole");

		// Speech resumes on the running timeline, in a group of its own.
		let (resumed, at) = frame(first + 1).expect("speech after the end");
		assert_eq!(at, 3_000_000);
		assert!(
			!read[..first]
				.iter()
				.any(|item| matches!(item, Read::Frame { group, .. } if *group == resumed))
		);
		assert_eq!(
			ends[1].0 - first - 1,
			second_dtx - 150,
			"the speech and the hangover after it"
		);

		// Nothing follows the second end: the finish is silence too.
		assert_eq!(ends[1].0, read.len() - 1, "{:?}", &read[ends[1].0..]);

		// The local indicator follows what the track carries.
		assert_eq!(activity[first_dtx - 1], Activity::Active);
		assert!(activity[first_dtx..150].iter().all(|activity| activity.is_dtx()));
		assert!(activity[150..200].iter().all(|activity| activity.is_active()));
	}
}

/// Only voice suppresses silence: music, and audio of no known kind, publish every frame.
#[tokio::test(start_paused = true)]
async fn other_kinds_send_their_silence() {
	let frames = talk();
	for kind in [None, Some(super::super::Kind::Music)] {
		let (read, activity) = gated(kind, Duration::from_millis(20), &frames).await;
		let published: Vec<u64> = (read.iter())
			.filter_map(|item| match item {
				moq_mux::container::Read::Frame { frame, .. } => Some(micros(frame.timestamp)),
				_ => None,
			})
			.collect();
		let every: Vec<u64> = (0..frames.len() as u64).map(|index| index * 20_000).collect();
		assert_eq!(published[..frames.len()], every, "{kind:?}");
		// The only end is the finish's, which bounds the padded final frame.
		let ends = (read.iter())
			.filter(|item| matches!(item, moq_mux::container::Read::End { .. }))
			.count();
		assert_eq!(ends, 1, "{kind:?}");
		assert!(activity.iter().all(|activity| activity.is_active()), "{kind:?}");
	}
}

/// A mute while the talker is silent ends nothing new: the pause already declared its end.
#[kio::test]
async fn a_mute_in_a_voice_pause_adds_no_end() {
	let options = audio(mono(Some(super::super::Kind::Voice)));
	let (broadcast, catalog) = publication();
	let mut producer = Producer::new(&broadcast, catalog, Input::new(48_000, Layout::Mono), &options).unwrap();
	let mut reader = read(&broadcast).await;

	for (index, frame) in talk()[..150].iter().enumerate() {
		producer.write(&pcm_frame(frame, index as u64 * 20_000)).unwrap();
	}
	assert!(producer.activity().is_dtx());
	producer.discontinuity().unwrap();
	producer.write(&pcm_frame(&tone(), 3_000_000)).unwrap();
	drop(producer);

	let mut ends = 0;
	while let Ok(Some(item)) = reader.read().await {
		match item {
			moq_mux::container::Read::End { .. } => ends += 1,
			moq_mux::container::Read::Frame { frame, .. } if ends > 0 => {
				assert_eq!(micros(frame.timestamp), 3_000_000);
			}
			_ => {}
		}
	}
	assert_eq!(ends, 1);
}

// One 20 ms Opus frame at 48 kHz mono is exactly 960 f32 samples, so each
// `write` of this drains precisely one packet (no resampler, no leftover).
fn full_frame(timestamp_us: u64) -> Frame {
	pcm_frame(&vec![0.1; 960], timestamp_us)
}

fn pcm_frame(samples: &[f32], timestamp_us: u64) -> Frame {
	let data: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
	Frame::new(Timestamp::from_micros(timestamp_us).unwrap(), Bytes::from(data))
}

/// A join of zero would open a group per packet, so the producer refuses it
/// before advertising a track that would never carry the requested layout.
#[tokio::test(start_paused = true)]
async fn a_zero_join_is_refused() {
	let (broadcast, catalog) = publication();
	let options = Options {
		join: Duration::ZERO,
		..Options::default()
	};
	let Err(err) = Producer::new(&broadcast, catalog.clone(), Input::default(), &options) else {
		panic!("a zero join cannot open");
	};
	assert!(matches!(err, Error::Unsupported(_)), "unexpected error: {err:?}");
	assert!(catalog.snapshot().audio.renditions.is_empty());
}

/// Timeline breaks close a partial group and reset the resumed group's packet count.
#[kio::test]
async fn join_restarts_after_a_timeline_break() {
	for deferred in [false, true] {
		let (broadcast, catalog) = publication();
		let input = Input::new(48_000, Layout::Mono);
		let options = Options {
			track: Some("audio".to_string()),
			join: Duration::from_millis(100),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let mut track = broadcast
			.consume()
			.track("audio")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();

		for index in 0..2 {
			producer.write(&full_frame(index * 20_000)).unwrap();
		}
		let mut partial = track.recv_group().await.unwrap().expect("partial group");
		for _ in 0..2 {
			assert!(
				partial.read_frame().await.unwrap().is_some(),
				"packets forward before the group fills"
			);
		}
		assert!(partial.poll_read_frame(&kio::Waiter::noop()).is_pending());

		if deferred {
			producer.reanchor();
			assert!(partial.poll_read_frame(&kio::Waiter::noop()).is_pending());
		} else {
			producer.discontinuity().unwrap();
			for _ in 0..2 {
				assert!(
					partial.read_frame().await.unwrap().is_some(),
					"the flush's end and tail packet join the group"
				);
			}
			assert!(partial.read_frame().await.unwrap().is_none());
		}
		for index in 0..5 {
			producer.write(&full_frame(1_000_000 + index * 20_000)).unwrap();
		}
		assert!(partial.read_frame().await.unwrap().is_none());
		let mut resumed = track.recv_group().await.unwrap().expect("resumed group");
		assert_eq!(
			resumed.start, 1_000_000,
			"the resumed group starts at its first packet, in the track's microseconds"
		);
		for _ in 0..5 {
			assert!(resumed.read_frame().await.unwrap().is_some());
		}
		assert!(resumed.read_frame().await.unwrap().is_none());
	}
}

/// Group starts strictly increase, so a reanchor never stamps below where the packets before
/// it end: an AAC resume closer than its encoder delay, or one that rewinds, shifts its
/// timeline so the priming starts there, keeping each packet's spacing.
#[kio::test]
async fn a_reanchor_resumes_no_earlier_than_the_packets_before_it_end() {
	async fn pts(resume_us: u64) -> Vec<u128> {
		let (broadcast, catalog) = publication();

		let options = Options {
			track: Some("audio".to_string()),
			config: aac_config(),
			// A group per packet, so the break follows a group that ended whole.
			join: Duration::from_millis(20),
			..Options::default()
		};
		let mut producer = aac(&broadcast, catalog, &options);

		let mut reader = read(&broadcast).await;

		// Stamped 956_000 to 1_020_000, the last packet ending at 1_041_333.
		producer.write(&pcm_frame(&[0.1; 4 * 1024], 1_000_000)).unwrap();
		producer.reanchor();
		producer.write(&pcm_frame(&[0.1; 4 * 1024], resume_us)).unwrap();
		let mut pts = Vec::new();
		for _ in 0..8 {
			pts.push(
				packet(&mut reader)
					.await
					.expect("a packet")
					.timestamp
					.as_micros()
					.unwrap(),
			);
		}
		pts.split_off(4)
	}

	// Priming would start at 1_006_000, so the timeline shifts to start it at 1_041_333. The
	// break's marker starts there, so the group after it starts a microsecond later.
	let shifted = vec![1_041_334, 1_062_666, 1_083_999, 1_105_333];
	assert_eq!(pts(1_050_000).await, shifted);
	assert_eq!(pts(1_000_000).await, shifted);
}

/// Priming starting where the packets before a reanchor end lands on the break's marker, so the
/// muxer writes its first packet a unit later. Stopping with only priming in the open group
/// still cuts it at or past its packets, keeping the track.
#[tokio::test(start_paused = true)]
async fn stopping_after_priming_on_a_marker_keeps_the_track() {
	let (broadcast, catalog) = publication();
	let options = audio(aac_config());
	let mut producer = aac(&broadcast, catalog, &options);

	producer.write(&pcm_frame(&[0.1; 4 * 1024], 1_000_000)).unwrap();
	producer.reanchor();
	// The codec returns two priming packets, the first stamped at 1_041_333 and written at 1_041_334.
	producer.write(&pcm_frame(&[0.1; 2 * 1024], 1_000_000)).unwrap();
	producer
		.set_active(false, Timestamp::from_micros(1_100_000).unwrap())
		.unwrap();
	producer
		.set_active(true, Timestamp::from_micros(1_100_000).unwrap())
		.unwrap();
	producer.write(&pcm_frame(&[0.1; 3 * 1024], 1_021_333)).unwrap();
	drop(producer.finish().unwrap());
}

/// Media Foundation restarts its stream at a flush, so `finish` codes a partial tail in the
/// stream the full frames are in: a tail coded as a fresh stream's first frame would decode
/// as a fade-in, overlapped wrongly with the frame before it.
#[cfg(target_os = "windows")]
#[kio::test]
async fn aac_tail_joins_the_codec_stream() {
	let (broadcast, catalog) = publication();

	let input = Input::new(48_000, Layout::Mono);
	let config = Config::from_input(crate::encode::Codec::Aac, &input);
	let options = audio(config.clone());
	let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
	let mut reader = read(&broadcast).await;

	let (full, tail) = (8 * 1024, 300);
	let source: Vec<f32> = (0..full + tail)
		.map(|i| 0.4 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
		.collect();
	producer.write(&pcm_frame(&source, 1_000_000)).unwrap();
	drop(producer.finish().unwrap());

	let catalog = crate::encode::Encoder::new(&config).unwrap().catalog();
	let mut decoder = crate::decode::Decoder::new(&catalog, &crate::decode::Config::default()).unwrap();
	let mut decoded = Vec::new();
	while let Some(frame) = packet(&mut reader).await {
		decoded.extend(
			decoder
				.decode_all(&frame.payload)
				.unwrap()
				.into_iter()
				.flat_map(|d| d.samples),
		);
	}
	decoded.extend(decoder.flush_all().unwrap().into_iter().flat_map(|d| d.samples));
	assert!(decoded.len() >= full + tail, "{} samples", decoded.len());

	let (signal, noise) =
		source[full..]
			.iter()
			.zip(&decoded[full..full + tail])
			.fold((0.0f64, 0.0f64), |(signal, noise), (&a, &b)| {
				let (a, b) = (f64::from(a), f64::from(b));
				(signal + a * a, noise + (a - b) * (a - b))
			});
	let snr = 10.0 * (signal / noise).log10();
	assert!(snr > 30.0, "the tail decodes at {snr:.1} dB");
}

/// `Options::track = None` derives a codec-suffixed name rather than making
/// the caller invent one, mirroring the video side. Pins the exact name the
/// docs promise, and that a second producer doesn't collide with the first.
#[tokio::test(start_paused = true)]
async fn default_options_derive_the_track_name() {
	let (broadcast, catalog) = publication();

	let first = Producer::new(&broadcast, catalog.clone(), Input::default(), &Options::default()).unwrap();
	assert_eq!(first.track_name(), "0.opus");

	let second = Producer::new(&broadcast, catalog, Input::default(), &Options::default()).unwrap();
	assert_eq!(second.track_name(), "1.opus");
}

/// The rendition and the catalog's stats follow the encoder's target from the first on.
#[tokio::test(start_paused = true)]
async fn retuning_updates_the_published_bitrate_in_place() {
	let (broadcast, catalog) = publication();
	let options = audio(Config::default());
	let mut producer = publish(&broadcast, catalog.clone(), &options);
	let reported = || catalog.stats().remove("audio").and_then(|stats| stats.bitrate);
	assert_eq!(reported(), Some(producer.bitrate().as_bps()));
	let before = catalog.snapshot().audio.renditions["audio"].clone();
	let bitrate = moq_net::bandwidth::Rate::from_bps(64_000);
	producer.set_bitrate(bitrate).unwrap();
	let after = catalog.snapshot();
	assert_eq!(after.audio.renditions.len(), 1);
	let mut expected = before;
	expected.bitrate = Some(64_000);
	assert_eq!(after.audio.renditions["audio"], expected);
	assert_eq!(producer.track_name(), "audio");
	assert_eq!(producer.bitrate(), bitrate);
	assert_eq!(reported(), Some(64_000));
	// Encoded-byte detection must not replace the newly configured target.
	for timestamp in [0, 20_000, 40_000] {
		producer.write(&pcm_frame(&vec![0.1; 1920], timestamp)).unwrap();
	}
	assert_eq!(catalog.snapshot().audio.renditions["audio"].bitrate, Some(64_000));
}

/// Captured audio for [`capture_offsets`]: a device clock `ppm` fast of the host's, 10 ms
/// buffers stamped late by up to `late_us`, and from `jump.0` seconds in, stamps moved by
/// `jump.1` microseconds, as a host suspend (forward) or a burst of queued audio (backward).
struct Capture {
	input_rate: u32,
	codec_rate: u32,
	ppm: f64,
	seconds: u64,
	late_us: u64,
	jump: Option<(u64, i64)>,
}

/// How far each packet's PTS lands from the host instant its first sample was captured, in
/// microseconds, by when that sample was captured, in seconds.
///
/// The input is a ramp of its own sample index, so each packet's first sample names the input
/// sample it holds, whatever was resampled, slipped, or dropped. PCM keeps it exact.
async fn capture_offsets(capture: Capture) -> Vec<(f64, f64)> {
	let input = Input::new(capture.input_rate, Layout::Mono);
	let mut config = Config::from_input(super::super::Codec::Pcm, &input);
	config.sample_rate = capture.codec_rate;
	let options = Options {
		track: Some("audio".into()),
		config,
		clock: Some(Clock::Host),
		..Options::default()
	};
	let (broadcast, catalog) = publication();
	let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
	let mut reader = read(&broadcast).await;

	let device_rate = f64::from(capture.input_rate) * (1.0 + capture.ppm * 1e-6);
	let captured = |index: f64| {
		let at = 1.0 + index / device_rate;
		let jump = capture.jump.filter(|(from, _)| at - 1.0 >= *from as f64);
		at + jump.map_or(0.0, |(_, by)| by as f64 / 1e6)
	};
	let block = capture.input_rate as usize / 100;
	let total = capture.input_rate as usize * capture.seconds as usize;
	assert!(total < 1 << 24, "the ramp must stay exact in f32");
	// A fixed LCG, so the jitter is the same every run.
	let mut seed = 0x2545_f491_u64;
	let mut offsets = Vec::new();
	for start in (0..total).step_by(block) {
		seed = seed
			.wrapping_mul(6_364_136_223_846_793_005)
			.wrapping_add(1_442_695_040_888_963_407);
		let late = (seed >> 33) % capture.late_us.max(1);
		let at = (captured(start as f64) * 1e6) as u64 + late;
		let ramp: Vec<f32> = (start..start + block).map(|index| index as f32).collect();
		producer.write(&pcm_frame(&ramp, at)).unwrap();
		while let Some(Some(packet)) = now_or_never(packet(&mut reader)) {
			let first = captured(f64::from(f32::from_le_bytes(packet.payload[..4].try_into().unwrap())));
			offsets.push((first, packet.timestamp.as_micros().unwrap() as f64 - first * 1e6));
		}
		// One task poll per block: the simulator panics on a poll that reads ready too often.
		kio::clock::sim::yield_now().await;
	}
	offsets
}

/// Poll `future` once, for a reader that must not wait on packets not yet written.
fn now_or_never<F: std::future::Future>(future: F) -> Option<F::Output> {
	let mut future = std::pin::pin!(future);
	match future
		.as_mut()
		.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
	{
		Poll::Ready(output) => Some(output),
		Poll::Pending => None,
	}
}

/// The worst offset from `after` seconds on, against the first packet's, in milliseconds.
fn drift(offsets: &[(f64, f64)], after: f64) -> f64 {
	let start = offsets[0].1;
	let offsets = offsets.iter().filter(|(at, _)| *at >= after);
	offsets
		.map(|(_, offset)| (offset - start).abs() / 1e3)
		.fold(0.0, f64::max)
}

/// One 20 ms PCM frame: how far captured audio may drift from its video.
const FRAME_MS: f64 = 20.0;

/// A device clock at the 1000 ppm bound, either way, stays within a frame of its capture
/// stamps, slipping frames at the codec's rate and resampling onto another. Uncorrected, it
/// drifts 30 ms in these 30 s.
#[kio::test]
async fn capture_follows_the_device_clock_onto_the_host_clock() {
	for (input_rate, ppm) in [(48_000, 1000.0), (48_000, -1000.0), (44_100, 1000.0), (44_100, -1000.0)] {
		let offsets = capture_offsets(Capture {
			input_rate,
			codec_rate: 48_000,
			ppm,
			seconds: 30,
			late_us: 2_000,
			jump: None,
		})
		.await;
		let drift = drift(&offsets, 0.0);
		assert!(drift < FRAME_MS, "{input_rate} Hz at {ppm} ppm drifted {drift:.2} ms");
	}
}

/// Stamps that jump further than a ratio can slew put the PTS back on them within a second: a
/// suspended host re-anchors so the gap lands in the PTS, and audio queued past its time is
/// dropped until the stamps catch up, so the timeline never runs backwards.
#[kio::test]
async fn capture_recovers_from_a_jump_in_its_stamps() {
	for jump in [2_000_000, -500_000] {
		let offsets = capture_offsets(Capture {
			input_rate: 48_000,
			codec_rate: 48_000,
			ppm: 0.0,
			seconds: 12,
			late_us: 2_000,
			jump: Some((5, jump)),
		})
		.await;
		let recovered = 1.0 + 5.0 + jump.max(0) as f64 / 1e6 + 1.1;
		let drift = drift(&offsets, recovered);
		assert!(drift < FRAME_MS, "a {jump} us jump left {drift:.2} ms");
		let stamps: Vec<f64> = offsets.iter().map(|(at, offset)| at * 1e6 + offset).collect();
		assert!(stamps.is_sorted(), "a {jump} us jump moved the PTS backwards");
	}
}

/// The room a zero-epoch AAC timeline makes for its priming is a fixed offset, not drift: a
/// device on the host clock resamples the same number of frames whether its timeline shifted
/// or not. Steering the 44 ms out would slew it at the ratio bound for some 20 s and wind a
/// false rate into the loop.
#[kio::test]
async fn capture_steers_past_the_priming_room() {
	fn produced(epoch_us: u64) -> u64 {
		let (broadcast, catalog) = publication();
		let input = Input::new(48_000, Layout::Mono);
		let options = Options {
			track: Some("audio".to_string()),
			config: Config::from_input(crate::encode::Codec::Aac, &input),
			clock: Some(Clock::Host),
			..Options::default()
		};
		let _stub = crate::encode::backend::stub::install();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let block = [0.1; 480];
		for index in 0..2_000u64 {
			producer.write(&pcm_frame(&block, epoch_us + index * 10_000)).unwrap();
		}
		producer.frames_produced
	}

	let shifted = produced(0);
	let unshifted = produced(1_000_000);
	assert!(
		shifted.abs_diff(unshifted) < 1024,
		"the priming room was steered out: {shifted} frames against {unshifted}"
	);
}

/// The first frame's stamp anchors the timeline, which then counts samples whatever later stamps
/// say, until a reanchor lets an idle gap land in it.
#[kio::test]
async fn stamps_count_samples_from_the_anchor() {
	for (reanchor, second, expected) in [(false, 999_999, 1_020_000), (true, 5_000_000, 5_000_000)] {
		let (broadcast, catalog) = publication();
		let mut producer = publish(&broadcast, catalog, &audio(Config::default()));
		let mut reader = read(&broadcast).await;
		producer.write(&pcm_frame(&[0.1; 1920], 1_000_000)).unwrap();
		if reanchor {
			producer.reanchor();
		}
		producer.write(&pcm_frame(&[0.1; 1920], second)).unwrap();
		drop(producer.finish().unwrap());
		let stamps: Vec<u64> = packets(&mut reader).await.iter().map(|(at, _)| *at).collect();
		assert_eq!(stamps[..2], [1_000_000, expected], "reanchor={reanchor}");
	}
}

/// A resampled track starts at its first input stamp, its filter's startup silence dropped, and
/// `finish` flushes the partial chunk and the delay the filter still holds: 8838 frames at 44.1 kHz
/// are ~9620 at 48 kHz, and losing either drops back under the ten Opus packets this passes.
#[kio::test]
async fn a_resampled_track_keeps_its_start_and_tail() {
	let (broadcast, catalog) = publication();
	let options = audio(Config::new(48_000, Layout::Mono));
	let mut producer = Producer::new(&broadcast, catalog, Input::new(44_100, Layout::Mono), &options).unwrap();
	let mut reader = read(&broadcast).await;
	producer.write(&pcm_frame(&[0.25; 8_838], 1_000_000)).unwrap();
	drop(producer.finish().unwrap());
	let packets = packets(&mut reader).await;
	assert_eq!(packets[0].0, 1_000_000);
	assert_eq!(packets.len(), 11);
}

/// `reanchor` drops what the resampler and the codec's lookahead hold as well as the producer's own
/// samples, so `finish` flushes nothing stamped at an anchor that no longer exists.
#[kio::test]
async fn reanchor_drops_everything_buffered() {
	for (rate, samples, published) in [(44_100, 441, 0), (48_000, 960, 1)] {
		let (broadcast, catalog) = publication();
		let options = audio(Config::new(48_000, Layout::Mono));
		let mut producer = Producer::new(&broadcast, catalog, Input::new(rate, Layout::Mono), &options).unwrap();
		let mut reader = read(&broadcast).await;
		producer.write(&pcm_frame(&vec![0.25; samples], 0)).unwrap();
		producer.reanchor();
		drop(producer.finish().unwrap());
		assert_eq!(packets(&mut reader).await.len(), published, "{rate} Hz");
	}
}

/// The packet that reaches the join closes its group, so a join that isn't a whole number of
/// packets rounds up, and one shorter than a packet groups each. The default join is 100 ms.
#[tokio::test(start_paused = true)]
async fn join_packs_packets_per_group() {
	let default = Options::default().join;
	for (frame_us, join, expected) in [
		(20_000, Duration::from_millis(1), 1),
		(20_000, Duration::from_millis(30), 2),
		(2_500, default, 40),
		(10_000, default, 10),
		(20_000, default, 5),
		(40_000, default, 3),
	] {
		let (broadcast, catalog) = publication();
		let mut options = audio(Config::default());
		options.join = join;
		options.config.frame_duration = Duration::from_micros(frame_us);
		let mut producer = publish(&broadcast, catalog, &options);
		let mut reader = read(&broadcast).await;
		let samples = vec![0.1; (frame_us * 96_000 / 1_000_000) as usize];
		for index in 0..expected * 2 {
			producer
				.write(&pcm_frame(&samples, 1_000_000 + index * frame_us))
				.unwrap();
		}
		drop(producer.finish().unwrap());
		let mut groups = std::collections::BTreeMap::new();
		while let Some(read) = reader.read().await.unwrap() {
			if let moq_mux::container::Read::Frame { group, .. } = read {
				*groups.entry(group).or_insert(0) += 1;
			}
		}
		let sizes: Vec<u64> = groups.into_values().take(2).collect();
		assert_eq!(sizes, [expected; 2], "{frame_us} us packets, join {join:?}");
	}
}

/// Replayed groups reach the track as fresh arrivals, so only the encoder can tell they are old:
/// a live viewer rejoining after seconds idle would otherwise receive all of them first. A live
/// join's max age bounds the replay, whatever its deprecated `min` states, and one without a max
/// age drops nothing.
#[tokio::test(start_paused = true)]
async fn demand_replays_only_the_history_its_live_join_wants() {
	let max = Some(Duration::from_millis(130));
	// A 130 ms budget at frame 150 still wants the frames ending after it, 143 onward.
	for (min, max, first) in [
		(None, max, 143),
		(Some(Duration::ZERO), max, 143),
		(Some(Duration::from_secs(10)), max, 143),
		(None, None, 0),
	] {
		let (broadcast, catalog) = publication();
		let mut producer = publish(&broadcast, catalog, &pcm());
		producer.set_active(false, at(0)).unwrap();
		for index in 0..150 {
			producer.write(&frame_at(index, index as f32)).unwrap();
		}
		let live = moq_net::track::Start::Live { min, max };
		let live = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(live)]);
		let mut reader = subscribe(&broadcast, live).await;
		// One replay turn, read at once as a network subscriber is served: the group it wrote is
		// the newest the track holds, so the subscriber's own budget cannot judge it stale.
		producer.set_active(true, at(150)).unwrap();
		let replayed = packet(&mut reader).await.unwrap();
		assert_eq!(replayed.timestamp, at(first), "min {min:?}, max {max:?}");
		drop(producer.finish().unwrap());
	}
}

/// Retention ages retained audio from its capture clock without more capture: a zero-epoch AAC
/// timeline starts its packets 44 ms late to make room for the priming, but expires no later.
#[test]
fn retained_audio_expires_by_its_capture_clock() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let (opus, catalog) = publication();
	let opus = (
		publish(&opus, catalog, &audio(Config::default())),
		vec![0.1; 1920],
		20_000,
	);
	let (broadcast, catalog) = publication();
	// 1024 frames at 48 kHz end at 21_333 us, not 65_333 us.
	let aac = (aac(&broadcast, catalog, &audio(aac_config())), vec![0.1; 1024], 21_333);
	for (mut producer, samples, end) in [opus, aac] {
		let deadline = 30_000_000 + end;
		producer.set_active(false, Timestamp::ZERO).unwrap();
		producer.write(&pcm_frame(&samples, 0)).unwrap();
		assert_eq!(producer.backlog_deadline(), Some(Duration::from_micros(deadline)));
		producer
			.set_active(true, Timestamp::from_micros(deadline).unwrap())
			.unwrap();
		assert!(producer.backlog.is_empty());
		assert!(!producer.encoder.started());
		drop(producer.finish().unwrap());
	}
}

/// AAC can't signal its encoder delay, so each packet is stamped that much earlier and the first
/// input sample still decodes at the anchor. A codec that holds frames returns their packets late,
/// each still at the stamp of the frame it encoded, including those only `finish`'s drain releases.
#[kio::test]
async fn aac_packets_are_stamped_their_priming_early() {
	// 2112 frames of delay at 48 kHz is 44 ms, rounded down per packet. Priming can't start before
	// zero, so a zero anchor shifts the whole timeline by the deficit rather than squeezing the
	// priming onto one stamp a decoder reads as duplicates.
	for (anchor, stamps) in [
		(1_000_000, [956_000, 977_333, 998_666, 1_020_000, 1_041_333, 1_062_666]),
		(0, [0, 21_333, 42_666, 64_000, 85_333, 106_666]),
	] {
		let (broadcast, catalog) = publication();
		let mut producer = aac(&broadcast, catalog, &audio(aac_config()));
		let mut reader = read(&broadcast).await;
		// The stub holds the third frame, so only `finish` releases it and the three silent ones.
		producer.write(&pcm_frame(&[0.1; 3 * 1024], anchor)).unwrap();
		drop(producer.finish().unwrap());
		let published: Vec<(u64, u64)> = (packets(&mut reader).await.iter())
			.map(|(at, payload)| (u64::from_be_bytes(payload[..].try_into().unwrap()), *at))
			.collect();
		assert_eq!(published, (0..).zip(stamps).collect::<Vec<_>>(), "anchored at {anchor}");
	}
}

/// Clips too short to fill a packet, exactly one long, and several long each go out whole: the end
/// flushes the codec's lookahead, however the clip ends, and the decoder treats the next clip as a
/// fresh encoder, trimming its pre-skip so its audio lands at its own stamp.
#[kio::test]
async fn consecutive_utterances_each_keep_their_place_and_tail() {
	for frames in [860, 960, 2_780] {
		let impulse = frames - 100;
		let mut config = mono(None);
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(128_000));
		let mut decoder_config = Encoder::new(&config).unwrap().catalog();
		// Every packet counts here; the consumer's warmup tests cover trimming.
		decoder_config.warmup = None;
		let (broadcast, catalog) = publication();
		let mut producer =
			Producer::new(&broadcast, catalog, Input::new(48_000, Layout::Mono), &audio(config)).unwrap();
		let decode = DecodeOptions {
			delay: crate::decode::Delay::default().with_max(Duration::from_secs(10)),
			..DecodeOptions::new()
		};
		let mut audio = AudioConsumer::new(&broadcast.consume(), &decoder_config, "audio", decode)
			.await
			.unwrap();

		let mut pcm = vec![0.0f32; frames];
		pcm[impulse] = 1.0;
		producer.write(&pcm_frame(&pcm, 0)).unwrap();
		producer.discontinuity().unwrap();
		producer.write(&pcm_frame(&pcm, 1_000_000)).unwrap();
		drop(producer.finish().unwrap());

		// Each utterance's samples, by where they land relative to its start.
		let mut utterances = [Vec::new(), Vec::new()];
		while let Some(frame) = decoded_frame(&mut audio).await.unwrap() {
			let at = micros(frame.timestamp);
			let samples = &mut utterances[(at / 1_000_000) as usize];
			samples.resize((at % 1_000_000 * 48 / 1_000) as usize, 0.0);
			samples.extend_from_slice(&Format::F32.as_interleaved_f32(&frame.data, 1).unwrap());
		}
		for (utterance, samples) in utterances.iter().enumerate() {
			assert_eq!(samples.len(), frames, "utterance {utterance} of {frames}");
			let peak = (0..samples.len())
				.max_by(|&a, &b| samples[a].abs().total_cmp(&samples[b].abs()))
				.unwrap();
			assert!(
				peak.abs_diff(impulse) <= 4,
				"utterance {utterance} of {frames} put its impulse at {peak}, not {impulse}"
			);
		}
	}
}

/// The codec's terminal flush joins the open group, end marker included, so a subscriber with no
/// delay budget cannot give that group up for the tail's. Only a full group leaves the tail its own.
#[kio::test]
async fn the_terminal_flush_joins_the_open_group() {
	use moq_mux::container::Read;

	// Samples written, and the group the tail lands in, with five frames filling a group.
	for (samples, tail_group) in [(1_920, 0), (2_400, 0), (4_800, 100_000)] {
		for discontinuity in [false, true] {
			let (broadcast, catalog) = publication();
			let input = Input::new(48_000, Layout::Mono);
			let mut producer = Producer::new(&broadcast, catalog, input, &audio(mono(None))).unwrap();
			let mut reader = read(&broadcast).await;
			producer.write(&pcm_frame(&vec![0.1; samples], 0)).unwrap();
			if discontinuity {
				producer.discontinuity().unwrap();
			}
			drop(producer.finish().unwrap());

			let mut published = Vec::new();
			while let Some(item) = reader.read().await.unwrap() {
				published.push(item);
			}
			let case = format!("samples={samples} discontinuity={discontinuity}: {published:?}");
			let full = samples / 960;
			assert!(
				published[..full].iter().all(|item| matches!(item, Read::Frame { .. })),
				"{case}"
			);
			let ended = samples as u64 * 1_000_000 / 48_000;
			assert!(
				matches!(published[full], Read::End { group, end, .. } if group == tail_group && micros(end) == ended),
				"{case}"
			);
			assert!(
				matches!(published[full + 1], Read::Frame { group, .. } if group == tail_group),
				"{case}"
			);
		}
	}
}

/// The rendition a producer publishes is the encoder's own catalog, so neither can drift, except
/// that a resampler holds input past the frame it completes, so its delay is left to measurement.
#[tokio::test(start_paused = true)]
async fn publishes_the_encoder_catalog() {
	use super::super::Codec;

	for (codec, rate) in [(Codec::Opus, 48_000), (Codec::Pcm, 48_000), (Codec::Opus, 44_100)] {
		let (broadcast, catalog) = publication();
		let options = audio(Config {
			codec,
			..Config::default()
		});
		let input = Input::new(rate, Layout::Stereo);
		let _producer = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();
		let mut expected = Encoder::new(&options.config).unwrap().catalog();
		assert_eq!(expected.delay, Some(Duration::ZERO));
		if rate != options.config.sample_rate {
			expected.delay = None;
		}
		assert_eq!(
			catalog.snapshot().audio.renditions["audio"],
			expected,
			"{codec:?} {rate} Hz"
		);
	}
}
