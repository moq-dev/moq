//! Producers renewed or ended with the request they serve.

use super::*;

/// A producer handle as a test releases it.
type Released = Box<dyn std::any::Any>;

/// Releasing a producer ends an on-demand track: cleanly while nobody wants it, so a later reader
/// asks for it afresh. A track published upfront that a reader still wants ends it as dropped,
/// while one served on a request hands a reader that joined since the publisher saw it idle to
/// the broadcast's next request for the track.
async fn release_ends_on_demand(
	broadcast: &MoqBroadcastProducer,
	dynamic: &MoqBroadcastRequests,
	publish: impl Fn(Target) -> (Arc<crate::demand::MoqTrackDemand>, Released),
	name: &str,
) {
	let idle = format!("{name}-idle");
	let (demand, producer) = publish(Target::Named(idle.clone()));
	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for the track to start unwanted")
		.unwrap();
	drop(producer);
	let closed = kio::clock::timeout(TIMEOUT, kio::wait(|waiter| demand.inner().poll_closed(waiter)))
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for {idle} to close"));
	assert!(closed.is_ok(), "{idle} ended with {closed:?}");
	let again = {
		let consumer = broadcast.consume().unwrap();
		let idle = idle.clone();
		tokio::spawn(async move { consumer.subscribe_track_ordered(idle, None).await })
	};
	let request = renewal(dynamic, &idle).await;
	request.reject(404).unwrap();
	let again = kio::clock::timeout(TIMEOUT, again)
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for {idle}'s rejection"));
	assert!(again.unwrap().is_err());

	// Published upfront, nothing asked for the track, so nothing is asked for it again.
	let upfront = format!("{name}-upfront");
	let (demand, producer) = publish(Target::Named(upfront.clone()));
	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for the track to start unwanted")
		.unwrap();
	let late = subscribe(broadcast, &upfront).await;
	drop(producer);
	let err = ended(&late, &upfront).await;
	assert!(matches!(err, MoqError::Dropped), "{upfront}: {err:?}");

	// Served on a reader's request, it is asked for again: a reader joins after the publisher saw
	// nobody wanted the track, then the publisher releases.
	let first = {
		let consumer = broadcast.consume().unwrap();
		let name = name.to_string();
		tokio::spawn(async move { consumer.subscribe_track_ordered(name, None).await })
	};
	let request = renewal(dynamic, name).await;
	let (demand, producer) = publish(Target::Requested(request));
	let first = kio::clock::timeout(TIMEOUT, first)
		.await
		.unwrap_or_else(|_| panic!("timed out subscribing to {name}"))
		.unwrap()
		.unwrap();
	first.cancel();
	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for the first reader to leave")
		.unwrap();
	let late = kio::clock::timeout(TIMEOUT, subscribe(broadcast, name))
		.await
		.unwrap_or_else(|_| panic!("timed out subscribing to {name}"));
	drop(producer);
	let request = renewal(dynamic, name).await;
	// The info the reader holds: a renewal accepted with another aborts the track.
	let next = request.accept(Some(late.info())).unwrap();
	next.append_group(frame(us(0), b"")).unwrap().finish().unwrap();
	let group = kio::clock::timeout(TIMEOUT, late.next_group())
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for {name}'s group"))
		.unwrap();
	assert!(group.is_some(), "{name} ended under a reader");

	// Released while the reader still holds it, the next producer would be asked for again too.
	drop(group);
	late.cancel();
	let demand = next.demand().unwrap();
	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for the reader to leave")
		.unwrap();
}

/// The microphone a test publishes: mono 48 kHz PCM encoded to Opus in 20 ms frames.
pub(super) fn microphone(track: Option<String>) -> crate::audio::MoqAudioProducerOptions {
	crate::audio::MoqAudioProducerOptions {
		input: crate::audio::MoqAudioEncoderInput {
			format: crate::audio::MoqAudioSampleFormat::f32(),
			sample_rate: 48_000,
			channels: 1,
		},
		output: crate::audio::MoqAudioEncoderOutput {
			codec: crate::audio::MoqAudioCodec::opus(),
			sample_rate: None,
			channels: None,
			bitrate: None,
			frame_duration: Some(Duration::from_millis(20)),
		},
		track,
		bandwidth: None,
	}
}

/// The camera a test publishes: 320x240 RGBA at 30 fps, encoded by openh264.
pub(super) fn camera(track: Option<String>) -> crate::video::MoqVideoProducerOptions {
	crate::video::MoqVideoProducerOptions {
		input: crate::video::MoqVideoEncoderInput {
			format: crate::video::MoqVideoPixelFormat::rgba(),
			width: 320,
			height: 240,
			framerate: crate::video::MoqVideoFrameRate {
				numerator: 30,
				denominator: 1,
			},
			color: None,
		},
		output: crate::video::MoqVideoEncoderOutput {
			codec: crate::video::MoqVideoCodec::h264(),
			bitrate: None,
			join: None,
			backend: Some(crate::video::MoqVideoBackend::Software),
			preset: None,
		},
		track,
		bandwidth: None,
		lower: None,
	}
}

/// Wait for `name`'s reader to be handed to the broadcast's next request for it.
async fn renewal(dynamic: &MoqBroadcastRequests, name: &str) -> Arc<crate::producer::MoqTrackRequest> {
	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for {name} to be requested again"))
		.unwrap()
		.expect("the requests ended");
	assert_eq!(request.name().unwrap(), name);
	request
}

/// A native encoder serves a track asked for again after its producer was released while read,
/// published with the options it was first published with, and the reader reads what it encodes.
#[tokio::test]
async fn native_encoders_serve_a_renewal() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();

	let late = spawn_subscribe(&broadcast, "microphone");
	let request = renewal(&dynamic, "microphone").await;
	let audio = crate::audio::MoqAudioProducer::requested(&catalog, request, microphone(None)).unwrap();
	let late = late.await.unwrap();
	drop(audio);
	let request = renewal(&dynamic, "microphone").await;
	let audio = crate::audio::MoqAudioProducer::requested(&catalog, request, microphone(None)).unwrap();
	for index in 0..3 {
		let frame = crate::audio::MoqAudioFrame {
			timestamp: us(index * 20_000),
			data: vec![0; 960 * 4],
		};
		audio.write(frame).unwrap();
	}
	next_group(&late, "microphone").await;

	let late = spawn_subscribe(&broadcast, "camera");
	let request = renewal(&dynamic, "camera").await;
	let video = crate::video::MoqVideoProducer::requested(&catalog, request, camera(None))
		.await
		.unwrap();
	let late = late.await.unwrap();
	drop(video);
	let request = renewal(&dynamic, "camera").await;
	let video = crate::video::MoqVideoProducer::requested(&catalog, request, camera(None))
		.await
		.unwrap();
	let frame = crate::video::MoqVideoFrame {
		timestamp: us(0),
		data: vec![0x80; 320 * 240 * 4],
	};
	video.write(frame).await.unwrap();
	video.finish(None).await.unwrap();
	next_group(&late, "camera").await;
}

/// A native encoder serving a renewal with another track info than its readers hold fails,
/// rather than advertise a rendition the track will never carry, and its reader ends.
#[tokio::test]
async fn native_encoders_refuse_a_renewal_they_would_change() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();

	for name in ["microphone", "camera"] {
		let reader = spawn_subscribe(&broadcast, name);
		let track = renewal(&dynamic, name).await.accept(Some(timed_info())).unwrap();
		let reader = reader.await.unwrap();
		drop(track);
		let request = renewal(&dynamic, name).await;
		let served = match name {
			"microphone" => crate::audio::MoqAudioProducer::requested(&catalog, request, microphone(None)).map(drop),
			_ => crate::video::MoqVideoProducer::requested(&catalog, request, camera(None))
				.await
				.map(drop),
		};
		assert!(served.is_err(), "{name} served a renewal it changed");
		let ended = kio::clock::timeout(TIMEOUT, reader.next_group())
			.await
			.unwrap_or_else(|_| panic!("timed out waiting for {name} to end"));
		assert!(ended.is_err(), "{name}'s reader did not end");
	}
}

/// A requested encoder refuses a request it would publish wrong, rejecting it:
/// one naming another track, or one from another broadcast, whose readers would never find the
/// catalog's rendition.
#[tokio::test]
async fn native_encoders_refuse_a_request_they_cannot_serve() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let other = MoqBroadcastProducer::new().unwrap();
	let elsewhere = MoqMediaCatalogProducer::new(other.clone()).unwrap();

	let pending = {
		let consumer = broadcast.consume().unwrap();
		tokio::spawn(async move { consumer.subscribe_track_ordered("camera".into(), None).await })
	};
	let request = renewal(&dynamic, "camera").await;
	assert!(
		crate::video::MoqVideoProducer::requested(&elsewhere, request.clone(), camera(None))
			.await
			.is_err()
	);
	assert!(crate::audio::MoqAudioProducer::requested(&elsewhere, request.clone(), microphone(None)).is_err());
	assert!(
		crate::video::MoqVideoProducer::requested(&catalog, request, camera(Some("other".into())))
			.await
			.is_err()
	);
	let pending = kio::clock::timeout(TIMEOUT, pending)
		.await
		.expect("timed out waiting for the rejection");
	assert!(pending.unwrap().is_err());
}

#[tokio::test]
async fn release_ends_every_on_demand_producer() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let catalog = || MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();

	release_ends_on_demand(
		&broadcast,
		&dynamic,
		|target| {
			let track = target.raw(&broadcast);
			(track.demand().unwrap(), Box::new(track))
		},
		"raw",
	)
	.await;

	release_ends_on_demand(
		&broadcast,
		&dynamic,
		|target| {
			let media = MoqMediaTrackProducer::audio(
				&broadcast,
				target.media(),
				audio_init(MoqAudioFormat::opus(), opus_head()),
			)
			.unwrap();
			(media.demand().unwrap(), Box::new(media))
		},
		"media",
	)
	.await;

	release_ends_on_demand(
		&broadcast,
		&dynamic,
		|target| {
			let stream = MoqMediaTrackStreamProducer::video(
				&broadcast,
				target.media(),
				video_init(MoqVideoFormat::h264(), Vec::new()),
			)
			.unwrap();
			(stream.demand().unwrap(), Box::new(stream))
		},
		"stream",
	)
	.await;

	release_ends_on_demand(
		&broadcast,
		&dynamic,
		|target| {
			let audio = match target {
				Target::Named(name) => crate::audio::MoqAudioProducer::new(&catalog(), microphone(Some(name))),
				Target::Requested(request) => {
					crate::audio::MoqAudioProducer::requested(&catalog(), request, microphone(None))
				}
			}
			.unwrap();
			(audio.demand().unwrap(), Box::new(audio))
		},
		"microphone",
	)
	.await;

	release_ends_on_demand(
		&broadcast,
		&dynamic,
		|target| {
			// Blocks as a host without an executor would; the open runs off this thread.
			let video = match target {
				Target::Named(name) => {
					pollster::block_on(crate::video::MoqVideoProducer::open(&catalog(), camera(Some(name))))
				}
				Target::Requested(request) => pollster::block_on(crate::video::MoqVideoProducer::requested(
					&catalog(),
					request,
					camera(None),
				)),
			}
			.unwrap();
			(video.demand().unwrap(), Box::new(video))
		},
		"camera",
	)
	.await;

	release_ends_on_demand(
		&broadcast,
		&dynamic,
		|target| {
			let track = target.raw(&broadcast);
			let snapshot =
				MoqJsonSnapshotProducer::new(&broadcast, &track, MoqJsonSnapshotConfig { deltas: true }).unwrap();
			(snapshot.demand().unwrap(), Box::new(snapshot))
		},
		"snapshot",
	)
	.await;

	release_ends_on_demand(
		&broadcast,
		&dynamic,
		|target| {
			let track = target.raw(&broadcast);
			let log = MoqJsonStreamProducer::new(&broadcast, &track).unwrap();
			(log.demand().unwrap(), Box::new(log))
		},
		"log",
	)
	.await;

	release_ends_on_demand(
		&broadcast,
		&dynamic,
		|target| {
			let track = target.raw(&broadcast);
			let window = MoqJsonWindowProducer::new(
				&track,
				MoqJsonWindowConfig {
					checkpoint_records: None,
				},
			)
			.unwrap();
			(window.demand().unwrap(), Box::new(window))
		},
		"window",
	)
	.await;
}
