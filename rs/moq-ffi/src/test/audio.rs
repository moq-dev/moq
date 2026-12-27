//! Encoding and decoding audio tracks.

use super::*;

#[tokio::test]
async fn raw_audio_activity() {
	use crate::audio::*;

	const SAMPLE_RATE: u32 = 48_000;
	const FRAME_DURATION: Duration = Duration::from_millis(20);
	// FRAME_DURATION at SAMPLE_RATE.
	const FRAME_SAMPLES: usize = 960;
	const FIRST_TIMESTAMP_US: u64 = 1_000_000;
	const RESUMED_TIMESTAMP_US: u64 = 2_000_000;

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let audio = MoqAudioProducer::new(
		&MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::audio::MoqAudioProducerOptions {
			input: MoqAudioEncoderInput {
				format: MoqAudioSampleFormat::f32(),
				sample_rate: SAMPLE_RATE,
				channels: 1,
			},
			output: MoqAudioEncoderOutput {
				codec: MoqAudioCodec::opus(),
				sample_rate: None,
				channels: None,
				bitrate: None,
				frame_duration: Some(FRAME_DURATION),
			},
			track: Some("microphone".into()),
			bandwidth: None,
		},
	)
	.unwrap();
	assert_eq!(audio.demand().unwrap().name(), "microphone");

	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for raw audio catalog")
		.unwrap()
		.expect("expected a raw audio catalog");
	let rendition = MoqRendition::Audio {
		id: "microphone".into(),
		config: catalog.audio["microphone"].clone(),
	};
	let subscription = MoqMediaTrackConsumer::subscribe(
		&consumer,
		MoqMediaTrackConfig {
			rendition: rendition.clone(),
			subscription: None,
		},
	)
	.await
	.unwrap();
	kio::clock::timeout(TIMEOUT, audio.demand().unwrap().until_wanted())
		.await
		.expect("timed out waiting for raw audio to become used")
		.unwrap();
	audio
		.write(MoqAudioFrame {
			timestamp: us(FIRST_TIMESTAMP_US),
			data: vec![0; FRAME_SAMPLES * std::mem::size_of::<f32>()],
		})
		.unwrap();
	let first = kio::clock::timeout(TIMEOUT, next_encoded_frame(&subscription))
		.await
		.expect("timed out waiting for raw audio frame")
		.unwrap()
		.expect("expected a raw audio frame");
	assert_eq!(micros(first.timestamp), FIRST_TIMESTAMP_US);

	drop(subscription);
	kio::clock::timeout(TIMEOUT, audio.demand().unwrap().until_unwanted())
		.await
		.expect("timed out waiting for raw audio to become unused")
		.unwrap();

	let subscription = MoqMediaTrackConsumer::subscribe(
		&consumer,
		MoqMediaTrackConfig {
			rendition,
			subscription: None,
		},
	)
	.await
	.unwrap();
	kio::clock::timeout(TIMEOUT, audio.demand().unwrap().until_wanted())
		.await
		.expect("timed out waiting for raw audio to become used again")
		.unwrap();
	audio.reanchor().unwrap();
	audio
		.write(MoqAudioFrame {
			timestamp: us(RESUMED_TIMESTAMP_US),
			data: vec![0; FRAME_SAMPLES * std::mem::size_of::<f32>()],
		})
		.unwrap();
	let mut resumed = kio::clock::timeout(TIMEOUT, next_encoded_frame(&subscription))
		.await
		.expect("timed out waiting for resumed raw audio frame")
		.unwrap()
		.expect("expected a resumed raw audio frame");
	if resumed.timestamp == first.timestamp {
		resumed = kio::clock::timeout(TIMEOUT, next_encoded_frame(&subscription))
			.await
			.expect("timed out waiting for re-anchored raw audio frame")
			.unwrap()
			.expect("expected a re-anchored raw audio frame");
	}
	assert_eq!(micros(resumed.timestamp), RESUMED_TIMESTAMP_US);

	audio.finish().unwrap();
	broadcast.close().unwrap();
}

/// Distinct channel tones, continuous across calls from different producer threads.
fn audio_tone(start: usize, frames: usize, channels: usize) -> Vec<u8> {
	(start..start + frames)
		.flat_map(|sample| {
			(0..channels).flat_map(move |channel| {
				let frequency = if channel == 0 { 400.0 } else { 1000.0 };
				(0.4 * (std::f32::consts::TAU * frequency * sample as f32 / 48_000.0).sin()).to_le_bytes()
			})
		})
		.collect()
}

fn tone_power(samples: &[f32], frequency: f64) -> f64 {
	let coefficient = 2.0 * (std::f64::consts::TAU * frequency / 48_000.0).cos();
	let (mut previous, mut older) = (0.0, 0.0);
	for &sample in samples {
		let value = sample as f64 + coefficient * previous - older;
		older = previous;
		previous = value;
	}
	previous * previous + older * older - coefficient * previous * older
}

/// A packet the codec rejects is dropped, as libmoq and `moq play` drop it, so reads go on to
/// the packets after it rather than returning an error that ends a binding's audio track.
#[tokio::test]
async fn audio_consumer_drops_a_packet_the_codec_rejects() {
	use crate::audio::*;
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalogs = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("opus".into()),
		},
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let snapshot = catalogs.next().await.unwrap().unwrap();
	let decoder = MoqAudioConsumer::subscribe(
		&consumer,
		MoqAudioTrackConfig {
			id: "opus".into(),
			rendition: snapshot.audio["opus"].clone(),
			output: MoqAudioDecoderOutput {
				delay: Some(MoqDelay {
					min: Some(Duration::ZERO),
					max: Some(Duration::from_secs(30)),
				}),
				..audio_output()
			},
		},
	)
	.await
	.unwrap();
	// A 20 ms CELT packet with one empty frame, which libopus decodes, and the same
	// configuration framed as code 3 with zero frames, which it refuses.
	let good = [0xf8];
	let bad = [0xfb, 0x00];
	media.write_frame(frame(us(0), &good)).unwrap();
	let first = kio::clock::timeout(TIMEOUT, decoder.next()).await.unwrap().unwrap();
	assert!(matches!(first, Some(MoqAudioRead::Frame { .. })));
	media.write_frame(frame(us(20_000), &bad)).unwrap();
	media.write_frame(frame(us(40_000), &good)).unwrap();
	media.write_frame(frame(us(60_000), &good)).unwrap();
	// The rejected packet's 20 ms may come back concealed or as a gap; the reads go on to the
	// packets after it rather than ending in an error.
	loop {
		let read = kio::clock::timeout(TIMEOUT, decoder.next())
			.await
			.expect("timed out reading past the rejected packet")
			.expect("a rejected packet is dropped, not reported")
			.expect("the track goes on after the rejected packet");
		if let MoqAudioRead::Frame { frame } = read
			&& micros(frame.timestamp) >= 40_000
		{
			break;
		}
	}
	broadcast.close().unwrap();
}

/// Swift polls these calls on a 512 KiB cooperative thread, so opening Opus beneath the
/// driver's poll frames must fit there even unoptimized. An overflow aborts the process.
#[test]
fn opus_opens_on_a_foreign_thread() {
	use crate::audio::*;
	std::thread::Builder::new()
		.name("foreign-audio".into())
		.stack_size(512 * 1024)
		.spawn(|| {
			let broadcast = MoqBroadcastProducer::new().unwrap();
			let consumer = broadcast.consume().unwrap();
			let catalogs = pollster::block_on(MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)).unwrap();
			let _audio = MoqAudioProducer::new(
				&MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
				MoqAudioProducerOptions {
					input: MoqAudioEncoderInput {
						format: MoqAudioSampleFormat::f32(),
						sample_rate: 48_000,
						channels: 2,
					},
					output: MoqAudioEncoderOutput {
						codec: MoqAudioCodec::opus(),
						sample_rate: None,
						channels: None,
						bitrate: None,
						frame_duration: None,
					},
					track: Some("tone".into()),
					bandwidth: None,
				},
			)
			.unwrap();
			let snapshot = pollster::block_on(catalogs.next()).unwrap().unwrap();
			pollster::block_on(MoqAudioConsumer::subscribe(
				&consumer,
				MoqAudioTrackConfig {
					id: "tone".into(),
					rendition: snapshot.audio["tone"].clone(),
					output: audio_output(),
				},
			))
			.unwrap();
		})
		.unwrap()
		.join()
		.unwrap();
}

/// PCM written and finished from separate host threads survives the binding's locking and drain.
#[tokio::test]
async fn audio_raw_publish_from_many_threads() {
	use crate::audio::*;
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalogs = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let output = MoqAudioEncoderOutput {
		codec: MoqAudioCodec::opus(),
		sample_rate: None,
		channels: None,
		bitrate: None,
		frame_duration: Some(Duration::from_millis(20)),
	};
	let audio = MoqAudioProducer::new(
		&catalog,
		MoqAudioProducerOptions {
			input: MoqAudioEncoderInput {
				format: MoqAudioSampleFormat::f32(),
				sample_rate: 48_000,
				channels: 2,
			},
			output,
			track: Some("tone".into()),
			bandwidth: None,
		},
	)
	.unwrap();
	let snapshot = catalogs.next().await.unwrap().unwrap();
	let decoder = MoqAudioConsumer::subscribe(
		&consumer,
		crate::audio::MoqAudioTrackConfig {
			id: "tone".into(),
			rendition: snapshot.audio["tone"].clone(),
			output: MoqAudioDecoderOutput {
				// The track's whole max age: reading starts only after finish, and the budget
				// ages groups by wall clock, so a stalled host would otherwise skip the start.
				delay: Some(MoqDelay {
					min: Some(Duration::ZERO),
					max: Some(Duration::from_secs(30)),
				}),
				..audio_output()
			},
		},
	)
	.await
	.unwrap();
	for index in 0..8 {
		let producer = audio.clone();
		std::thread::spawn(move || {
			producer.write(MoqAudioFrame {
				timestamp: us(250_000 + index * 20_000),
				data: audio_tone(index as usize * 960, 960, 2),
			})
		})
		.join()
		.unwrap()
		.unwrap();
	}
	let closer = audio.clone();
	std::thread::spawn(move || closer.finish()).join().unwrap().unwrap();
	let mut pcm = Vec::new();
	while let Some(read) = kio::clock::timeout(TIMEOUT, decoder.next()).await.unwrap().unwrap() {
		let frame = match read {
			MoqAudioRead::Frame { frame } => frame,
			MoqAudioRead::End { end } => {
				assert_eq!(
					micros(end),
					250_000 + 8 * 20_000,
					"the finish ends after the last frame"
				);
				continue;
			}
			MoqAudioRead::Gap { .. } | MoqAudioRead::Unknown => panic!("nothing was lost"),
		};
		assert_eq!(
			micros(frame.timestamp),
			250_000 + pcm.len() as u64 / 2 * 1_000_000 / 48_000
		);
		pcm.extend(frame.data.as_chunks::<4>().0.iter().map(|s| f32::from_le_bytes(*s)));
	}
	assert_eq!(pcm.len(), 8 * 960 * 2, "finish must preserve the entire PCM duration");
	for (channel, want, other) in [(0, 400.0, 1000.0), (1, 1000.0, 400.0)] {
		let samples: Vec<f32> = pcm.iter().skip(channel).step_by(2).copied().collect();
		assert!(
			tone_power(&samples, want) > tone_power(&samples, other),
			"channel {channel} lost its tone"
		);
	}
	assert!(matches!(
		audio.write(MoqAudioFrame {
			timestamp: us(0),
			data: vec![0; 8]
		}),
		Err(MoqError::Closed)
	));
	broadcast.close().unwrap();
}

/// Reject incomplete PCM channel frames before feeding the codec.
#[tokio::test]
async fn audio_raw_publish_rejects_bad_frames() {
	use crate::audio::*;
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let audio = MoqAudioProducer::new(
		&catalog,
		MoqAudioProducerOptions {
			input: MoqAudioEncoderInput {
				format: MoqAudioSampleFormat::f32(),
				sample_rate: 48_000,
				channels: 2,
			},
			output: MoqAudioEncoderOutput {
				codec: MoqAudioCodec::opus(),
				sample_rate: None,
				channels: None,
				bitrate: None,
				frame_duration: Some(Duration::from_millis(20)),
			},
			track: None,
			bandwidth: None,
		},
	)
	.unwrap();
	for size in [1, 4, 7] {
		assert!(
			audio
				.write(MoqAudioFrame {
					timestamp: us(0),
					data: vec![0; size]
				})
				.is_err()
		);
	}
	audio.finish().unwrap();
	broadcast.close().unwrap();
}

/// The decoder's playout delay is configurable and stays observable while a read waits:
/// the decoder sits behind the read's lock, so the getter must not need it.
#[tokio::test]
async fn raw_audio_decode_delay() {
	use crate::audio::*;

	// 20 ms of a 400 Hz mono tone at 48 kHz.
	const FRAME_SAMPLES: usize = 960;
	const FRAME_US: u64 = 20_000;
	const FIXED: Duration = Duration::from_millis(80);

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let audio = MoqAudioProducer::new(
		&MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::audio::MoqAudioProducerOptions {
			input: MoqAudioEncoderInput {
				format: MoqAudioSampleFormat::f32(),
				sample_rate: 48_000,
				channels: 1,
			},
			output: MoqAudioEncoderOutput {
				codec: MoqAudioCodec::opus(),
				sample_rate: None,
				channels: None,
				bitrate: None,
				frame_duration: Some(Duration::from_micros(FRAME_US)),
			},
			track: Some("microphone".into()),
			bandwidth: None,
		},
	)
	.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for raw audio catalog")
		.unwrap()
		.expect("expected a raw audio catalog");
	let rendition = catalog.audio.get("microphone").unwrap().clone();

	let subscribe = |delay: Option<Duration>| {
		MoqAudioConsumer::subscribe(
			&consumer,
			crate::audio::MoqAudioTrackConfig {
				id: "microphone".into(),
				rendition: rendition.clone(),
				output: MoqAudioDecoderOutput {
					// No max delay: at zero, a read that runs late under load finds group 0
					// stale and the mid-join warmup trims the rest, so the read never returns.
					delay: Some(MoqDelay { min: delay, max: None }),
					estimate: delay.is_none(),
					..audio_output()
				},
			},
		)
	};
	let fixed = subscribe(Some(FIXED)).await.unwrap();
	let estimated = subscribe(None).await.unwrap();
	assert_eq!(fixed.delay(), FIXED);
	let initial = estimated.delay();

	// Both reads park on the decoder before any audio exists.
	let read = |decoded: Arc<MoqAudioConsumer>| tokio::spawn(async move { decoded.next().await });
	let (fixed_read, estimated_read) = (read(fixed.clone()), read(estimated.clone()));
	tokio::task::yield_now().await;
	assert_eq!(fixed.delay(), FIXED, "readable while a read holds the decoder");

	for i in 0..2 {
		audio
			.write(MoqAudioFrame {
				timestamp: us(i * FRAME_US),
				data: audio_tone(i as usize * FRAME_SAMPLES, FRAME_SAMPLES, 1),
			})
			.unwrap();
	}
	for read in [fixed_read, estimated_read] {
		let read = kio::clock::timeout(TIMEOUT, read)
			.await
			.expect("timed out waiting for decoded audio")
			.unwrap()
			.unwrap();
		let Some(MoqAudioRead::Frame { frame }) = read else {
			panic!("expected a decoded frame");
		};
		let pcm: Vec<f32> = frame
			.data
			.as_chunks::<4>()
			.0
			.iter()
			.map(|s| f32::from_le_bytes(*s))
			.collect();
		assert!(
			tone_power(&pcm, 400.0) > tone_power(&pcm, 1000.0),
			"delay path lost the tone"
		);
	}

	assert_eq!(fixed.delay(), FIXED, "a fixed delay ignores arrivals");
	// The decoded frame's duration joins the estimate, so the mirror must have moved.
	assert_ne!(estimated.delay(), initial, "the estimate updates as frames are read");

	audio.finish().unwrap();
	broadcast.close().unwrap();
}

/// Each encoder the publisher stops, by a reanchor or a finish, reaches the caller as an
/// end in microseconds rather than vanishing between frames.
#[tokio::test]
async fn raw_audio_decode_reports_encoder_ends() {
	use crate::audio::*;

	const FRAME_SAMPLES: usize = 960;
	const FRAME_US: u64 = 20_000;
	const RESUMED_US: u64 = 1_000_000;

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalogs = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let audio = MoqAudioProducer::new(
		&MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		MoqAudioProducerOptions {
			input: MoqAudioEncoderInput {
				format: MoqAudioSampleFormat::f32(),
				sample_rate: 48_000,
				channels: 1,
			},
			output: MoqAudioEncoderOutput {
				codec: MoqAudioCodec::opus(),
				sample_rate: None,
				channels: None,
				bitrate: None,
				frame_duration: Some(Duration::from_micros(FRAME_US)),
			},
			track: Some("microphone".into()),
			bandwidth: None,
		},
	)
	.unwrap();
	let snapshot = catalogs.next().await.unwrap().unwrap();
	let decoder = MoqAudioConsumer::subscribe(
		&consumer,
		crate::audio::MoqAudioTrackConfig {
			id: "microphone".into(),
			rendition: snapshot.audio["microphone"].clone(),
			output: MoqAudioDecoderOutput {
				// Reading starts only after finish, so keep every group.
				delay: Some(MoqDelay {
					min: Some(Duration::ZERO),
					max: Some(Duration::from_secs(30)),
				}),
				..audio_output()
			},
		},
	)
	.await
	.unwrap();

	for (i, timestamp_us) in [0, FRAME_US, RESUMED_US, RESUMED_US + FRAME_US].into_iter().enumerate() {
		if timestamp_us == RESUMED_US {
			audio.reanchor().unwrap();
		}
		audio
			.write(MoqAudioFrame {
				timestamp: us(timestamp_us),
				data: audio_tone(i * FRAME_SAMPLES, FRAME_SAMPLES, 1),
			})
			.unwrap();
	}
	audio.finish().unwrap();

	let mut ends = Vec::new();
	let mut frames = Vec::new();
	while let Some(read) = kio::clock::timeout(TIMEOUT, decoder.next()).await.unwrap().unwrap() {
		match read {
			MoqAudioRead::Frame { frame } => frames.push((ends.len(), micros(frame.timestamp))),
			MoqAudioRead::Gap { .. } | MoqAudioRead::Unknown => panic!("nothing was lost"),
			MoqAudioRead::End { end } => ends.push(micros(end)),
		}
	}
	// The reanchor drops whatever the first encoder's lookahead still held, while the
	// finish drains the second one completely.
	assert_eq!(ends.len(), 2, "{ends:?}");
	assert!(ends[0] > 0 && ends[0] <= 2 * FRAME_US, "{ends:?}");
	assert_eq!(ends[1], RESUMED_US + 2 * FRAME_US);
	assert!(
		frames.iter().any(|&(epoch, _)| epoch == 1),
		"the reanchored encoder decodes after the first end: {frames:?}"
	);
	for (epoch, timestamp_us) in frames {
		if epoch == 0 {
			assert!(timestamp_us < ends[0], "{timestamp_us} past the first end");
		} else {
			assert!(timestamp_us >= RESUMED_US, "{timestamp_us} before the reanchor");
		}
	}
	broadcast.close().unwrap();
}

/// Opus' 2.5 ms frame survives the trip to the encoder, and a duration Opus can't frame is
/// refused.
#[tokio::test]
async fn raw_audio_frame_durations() {
	use crate::audio::*;

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let input = || MoqAudioEncoderInput {
		format: MoqAudioSampleFormat::f32(),
		sample_rate: 48_000,
		channels: 1,
	};
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let output = |frame_duration| MoqAudioEncoderOutput {
		codec: MoqAudioCodec::opus(),
		sample_rate: None,
		channels: None,
		bitrate: None,
		frame_duration: Some(frame_duration),
	};

	let audio = MoqAudioProducer::new(
		&catalog,
		crate::audio::MoqAudioProducerOptions {
			input: input(),
			output: output(Duration::from_micros(2_500)),
			track: Some("fine".into()),
			bandwidth: None,
		},
	)
	.unwrap();
	// 2.5 ms of silence at 48 kHz, mono f32: exactly one encoded frame.
	audio
		.write(MoqAudioFrame {
			timestamp: us(0),
			data: vec![0; 120 * std::mem::size_of::<f32>()],
		})
		.unwrap();
	audio.finish().unwrap();

	let coarse = MoqAudioProducer::new(
		&catalog,
		crate::audio::MoqAudioProducerOptions {
			input: input(),
			output: output(Duration::from_millis(2)),
			track: Some("coarse".into()),
			bandwidth: None,
		},
	);
	assert!(
		matches!(coarse, Err(MoqError::Audio { .. })),
		"2 ms is not an opus frame duration"
	);

	broadcast.close().unwrap();
}

/// An absent frame duration takes the codec's own frame, 1024 samples for AAC.
#[tokio::test]
async fn raw_audio_codec_default_frame() {
	use crate::audio::*;

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let input = || MoqAudioEncoderInput {
		format: MoqAudioSampleFormat::f32(),
		sample_rate: 48_000,
		channels: 2,
	};
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let output = |codec| MoqAudioEncoderOutput {
		codec,
		sample_rate: None,
		channels: None,
		bitrate: None,
		frame_duration: None,
	};

	let opus = MoqAudioProducer::new(
		&catalog,
		crate::audio::MoqAudioProducerOptions {
			input: input(),
			output: output(MoqAudioCodec::opus()),
			track: Some("opus".into()),
			bandwidth: None,
		},
	)
	.unwrap();
	opus.finish().unwrap();

	assert_eq!(MoqAudioCodec::aac().codec(), moq_audio::encode::Codec::Aac);
	let aac = MoqAudioProducer::new(
		&catalog,
		crate::audio::MoqAudioProducerOptions {
			input: input(),
			output: output(MoqAudioCodec::aac()),
			track: Some("aac".into()),
			bandwidth: None,
		},
	);
	aac.unwrap().finish().unwrap();

	// 0 still means 1024 samples after an output-rate override, not the input rate.
	let mut resampled = output(MoqAudioCodec::aac());
	resampled.sample_rate = Some(48_000);
	let aac = MoqAudioProducer::new(
		&catalog,
		crate::audio::MoqAudioProducerOptions {
			input: MoqAudioEncoderInput {
				format: MoqAudioSampleFormat::f32(),
				sample_rate: 44_100,
				channels: 2,
			},
			output: resampled,
			track: Some("aac-rate".into()),
			bandwidth: None,
		},
	);
	aac.unwrap().finish().unwrap();

	broadcast.close().unwrap();
}

#[tokio::test]
async fn local_publish_consume_audio() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "live");
	let init = opus_head();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();

	let announcement = next_announced(&announced).await;

	assert_eq!(announcement.prefix, "live");

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();

	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");

	assert_eq!(catalog.audio.len(), 1);
	let (track_name, audio) = catalog.audio.iter().next().unwrap();
	assert_eq!(audio.codec, "opus");
	assert_eq!(audio.sample_rate, 48000);
	assert_eq!(audio.channel_count, 2);
	assert!(catalog.video.is_empty());

	let media_consumer = MoqMediaTrackConsumer::subscribe(
		&broadcast_consumer,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Audio {
				id: track_name.clone(),
				config: audio.clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();

	let payload = b"opus audio payload data".to_vec();
	media
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(1_000_000),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
		.await
		.expect("timed out waiting for frame")
		.unwrap()
		.expect("expected a frame");

	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 1_000_000);

	broadcast.close().unwrap();
}

/// The decoder resolves native PCM from the codec configuration before the first read.
#[tokio::test(start_paused = true)]
async fn audio_resolved_format() {
	use crate::audio::*;
	for (bytes, channels) in [
		(
			include_bytes!("../../../moq-audio/src/decode/test_data/opus-speech.mp4").as_slice(),
			1,
		),
		(
			include_bytes!("../../../moq-audio/src/decode/test_data/aac-48000-stereo.mp4").as_slice(),
			2,
		),
		#[cfg(any(target_os = "macos", target_os = "windows"))]
		(
			include_bytes!("../../../moq-audio/src/decode/test_data/aac-he-v1.mp4").as_slice(),
			2,
		),
		#[cfg(any(target_os = "macos", target_os = "windows"))]
		(
			include_bytes!("../../../moq-audio/src/decode/test_data/aac-he-v2.mp4").as_slice(),
			2,
		),
	] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = MoqBroadcastConsumer::new(broadcast.consume());
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
		importer.decode(bytes).unwrap();
		let _source = importer.finish().unwrap();
		let catalogs = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
			.await
			.unwrap();
		let snapshot = catalogs.next().await.unwrap().unwrap();
		let (id, mut rendition) = snapshot.audio.into_iter().next().unwrap();
		rendition.sample_rate = 32_000;
		rendition.channel_count = 1;
		for (rate, count) in [(None, None), (Some(24_000), Some(1))] {
			let decoder = MoqAudioConsumer::subscribe(
				&consumer,
				MoqAudioTrackConfig {
					id: id.clone(),
					rendition: rendition.clone(),
					output: MoqAudioDecoderOutput {
						sample_rate: rate,
						channels: count,
						delay: Some(MoqDelay { min: None, max: None }),
						..audio_output()
					},
				},
			)
			.await
			.unwrap();
			assert_eq!(decoder.sample_rate(), rate.unwrap_or(48_000), "{}", rendition.codec);
			assert_eq!(decoder.channels(), count.unwrap_or(channels), "{}", rendition.codec);
			assert!(matches!(
				decoder.next().await.unwrap(),
				Some(MoqAudioRead::Frame { .. })
			));
			decoder.cancel();
		}
	}
}

/// Setup, rather than the first packet, decides whether a rendition is usable.
#[tokio::test]
async fn audio_subscribe_configuration_boundary() {
	use crate::audio::MoqAudioConsumer;
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let _track = broadcast.publish_track("audio".into(), None).unwrap();
	let consumer = broadcast.consume().unwrap();
	// The names alone cannot decide: an mp4a.40.2 description may declare another
	// profile, and a present, malformed OpusHead must never be replaced by catalog
	// fields. Every refusal is one no backend opens on any platform.
	for (codec, description, channels, supported) in [
		("opus", None, 2, true),
		("opus", Some(opus_head()), 2, true),
		("opus", Some(vec![]), 2, false),
		("opus", Some(opus_head()[..18].to_vec()), 2, false),
		("opus", None, 6, false),
		("pcm", None, 6, true),
		("pcm", Some(vec![]), 2, false),
		("flac", None, 2, false),
		("unknown", None, 2, false),
		("mp4a.40.bad", None, 2, false),
		("mp4a.40.2", Some(vec![0x11, 0x90]), 2, true),
		// AAC Main and LTP.
		("mp4a.40.2", Some(vec![0x09, 0x90]), 2, false),
		("mp4a.40.2", Some(vec![0x21, 0x90]), 2, false),
		("mp4a.40.2", Some(vec![0x11]), 2, false),
		// Frequency index 15 promises a 24-bit rate that is absent from these two bytes.
		("mp4a.40.2", Some(vec![0x17, 0x90]), 2, false),
		// Seven channels have no channelConfiguration to synthesize.
		("mp4a.40.2", None, 7, false),
		("mp4a.40.5", None, 2, true),
	] {
		let mut config = sibling_audio("");
		config.codec = codec.into();
		config.description = description;
		config.channel_count = channels;
		let result = MoqAudioConsumer::subscribe(
			&consumer,
			crate::audio::MoqAudioTrackConfig {
				id: "audio".into(),
				rendition: config,
				output: audio_output(),
			},
		)
		.await;
		if supported {
			result.unwrap().cancel();
		} else {
			let error = result.err();
			assert!(
				matches!(&error, Some(MoqError::UnsupportedConfig { .. })),
				"{codec}/{channels}: {error:?}"
			);
		}
	}
	// An output layout the decoder cannot produce is refused too. A zero output rate
	// is a caller error no rendition avoids, and a missing track is not a refusal.
	let layout = crate::audio::MoqAudioDecoderOutput {
		channels: Some(0),
		..audio_output()
	};
	assert!(matches!(
		MoqAudioConsumer::subscribe(
			&consumer,
			crate::audio::MoqAudioTrackConfig {
				id: "audio".into(),
				rendition: sibling_audio(""),
				output: layout
			}
		)
		.await,
		Err(MoqError::UnsupportedConfig { .. })
	));
	let rate = crate::audio::MoqAudioDecoderOutput {
		sample_rate: Some(0),
		..audio_output()
	};
	assert!(matches!(
		MoqAudioConsumer::subscribe(
			&consumer,
			crate::audio::MoqAudioTrackConfig {
				id: "audio".into(),
				rendition: sibling_audio(""),
				output: rate
			}
		)
		.await,
		Err(MoqError::Audio { .. })
	));
	let missing = MoqAudioConsumer::subscribe(
		&consumer,
		crate::audio::MoqAudioTrackConfig {
			id: "missing".into(),
			rendition: sibling_audio(""),
			output: audio_output(),
		},
	)
	.await;
	assert!(matches!(missing, Err(MoqError::NotFound)), "{:?}", missing.err());
	let _limited = broadcast
		.publish_track(
			"limited".into(),
			Some(MoqTrackInfo {
				priority: 0,
				max_age: Some(Duration::from_millis(10)),
				refresh: Default::default(),
				timescale: None,
				compression: None,
			}),
		)
		.unwrap();
	let retained = MoqAudioConsumer::subscribe(
		&consumer,
		crate::audio::MoqAudioTrackConfig {
			id: "limited".into(),
			rendition: sibling_audio(""),
			output: crate::audio::MoqAudioDecoderOutput {
				delay: Some(MoqDelay {
					min: Some(Duration::from_millis(20)),
					max: None,
				}),
				..audio_output()
			},
		},
	)
	.await;
	assert!(matches!(retained, Err(MoqError::Audio { .. })));
	broadcast.close().unwrap();
}
