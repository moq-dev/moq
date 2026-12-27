use super::origin::*;
use super::producer::*;
use super::server::{MoqServer, MoqServerConfig, MoqServerTls, MoqTransport};
use super::session::{MoqClient, MoqClientConfig, MoqClientTls, MoqSession};
use crate::consumer::MoqBroadcastConsumer;
use crate::consumer::MoqFetchGroupOptions;
use crate::consumer::MoqGroupConsumer;
use crate::consumer::MoqMetaConsumer;
use crate::consumer::MoqTrackConsumer;
use crate::consumer::{MoqDelay, MoqOrder, MoqRange, MoqSubscription, moq_subscription_defaults};
use crate::datagram::*;
use crate::error::{MoqError, MoqProtocolError, MoqProtocolKind};
use crate::identity::MoqIdentity;
use crate::json::{
	MoqJsonSnapshotConfig, MoqJsonSnapshotConsumer, MoqJsonSnapshotProducer, MoqJsonStreamConsumer,
	MoqJsonStreamProducer, MoqJsonWindowConfig, MoqJsonWindowConsumer, MoqJsonWindowEvent, MoqJsonWindowProducer,
	MoqJsonWindowTimed,
};
use crate::media::*;
use crate::session::{
	MoqBackoff, MoqCongestionControl, MoqConnectionPhase, MoqQuicConfig, MoqWebSocketConfig, moq_client_defaults,
	moq_versions,
};
use moq_net::frame::Frame;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

mod rung;

use crate::{moq_extract_jwt, moq_redact_url};

#[test]
fn exported_helpers_match_rust_core() {
	assert_eq!(
		moq_redact_url("https://user:pass@[::1]/room?jwt=secret#frag".into()).unwrap(),
		"https://[::1]/room"
	);
	assert_eq!(
		moq_extract_jwt("https://relay/?jwt=&jwt=token".into())
			.unwrap()
			.as_deref(),
		Some("token")
	);
	assert_eq!(moq_extract_jwt("https://relay/?jwt=".into()).unwrap(), None);
	let invalid = "bad?jwt=secret";
	for err in [
		moq_extract_jwt(invalid.into()).unwrap_err(),
		moq_redact_url(invalid.into()).unwrap_err(),
	] {
		assert!(matches!(err, MoqError::Url { .. }));
		assert!(!err.to_string().contains("secret"));
	}
}

/// `value` microseconds.
fn us(value: u64) -> MoqTimestamp {
	MoqTimestamp {
		value,
		scale: Some(1_000_000),
	}
}

/// A frame of `payload` at `timestamp`.
fn frame(timestamp: MoqTimestamp, payload: &[u8]) -> MoqFrame {
	MoqFrame {
		payload: payload.to_vec(),
		timestamp,
	}
}

/// `timestamp` in whole microseconds, whatever scale it was read at.
fn micros(timestamp: MoqTimestamp) -> u64 {
	moq_net::Timestamp::try_from(timestamp).unwrap().as_micros().unwrap() as u64
}

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// An explicitly timed raw track, whose frame API accepts microsecond timestamps.
fn timed_info() -> MoqTrackInfo {
	MoqTrackInfo {
		priority: 0,
		max_age: Some(Duration::ZERO),
		refresh: Default::default(),
		timescale: Some(1_000_000),
		compression: None,
	}
}

/// [`timed_info`] with no publisher age limit, for a test that reads superseded groups.
fn unlimited_info() -> MoqTrackInfo {
	MoqTrackInfo {
		max_age: None,
		..timed_info()
	}
}

const TIMEOUT: Duration = Duration::from_secs(10);

/// Wait until the FFI runtime has polled work spawned ahead of this call.
async fn ffi_caught_up() {
	let (tx, rx) = tokio::sync::oneshot::channel();
	crate::ffi::spawn(async move {
		let _ = tx.send(());
	});
	rx.await.expect("ffi runtime dropped the catch-up task");
}

/// Spawn `fut`, poll it once, and wait until the FFI runtime has caught up with what that started.
async fn spawn_parked<F, T>(fut: F) -> tokio::task::JoinHandle<T>
where
	F: Future<Output = T> + Send + 'static,
	T: Send + 'static,
{
	let (started, started_rx) = tokio::sync::oneshot::channel();
	let handle = tokio::spawn(async move {
		tokio::pin!(fut);
		let mut started = Some(started);
		let first = std::future::poll_fn(|cx| {
			let poll = fut.as_mut().poll(cx);
			if let Some(started) = started.take() {
				let _ = started.send(());
			}
			std::task::Poll::Ready(poll)
		})
		.await;
		match first {
			std::task::Poll::Ready(value) => value,
			std::task::Poll::Pending => fut.await,
		}
	});
	kio::clock::timeout(TIMEOUT, started_rx)
		.await
		.expect("timed out waiting for the read to start")
		.expect("the read task dropped before polling");
	kio::clock::timeout(TIMEOUT, ffi_caught_up())
		.await
		.expect("timed out waiting for the FFI runtime to poll the read");
	handle
}

/// Trust any certificate, for dialing a server with a generated one.
fn insecure_tls() -> MoqClientTls {
	MoqClientTls {
		insecure: true,
		..Default::default()
	}
}

/// A self-signed identity for `localhost`.
fn localhost_tls() -> MoqServerTls {
	MoqServerTls {
		generate: vec!["localhost".into()],
		..Default::default()
	}
}

/// Retry pacing fast enough for a test, retrying forever.
fn fast_backoff() -> MoqBackoff {
	MoqBackoff {
		initial: Some(Duration::from_millis(50)),
		multiplier: Some(2),
		max: Some(Duration::from_millis(200)),
		max_unlimited: false,
		timeout: None,
	}
}

/// Wait until an `accept` is parked on `server`'s queue.
async fn wait_until_accepting(server: &MoqServer) {
	kio::clock::timeout(TIMEOUT, async {
		while !server.accepting() {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("timed out waiting for accept to park");
}

/// Wait until `read_frame` has taken `group` off the ordered cursor.
async fn wait_group_acquired(mut demand: moq_net::group::Demand) {
	kio::clock::timeout(TIMEOUT, async { while !demand.wanted_changed().await.unwrap() {} })
		.await
		.expect("timed out waiting for the group to be acquired");
}

/// A millisecond track published straight through moq-net, so a test can open a group whose
/// first frame is still arriving, as one does over the wire, and a raw reader of it.
fn streaming_track() -> (
	moq_net::broadcast::Producer,
	moq_net::track::Producer,
	Arc<MoqTrackConsumer>,
) {
	streaming_track_with(None)
}

/// [`streaming_track`], read with `subscription`.
fn streaming_track_with(
	subscription: Option<MoqSubscription>,
) -> (
	moq_net::broadcast::Producer,
	moq_net::track::Producer,
	Arc<MoqTrackConsumer>,
) {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"status",
			Some(moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)),
		)
		.unwrap();
	let subscription = subscription.map(|subscription| moq_net::track::Subscription::try_from(subscription).unwrap());
	let consumer = Arc::new(MoqTrackConsumer::new(
		track.subscribe(subscription),
		true,
		Default::default(),
		crate::ffi::Background::default(),
	));
	(broadcast, track, consumer)
}

/// Open the next group of `track` at `ms` with a first frame of `size` bytes still to write.
fn open_frame(track: &moq_net::track::Producer, ms: u64, size: u64) -> moq_net::frame::Producer {
	track
		.append_frame(moq_net::frame::Info {
			size,
			timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
		})
		.unwrap()
}

/// Run `read_frame` until it has taken the group `demand` watches, proving it did not treat
/// the current group as EOF, then abort that call. The group stays in the reader.
async fn cancel_parked_read_frame(consumer: &Arc<MoqTrackConsumer>, demand: moq_net::group::Demand) {
	let mut read = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.read_frame().await }).await
	};
	tokio::select! {
		result = &mut read => match result {
			Ok(Ok(Some(_))) => panic!("read_frame returned a frame before one was written"),
			Ok(Ok(None)) => panic!("read_frame returned EOF before a frame was written"),
			Ok(Err(err)) => panic!("read_frame errored before a frame was written: {err:?}"),
			Err(err) => panic!("read task failed: {err:?}"),
		},
		_ = wait_group_acquired(demand) => {}
	}
	read.abort();
	match read.await {
		Err(err) => assert!(err.is_cancelled()),
		Ok(Ok(Some(_))) => panic!("aborted read returned a frame"),
		Ok(Ok(None)) => panic!("aborted read returned EOF"),
		Ok(Err(err)) => panic!("aborted read errored: {err:?}"),
	}
}

fn assert_protocol(err: &MoqError, scope: crate::error::MoqErrorScope, kind: crate::error::MoqProtocolKind) {
	match err {
		MoqError::Protocol { details: protocol } => {
			assert_eq!(protocol.scope, scope, "{err:?}");
			assert_eq!(protocol.kind, kind, "{err:?}");
		}
		other => panic!("expected Protocol {kind:?}/{scope:?}, got {other:?}"),
	}
}

#[tokio::test]
async fn call_cancels_inner_on_drop() {
	struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

	impl Drop for DropSignal {
		fn drop(&mut self) {
			let _ = self.0.take().unwrap().send(());
		}
	}

	let (started_tx, started_rx) = tokio::sync::oneshot::channel();
	let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
	let outer = tokio::spawn(crate::ffi::run(async move {
		let _drop = DropSignal(Some(dropped_tx));
		started_tx.send(()).unwrap();
		std::future::pending::<Result<(), MoqError>>().await
	}));

	kio::clock::timeout(TIMEOUT, started_rx)
		.await
		.expect("timed out waiting for call to start")
		.unwrap();
	outer.abort();
	assert!(outer.await.unwrap_err().is_cancelled());
	kio::clock::timeout(TIMEOUT, dropped_rx)
		.await
		.expect("timed out waiting for call to be dropped")
		.unwrap();
}

/// A bare [`MoqAudioInit`] with a format and its init bytes.
fn audio_init(format: Arc<MoqAudioFormat>, data: Vec<u8>) -> MoqAudioInit {
	MoqAudioInit {
		format,
		data,
		label: None,
	}
}

fn video_init(format: Arc<MoqVideoFormat>, data: Vec<u8>) -> MoqVideoInit {
	MoqVideoInit {
		format,
		data,
		label: None,
		hint: None,
		lower: None,
	}
}

/// Wait for `path` to be announced on `origin` and return its consumer.
///
/// A local reference published asynchronously may appear after discovery has synced empty.
/// These tests wait for that future announcement before resolving the reference.
async fn await_announced(consumer: &MoqOriginConsumer, path: &str) -> Arc<MoqBroadcastConsumer> {
	let announced = consumer.follow(path.into(), None).unwrap();
	kio::clock::timeout(TIMEOUT, announced.available())
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for {path} to be announced"))
		.unwrap()
		.expect("the first change is an identity")
}

/// A broadcast and the route that keeps it announced.
struct Announced {
	_route: Arc<MoqRoute>,
	broadcast: Arc<MoqBroadcastProducer>,
}

impl std::ops::Deref for Announced {
	type Target = Arc<MoqBroadcastProducer>;

	fn deref(&self) -> &Self::Target {
		&self.broadcast
	}
}

/// Create a visible route, with nothing to populate yet.
fn create_announced(origin: &MoqOriginProducer, path: &str) -> Announced {
	let route = origin.route(path.into(), MoqRouteOptions::default()).unwrap();
	Announced {
		broadcast: route.broadcast(),
		_route: route,
	}
}

/// Options creating a route hidden until it announces.
fn hidden() -> MoqRouteOptions {
	MoqRouteOptions {
		hidden: true,
		..Default::default()
	}
}

/// The next announce event, failing the test on a timeout or a closed origin.
async fn next_event(announced: &MoqAnnounceConsumer) -> MoqAnnounceEvent {
	kio::clock::timeout(TIMEOUT, announced.next())
		.await
		.expect("timed out waiting for an announce event")
		.unwrap()
		.expect("origin ended while waiting for an announce event")
}

/// The next newly announced route.
async fn next_announced(announced: &MoqAnnounceConsumer) -> MoqAnnounce {
	match next_event(announced).await {
		MoqAnnounceEvent::Present { announce } => announce,
		other => panic!("expected an announcement, got {other:?}"),
	}
}

/// A rendition whose ID is its track name, for a track with no catalog of its own.
fn rendition(id: &str, container: MoqContainer) -> MoqRendition {
	MoqRendition::Video {
		id: id.into(),
		config: MoqVideo {
			preference: 0,
			label: None,
			broadcast: None,
			track: None,
			codec: "avc1.64001f".into(),
			description: None,
			coded: None,
			display_aspect: None,
			bitrate: None,
			enabled: true,
			framerate: None,
			container,
		},
	}
}

/// A rendition whose catalog `broadcast` field names `reference`.
fn referencing(reference: Option<&str>) -> MoqRendition {
	let mut rendition = rendition("video", MoqContainer::Legacy);
	let MoqRendition::Video { config, .. } = &mut rendition else {
		unreachable!()
	};
	config.broadcast = reference.map(Into::into);
	rendition
}

/// The `audio` rendition, an Opus track in `container`.
fn audio_rendition(container: MoqContainer) -> MoqRendition {
	let mut config = sibling_audio("audio");
	config.broadcast = None;
	config.container = container;
	MoqRendition::Audio {
		id: "audio".into(),
		config,
	}
}

/// An Opus rendition whose catalog `broadcast` field names `reference`.
fn sibling_audio(reference: &str) -> crate::media::MoqAudio {
	use crate::media::{MoqAudio, MoqContainer};

	MoqAudio {
		label: None,
		broadcast: Some(reference.to_string()),
		track: None,
		codec: "opus".to_string(),
		description: None,
		sample_rate: 48_000,
		channel_count: 2,
		bitrate: None,
		enabled: true,
		container: MoqContainer::Legacy,
		jitter: None,
		warmup: None,
	}
}

fn audio_output() -> crate::audio::MoqAudioDecoderOutput {
	use crate::audio::{MoqAudioDecoderOutput, MoqAudioSampleFormat};
	MoqAudioDecoderOutput {
		format: MoqAudioSampleFormat::f32(),
		sample_rate: None,
		channels: None,
		delay: None,
		estimate: true,
		start: None,
	}
}

/// Build a valid OpusHead init buffer (RFC 7845 §5.1).
fn opus_head() -> Vec<u8> {
	let mut head = Vec::with_capacity(19);
	head.extend_from_slice(b"OpusHead");
	head.push(1); // version
	head.push(2); // channel count (stereo)
	head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
	head.extend_from_slice(&48000u32.to_le_bytes()); // sample rate
	head.extend_from_slice(&0u16.to_le_bytes()); // output gain
	head.push(0); // channel mapping family
	head
}

/// H.264 Annex B init with SPS + PPS extracted from Big Buck Bunny (1280x720, High profile, Level 3.1).
fn h264_init() -> Vec<u8> {
	let mut init = Vec::new();
	// SPS NAL unit (from bbb.mp4 avcC)
	init.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]); // start code
	init.extend_from_slice(&[
		0x67, 0x64, 0x00, 0x1f, 0xac, 0x24, 0x84, 0x01, 0x40, 0x16, 0xec, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40,
		0x00, 0x00, 0x0c, 0x23, 0xc6, 0x0c, 0x92,
	]);
	// PPS NAL unit (from bbb.mp4 avcC)
	init.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]); // start code
	init.extend_from_slice(&[0x68, 0xee, 0x32, 0xc8, 0xb0]);
	init
}

#[test]
fn origin_config_set_cache_capacity() {
	let origin = MoqOriginProducer::new(MoqOriginConfig {
		cache_capacity_bytes: Some(4096),
		..Default::default()
	});
	assert_eq!(origin.inner().config().pool.capacity(), Some(4096));
	assert_eq!(
		origin.inner().config().pool.expiry(),
		Some(moq_net::cache::DEFAULT_EXPIRY)
	);
}

#[tokio::test]
async fn route_options_reach_the_announced_route() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin
		.route(
			"priced-route".into(),
			MoqRouteOptions {
				cost: 9,
				..Default::default()
			},
		)
		.unwrap();

	// Reading an advertisement preserves its static production price and the route's
	// identity.
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let info = next_announced(&announced).await.route;
	assert_eq!(info.cost, 9);
	assert_eq!(info.identity, route.identity());

	// Re-pricing changes the route in place: the listing never reports it, but a fresh
	// listing reads the new price under the same identity.
	route.set_cost(4).unwrap();
	let repriced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let info = next_announced(&repriced).await.route;
	assert_eq!(info.cost, 4);
	assert_eq!(info.identity, route.identity());

	route.broadcast().close().unwrap();
}

#[tokio::test]
async fn route_options_name_an_identity_or_refuse() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();

	// A stable identity is served as named.
	let route = origin
		.route(
			"identity-route".into(),
			MoqRouteOptions {
				identity: Some(MoqStableIdentity {
					id: MoqIdentity::parse("cam".into()).unwrap(),
					epoch: 3,
				}),
				..Default::default()
			},
		)
		.unwrap();
	let served = route.identity();
	assert_eq!(served.text(), "cam");
	assert!(!served.is_minted());
	assert_eq!(next_announced(&announced).await.route.identity, served);

	// Even a cheaper route for the same stream cannot displace a newer epoch.
	route.set_cost(7).unwrap();
	let older = origin
		.route(
			"identity-route".into(),
			MoqRouteOptions {
				identity: Some(MoqStableIdentity { id: served, epoch: 2 }),
				..Default::default()
			},
		)
		.unwrap();
	let fresh = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	assert_eq!(next_announced(&fresh).await.route.cost, 7);
	older.cancel();

	// An identity is never empty, and text never names a minted one.
	assert!(matches!(
		MoqIdentity::parse(String::new()),
		Err(MoqError::InvalidIdentity { .. })
	));
	assert!(!MoqIdentity::parse("~cam".into()).unwrap().is_minted());

	route.cancel();
}

#[tokio::test]
async fn a_new_route_at_a_path_restarts_its_followers() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let following = consumer.follow("identity-route".into(), None).unwrap();
	let first = origin.route("identity-route".into(), Default::default()).unwrap();
	let announce = next_announced(&announced).await;
	assert_eq!(announce.route.identity, first.identity());
	following.available().await.unwrap().unwrap();

	// A new run of the same publisher is a new route with its own identity: followers
	// restart onto it, while the path stays listed.
	let second = origin.route("identity-route".into(), Default::default()).unwrap();
	assert_ne!(first.identity(), second.identity());
	kio::clock::timeout(TIMEOUT, following.available())
		.await
		.expect("the new identity is handed out")
		.unwrap()
		.unwrap();

	// The next listed event is the path going absent: the restart was never read, so the
	// absence retracts the identity the listing holds.
	first.withdraw().unwrap();
	second.withdraw().unwrap();
	match next_event(&announced).await {
		MoqAnnounceEvent::Absent { announce } => assert_eq!(announce.route.identity, first.identity()),
		other => panic!("expected an absence, got {other:?}"),
	}

	first.cancel();
	second.cancel();
}

/// A media track reserves through its demand, so an app that publishes
/// pre-encoded frames (OBS) can follow the grant like a raw track can.
#[tokio::test]
async fn media_track_reserves_through_its_demand() {
	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	let bandwidth = crate::bandwidth::MoqAllocator::new(moq_net::bandwidth::Allocator::new(estimate.consume()));

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let audio = |name: &str| {
		MoqMediaTrackProducer::audio(
			&broadcast,
			MoqMediaTarget::Named {
				name: Some(name.into()),
			},
			audio_init(MoqAudioFormat::opus(), opus_head()),
		)
		.unwrap()
	};
	let media = audio("media");
	let sibling = audio("sibling");
	let demand = media.demand().unwrap();
	let sibling_demand = sibling.demand().unwrap();
	let _sibling_sub = subscribe(&broadcast, &sibling_demand.name()).await;
	let reservation = bandwidth.reserve(&demand, 4_000_000);
	let sibling_reservation = bandwidth.reserve(&sibling_demand, 4_000_000);
	// No subscriber yet: it claims nothing from its sibling, and reads what it would get.
	assert_eq!(sibling_reservation.rate(), Some(3_000_000));
	assert_eq!(reservation.rate(), Some(1_500_000));

	let _sub = subscribe(&broadcast, &demand.name()).await;
	assert_eq!(sibling_reservation.rate(), Some(1_500_000));
	assert_eq!(reservation.rate(), Some(1_500_000));
}

#[tokio::test]
async fn raw_track_activity() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), None).unwrap();
	let demand = track.demand().unwrap();
	assert_eq!(demand.name(), "status");

	let consumer = track.consume(None).unwrap();
	kio::clock::timeout(TIMEOUT, demand.until_wanted())
		.await
		.expect("timed out waiting for raw track to become used")
		.unwrap();

	drop(consumer);
	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for raw track to become unused")
		.unwrap();
}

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
async fn raw_track_datagram_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	// A datagram track captures its clock at creation. Freeze just that clock so a
	// scheduling pause between write and recv cannot expire the only datagram, while
	// leaving the runtime and recv timeout on their own clocks.
	let track = {
		let _clock = frozen_datagram_clock();
		broadcast
			.create_datagrams(
				"events".into(),
				Some(MoqDatagramInfo {
					priority: 0,
					timescale: Some(1_000_000),
				}),
			)
			.unwrap()
	};
	let consumer = track.consume().unwrap();
	let payload = b"hello datagram".to_vec();

	// A local reader receives what is sent after it was created, before its first read.
	track
		.write(MoqDatagram {
			timestamp: us(123_456),
			payload: payload.clone(),
		})
		.unwrap();
	let datagram = kio::clock::timeout(TIMEOUT, consumer.recv())
		.await
		.expect("timed out waiting for datagram")
		.unwrap()
		.expect("expected a datagram");

	assert_eq!(micros(datagram.timestamp), 123_456);
	assert_eq!(datagram.payload, payload);
}

#[tokio::test]
async fn raw_track_info_reports_publisher_properties() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		priority: 7,
		max_age: Some(Duration::from_millis(2_500)),
		refresh: MoqTrackRefresh {
			ratio: Some(2),
			interval: Some(Duration::from_millis(500)),
		},
		timescale: Some(90_000),
		compression: Some(MoqCompression::deflate()),
	};
	let track = broadcast.publish_track("status".into(), Some(info)).unwrap();
	let consumer = track.consume(None).unwrap();

	let got = consumer.info();
	assert_eq!(got.priority, 7);
	assert_eq!(got.max_age, Some(Duration::from_millis(2_500)));
	assert_eq!(
		got.refresh,
		MoqTrackRefresh {
			ratio: Some(2),
			interval: Some(Duration::from_millis(500)),
		}
	);
	assert_eq!(got.timescale, Some(90_000));
	assert_eq!(got.compression.unwrap().name(), "deflate");
}

#[tokio::test]
async fn raw_track_update_does_not_wait_for_pending_read() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let consumer = track.consume(None).unwrap();

	let read = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.read_frame().await })
	};

	consumer
		.update(MoqSubscription {
			delay: MoqDelay {
				min: Some(Duration::ZERO),
				max: Some(Duration::from_millis(25)),
			},
			ranges: Some(vec![MoqRange {
				start: Some(MoqTimestamp::unscaled(0)),
				end: None,
				..Default::default()
			}]),
		})
		.unwrap();

	let payload = b"updated subscription".to_vec();
	track
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(20_000),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("timed out waiting for raw frame")
		.expect("read task panicked")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 20_000);
}

/// A stated `delay.min` joins no further back, and holds that join where it started: a reader that
/// has yet to read loses nothing written since.
#[tokio::test]
async fn a_stated_min_keeps_everything_since_the_join() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("status".into(), Some(unlimited_info()))
		.unwrap();
	let subscription = MoqSubscription {
		delay: MoqDelay {
			min: Some(Duration::ZERO),
			max: None,
		},
		ranges: None,
	};
	let consumer = broadcast.consume().unwrap();
	let remote = async || {
		let track = consumer.subscribe_track("status".into(), Some(subscription.clone()));
		track.await.unwrap()
	};
	let write = |at: std::ops::Range<u64>| {
		for at in at {
			let group = track.append_group(frame(us(at * 20_000), at.to_string().as_bytes()));
			group.unwrap().finish().unwrap();
		}
	};

	let first = [track.consume(Some(subscription.clone())).unwrap(), remote().await];
	write(1..4);
	let second = [track.consume(Some(subscription.clone())).unwrap(), remote().await];
	write(4..7);
	track.finish().unwrap();

	for (consumers, expected) in [(first, 1..7), (second, 3..7)] {
		for consumer in consumers {
			for at in expected.clone() {
				let group = kio::clock::timeout(TIMEOUT, consumer.next_group()).await.unwrap();
				assert_eq!(group.unwrap().unwrap().start(), at * 20_000);
			}
			assert!(consumer.next_group().await.unwrap().is_none());
		}
	}
}

/// A subscription from the oldest group, urgent, which a default reader's demand never asks.
fn history() -> moq_net::track::Subscription {
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL.with_priority(7)])
}

/// Cancelling a track consumer releases its ranges and priority from the track's demand at
/// once, while another reader keeps the track open, and later updates and refreshes fail.
#[tokio::test]
async fn cancelled_track_consumer_releases_its_demand() {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track("status", Some(moq_net::track::Info::default()))
		.unwrap();
	let _other = track.subscribe(None);
	let alone = track.subscription();

	let consumer = MoqTrackConsumer::new(
		track.subscribe(history()),
		true,
		Default::default(),
		crate::ffi::Background::default(),
	);
	assert_ne!(track.subscription(), alone, "the consumer's ranges join the demand");
	consumer.cancel();
	assert_eq!(
		track.subscription(),
		alone,
		"released at cancel, not when the handle drops"
	);
	assert!(matches!(
		consumer.update(moq_subscription_defaults()),
		Err(MoqError::Cancelled)
	));
	assert!(matches!(consumer.refresh().await, Err(MoqError::Cancelled)));
}

/// Cancelling a metadata consumer releases its ranges and priority from the track's demand at
/// once, while another reader keeps the track open, and later updates fail.
#[tokio::test]
async fn cancelled_meta_consumer_releases_its_demand() {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track("status", Some(moq_net::track::Info::default()))
		.unwrap();
	let _other = track.subscribe(None);
	let alone = track.subscription();

	let meta = kio::clock::timeout(
		TIMEOUT,
		broadcast.consume().meta("status").unwrap().subscribe(history()),
	)
	.await
	.unwrap()
	.unwrap();
	let consumer = MoqMetaConsumer::new(meta, Default::default(), crate::ffi::Background::default());
	assert_ne!(track.subscription(), alone, "the consumer's ranges join the demand");
	consumer.cancel();
	assert_eq!(
		track.subscription(),
		alone,
		"released at cancel, not when the handle drops"
	);
	assert!(matches!(
		consumer.update(moq_subscription_defaults()),
		Err(MoqError::Cancelled)
	));
}

/// Subscribe to `name` on `broadcast` as a raw track, for a typed consumer to take over.
async fn subscribe(broadcast: &MoqBroadcastProducer, name: &str) -> Arc<MoqTrackConsumer> {
	broadcast
		.consume()
		.unwrap()
		.subscribe_track(name.into(), None)
		.await
		.unwrap()
}

#[tokio::test(start_paused = true)]
async fn data_writes_preserve_the_callers_timestamp() {
	// A 90 kHz tick, which no microsecond count holds exactly.
	let timestamp = MoqTimestamp {
		value: 123_457,
		scale: Some(90_000),
	};
	for kind in ["json snapshot", "json stream"] {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let track = broadcast
			.publish_track(
				"data".into(),
				Some(MoqTrackInfo {
					priority: 0,
					max_age: Some(Duration::ZERO),
					refresh: Default::default(),
					timescale: timestamp.scale,
					compression: None,
				}),
			)
			.unwrap();
		let consumer = subscribe(&broadcast, "data").await;
		let payload = b"{\"n\":1}";
		match kind {
			"json snapshot" => {
				let producer =
					MoqJsonSnapshotProducer::new(&broadcast, &track, MoqJsonSnapshotConfig { deltas: false }).unwrap();
				producer
					.update(String::from_utf8(payload.to_vec()).unwrap(), timestamp)
					.unwrap();
				producer.finish().unwrap();
			}
			"json stream" => {
				let producer = MoqJsonStreamProducer::new(&broadcast, &track).unwrap();
				producer
					.append(String::from_utf8(payload.to_vec()).unwrap(), timestamp)
					.unwrap();
				producer.finish().unwrap();
			}
			_ => unreachable!(),
		}
		let frame = consumer.read_frame().await.unwrap().unwrap();
		assert_eq!(frame.payload, payload, "{kind}");
		assert_eq!(frame.timestamp, timestamp, "{kind}");
		assert_eq!(consumer.info().timescale, timestamp.scale);
		broadcast.close().unwrap();
	}
}

#[tokio::test(start_paused = true)]
async fn whole_media_frames_require_the_callers_timestamp() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	assert!(matches!(
		media.write_frame(MoqFrame {
			payload: b"opus frame".to_vec(),
			timestamp: MoqTimestamp::unscaled(0)
		}),
		Err(MoqError::Codec { .. })
	));
	media
		.write_frame(MoqFrame {
			payload: b"opus frame".to_vec(),
			timestamp: us(0),
		})
		.unwrap();
	media.finish().unwrap();
	broadcast.close().unwrap();
}

/// Every binding's whole-frame audio closes a group on the frame that brings it to 100 ms without
/// calling `cut`, and an explicit `cut` still closes one early.
#[tokio::test(start_paused = true)]
async fn audio_groups_close_at_one_hundred_milliseconds() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("mic".into()),
		},
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	// No lateness limit: the default skips a finished newest group once the FFI runtime's real
	// clock passes its 100 ms span, which a reader slowed by load can reach before it reads.
	let track = broadcast
		.consume()
		.unwrap()
		.subscribe_track(
			"mic".into(),
			Some(MoqSubscription {
				delay: MoqDelay { min: None, max: None },
				ranges: None,
			}),
		)
		.await
		.unwrap();

	// TOC config 1, code 0: one 20 ms SILK frame.
	let packet = vec![1 << 3, 0, 0];
	let mut next = 0;
	for (frames, cut) in [(5, false), (3, true), (5, false)] {
		for _ in 0..frames {
			media
				.write_frame(MoqFrame {
					payload: packet.clone(),
					timestamp: us(next * 20_000),
				})
				.unwrap();
			next += 1;
		}
		if cut {
			media.cut().unwrap();
		}
		let group = kio::clock::timeout(TIMEOUT, track.recv_group())
			.await
			.expect("timed out waiting for a group")
			.unwrap()
			.expect("expected a group");
		let mut read = 0;
		while kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("the group closes without another write")
			.unwrap()
			.is_some()
		{
			read += 1;
		}
		assert_eq!(read, frames);
	}
	media.finish().unwrap();
	broadcast.close().unwrap();
}

#[tokio::test]
async fn catalog_now_fixes_the_clock_for_later_media() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let clock = broadcast
		.with_state(|state| Ok(state.catalog.snapshot().sync.clock))
		.unwrap();
	// Withhold publication so only the explicit clock read can fix it before the first frame.
	let reserved = broadcast.with_state(|state| Ok(state.catalog.reserve())).unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let now = catalog.now().unwrap();
	assert!(now.value > 0);
	media
		.write_frame(MoqFrame {
			payload: b"opus frame".to_vec(),
			timestamp: us(1_000_000),
		})
		.unwrap();
	assert_eq!(
		broadcast
			.with_state(|state| Ok(state.catalog.snapshot().sync.clock))
			.unwrap(),
		clock
	);
	drop(reserved);
	media.finish().unwrap();
	broadcast.close().unwrap();
	assert!(matches!(catalog.now(), Err(MoqError::Closed)));
}

/// `next` yields every state in order with its timestamp; `latest` skips to the newest.
#[tokio::test]
async fn json_snapshot_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonSnapshotConfig { deltas: true };
	let info = MoqTrackInfo {
		priority: 0,
		max_age: Some(Duration::ZERO),
		timescale: Some(1_000_000),
		refresh: Default::default(),
		compression: Some(MoqCompression::deflate()),
	};
	let track = broadcast.publish_track("meta".into(), Some(info)).unwrap();
	let producer = MoqJsonSnapshotProducer::new(&broadcast, &track, config.clone()).unwrap();
	assert!(
		matches!(track.demand(), Err(MoqError::Closed)),
		"the producer takes over the track"
	);
	let consumer = MoqJsonSnapshotConsumer::new(&broadcast.consume().unwrap(), "meta".into(), None).unwrap();

	for n in 1..=4 {
		producer.update(format!(r#"{{"a":{n}}}"#), us(n * 1000)).unwrap();
	}

	let value = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for json snapshot")
		.unwrap()
		.expect("expected a value");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
		serde_json::json!({ "a": 1 })
	);
	assert_eq!(micros(value.timestamp), 1000);

	let value = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for json snapshot delta")
		.unwrap()
		.expect("expected a value");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
		serde_json::json!({ "a": 2 })
	);
	assert_eq!(micros(value.timestamp), 2000);

	// `latest` skips the buffered third state.
	let value = kio::clock::timeout(TIMEOUT, consumer.latest())
		.await
		.expect("timed out waiting for the latest json snapshot")
		.unwrap()
		.expect("expected a value");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
		serde_json::json!({ "a": 4 })
	);
	assert_eq!(micros(value.timestamp), 4000);

	producer.finish().unwrap();
	assert!(matches!(
		producer.update(r#"{"a":5}"#.into(), us(5000)),
		Err(MoqError::Closed)
	));
	let end = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for the end of the json snapshot")
		.unwrap();
	assert_eq!(end, None);
}

/// An idle snapshot producer restates its value in a fresh group once a join finds more deltas
/// than the track's refresh ratio allows.
#[tokio::test]
async fn json_snapshot_refreshes_for_a_joiner() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track(
			"meta".into(),
			Some(MoqTrackInfo {
				priority: 127,
				max_age: Some(Duration::ZERO),
				refresh: MoqTrackRefresh {
					ratio: Some(1),
					interval: None,
				},
				timescale: Some(1_000_000),
				compression: None,
			}),
		)
		.unwrap();
	let config = MoqJsonSnapshotConfig { deltas: true };
	let producer = MoqJsonSnapshotProducer::new(&broadcast, &track, config.clone()).unwrap();
	for n in 0..4 {
		producer.update(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
	}

	// The join crosses the ratio, so the producer restates the value without another update. The
	// joiner may read the open group first or skip straight to the restatement.
	let joiner = subscribe(&broadcast, "meta").await;
	let refreshed = kio::clock::timeout(TIMEOUT, async {
		loop {
			let group = joiner.recv_group().await.unwrap().expect("expected a group");
			if group.start() > 0 {
				return group;
			}
		}
	})
	.await
	.expect("timed out waiting for the refresh");
	assert_eq!(
		refreshed.start(),
		3001,
		"the restatement starts one tick after the value"
	);
	let consumer = MoqJsonSnapshotConsumer::new(&broadcast.consume().unwrap(), "meta".into(), None).unwrap();
	let value = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for the restated value")
		.unwrap()
		.expect("expected a value");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
		serde_json::json!({ "n": 3 })
	);

	producer.finish().unwrap();
}

/// JSON producers report subscriber demand through a handle, like the media and raw track producers.
#[tokio::test]
async fn json_demand() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let snapshot_config = MoqJsonSnapshotConfig { deltas: true };
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let snapshot = MoqJsonSnapshotProducer::new(&broadcast, &track, snapshot_config.clone()).unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let stream = MoqJsonStreamProducer::new(&broadcast, &track).unwrap();
	let snapshot_demand = snapshot.demand().unwrap();
	let stream_demand = stream.demand().unwrap();
	assert_eq!(snapshot_demand.name(), "status");
	assert_eq!(stream_demand.name(), "events");
	assert!(!snapshot_demand.wanted());

	let snapshot_consumer = MoqJsonSnapshotConsumer::new(&broadcast.consume().unwrap(), "status".into(), None).unwrap();
	let stream_consumer = MoqJsonStreamConsumer::new(&*subscribe(&broadcast, "events").await).unwrap();

	kio::clock::timeout(TIMEOUT, snapshot_demand.until_wanted())
		.await
		.expect("timed out waiting for the json snapshot to become used")
		.unwrap();
	kio::clock::timeout(TIMEOUT, stream_demand.until_wanted())
		.await
		.expect("timed out waiting for the json stream to become used")
		.unwrap();
	assert!(snapshot_demand.wanted());

	drop(snapshot_consumer);
	drop(stream_consumer);
	kio::clock::timeout(TIMEOUT, snapshot_demand.until_unwanted())
		.await
		.expect("timed out waiting for the json snapshot to become unused")
		.unwrap();
	kio::clock::timeout(TIMEOUT, stream_demand.until_unwanted())
		.await
		.expect("timed out waiting for the json stream to become unused")
		.unwrap();

	snapshot.finish().unwrap();
	stream.finish().unwrap();
	assert!(matches!(snapshot.demand(), Err(MoqError::Closed)));
	assert!(matches!(stream.demand(), Err(MoqError::Closed)));
	assert!(matches!(snapshot_demand.until_wanted().await, Err(MoqError::Closed)));
	assert!(matches!(stream_demand.until_wanted().await, Err(MoqError::Closed)));
}

/// Read the next window event, failing the test if none arrives.
async fn next_window(consumer: &MoqJsonWindowConsumer) -> Option<MoqJsonWindowTimed> {
	kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for a json window event")
		.unwrap()
}

fn window_push(index: u64, n: u64) -> MoqJsonWindowEvent {
	MoqJsonWindowEvent::Push {
		index,
		value: format!(r#"{{"n":{n}}}"#),
	}
}

/// A live reader sees each push and pop in order, with its timestamp.
#[tokio::test]
async fn json_window_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let track = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	assert!(
		matches!(track.demand(), Err(MoqError::Closed)),
		"the producer takes over the track"
	);
	let consumer = MoqJsonWindowConsumer::new(&*subscribe(&broadcast, "log").await).unwrap();

	for n in 0..3 {
		producer.push(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
	}
	producer.pop(2, us(3000)).unwrap();

	for n in 0..3 {
		let event = next_window(&consumer).await.expect("expected a push");
		assert_eq!(
			event,
			MoqJsonWindowTimed {
				event: window_push(n, n),
				timestamp: us(n * 1000),
			}
		);
	}
	assert_eq!(
		next_window(&consumer).await,
		Some(MoqJsonWindowTimed {
			event: MoqJsonWindowEvent::Pop { start: 0, end: 2 },
			timestamp: us(3000),
		})
	);

	producer.finish().unwrap();
	assert!(matches!(
		producer.push(r#"{"n":3}"#.into(), us(4000)),
		Err(MoqError::Closed)
	));
	assert!(matches!(producer.pop(1, us(4000)), Err(MoqError::Closed)));
	assert_eq!(next_window(&consumer).await, None);
}

/// A finished window outlives its handles: the broadcast keeps it, so a late subscriber still
/// reads it until the broadcast closes.
#[tokio::test]
async fn json_window_finish_serves_a_late_subscriber() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let track = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	producer.push(r#"{"n":0}"#.into(), us(0)).unwrap();
	producer.finish().unwrap();
	// A binding's garbage collector may release both handles before the broadcast closes.
	drop(producer);
	drop(track);

	let consumer = MoqJsonWindowConsumer::new(&*subscribe(&broadcast, "log").await).unwrap();
	assert_eq!(
		next_window(&consumer).await,
		Some(MoqJsonWindowTimed {
			event: window_push(0, 0),
			timestamp: us(0),
		})
	);
	assert_eq!(next_window(&consumer).await, None);
}

/// A cut closes the open group, so the next push opens a new group whose header restates the
/// retained window, while a live reader sees only the new record.
#[tokio::test]
async fn json_window_cut_restates_the_window() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let track = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	let raw = subscribe(&broadcast, "log").await;
	let consumer = MoqJsonWindowConsumer::new(&*subscribe(&broadcast, "log").await).unwrap();

	for n in 0..3 {
		producer.push(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
	}
	producer.pop(1, us(3000)).unwrap();
	let events = [
		(window_push(0, 0), 0),
		(window_push(1, 1), 1000),
		(window_push(2, 2), 2000),
		(MoqJsonWindowEvent::Pop { start: 0, end: 1 }, 3000),
	];
	for (event, at) in events {
		assert_eq!(
			next_window(&consumer).await,
			Some(MoqJsonWindowTimed {
				event,
				timestamp: us(at),
			})
		);
	}

	producer.cut().unwrap();
	producer.cut().unwrap();
	producer.push(r#"{"n":3}"#.into(), us(4000)).unwrap();

	let group = kio::clock::timeout(TIMEOUT, async {
		loop {
			let group = raw.recv_group().await.unwrap().expect("expected a group");
			if group.start() > 0 {
				return group;
			}
		}
	})
	.await
	.expect("timed out waiting for the cut's group");
	assert_eq!(
		group.start(),
		4000,
		"a repeated cut opens no extra group: the next starts at the next push"
	);
	let header = group.read_frame().await.unwrap().expect("expected the header");
	assert_eq!(
		serde_json::from_slice::<serde_json::Value>(&header.payload).unwrap(),
		serde_json::json!({ "offset": 1, "records": [{ "n": 1 }, { "n": 2 }, { "n": 3 }] })
	);

	// The restated records are already delivered, so the live reader sees only the new one.
	assert_eq!(
		next_window(&consumer).await,
		Some(MoqJsonWindowTimed {
			event: window_push(3, 3),
			timestamp: us(4000),
		})
	);

	producer.finish().unwrap();
	assert!(matches!(producer.cut(), Err(MoqError::Closed)));
}

/// A joiner past the refresh ratio gets the window restated in a fresh group, holding only the
/// checkpoint's records, so it learns of the older ones as a skip.
#[tokio::test]
async fn json_window_refreshes_a_bounded_checkpoint_for_a_joiner() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track(
			"log".into(),
			Some(MoqTrackInfo {
				priority: 127,
				max_age: Some(Duration::ZERO),
				refresh: MoqTrackRefresh {
					ratio: Some(1),
					interval: None,
				},
				timescale: Some(1_000_000),
				compression: None,
			}),
		)
		.unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: Some(2),
	};
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	for n in 0..5 {
		producer.push(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
	}

	// The join crosses the ratio, so the producer restates the window without another edit.
	let joiner = subscribe(&broadcast, "log").await;
	kio::clock::timeout(TIMEOUT, async {
		while joiner.recv_group().await.unwrap().expect("expected a group").start() == 0 {}
	})
	.await
	.expect("timed out waiting for the refresh");

	let consumer = MoqJsonWindowConsumer::new(&*subscribe(&broadcast, "log").await).unwrap();
	let events = [
		MoqJsonWindowEvent::Skip { start: 0, end: 3 },
		window_push(3, 3),
		window_push(4, 4),
	];
	for event in events {
		assert_eq!(next_window(&consumer).await.map(|timed| timed.event), Some(event));
	}

	producer.finish().unwrap();
}

#[test]
fn json_window_refuses_zero_checkpoint_records() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("log".into(), None).unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: Some(0),
	};
	assert!(matches!(
		MoqJsonWindowProducer::new(&track, config),
		Err(MoqError::JsonTrack { .. })
	));
	assert!(track.demand().is_ok(), "a refused config leaves the track open");
}

/// Every edit is timed, so a track without a timescale is refused up front and handed back.
#[test]
fn json_window_refuses_an_untimed_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("log".into(), None).unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let refused = MoqJsonWindowProducer::new(&track, config);
	assert!(
		matches!(&refused, Err(MoqError::Protocol { details }) if details.kind == MoqProtocolKind::TimestampMismatch),
		"{:?}",
		refused.err()
	);
	assert!(track.demand().is_ok(), "a refused track stays open");
}

/// The window producer reports subscriber demand. Its finish hands the track to the broadcast,
/// so the demand ends when the broadcast does.
#[tokio::test]
async fn json_window_demand() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let track = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	let demand = producer.demand().unwrap();
	assert_eq!(demand.name(), "log");
	assert!(!demand.wanted());

	let consumer = MoqJsonWindowConsumer::new(&*subscribe(&broadcast, "log").await).unwrap();
	kio::clock::timeout(TIMEOUT, demand.until_wanted())
		.await
		.expect("timed out waiting for the json window to become used")
		.unwrap();
	drop(consumer);
	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for the json window to become unused")
		.unwrap();

	producer.finish().unwrap();
	assert!(matches!(producer.demand(), Err(MoqError::Closed)));
	broadcast.close().unwrap();
	let ended = kio::clock::timeout(TIMEOUT, demand.until_wanted())
		.await
		.expect("timed out waiting for the finished window");
	assert!(matches!(ended, Err(MoqError::Closed)), "{ended:?}");
}

/// A demand handle waits without the producer, and fails once the track is gone.
///
/// After `finish`, demand stays open until the raw track handle is released or, for a media
/// track handed to the broadcast, until the broadcast closes.
#[tokio::test]
async fn demand_handle_outlives_finish() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), None).unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let track_demand = track.demand().unwrap();
	let media_demand = media.demand().unwrap();
	assert_eq!(media_demand.name(), media.demand().unwrap().name());

	let consumer = track.consume(None).unwrap();
	kio::clock::timeout(TIMEOUT, track_demand.until_wanted())
		.await
		.expect("timed out waiting for the raw track to become used")
		.unwrap();
	drop(consumer);

	track.finish().unwrap();
	drop(track);
	media.finish().unwrap();
	broadcast.close().unwrap();
	let track_err = kio::clock::timeout(TIMEOUT, track_demand.until_wanted())
		.await
		.expect("timed out waiting for the finished raw track");
	let media_err = kio::clock::timeout(TIMEOUT, media_demand.until_wanted())
		.await
		.expect("timed out waiting for the finished media track");
	assert!(matches!(track_err, Err(MoqError::Closed)), "{track_err:?}");
	assert!(matches!(media_err, Err(MoqError::Closed)), "{media_err:?}");
}

/// A demand's refresh resolves while a subscriber asks for a new group: the first group of a
/// track with none, then a join over the ratio. The next group answers each, and a finished
/// track ends the wait.
#[tokio::test]
async fn demand_refresh_asks_for_a_group() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		refresh: MoqTrackRefresh {
			ratio: Some(0),
			interval: None,
		},
		..timed_info()
	};
	let track = broadcast.publish_track("status".into(), Some(info)).unwrap();
	let demand = track.demand().unwrap();
	let noop = || std::task::Context::from_waker(std::task::Waker::noop());
	assert!(
		Box::pin(demand.refresh()).as_mut().poll(&mut noop()).is_pending(),
		"nobody asks"
	);

	let first = track.consume(None).unwrap();
	kio::clock::timeout(TIMEOUT, demand.refresh())
		.await
		.expect("timed out waiting for the first group to be asked for")
		.unwrap();
	let group = track.append_group(frame(us(0), b"key")).unwrap();
	group.write_frame(frame(us(1), b"delta")).unwrap();
	assert!(
		Box::pin(demand.refresh()).as_mut().poll(&mut noop()).is_pending(),
		"the group answered it"
	);

	let join = track.consume(None).unwrap();
	kio::clock::timeout(TIMEOUT, demand.refresh())
		.await
		.expect("timed out waiting for the join to ask for a group")
		.unwrap();

	drop((first, join));
	group.finish().unwrap();
	track.finish().unwrap();
	drop(track);
	broadcast.close().unwrap();
	let err = kio::clock::timeout(TIMEOUT, demand.refresh())
		.await
		.expect("timed out waiting for the finished track");
	assert!(matches!(err, Err(MoqError::Closed)), "{err:?}");
}

/// A subscriber's refresh returns once the publisher reads the request, and cancelling it
/// before then withdraws the request.
#[tokio::test]
async fn subscriber_refresh_returns_once_sent() {
	let _runtime = crate::ffi::enter();
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		refresh: MoqTrackRefresh {
			ratio: Some(0),
			interval: None,
		},
		..timed_info()
	};
	let track = broadcast.publish_track("status".into(), Some(info)).unwrap();
	let demand = track.demand().unwrap();
	let consumer = track.consume(None).unwrap();
	let group = track.append_group(frame(us(0), b"key")).unwrap();
	group.write_frame(frame(us(1), b"delta")).unwrap();
	let noop = || std::task::Context::from_waker(std::task::Waker::noop());

	let mut withdrawn = Box::pin(consumer.refresh());
	assert!(withdrawn.as_mut().poll(&mut noop()).is_pending(), "not read yet");
	drop(withdrawn);
	assert!(
		Box::pin(demand.refresh()).as_mut().poll(&mut noop()).is_pending(),
		"the cancelled call withdrew its request"
	);

	let (sent, asked) = tokio::join!(
		kio::clock::timeout(TIMEOUT, consumer.refresh()),
		kio::clock::timeout(TIMEOUT, demand.refresh())
	);
	asked.expect("timed out waiting for the request").unwrap();
	sent.expect("timed out waiting for the send").unwrap();
}

/// A standalone broadcast drives its own cache pool, so a refresh its track's interval defers
/// still goes out once the interval passes, even after the broadcast handle drops without a
/// close and leaves the track to end on its own.
#[test]
fn standalone_refresh_waits_out_the_interval() {
	// Nextest runs each test in its own process, so this one starts the runtime, on a clock
	// only it moves.
	assert!(
		crate::ffi::start_test_clock(),
		"the runtime already started: run under nextest"
	);
	let clock = crate::ffi::test_clock().unwrap();
	// Every read on this thread, such as a group's arrival, on that clock too.
	let _runtime = crate::ffi::enter();
	const INTERVAL: Duration = Duration::from_millis(200);
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		refresh: MoqTrackRefresh {
			ratio: None,
			interval: Some(INTERVAL),
		},
		..timed_info()
	};
	let track = broadcast.publish_track("status".into(), Some(info)).unwrap();
	let demand = track.demand().unwrap();
	let consumer = track.consume(None).unwrap();
	drop(broadcast);
	track.append_group(frame(us(0), b"")).unwrap().finish().unwrap();

	struct Woken(std::sync::Mutex<std::sync::mpsc::Sender<()>>);
	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			let _ = self.0.lock().unwrap().send(());
		}
	}
	let (wake, woken) = std::sync::mpsc::channel();
	let waker = std::task::Waker::from(Arc::new(Woken(std::sync::Mutex::new(wake))));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut sent = std::pin::pin!(consumer.refresh());
	let mut asked = std::pin::pin!(demand.refresh());
	assert!(sent.as_mut().poll(&mut cx).is_pending(), "deferred");
	clock.advance(INTERVAL - Duration::from_millis(1)).unwrap();
	assert!(asked.as_mut().poll(&mut cx).is_pending(), "not due yet");
	assert!(sent.as_mut().poll(&mut cx).is_pending());

	while woken.try_recv().is_ok() {}
	clock.advance(Duration::from_millis(1)).unwrap();
	// Only the pool's driver fires the deadline that wakes the waiting publisher.
	woken
		.recv_timeout(TIMEOUT)
		.expect("the driver wakes the publisher once due");
	assert!(matches!(asked.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(()))));
	assert!(matches!(sent.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(()))));
}

#[tokio::test]
async fn json_stream_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonStreamProducer::new(&broadcast, &track).unwrap();
	let consumer = MoqJsonStreamConsumer::new(&*subscribe(&broadcast, "events").await).unwrap();

	for n in 0..3 {
		producer.append(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
		let value = kio::clock::timeout(TIMEOUT, consumer.next())
			.await
			.expect("timed out waiting for json stream record")
			.unwrap()
			.expect("expected a record");
		assert_eq!(
			serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
			serde_json::json!({ "n": n })
		);
		assert_eq!(micros(value.timestamp), n * 1000);
	}
	producer.finish().unwrap();
}

/// A JSON producer serves a track a subscriber requested, which the broadcast never created by name.
#[tokio::test]
async fn json_on_requested_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();

	// The subscribe stays pending until the request is accepted, so run it concurrently.
	let subscribe = {
		let consumer = broadcast.consume().unwrap();
		tokio::spawn(async move { consumer.subscribe_track("events".into(), None).await })
	};
	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");
	let producer = MoqJsonStreamProducer::new(&broadcast, &request.accept(Some(timed_info())).unwrap()).unwrap();
	let track = kio::clock::timeout(TIMEOUT, subscribe)
		.await
		.expect("timed out waiting for the subscribe")
		.unwrap()
		.unwrap();
	let consumer = MoqJsonStreamConsumer::new(&track).unwrap();

	producer.append(r#"{"n":1}"#.into(), us(1000)).unwrap();
	let value = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for json stream record")
		.unwrap()
		.expect("expected a record");
	assert_eq!(value.value, r#"{"n":1}"#);
}

/// A JSON consumer refuses a track that has already read a group, and closes one it takes over.
#[tokio::test]
async fn json_consumer_takes_an_unread_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();

	let read = broadcast
		.consume()
		.unwrap()
		.subscribe_track("events".into(), None)
		.await
		.unwrap();
	track
		.append_group(frame(MoqTimestamp::unscaled(0), b""))
		.unwrap()
		.finish()
		.unwrap();
	kio::clock::timeout(TIMEOUT, read.recv_group())
		.await
		.expect("timed out waiting for a group")
		.unwrap()
		.expect("expected a group");
	assert!(matches!(
		MoqJsonStreamConsumer::new(&read),
		Err(MoqError::AlreadyCommitted)
	));

	let unread = subscribe(&broadcast, "events").await;
	MoqJsonStreamConsumer::new(&unread).unwrap();
	assert!(matches!(unread.recv_group().await, Err(MoqError::Cancelled)));
	assert!(matches!(MoqJsonStreamConsumer::new(&unread), Err(MoqError::Closed)));
}

#[tokio::test]
async fn track_request_demand_survives_accept() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = tokio::spawn(async move { consumer.subscribe_track("events".into(), None).await });
	let request = dynamic.requested_track().await.unwrap().expect("the requests ended");
	let demand = request.demand().unwrap();
	assert_eq!(demand.name(), "events");
	assert!(demand.wanted());
	let track = request.accept(None).unwrap();
	assert!(matches!(request.demand(), Err(MoqError::AlreadyResponded)));
	let consumer = subscribe.await.unwrap().unwrap();
	demand.until_wanted().await.unwrap();
	consumer.cancel();
	demand.until_unwanted().await.unwrap();
	let consumer = track.consume(None).unwrap();
	demand.until_wanted().await.unwrap();
	consumer.cancel();
	demand.until_unwanted().await.unwrap();
	// Released unfinished and unwanted, the track ends, which its watcher reports as `Closed`.
	drop(track);
	broadcast.close().unwrap();
	let Err(err) = demand.until_wanted().await else {
		panic!("the watcher outlived its track");
	};
	assert!(matches!(err, MoqError::Closed), "{err:?}");
}

/// A producer handle as a test releases it.
type Released = Box<dyn std::any::Any>;

/// Where a test publishes a track: upfront under a name, or on a reader's request for it.
enum Target {
	Named(String),
	Requested(Arc<crate::producer::MoqTrackRequest>),
}

impl Target {
	/// A raw track on the target.
	fn raw(self, broadcast: &MoqBroadcastProducer) -> Arc<MoqTrackProducer> {
		match self {
			Self::Named(name) => broadcast.publish_track(name, Some(timed_info())).unwrap(),
			Self::Requested(request) => request.accept(Some(timed_info())).unwrap(),
		}
	}

	/// The media target it names.
	fn media(self) -> MoqMediaTarget {
		match self {
			Self::Named(name) => MoqMediaTarget::Named { name: Some(name) },
			Self::Requested(request) => MoqMediaTarget::Requested { request },
		}
	}
}

/// The reader's end, past any groups it still had to read: it must end with an error.
async fn ended(reader: &MoqTrackConsumer, name: &str) -> MoqError {
	loop {
		match kio::clock::timeout(TIMEOUT, reader.recv_group())
			.await
			.unwrap_or_else(|_| panic!("timed out waiting for {name} to end"))
		{
			Ok(Some(_)) => continue,
			Ok(None) => panic!("{name} ended cleanly"),
			Err(err) => return err,
		}
	}
}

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
		tokio::spawn(async move { consumer.subscribe_track(idle, None).await })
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
		tokio::spawn(async move { consumer.subscribe_track(name, None).await })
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
	let group = kio::clock::timeout(TIMEOUT, late.recv_group())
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
fn microphone(track: Option<String>) -> crate::audio::MoqAudioProducerOptions {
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
fn camera(track: Option<String>) -> crate::video::MoqVideoProducerOptions {
	crate::video::MoqVideoProducerOptions {
		input: crate::video::MoqVideoEncoderInput {
			format: crate::video::MoqVideoPixelFormat::rgba(),
			width: 320,
			height: 240,
			framerate: crate::video::MoqVideoFrameRate {
				numerator: 30,
				denominator: 1,
			},
		},
		output: crate::video::MoqVideoEncoderOutput {
			codec: crate::video::MoqVideoCodec::h264(),
			bitrate: None,
			join: None,
			backend: Some(crate::video::MoqVideoBackend::Software),
		},
		track,
		bandwidth: None,
		lower: None,
	}
}

/// Subscribe to `name` without waiting, for a track a request handler has yet to serve.
fn spawn_subscribe(broadcast: &MoqBroadcastProducer, name: &str) -> tokio::task::JoinHandle<Arc<MoqTrackConsumer>> {
	let consumer = broadcast.consume().unwrap();
	let name = name.to_string();
	tokio::spawn(async move { consumer.subscribe_track(name, None).await.unwrap() })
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

/// Wait for the next group `reader` reads, which must come.
async fn next_group(reader: &MoqTrackConsumer, name: &str) {
	let group = kio::clock::timeout(TIMEOUT, reader.recv_group())
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for {name}'s group"))
		.unwrap();
	assert!(group.is_some(), "{name} ended under a reader");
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
	video.finish().await.unwrap();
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
		let ended = kio::clock::timeout(TIMEOUT, reader.recv_group())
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
		tokio::spawn(async move { consumer.subscribe_track("camera".into(), None).await })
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

/// A datagram handler keeps its broadcast alive independently of the stream handler.
#[tokio::test]
async fn requested_datagrams_outlive_the_broadcast_handle() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let requests = broadcast.requests().unwrap();
	let datagrams = requests.datagrams().unwrap();
	let consumer = broadcast.consume().unwrap().datagrams("events".into()).unwrap();
	drop(requests);
	drop(broadcast);
	let request = datagrams.requested().await.unwrap().expect("the requests ended");
	assert_eq!(request.name().unwrap(), "events");
	assert_eq!(request.priority().unwrap(), Some(0));
	let producer = request.accept(None).unwrap();
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(0),
			payload: b"beep".to_vec(),
		})
		.unwrap();
	assert_eq!(consumer.recv().await.unwrap().unwrap().payload, b"beep");
}

#[tokio::test]
async fn track_request_demand_ends_on_rejection() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = tokio::spawn(async move { consumer.subscribe_track("events".into(), None).await });
	let request = dynamic.requested_track().await.unwrap().expect("the requests ended");
	let demand = request.demand().unwrap();
	request.reject(404).unwrap();
	assert!(subscribe.await.unwrap().is_err());
	assert!(demand.until_wanted().await.is_err());
	assert!(matches!(request.demand(), Err(MoqError::AlreadyResponded)));
}

#[tokio::test]
async fn dynamic_track_request() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	// The subscribe stays pending until the request is accepted below, so run it on a
	// concurrent task.
	let subscribe = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.subscribe_track("events".into(), None).await })
	};

	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(request.name().unwrap(), "events");

	// Accept the request as a raw track (which unblocks the subscribe), then write.
	let track = request.accept(Some(timed_info())).unwrap();
	let payload = b"hello dynamic track".to_vec();
	track
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(0),
		})
		.unwrap();

	let track_consumer = kio::clock::timeout(TIMEOUT, subscribe)
		.await
		.expect("timed out waiting for subscribe")
		.expect("subscribe task panicked")
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, track_consumer.read_frame())
		.await
		.expect("timed out waiting for dynamic track frame")
		.unwrap()
		.expect("expected a frame");

	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 0);
	track.finish().unwrap();
}

#[tokio::test]
async fn raw_untimed_frames_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("untimed".into(), None).unwrap();
	let consumer = track.consume(None).unwrap();
	assert_eq!(consumer.info().timescale, None);
	// A scale-less frame's timestamp is its group key: a track write opens the group there.
	track
		.write_frame(MoqFrame {
			payload: b"frame".to_vec(),
			timestamp: MoqTimestamp::unscaled(5),
		})
		.unwrap();
	let read = consumer.read_frame().await.unwrap().unwrap();
	assert_eq!(read.payload, b"frame");
	assert_eq!(read.timestamp, MoqTimestamp::unscaled(5));
	let mismatched = track.append_group(frame(MoqTimestamp::unscaled(5), b"group"));
	assert!(matches!(
		mismatched,
		Err(MoqError::Protocol {
			details: MoqProtocolError {
				kind: MoqProtocolKind::TimestampMismatch,
				..
			}
		})
	));
	let group = track.append_group(frame(MoqTimestamp::unscaled(6), b"group")).unwrap();
	assert_eq!(group.start(), 6);
	let reader = group.consume().unwrap();
	group.finish().unwrap();
	let frame = reader.read_frame().await.unwrap().unwrap();
	assert_eq!(frame.payload, b"group");
	assert_eq!(frame.timestamp, MoqTimestamp::unscaled(6));
	track.finish().unwrap();
}

/// `append_group` starts the group at its timestamp, in the track's timescale, and only moving
/// forward.
#[test]
fn append_group_starts_at_its_timestamp() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("timed".into(), Some(timed_info())).unwrap();
	let millis = MoqTimestamp {
		value: 2,
		scale: Some(1_000),
	};
	assert_eq!(track.append_group(frame(millis, b"")).unwrap().start(), 2_000);
	assert!(track.append_group(frame(us(2_000), b"")).is_err());
	assert!(track.append_group(frame(MoqTimestamp::unscaled(3_000), b"")).is_err());
	assert_eq!(track.append_group(frame(us(2_001), b"")).unwrap().start(), 2_001);
}

/// An explicitly timed raw track refuses unscaled timestamps.
#[test]
fn raw_timed_writes_need_a_scale() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let untimed = || MoqFrame {
		payload: b"ready".to_vec(),
		timestamp: MoqTimestamp::unscaled(0),
	};
	let refused = |err: MoqError| {
		matches!(
			err,
			MoqError::Protocol {
				details: MoqProtocolError {
					kind: MoqProtocolKind::TimestampMismatch,
					..
				}
			}
		)
	};
	assert!(refused(track.write_frame(untimed()).unwrap_err()));
	assert!(refused(track.append_group(untimed()).err().unwrap()));
	let group = track.append_group(frame(us(0), b"")).unwrap();
	assert!(refused(group.write_frame(untimed()).unwrap_err()));
}

#[tokio::test]
async fn raw_frame_timestamps() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let consumer = track.consume(None).unwrap();

	let payload = b"ready".to_vec();
	track
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(12_345),
		})
		.unwrap();

	let read = kio::clock::timeout(TIMEOUT, consumer.read_frame())
		.await
		.expect("timed out waiting for raw track frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(read.payload, payload);
	assert_eq!(micros(read.timestamp), 12_345);

	let payload = b"group frame".to_vec();
	let group = track.append_group(frame(us(23_456), &payload)).unwrap();
	let group_consumer = group.consume().unwrap();
	group.finish().unwrap();

	let frame = kio::clock::timeout(TIMEOUT, group_consumer.read_frame())
		.await
		.expect("timed out waiting for raw group frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 23_456);

	track.finish().unwrap();
}

#[tokio::test]
async fn timestamps_are_exact() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		timescale: Some(90_000),
		..timed_info()
	};
	let track = broadcast.publish_track("video".into(), Some(info)).unwrap();
	let consumer = track.consume(None).unwrap();

	// A present zero stays present, and one 90 kHz tick reads back as itself rather than
	// the 11 µs it floors to.
	for value in [0, 1] {
		let timestamp = MoqTimestamp {
			value,
			scale: Some(90_000),
		};
		track
			.write_frame(MoqFrame {
				payload: b"frame".to_vec(),
				timestamp,
			})
			.unwrap();
		let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(frame.timestamp, timestamp);
	}

	for invalid in [
		MoqTimestamp {
			value: 0,
			scale: Some(0),
		},
		MoqTimestamp {
			value: 0,
			scale: Some(1 << 62),
		},
		MoqTimestamp {
			value: 1 << 61,
			scale: Some(90_000),
		},
	] {
		let frame = MoqFrame {
			payload: b"frame".to_vec(),
			timestamp: invalid,
		};
		assert!(
			matches!(track.write_frame(frame), Err(MoqError::TimeOverflow)),
			"{invalid:?}"
		);
	}
}

#[test]
fn raw_track_supports_sparse_groups_and_known_end() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("sparse".into(), None).unwrap();
	let at = |key| frame(MoqTimestamp::unscaled(key), b"");

	let group = track.append_group(at(2)).unwrap();
	assert_eq!(group.start(), 2);
	group.finish().unwrap();

	track.finish_at(5).unwrap();
	let group = track.append_group(at(4)).unwrap();
	group.finish().unwrap();
	assert!(track.append_group(at(5)).is_err());
	track.finish().unwrap();
}

#[test]
fn raw_track_skips_are_final() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("skipped".into(), None).unwrap();
	let at = |key| frame(MoqTimestamp::unscaled(key), b"");

	let requests = track.requests().unwrap();
	requests.create_group(at(0)).unwrap().finish().unwrap();
	requests.skip_groups(0, 3).unwrap();
	// The written group keeps what it is; the rest of the range is final.
	assert!(requests.create_group(at(2)).is_err());
	requests.create_group(at(3)).unwrap().finish().unwrap();
	requests.skip_groups(4, 5).unwrap();
	assert!(track.append_group(at(4)).is_err());
	// A group skipped mid-write is final too.
	let group = track.append_group(at(5)).unwrap();
	group.skip().unwrap();
	assert!(requests.create_group(at(5)).is_err());
	assert!(matches!(group.skip(), Err(MoqError::Closed)));
	track.close();
}

/// Every item a moq-net reader of `name` from the oldest group returns until one would block,
/// as `group 3` or `gap 0..3 (error)`: the bindings pass gaps over, so a test reads them here.
/// The caller runs on a paused clock, so the wait for a blocked read costs no time.
async fn raw_items(broadcast: &MoqBroadcastProducer, name: &str) -> Vec<String> {
	let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let track = broadcast.consume_inner().unwrap().track(name).unwrap();
	let mut ordered = track.subscribe(Some(subscription)).await.unwrap().ordered();
	let mut items = Vec::new();
	loop {
		let next = kio::clock::timeout(Duration::from_millis(50), ordered.next_item()).await;
		match next {
			Ok(Ok(Some(moq_net::track::Item::Group(group)))) => items.push(format!("group {}", group.start)),
			Ok(Ok(Some(moq_net::track::Item::Gap { range, error, .. }))) => {
				items.push(format!("gap {range:?} ({error})"))
			}
			Ok(Ok(Some(_))) => items.push("unknown".into()),
			Ok(Ok(None)) => return items,
			Ok(Err(err)) => panic!("read failed: {err}"),
			Err(_) => return items,
		}
	}
}

#[tokio::test(start_paused = true)]
async fn raw_track_drops_below_its_first_group() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let at = |key| frame(MoqTimestamp::unscaled(key), b"");

	// The first append skips every group below it.
	let skipped = broadcast.publish_track("skipped".into(), None).unwrap();
	skipped.append_group(at(3)).unwrap().finish().unwrap();

	let dropped = broadcast.publish_track("dropped".into(), None).unwrap();
	let requests = dropped.requests().unwrap();
	requests.drop_groups(0, 3).unwrap();
	dropped.append_group(at(3)).unwrap().finish().unwrap();

	let skips = raw_items(&broadcast, "skipped").await;
	let drops = raw_items(&broadcast, "dropped").await;
	// Skipped groups never existed, so they leave no gap.
	assert_eq!(skips, ["group 3"]);
	let not_found = moq_net::Error::Stream(moq_net::StreamError::NotFound).to_string();
	assert_eq!(drops, [format!("gap 0..3 ({not_found})"), "group 3".into()]);

	// Unlike a skip, a drop is not final.
	assert!(skipped.requests().unwrap().create_group(at(1)).is_err());
	requests.create_group(at(1)).unwrap().finish().unwrap();

	dropped.close();
}

#[test]
fn track_requests_drops_are_not_final() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("dropped".into(), None).unwrap();
	let at = |key| frame(MoqTimestamp::unscaled(key), b"");

	let requests = track.requests().unwrap();
	requests.drop_groups(0, 3).unwrap();
	// Unlike a skip, a dropped group may still be created.
	requests.create_group(at(2)).unwrap().finish().unwrap();
	requests.cancel();
	assert!(matches!(requests.drop_groups(3, 4), Err(MoqError::Cancelled)));
}

/// Closing a finished track's handle leaves the clean end it declared, since its broadcast keeps
/// the finished track, and closes only the handle.
#[tokio::test]
async fn close_after_finish_keeps_the_end() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("closed".into(), Some(timed_info())).unwrap();
	let consumer = track.consume(None).unwrap();

	track
		.write_frame(MoqFrame {
			payload: b"last".to_vec(),
			timestamp: us(0),
		})
		.unwrap();
	track.finish().unwrap();
	track.close();
	track.close();
	assert!(matches!(track.largest(), Err(MoqError::Closed)));
	assert!(consumer.read_frame().await.unwrap().is_some());
	assert!(consumer.read_frame().await.unwrap().is_none());
}

/// A finished group was produced: aborting it only releases the handle, so its readers still
/// read it whole.
#[tokio::test]
async fn abort_after_finish_keeps_the_group() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("aborted".into(), Some(timed_info())).unwrap();
	let group = track.append_group(frame(us(0), b"late abort")).unwrap();
	let consumer = group.consume().unwrap();

	group.finish().unwrap();
	group.abort().unwrap();

	let read = consumer.read_frame().await.unwrap().expect("the finished frame");
	assert_eq!(read.payload, b"late abort");
	assert!(consumer.read_frame().await.unwrap().is_none());
}

#[tokio::test]
async fn raw_group_abort_reaches_consumer() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("aborted".into(), None).unwrap();
	let group = track.append_group(frame(MoqTimestamp::unscaled(0), b"head")).unwrap();
	let consumer = group.consume().unwrap();

	group.abort().unwrap();
	assert!(consumer.read_frame().await.is_err());
}

/// A track's frame read passes a group its publisher aborted, as it does any failed group: only
/// the track's own end ends the read.
#[tokio::test]
async fn track_read_frame_passes_an_aborted_group() {
	let (_broadcast, track, consumer) = streaming_track();

	// The read takes the open group, then waits on its first frame when the abort lands.
	let cut = open_frame(&track, 0, 1);
	let read = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.read_frame().await }).await
	};
	wait_group_acquired(cut.group().demand()).await;
	cut.abort();
	let next = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"next".as_slice(),
		))
		.unwrap();
	next.finish().unwrap();
	let frame = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("the read never ended")
		.unwrap()
		.unwrap()
		.expect("the group after the abort");
	assert_eq!(frame.payload, b"next");

	drop(track);
	assert!(
		matches!(consumer.read_frame().await, Err(MoqError::Dropped)),
		"releasing the track ends the read"
	);
}

#[tokio::test]
async fn dynamic_track_request_can_abort() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	// The subscribe stays pending until the request is resolved; aborting an
	// unaccepted request rejects it, so the subscribe fails instead of succeeding.
	let subscribe = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.subscribe_track("unknown".into(), None).await })
	};

	let track = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");

	track.reject(404).unwrap();
	assert!(matches!(track.name(), Err(MoqError::AlreadyResponded)));

	let result = kio::clock::timeout(TIMEOUT, subscribe)
		.await
		.expect("timed out waiting for subscribe")
		.expect("subscribe task panicked");
	assert!(result.is_err(), "subscribe to a rejected track should fail");
}

#[tokio::test]
async fn fetches_cached_group_without_subscribing() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let group = track.append_group(frame(us(0), b"first")).unwrap();
	group.write_frame(frame(us(20_000), b"second")).unwrap();
	group.finish().unwrap();

	let consumer = broadcast.consume().unwrap();
	let fetched = consumer
		.fetch_group("events".into(), 0, Some(MoqFetchGroupOptions { priority: 7 }))
		.await
		.unwrap();

	assert_eq!(fetched.start(), 0);
	let frame = fetched.read_frame().await.unwrap().expect("expected first frame");
	assert_eq!(frame.payload, b"first".to_vec());
	assert_eq!(micros(frame.timestamp), 0);
	let frame = fetched.read_frame().await.unwrap().expect("expected second frame");
	assert_eq!(frame.payload, b"second".to_vec());
	assert_eq!(micros(frame.timestamp), 20_000);
	assert!(fetched.read_frame().await.unwrap().is_none());
}

#[tokio::test]
async fn fetches_cached_media_group_and_decodes_container() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast.create_track("media", timed()).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());
	let mut media = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);

	media
		.write(
			moq_mux::container::Frame::new(
				moq_net::Timestamp::from_micros(1_000_000).unwrap(),
				bytes::Bytes::from_static(b"keyframe"),
			)
			.with_keyframe(true),
		)
		.unwrap();
	media
		.write(moq_mux::container::Frame::new(
			moq_net::Timestamp::from_micros(1_020_000).unwrap(),
			bytes::Bytes::from_static(b"delta"),
		))
		.unwrap();
	let _finished = media.finish().unwrap();

	let fetched = MoqMediaGroupConsumer::fetch(
		&consumer,
		MoqMediaGroupConfig {
			rendition: rendition("media", crate::media::MoqContainer::Legacy),
			// The group starts at its first frame, a second in, in the track's milliseconds.
			start: 1000,
			options: Some(MoqFetchGroupOptions { priority: 7 }),
		},
	)
	.await
	.unwrap();

	assert_eq!(fetched.start(), 1000);
	let frame = fetched.next().await.unwrap().expect("expected keyframe");
	assert_eq!(frame.payload, b"keyframe");
	assert_eq!(micros(frame.timestamp), 1_000_000);
	assert!(frame.keyframe);
	let frame = fetched.next().await.unwrap().expect("expected delta frame");
	assert_eq!(frame.payload, b"delta");
	assert_eq!(micros(frame.timestamp), 1_020_000);
	assert!(!frame.keyframe);
	assert!(fetched.next().await.unwrap().is_none());
}

#[tokio::test]
async fn fetch_media_group_rejects_invalid_container_before_fetching() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let _track = broadcast.create_track("media", timed()).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());

	let result = MoqMediaGroupConsumer::fetch(
		&consumer,
		MoqMediaGroupConfig {
			rendition: rendition("media", crate::media::MoqContainer::Cmaf { init: Vec::new() }),
			start: 0,
			options: None,
		},
	)
	.await;

	assert!(matches!(result, Err(MoqError::Codec { .. })));
}

#[tokio::test]
async fn fetch_media_group_decodes_multiple_cmaf_samples() {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
	let init = muxer.init().unwrap().expect("VP8 init should be available");
	let catalog_container = hang::catalog::Container::Cmaf { init: init.clone() };
	let container = moq_mux::catalog::hang::Wire::new(&catalog_container, moq_mux::container::Kind::Video).unwrap();

	let broadcast = moq_net::broadcast::Info::new().produce();
	// A CMAF track counts in its init's ticks. The group outlives its end, which a finished
	// track's last group otherwise ages from.
	let info = moq_net::track::Info::default()
		.with_timescale(muxer.timescale())
		.with_max_age(None);
	let track = broadcast.create_track("video", info).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());
	// Buffer both samples into one moof+mdat, which is what this decodes.
	let mut media = moq_mux::container::Producer::new(track, container).with_buffer(Duration::from_secs(1));
	for (timestamp_us, payload, keyframe) in [
		(2_000_000, bytes::Bytes::from_static(b"keyframe"), true),
		(2_020_000, bytes::Bytes::from_static(b"delta"), false),
	] {
		media
			.write(
				moq_mux::container::Frame::new(moq_net::Timestamp::from_micros(timestamp_us).unwrap(), payload)
					.with_keyframe(keyframe)
					.with_duration(Some(moq_net::Timestamp::from_micros(20_000).unwrap())),
			)
			.unwrap();
	}
	let _finished = media.finish().unwrap();
	let fetched = kio::clock::timeout(
		TIMEOUT,
		MoqMediaGroupConsumer::fetch(
			&consumer,
			MoqMediaGroupConfig {
				rendition: rendition("video", crate::media::MoqContainer::Cmaf { init: init.to_vec() }),
				// The group starts at its first sample, in the init's ticks.
				start: moq_net::Timestamp::from_micros(2_000_000)
					.unwrap()
					.convert(muxer.timescale())
					.unwrap()
					.value(),
				options: None,
			},
		),
	)
	.await
	.expect("timed out fetching CMAF group")
	.unwrap();

	let first = kio::clock::timeout(TIMEOUT, fetched.next())
		.await
		.expect("timed out reading first CMAF sample")
		.unwrap()
		.expect("expected first sample");
	assert_eq!(first.payload, b"keyframe");
	assert_eq!(micros(first.timestamp), 2_000_000);
	assert!(first.keyframe);
	let second = kio::clock::timeout(TIMEOUT, fetched.next())
		.await
		.expect("timed out reading second CMAF sample")
		.unwrap()
		.expect("expected second sample");
	assert_eq!(second.payload, b"delta");
	assert_eq!(micros(second.timestamp), 2_020_000);
	assert!(!second.keyframe);
	assert!(
		kio::clock::timeout(TIMEOUT, fetched.next())
			.await
			.expect("timed out finishing CMAF group")
			.unwrap()
			.is_none()
	);
}

/// Write one legacy-container frame whose transport timestamp disagrees with its media time,
/// the way a receiver that stamps arrival time would see it.
/// `payload` presented at `media_us`, in the hang `legacy` container.
fn legacy(media_us: u64, payload: &'static [u8]) -> bytes::Bytes {
	let mut encoded = bytes::BytesMut::new();
	hang::container::Frame {
		timestamp: moq_net::Timestamp::from_micros(media_us).unwrap(),
		payload: bytes::Bytes::from_static(payload),
	}
	.encode(&mut encoded)
	.unwrap();
	encoded.freeze()
}

/// A group of `track` starting at `transport_us`, whose first frame is [`legacy`].
fn open_legacy(
	track: &moq_net::track::Producer,
	transport_us: u64,
	media_us: u64,
	payload: &'static [u8],
) -> moq_net::group::Producer {
	let at = moq_net::Timestamp::from_micros(transport_us).unwrap();
	track.append_group(Frame::new(at, legacy(media_us, payload))).unwrap()
}

fn write_legacy(group: &mut moq_net::group::Producer, transport_us: u64, media_us: u64, payload: &'static [u8]) {
	group
		.write_frame(Frame::new(
			moq_net::Timestamp::from_micros(transport_us).unwrap(),
			legacy(media_us, payload),
		))
		.unwrap();
}

/// A broadcast with one legacy-container track, and a raw consumer subscribed to it.
async fn legacy_track() -> (
	moq_net::broadcast::Producer,
	moq_net::track::Producer,
	Arc<MoqTrackConsumer>,
) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast.create_track("audio", hang::container::track_info(0)).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume())
		.subscribe_track("audio".into(), None)
		.await
		.unwrap();
	(broadcast, track, consumer)
}

async fn recv_raw_group(track: &MoqTrackConsumer) -> Arc<MoqGroupConsumer> {
	kio::clock::timeout(TIMEOUT, track.recv_group())
		.await
		.expect("timed out waiting for a group")
		.unwrap()
		.expect("expected a group")
}

async fn recv_media_group(track: &MoqTrackConsumer) -> Arc<MoqMediaGroupConsumer> {
	let group = recv_raw_group(track).await;
	MoqMediaGroupConsumer::new(&group, audio_rendition(MoqContainer::Legacy)).unwrap()
}

async fn next_media(group: &MoqMediaGroupConsumer) -> Result<Option<MoqMediaFrame>, MoqError> {
	kio::clock::timeout(TIMEOUT, group.next())
		.await
		.expect("timed out reading a media frame")
}

/// Raw groups received in arrival order decode as their frames land: a stalled group is
/// neither skipped nor blocks a newer one, and each timestamp is the container's media time,
/// not the transport's.
#[tokio::test]
async fn media_group_decodes_arrival_order_groups() {
	let (_broadcast, track, consumer) = legacy_track().await;

	let mut first = open_legacy(&track, 1, 1_000_000, b"a");
	let first_media = recv_media_group(&consumer).await;
	assert_eq!(first_media.start(), 1);
	let frame = next_media(&first_media).await.unwrap().expect("expected a frame");
	assert_eq!(frame.payload, b"a");
	assert_eq!(micros(frame.timestamp), 1_000_000);
	assert!(frame.keyframe);

	// A newer group lands while the first is stalled mid-way.
	let second = open_legacy(&track, 3, 1_040_000, b"c");
	let second_media = recv_media_group(&consumer).await;
	assert_eq!(second_media.start(), 3);
	let frame = next_media(&second_media).await.unwrap().expect("expected a frame");
	assert_eq!(frame.payload, b"c");
	assert_eq!(micros(frame.timestamp), 1_040_000);

	// The stalled group resumes and is still delivered.
	write_legacy(&mut first, 2, 1_020_000, b"b");
	let frame = next_media(&first_media)
		.await
		.unwrap()
		.expect("expected the stalled group's frame");
	assert_eq!(frame.payload, b"b");
	assert_eq!(micros(frame.timestamp), 1_020_000);
	assert!(!frame.keyframe);

	first.finish().unwrap();
	second.finish().unwrap();
	assert!(next_media(&first_media).await.unwrap().is_none());
	assert!(next_media(&second_media).await.unwrap().is_none());
}

/// Decoding takes over the raw group, and refuses one that already read a frame, since the
/// decoder would start mid-group. A refusal leaves the raw handle readable.
#[tokio::test]
async fn media_group_takes_over_an_unread_group() {
	let (_broadcast, track, consumer) = legacy_track().await;
	let mut group = open_legacy(&track, 1, 1_000_000, b"a");
	write_legacy(&mut group, 2, 1_020_000, b"b");
	group.finish().unwrap();

	let raw = recv_raw_group(&consumer).await;
	assert!(raw.read_frame().await.unwrap().is_some());
	assert!(matches!(
		MoqMediaGroupConsumer::new(&raw, audio_rendition(MoqContainer::Legacy)),
		Err(MoqError::AlreadyCommitted)
	));
	assert!(
		raw.read_frame().await.unwrap().is_some(),
		"the refusal kept the raw handle"
	);

	let _group = open_legacy(&track, 3, 1_040_000, b"c");
	let raw = recv_raw_group(&consumer).await;
	let media = MoqMediaGroupConsumer::new(&raw, audio_rendition(MoqContainer::Legacy)).unwrap();
	assert!(matches!(raw.read_frame().await, Err(MoqError::Cancelled)));
	assert_eq!(
		next_media(&media).await.unwrap().expect("expected a frame").payload,
		b"c"
	);
}

/// A container that can't be configured fails before taking the group, and a frame the
/// container can't decode fails the read rather than being passed through.
#[tokio::test]
async fn media_group_fails_loudly_on_bad_containers() {
	let (_broadcast, track, consumer) = legacy_track().await;
	// A truncated varint timestamp: the 2-byte form with only its first byte.
	let _group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_micros(1).unwrap(),
			bytes::Bytes::from_static(&[0x40]),
		))
		.unwrap();

	let raw = recv_raw_group(&consumer).await;
	assert!(matches!(
		MoqMediaGroupConsumer::new(&raw, audio_rendition(MoqContainer::Cmaf { init: Vec::new() })),
		Err(MoqError::Codec { .. })
	));
	let media = MoqMediaGroupConsumer::new(&raw, audio_rendition(MoqContainer::Legacy)).unwrap();
	assert!(next_media(&media).await.is_err());
}

/// A group decodes with its rendition's media role, whether wrapped or fetched, so a CTS video
/// group's offset-only endpoint object ends the group rather than reading as an empty frame.
#[tokio::test]
async fn media_group_decodes_endpoints_by_role() {
	let (broadcast, track, consumer) = legacy_track().await;
	// A zero CTS before the payload, then an endpoint object carrying only its CTS.
	let mut group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_micros(0).unwrap(),
			bytes::Bytes::from_static(&[0x00, b'a']),
		))
		.unwrap();
	group
		.write_frame(Frame::new(
			moq_net::Timestamp::from_micros(20_000).unwrap(),
			bytes::Bytes::from_static(&[0x00]),
		))
		.unwrap();
	group.finish().unwrap();

	// A video rendition of the track `legacy_track` names `audio`.
	let video = rendition("audio", MoqContainer::Cts);
	let raw = recv_raw_group(&consumer).await;
	let wrapped = MoqMediaGroupConsumer::new(&raw, video.clone()).unwrap();
	let fetched = MoqMediaGroupConsumer::fetch(
		&MoqBroadcastConsumer::new(broadcast.consume()),
		MoqMediaGroupConfig {
			rendition: video,
			start: 0,
			options: None,
		},
	)
	.await
	.unwrap();
	for media in [wrapped, fetched] {
		let frame = next_media(&media).await.unwrap().expect("expected a frame");
		assert_eq!(frame.payload, b"a");
		assert!(
			next_media(&media).await.unwrap().is_none(),
			"the endpoint is not a frame"
		);
	}
}

#[tokio::test]
async fn dynamic_track_serves_fetch_miss_and_priority() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move {
		consumer
			.fetch_group("events".into(), 5, Some(MoqFetchGroupOptions { priority: 11 }))
			.await
	});

	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(request.start(), MoqPosition { group: 5, frame: 0 });
	assert_eq!(request.end(), 6);
	assert_eq!(request.priority().unwrap(), 11);
	assert_eq!(request.wanted(), Some(5));

	let group = request.accept(5).unwrap();
	group
		.write_frame(MoqFrame {
			payload: b"fetched".to_vec(),
			timestamp: us(5),
		})
		.unwrap();
	group.finish().unwrap();

	let fetched = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("timed out waiting for fetch")
		.expect("fetch task panicked")
		.unwrap();
	assert_eq!(fetched.start(), 5);
	let frame = fetched.read_frame().await.unwrap().expect("expected fetched frame");
	assert_eq!(frame.payload, b"fetched".to_vec());
	assert_eq!(micros(frame.timestamp), 5);
}

/// A handler answers a reader's time start that no cached group places with the group below
/// the time, from anywhere down to the fill's floor, as an index would.
#[tokio::test]
async fn a_fill_answers_a_time_start_from_its_floor() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	let dynamic = track.requests().unwrap();
	dynamic
		.create_group(frame(us(10_000), b"live"))
		.unwrap()
		.finish()
		.unwrap();
	let reader = track
		.consume(Some(MoqSubscription {
			delay: MoqDelay {
				min: Some(Duration::ZERO),
				max: Some(Duration::from_secs(10)),
			},
			ranges: Some(vec![MoqRange {
				start: Some(MoqTimestamp::unscaled(7_000)),
				order: Some(MoqOrder::Ascending),
				..Default::default()
			}]),
		}))
		.unwrap();
	let first = tokio::spawn(async move { reader.next_group().await.map(|group| group.map(|group| group.start())) });

	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for the time start's fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(
		(fill.start(), fill.floor(), fill.end()),
		(MoqPosition { group: 7_000, frame: 0 }, 0, 7_001)
	);
	let group = fill.accept(4_000).unwrap();
	assert!(
		fill.is_wanted(7_000) && !fill.is_wanted(4_000),
		"readers still want the start's key while its answer fills"
	);
	group.write_frame(frame(us(4_000), b"history")).unwrap();
	group.finish().unwrap();
	assert_eq!(fill.wanted(), None, "the group below answers the start");

	let first = kio::clock::timeout(TIMEOUT, first)
		.await
		.expect("timed out waiting for the reader")
		.unwrap()
		.unwrap();
	assert_eq!(first, Some(4_000));
}

#[tokio::test]
async fn fill_goes_unwanted_when_the_fetcher_leaves() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("events".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.wanted_changed().await.unwrap(), Some(5));
	assert!(fill.is_wanted(5));
	assert!(!fill.is_wanted(6), "outside the fill");

	fetch.abort();
	let wanted = kio::clock::timeout(TIMEOUT, fill.wanted_changed())
		.await
		.expect("timed out waiting for the abandoned fetch to become unwanted")
		.unwrap();
	assert_eq!(wanted, None);
	assert_eq!(fill.wanted(), None);
	kio::clock::timeout(TIMEOUT, fill.unwanted(5))
		.await
		.expect("an unwanted fill wants none of its groups")
		.unwrap();
	assert!(!fill.is_wanted(5));
}

/// Cancelling a fill releases it at once: its waits end, and the fetcher hears the group dropped.
#[tokio::test]
async fn cancelling_a_fill_releases_it() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("events".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.wanted_changed().await.unwrap(), Some(5));
	let parked = {
		let fill = fill.clone();
		tokio::spawn(async move { fill.unwanted(5).await })
	};
	tokio::task::yield_now().await;

	fill.cancel();
	assert!(matches!(parked.await.unwrap(), Err(MoqError::Cancelled)));
	assert!(matches!(fill.wanted_changed().await, Err(MoqError::Cancelled)));
	assert!(matches!(fill.accept(5), Err(MoqError::Cancelled)));
	assert!(matches!(fill.priority(), Err(MoqError::Cancelled)));
	assert_eq!((fill.wanted(), fill.is_wanted(5), fill.end()), (None, false, 6));
	let fetched = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("the released fill should answer the fetch")
		.unwrap();
	assert!(fetched.is_err(), "a dropped group is not served");
}

/// Cancelling a demand watcher ends its parked and later waits.
#[tokio::test]
async fn cancelling_a_demand_ends_its_waits() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let demand = track.demand().unwrap();
	assert!(!demand.wanted_changed().await.unwrap());
	let parked = {
		let demand = demand.clone();
		tokio::spawn(async move { demand.wanted_changed().await })
	};
	tokio::task::yield_now().await;

	demand.cancel();
	assert!(matches!(parked.await.unwrap(), Err(MoqError::Cancelled)));
	assert!(matches!(demand.refresh().await, Err(MoqError::Cancelled)));
	assert_eq!(demand.name(), "events");
}

/// A foreign cancel only stops polling `wanted_changed`; uniffi drops it later, at
/// `rust_future_free`. Until then the cancelled call must not consume the change the next
/// call is waiting for.
#[tokio::test]
async fn fill_wanted_changed_cancelled_before_free_leaves_the_change() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("events".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.wanted_changed().await.unwrap(), Some(5));

	// Poll once, then stop without dropping, which is all `rust_future_cancel` does.
	let mut cancelled = Box::pin(fill.wanted_changed());
	let first = std::future::poll_fn(|cx| std::task::Poll::Ready(cancelled.as_mut().poll(cx))).await;
	assert!(first.is_pending());

	fetch.abort();
	// Give anything still driving the cancelled call the chance to take the change.
	ffi_caught_up().await;

	let next = fill.wanted_changed();
	drop(cancelled);
	let wanted = kio::clock::timeout(TIMEOUT, next)
		.await
		.expect("the cancelled call took the change")
		.unwrap();
	assert_eq!(wanted, None);
}

#[tokio::test]
async fn dynamic_track_rejects_fetch_miss() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("events".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	fill.drop_groups(5, 6);
	assert_eq!(fill.wanted(), None, "the dropped group is answered");

	let result = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("timed out waiting for rejected fetch")
		.expect("fetch task panicked");
	assert!(matches!(result, Err(MoqError::NotFound)), "got {:?}", result.err());
	assert!(fill.accept(5).is_err(), "a dropped group is answered already");
}

#[tokio::test]
async fn fetch_miss_without_dynamic_is_not_found() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let _track = broadcast.publish_track("events".into(), None).unwrap();
	let consumer = broadcast.consume().unwrap();

	let result = consumer.fetch_group("events".into(), 5, None).await;
	assert!(matches!(result, Err(MoqError::NotFound)));
}

#[tokio::test]
async fn fetch_unknown_track_is_not_found() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();

	let result = consumer.fetch_group("missing".into(), 0, None).await;
	assert!(matches!(result, Err(MoqError::NotFound)));
}

#[tokio::test]
async fn requested_track_dynamic_survives_accept() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let broadcast_dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("archive".into(), 9, None).await });
	let request = kio::clock::timeout(TIMEOUT, broadcast_dynamic.requested_track())
		.await
		.expect("timed out waiting for track request")
		.unwrap()
		.expect("the requests ended");
	let track_dynamic = request.requests().unwrap();
	let _track = request.accept(Some(timed_info())).unwrap();

	let fill = kio::clock::timeout(TIMEOUT, track_dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.start().group, 9);
	let group = fill.accept(9).unwrap();
	group
		.write_frame(MoqFrame {
			payload: b"archive".to_vec(),
			timestamp: us(9),
		})
		.unwrap();
	group.finish().unwrap();

	let fetched = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("timed out waiting for fetch")
		.expect("fetch task panicked")
		.unwrap();
	let frame = fetched.read_frame().await.unwrap().expect("expected archive frame");
	assert_eq!(frame.payload, b"archive".to_vec());
	assert_eq!(micros(frame.timestamp), 9);
}

#[tokio::test]
async fn video_publish_named_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();

	let init = || video_init(MoqVideoFormat::h264(), h264_init());
	let hd = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("hd".into()),
		},
		init(),
	)
	.unwrap();
	assert_eq!(hd.demand().unwrap().name(), "hd");
	let sd = MoqMediaTrackStreamProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("sd".into()),
		},
		init(),
	)
	.unwrap();
	assert_eq!(sd.demand().unwrap().name(), "sd");
	sd.finish().unwrap();
	assert!(matches!(sd.demand(), Err(MoqError::Closed)));
	drop(sd);

	// A name is the caller's contract, so a duplicate fails rather than being made unique.
	assert!(matches!(
		MoqMediaTrackProducer::video(
			&broadcast,
			MoqMediaTarget::Named {
				name: Some("hd".into())
			},
			init()
		),
		Err(MoqError::Codec { .. })
	));

	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");
	assert!(catalog.video.contains_key("hd"), "catalog: {:?}", catalog.video.keys());
}

/// A pre-encoded rung above a lower rendition sits one priority below it, so an allocator
/// funds the lower one first, and disables in the catalog without leaving it.
#[tokio::test]
async fn video_rung_sits_below_its_lower_and_disables() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();

	let named = |name: &str| MoqMediaTarget::Named {
		name: Some(name.into()),
	};
	let low = MoqMediaTrackProducer::video(
		&broadcast,
		named("low"),
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let high = MoqMediaTrackProducer::video(
		&broadcast,
		named("high"),
		MoqVideoInit {
			lower: Some(MoqMediaProducer::Track { producer: low.clone() }),
			..video_init(MoqVideoFormat::h264(), h264_init())
		},
	)
	.unwrap();

	let priority = |name: &str| {
		let consumer = consumer.clone();
		let name = name.to_string();
		async move { consumer.subscribe_track(name, None).await.unwrap().info().priority }
	};
	assert_eq!(priority("low").await, hang::catalog::PRIORITY.video);
	assert_eq!(priority("high").await, hang::catalog::PRIORITY.video - 1);

	high.set_enabled(false).unwrap();
	let disabled = loop {
		let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
			.await
			.expect("timed out waiting for catalog")
			.unwrap()
			.expect("expected a catalog");
		if catalog.video.get("high").is_some_and(|high| !high.enabled) {
			break catalog;
		}
	};
	assert!(disabled.video["low"].enabled);
}

/// A byte-stream rung above another sits one priority below it, so a grant short of both funds
/// the lower one first. Disabled, it drops what is written to it, and enabled again it resumes at
/// the next keyframe in the stream.
#[tokio::test]
async fn stream_rung_is_funded_after_its_lower_and_resumes_at_a_keyframe() {
	let _runtime = crate::ffi::enter();
	let clock = crate::ffi::test_clock().unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	let bandwidth = crate::bandwidth::MoqAllocator::new(moq_net::bandwidth::Allocator::new(estimate.consume()));
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();

	let named = |name: &str| MoqMediaTarget::Named {
		name: Some(name.into()),
	};
	let low = MoqMediaTrackStreamProducer::video(
		&broadcast,
		named("low"),
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let high = MoqMediaTrackStreamProducer::video(
		&broadcast,
		named("high"),
		MoqVideoInit {
			lower: Some(MoqMediaProducer::Stream { producer: low.clone() }),
			..video_init(MoqVideoFormat::h264(), h264_init())
		},
	)
	.unwrap();

	let low_track = consumer.subscribe_track("low".into(), None).await.unwrap();
	let high_track = consumer.subscribe_track("high".into(), None).await.unwrap();
	assert_eq!(low_track.info().priority, hang::catalog::PRIORITY.video);
	assert_eq!(high_track.info().priority, hang::catalog::PRIORITY.video - 1);

	// The higher rung asks for more, but strict priority fills the lower one first.
	let low_reservation = bandwidth.reserve(&low.demand().unwrap(), 2_000_000);
	let high_reservation = bandwidth.reserve(&high.demand().unwrap(), 4_000_000);
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	assert_eq!(low_reservation.rate(), Some(2_000_000));
	assert_eq!(high_reservation.rate(), Some(1_000_000));

	// Each keyframe ends in its own slice bytes, to tell which one went out.
	let keyframe = |last: u8| {
		let mut bytes = h264_init();
		bytes.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, last]);
		bytes
	};
	let delta = [0, 0, 0, 1, 0x41, 0x9a, 0x21, 0x22];
	// The splitter emits an access unit once the next one starts, hence the trailing deltas.
	let write = |bytes: &[&[u8]]| {
		for bytes in bytes {
			clock.advance(Duration::from_millis(33)).unwrap();
			high.write(bytes.to_vec()).unwrap();
		}
	};
	let next_frame = async || {
		loop {
			let frame = kio::clock::timeout(TIMEOUT, high_track.read_frame())
				.await
				.expect("timed out waiting for a frame")
				.unwrap()
				.expect("the track ended");
			// The discontinuity marker is empty.
			if !frame.payload.is_empty() {
				return frame.payload;
			}
		}
	};
	let high_enabled = async |enabled: bool| loop {
		let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
			.await
			.expect("timed out waiting for catalog")
			.unwrap()
			.expect("expected a catalog");
		if catalog.video.get("high").is_some_and(|high| high.enabled == enabled) {
			assert!(catalog.video["low"].enabled);
			break;
		}
	};

	write(&[&keyframe(0x21), &delta, &delta]);
	assert!(next_frame().await.ends_with(&[0x21]));

	high.set_enabled(false).unwrap();
	high_enabled(false).await;
	// The stream keeps flowing, but none of it goes out, the keyframe included.
	write(&[&delta, &keyframe(0x23), &delta, &delta]);

	high.set_enabled(true).unwrap();
	write(&[&delta, &keyframe(0x24), &delta, &delta]);
	high_enabled(true).await;
	// What went out before the disable is read first, then the track resumes.
	loop {
		let frame = next_frame().await;
		assert!(!frame.ends_with(&[0x23]), "the disabled rung's keyframe went out");
		if frame.ends_with(&[0x24]) {
			break;
		}
	}
}

/// A keyframe whose SPS names another level is a new decoder identity, so the track producer moves
/// to a new track, and its demand follows rather than watching the one that ended.
#[tokio::test]
async fn video_track_demand_follows_a_new_level() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let hd = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("hd".into()),
		},
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let keyframe = |level: u8| {
		let mut bytes = h264_init();
		// The SPS's level_idc, after its NAL header, profile, and constraint bytes.
		bytes[7] = level;
		bytes.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
		bytes
	};
	hd.write_frame(MoqFrame {
		payload: keyframe(0x1f),
		timestamp: us(0),
	})
	.unwrap();
	assert_eq!(hd.demand().unwrap().name(), "hd");
	hd.write_frame(MoqFrame {
		payload: keyframe(0x28),
		timestamp: us(40_000),
	})
	.unwrap();
	assert_eq!(hd.demand().unwrap().name(), "hd/1");
	hd.finish().unwrap();
}

/// The raw-stream producer frames Annex-B written in arbitrary chunks, and
/// `finish` publishes the last access unit even with no start code after it.
#[tokio::test]
async fn track_stream_producer_publishes_its_last_access_unit() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let stream = MoqMediaTrackStreamProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("video".into()),
		},
		video_init(MoqVideoFormat::h264(), Vec::new()),
	)
	.unwrap();
	let track = consumer.subscribe_track("video".into(), None).await.unwrap();

	let idr = [0x65, 0x88, 0x84, 0x21];
	let mut bytes = h264_init();
	bytes.extend_from_slice(&[0, 0, 0, 1]);
	bytes.extend_from_slice(&idr);
	for chunk in bytes.chunks(5) {
		stream.write(chunk.to_vec()).unwrap();
	}
	stream.finish().unwrap();

	let frame = kio::clock::timeout(TIMEOUT, track.read_frame())
		.await
		.expect("timed out waiting for the access unit")
		.unwrap()
		.expect("finish dropped the last access unit");
	assert!(frame.payload.ends_with(&idr), "{:02x?}", frame.payload);
}

#[tokio::test]
async fn requested_track_keeps_its_name() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = tokio::spawn(async move {
		MoqMediaTrackConsumer::subscribe(
			&consumer,
			MoqMediaTrackConfig {
				rendition: rendition("requested", crate::media::MoqContainer::Legacy),
				subscription: None,
			},
		)
		.await
	});

	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");

	let media = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Requested {
			request: request.clone(),
		},
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	assert_eq!(media.demand().unwrap().name(), "requested");
	subscribe.abort();
}

/// An answered request refuses a second answer as such, and one whose answer failed after taking
/// it reports that failure rather than looking answered.
#[tokio::test]
async fn a_track_request_reports_its_answer() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = |name: &'static str| {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.subscribe_track(name.into(), None).await })
	};
	let _first = subscribe("first");
	let first = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.unwrap()
		.unwrap()
		.expect("the requests ended");
	first.accept(None).unwrap();
	let rejected = first.reject(0);

	let _second = subscribe("second");
	let second = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.unwrap()
		.unwrap()
		.expect("the requests ended");
	let failed = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Requested {
			request: second.clone(),
		},
		audio_init(MoqAudioFormat::opus(), vec![1, 2, 3]),
	);
	let failed = failed.map(|_| ());
	assert!(matches!(failed, Err(MoqError::Codec { .. })), "{failed:?}");
	let later = second.reject(0);
	assert!(matches!(rejected, Err(MoqError::AlreadyResponded)), "{rejected:?}");
	// The saved failure is the import's own error, reason included.
	assert_eq!(format!("{later:?}"), format!("{failed:?}"));
}

#[tokio::test]
async fn dynamic_track_request_can_publish_media() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();

	// Importing onto the request accepts it (at the media timescale), which is what
	// unblocks the media subscribe, so it runs on a concurrent task until then.
	let subscribe = {
		let consumer = consumer.clone();
		tokio::spawn(async move {
			MoqMediaTrackConsumer::subscribe(
				&consumer,
				MoqMediaTrackConfig {
					rendition: rendition("requested-audio", crate::media::MoqContainer::Legacy),
					subscription: None,
				},
			)
			.await
		})
	};

	let track = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(track.name().unwrap(), "requested-audio");

	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Requested { request: track.clone() },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	assert_eq!(media.demand().unwrap().name(), "requested-audio");
	assert!(matches!(track.name(), Err(MoqError::AlreadyResponded)));

	let media_consumer = kio::clock::timeout(TIMEOUT, subscribe)
		.await
		.expect("timed out waiting for subscribe")
		.expect("subscribe task panicked")
		.unwrap();

	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");
	let audio = catalog
		.audio
		.get("requested-audio")
		.expect("requested track should be in catalog");
	assert_eq!(audio.codec, "opus");
	assert_eq!(audio.sample_rate, 48000);
	assert_eq!(audio.channel_count, 2);

	let payload = b"dynamic opus frame".to_vec();
	media
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(20_000),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
		.await
		.expect("timed out waiting for media frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 20_000);

	media.discontinuity().unwrap();
	media.finish().unwrap();
	assert!(matches!(media.discontinuity(), Err(MoqError::Closed)));
}

#[tokio::test]
async fn media_track_activity_and_name() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let init = opus_head();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();
	let track_name = media.demand().unwrap().name();
	assert_eq!(track_name, "0.opus");

	let broadcast_consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");
	assert!(catalog.audio.contains_key(&track_name));

	let track_consumer = broadcast_consumer.subscribe_track(track_name, None).await.unwrap();
	kio::clock::timeout(TIMEOUT, media.demand().unwrap().until_wanted())
		.await
		.expect("timed out waiting for media track to become used")
		.unwrap();

	drop(track_consumer);
	kio::clock::timeout(TIMEOUT, media.demand().unwrap().until_unwanted())
		.await
		.expect("timed out waiting for media track to become unused")
		.unwrap();
}

#[tokio::test]
async fn publish_media_aac_populates_description() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = moq_mux::codec::aac::Config::new(2, 44_100, 2);
	let init = config.encode().unwrap();
	let _media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::aac(), init.to_vec()),
	)
	.unwrap();

	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");

	assert_eq!(catalog.audio.len(), 1);
	let audio = catalog.audio.values().next().unwrap();
	assert_eq!(audio.codec, "mp4a.40.2");
	assert_eq!(audio.sample_rate, config.sample_rate);
	assert_eq!(audio.channel_count, config.channel_count);
	assert_eq!(audio.description.as_deref(), Some(init.as_ref()));
}

/// Audio resolves its rendition from the init bytes, so bad ones fail here rather than surfacing
/// as a decode error on the first frame. (An unrecognized *format* can no longer be expressed: it
/// is an enum, and moq-mux owns the string boundary where that check still means something.)
#[test]
fn audio_rejects_bad_init_bytes() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let err = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), vec![]),
	)
	.err()
	.expect("an OpusHead-less opus track should fail");
	assert!(
		matches!(err, crate::error::MoqError::Codec { .. }),
		"expected Codec error, got {err}"
	);
}

/// A hidden route does not exist for anyone: nothing crosses the announce cursor and
/// nothing resolves until `announce`, locally exactly as for a peer. `follow` waits for
/// the announcement.
#[tokio::test]
async fn a_hidden_route_is_invisible_until_announced() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin.route("live".into(), hidden()).unwrap();

	let unroutable = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("an unroutable request answers at once");
	assert!(unroutable.is_err(), "an unannounced broadcast is unroutable");

	// Creating a route updates every cursor at once, so a first poll sees anything it advertised.
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let mut pending = std::pin::pin!(announced.next());
	let waiting = consumer.follow("live".into(), None).unwrap();
	let mut waited = std::pin::pin!(waiting.available());
	let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
	assert!(
		pending.as_mut().poll(&mut cx).is_pending(),
		"a hidden route must not advertise the path"
	);
	assert!(
		waited.as_mut().poll(&mut cx).is_pending(),
		"an unannounced broadcast must not resolve"
	);

	route.announce().unwrap();
	kio::clock::timeout(TIMEOUT, waited)
		.await
		.expect("timed out waiting for the announced broadcast")
		.expect("the announced broadcast resolves");
	let update = kio::clock::timeout(TIMEOUT, pending)
		.await
		.expect("timed out waiting for announce")
		.expect("announce reaches the cursor")
		.expect("the cursor is still open");
	assert!(
		matches!(&update, MoqAnnounceEvent::Present { announce } if announce.prefix == "live"),
		"{update:?}"
	);
	route.broadcast().close().unwrap();
}

/// Waiting for an exact path must hand the broadcast back named by that path, the base a
/// catalog's relative `broadcast` references resolve against. Implementing the wait by
/// rooting the cursor *at* the path would name it "", making the broadcast its own root, so
/// a legal `../sibling` reference would read as escaping for every binding built on this.
#[tokio::test]
async fn follow_keeps_the_requested_path() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let broadcast = create_announced(&origin, "a/pub");

	let announced = consumer.follow("a/pub".into(), None).unwrap();
	let waited = kio::clock::timeout(TIMEOUT, announced.available())
		.await
		.expect("timed out waiting for the announcement")
		.unwrap()
		.unwrap();
	assert_eq!(waited.inner().info().path.as_str(), "a/pub");

	// The same broadcast reached by request names itself identically.
	let requested = kio::clock::timeout(TIMEOUT, consumer.request("a/pub".into(), None))
		.await
		.expect("timed out requesting the broadcast")
		.unwrap();
	assert_eq!(requested.inner().info().path.as_str(), "a/pub");

	broadcast.close().unwrap();
}

/// A catalog rendition may name a sibling broadcast (`./source`), and the track then lives
/// there, not on the broadcast the catalog came from. Dropping the reference either fails to
/// find the track or silently decodes a same-named local one with mismatched metadata.
#[tokio::test]
async fn audio_consumer_follows_a_sibling_broadcast_reference() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();

	// The catalog's broadcast deliberately has no "audio" track: only the sibling serves it.
	let catalog = create_announced(&origin, "a/pub");
	let source = create_announced(&origin, "a/source");
	let _audio = source.publish_track("audio".into(), None).unwrap();

	// Both, not just the catalog broadcast: the reference resolves against `a/source`.
	let broadcast = await_announced(&consumer, "a/pub").await;
	await_announced(&consumer, "a/source").await;

	let decoded = kio::clock::timeout(
		TIMEOUT,
		crate::audio::MoqAudioConsumer::subscribe(
			&broadcast,
			crate::audio::MoqAudioTrackConfig {
				id: "audio".into(),
				rendition: sibling_audio("./source"),
				output: audio_output(),
			},
		),
	)
	.await
	.expect("timed out subscribing to the referenced track");
	decoded.expect("the rendition's broadcast reference should resolve to the sibling");

	// Without the reference the same call has nowhere to find the track.
	let missing = kio::clock::timeout(
		TIMEOUT,
		crate::audio::MoqAudioConsumer::subscribe(
			&broadcast,
			crate::audio::MoqAudioTrackConfig {
				id: "audio".into(),
				rendition: sibling_audio(""),
				output: audio_output(),
			},
		),
	)
	.await
	.expect("timed out subscribing to the catalog broadcast");
	assert!(
		missing.is_err(),
		"the catalog broadcast does not serve the track itself"
	);

	catalog.close().unwrap();
	source.close().unwrap();
}

/// A container subscription and a group fetch take the rendition, not a track name, and follow
/// both its broadcast reference and its `track`. Every other pairing of broadcast and name serves
/// a decoy, so dropping either half of the rendition reads the wrong content.
#[tokio::test]
async fn media_consumers_follow_a_rendition_track_in_a_sibling_broadcast() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let catalog = create_announced(&origin, "a/pub");
	let source = create_announced(&origin, "a/source");

	let publish = |broadcast: &MoqBroadcastProducer, name: &str, payload: &'static [u8]| {
		let track = broadcast
			.with_state(|state| Ok(state.broadcast.create_track(name, timed()).unwrap()))
			.unwrap();
		let mut media = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
		);
		media
			.write(
				moq_mux::container::Frame::new(
					moq_net::Timestamp::from_micros(0).unwrap(),
					bytes::Bytes::from_static(payload),
				)
				.with_keyframe(true),
			)
			.unwrap();
		media
	};
	let _right = publish(&source, "camera", b"right");
	let _decoys = [
		publish(&source, "hd", b"wrong"),
		publish(&catalog, "hd", b"wrong"),
		publish(&catalog, "camera", b"wrong"),
	];

	let broadcast = await_announced(&consumer, "a/pub").await;
	await_announced(&consumer, "a/source").await;

	let MoqRendition::Video { mut config, .. } = rendition("hd", MoqContainer::Legacy) else {
		unreachable!()
	};
	config.broadcast = Some("./source".into());
	config.track = Some("camera".into());
	let rendition = MoqRendition::Video {
		id: "hd".into(),
		config,
	};

	let live = kio::clock::timeout(
		TIMEOUT,
		MoqMediaTrackConsumer::subscribe(
			&broadcast,
			MoqMediaTrackConfig {
				rendition: rendition.clone(),
				subscription: None,
			},
		),
	)
	.await
	.expect("timed out subscribing to the rendition")
	.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&live))
		.await
		.expect("timed out reading the rendition")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, b"right");

	let fetched = kio::clock::timeout(
		TIMEOUT,
		MoqMediaGroupConsumer::fetch(
			&broadcast,
			MoqMediaGroupConfig {
				rendition,
				start: 0,
				options: None,
			},
		),
	)
	.await
	.expect("timed out fetching the rendition")
	.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, fetched.next())
		.await
		.expect("timed out reading the fetched group")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, b"right");

	catalog.close().unwrap();
	source.close().unwrap();
}

/// An announcement prefix does not re-root the origin, so relative broadcast references
/// keep the same meaning as they have on the whole consumer.
#[tokio::test]
async fn followed_broadcasts_resolve_siblings_under_the_prefix() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer
		.announced(MoqAnnounceConfig {
			prefix: "a".into(),
			hidden: false,
		})
		.unwrap();

	let catalog = create_announced(&origin, "a/pub");
	let source = create_announced(&origin, "a/source");
	let _video = source.publish_track("video".into(), None).unwrap();

	// `a/source` may be announced first, so keep reading until the catalog broadcast arrives.
	let broadcast = loop {
		let announcement = next_announced(&announced).await;
		let prefix = announcement.prefix;
		assert!(
			matches!(prefix.as_str(), "a/pub" | "a/source"),
			"covered prefix should stay relative to the origin: {prefix}"
		);
		if prefix == "a/pub" {
			break await_announced(&consumer, "a/pub").await;
		}
	};

	await_announced(&consumer, "a/source").await;

	let sibling = kio::clock::timeout(TIMEOUT, broadcast.resolve(referencing(Some("./source"))))
		.await
		.expect("timed out resolving the reference")
		.unwrap();
	kio::clock::timeout(TIMEOUT, sibling.subscribe_track("video".into(), None))
		.await
		.expect("timed out subscribing on the resolved broadcast")
		.unwrap();

	catalog.close().unwrap();
	source.close().unwrap();
}

/// A prefix lists itself and what lies beneath it, and refuses a wildcard loudly.
#[tokio::test]
async fn announced_lists_a_prefix_and_refuses_a_wildcard() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer
		.announced(MoqAnnounceConfig {
			prefix: "room/alice".into(),
			hidden: false,
		})
		.unwrap();
	let _other = create_announced(&origin, "room/bob/chat");
	let _chat = create_announced(&origin, "room/alice/chat");
	assert_eq!(next_announced(&announced).await.prefix, "room/alice/chat");

	let wildcard = consumer.announced(MoqAnnounceConfig {
		prefix: "room/*".into(),
		hidden: false,
	});
	assert!(matches!(wildcard, Err(MoqError::InvalidPrefix { .. })));
}

/// A `.`-named broadcast is listed only when the config opts in or the prefix names it.
#[tokio::test]
async fn announced_hides_dot_paths_unless_asked() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let _stats = create_announced(&origin, ".stats/node");
	let _cam = create_announced(&origin, "cam");

	for (prefix, hidden, expected) in [
		("", false, "cam"),
		("", true, ".stats/node"),
		(".stats", false, ".stats/node"),
	] {
		let announced = consumer
			.announced(MoqAnnounceConfig {
				prefix: prefix.into(),
				hidden,
			})
			.unwrap();
		// Updates arrive in path order, and `.` sorts before letters.
		let update = next_announced(&announced).await;
		assert_eq!(update.prefix, expected, "prefix {prefix:?}, hidden {hidden}");
	}
}

/// A broadcast consumed straight from a local producer has no origin, so a rendition naming a
/// sibling names nothing. Reporting that beats silently reading the catalog's own broadcast.
#[tokio::test]
async fn resolve_rejects_a_reference_without_an_origin() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let _audio = broadcast.create_track("audio", timed()).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());

	// An absent or empty reference still names this broadcast, so it needs no origin. A reference
	// made only of slashes is refused rather than read as the empty one.
	consumer.resolve(referencing(None)).await.unwrap();
	consumer.resolve(referencing(Some(""))).await.unwrap();
	assert!(consumer.resolve(referencing(Some("/"))).await.is_err());

	// Reported in normalized form, matching `EscapingBroadcast` and libmoq: it names what the
	// resolver actually tried to reach, not the caller's spelling of it.
	match consumer.resolve(referencing(Some("./source"))).await {
		Err(MoqError::UnresolvableBroadcast { reason: reference }) => assert_eq!(reference, "source"),
		Err(err) => panic!("wrong error for an unresolvable reference: {err:?}"),
		Ok(_) => panic!("a standalone broadcast cannot resolve a sibling"),
	}
}

/// A resolved sibling carries the origin too, so its own catalog's references keep resolving.
#[tokio::test]
async fn resolve_returns_a_broadcast_that_resolves_further_references() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();

	let catalog = create_announced(&origin, "a/pub");
	let source = create_announced(&origin, "a/source");
	let _video = source.publish_track("video".into(), None).unwrap();

	let broadcast = await_announced(&consumer, "a/pub").await;
	await_announced(&consumer, "a/source").await;

	let sibling = kio::clock::timeout(TIMEOUT, broadcast.resolve(referencing(Some("./source"))))
		.await
		.expect("timed out resolving the reference")
		.unwrap();
	assert_eq!(sibling.inner().info().path.as_str(), "a/source");

	// The sibling is a full consumer: the referenced track subscribes on it directly.
	kio::clock::timeout(TIMEOUT, sibling.subscribe_track("video".into(), None))
		.await
		.expect("timed out subscribing on the resolved broadcast")
		.unwrap();

	// And it can follow a reference of its own, back to where we started.
	let back = kio::clock::timeout(TIMEOUT, sibling.resolve(referencing(Some("./pub"))))
		.await
		.expect("timed out resolving back")
		.unwrap();
	assert_eq!(back.inner().info().path.as_str(), "a/pub");

	catalog.close().unwrap();
	source.close().unwrap();
}

#[tokio::test]
async fn announce_and_withdraw_toggle_discovery() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();

	// The consumer observes the flag through the announce stream: an active
	// announcement, then its retraction.
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	async fn wait_live(announced: &MoqAnnounceConsumer, active: bool) -> MoqAnnounce {
		loop {
			match next_event(announced).await {
				MoqAnnounceEvent::Present { announce } if active && announce.prefix == "live" => return announce,
				MoqAnnounceEvent::Absent { announce } if !active && announce.prefix == "live" => return announce,
				_ => {}
			}
		}
	}
	assert_eq!(wait_live(&announced, true).await.route.identity, route.identity());

	route.withdraw().unwrap();
	wait_live(&announced, false).await;

	// Withdrawn for local consumers exactly as for peers.
	let unroutable = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("an unroutable request answers at once");
	assert!(unroutable.is_err(), "a withdrawn broadcast is unroutable");

	// Announcing again brings the same stream back.
	route.announce().unwrap();
	assert_eq!(wait_live(&announced, true).await.route.identity, route.identity());
	kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("timed out requesting the reannounced broadcast")
		.expect("a reannounced broadcast resolves");

	route.broadcast().close().unwrap();
}

/// The route alone keeps its broadcast announced: dropping the broadcast handle retracts
/// nothing, while dropping or cancelling the route retracts it and its broadcast lives on.
#[tokio::test]
async fn the_route_keeps_its_broadcast_announced() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let live = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let broadcast = live.broadcast();
	assert!(Arc::ptr_eq(&broadcast, &live.broadcast()));
	drop(broadcast);
	await_announced(&consumer, "live").await;

	let dropped = origin.route("dropped".into(), MoqRouteOptions::default()).unwrap();
	let dropped_broadcast = dropped.broadcast();
	await_announced(&consumer, "dropped").await;
	drop(dropped);
	let cancelled = origin.route("cancelled".into(), MoqRouteOptions::default()).unwrap();
	let cancelled_broadcast = cancelled.broadcast();
	await_announced(&consumer, "cancelled").await;
	cancelled.cancel();
	assert!(matches!(cancelled.announce(), Err(MoqError::Cancelled)));
	for path in ["dropped", "cancelled"] {
		let unroutable = kio::clock::timeout(TIMEOUT, consumer.request(path.into(), None))
			.await
			.expect("an unroutable request answers at once");
		assert!(unroutable.is_err(), "a retracted route is unroutable");
	}
	for broadcast in [dropped_broadcast, cancelled_broadcast] {
		broadcast.publish_track("data".into(), None).unwrap();
		broadcast.close().unwrap();
	}

	live.broadcast().close().unwrap();
	let unroutable = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("an unroutable request answers at once");
	assert!(unroutable.is_err(), "a closed broadcast is unroutable");
}

/// A route outliving its closed broadcast cannot announce, re-price, or withdraw the route
/// that replaced it at the same path.
#[tokio::test]
async fn a_closed_route_leaves_its_replacement_alone() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let stale = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	stale.broadcast().close().unwrap();

	let replacement = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	assert!(matches!(stale.announce(), Err(MoqError::Closed)));
	assert!(matches!(stale.set_cost(1), Err(MoqError::Closed)));
	stale.withdraw().unwrap();
	kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("timed out requesting the replacement")
		.expect("the replacement still resolves");

	replacement.broadcast().close().unwrap();
}

#[tokio::test]
async fn finish_unpublishes() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let broadcast = create_announced(&origin, "live");

	let announced = consumer.follow("live".into(), None).unwrap();
	kio::clock::timeout(TIMEOUT, announced.available())
		.await
		.expect("timed out waiting for the announcement")
		.unwrap()
		.unwrap();

	// A graceful finish detaches immediately; the path stops resolving. Removal is
	// asynchronous, so poll until it takes effect.
	broadcast.close().unwrap();
	let removed = kio::clock::timeout(TIMEOUT, async {
		loop {
			if consumer.request("live".into(), None).await.is_err() {
				return;
			}
			kio::clock::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await;
	assert!(removed.is_ok(), "close should unpublish the broadcast");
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

#[tokio::test]
async fn video_publish_consume() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-test");
	let init = h264_init();
	let media = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		video_init(MoqVideoFormat::h264(), init),
	)
	.unwrap();

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();

	let announcement = next_announced(&announced).await;

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();

	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");

	assert_eq!(catalog.video.len(), 1);
	let (track_name, video) = catalog.video.iter().next().unwrap();
	assert!(
		video.codec.starts_with("avc1.") || video.codec.starts_with("avc3."),
		"codec should be avc1/avc3, got {}",
		video.codec
	);
	let coded = video.coded.as_ref().expect("coded dimensions should be set");
	assert_eq!(coded.width, 1280);
	assert_eq!(coded.height, 720);
	assert!(catalog.audio.is_empty());

	let media_consumer = MoqMediaTrackConsumer::subscribe(
		&broadcast_consumer,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Video {
				id: track_name.clone(),
				config: video.clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();

	let keyframe = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB, 0xCC];
	media
		.write_frame(MoqFrame {
			payload: keyframe,
			timestamp: us(0),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected frame");

	assert_eq!(micros(frame.timestamp), 0);
	assert!(!frame.payload.is_empty(), "frame should have payload data");

	broadcast.close().unwrap();
}

/// The raw-video publish path: hand mid-gray RGBA to `MoqVideoProducer` and check
/// that the encoder's own output reaches a subscriber, described by a catalog
/// rendition the importer built from the encoded keyframe.
#[tokio::test]
async fn video_raw_publish_consume() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-raw-test");

	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30_000,
					denominator: 1001,
				},
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: None,
				join: None,
				// Software so the test is deterministic everywhere: `Auto` would
				// reach for a hardware backend that CI runners don't have.
				backend: Some(MoqVideoBackend::Software),
			},
			track: Some("camera".into()),
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();
	assert_eq!(video.demand().unwrap().name(), "camera");
	let local_consumer = broadcast.consume().unwrap();
	let demand_consumer = local_consumer.subscribe_track("camera".into(), None).await.unwrap();
	kio::clock::timeout(TIMEOUT, video.demand().unwrap().until_wanted())
		.await
		.expect("timed out waiting for video demand")
		.unwrap();
	drop(demand_consumer);
	kio::clock::timeout(TIMEOUT, video.demand().unwrap().until_unwanted())
		.await
		.expect("timed out waiting for video demand to clear")
		.unwrap();

	// Writes while unwatched leave the rendition discoverable.
	video.cut().await.unwrap();
	let rgba = vec![0x80u8; 320 * 240 * 4];
	for i in 0..5u64 {
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 1_001_000 / 30),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");

	assert_eq!(catalog.video.len(), 1);
	let (track_name, rendition) = catalog.video.iter().next().unwrap();
	assert_eq!(track_name, "camera");
	assert!(
		rendition.codec.starts_with("avc3."),
		"codec should be avc3, got {}",
		rendition.codec
	);
	let coded = rendition.coded.as_ref().expect("coded dimensions should be set");
	assert_eq!(coded.width, 320);
	assert_eq!(coded.height, 240);
	assert!(catalog.audio.is_empty());
	assert!((rendition.framerate.unwrap() - 30_000.0 / 1001.0).abs() < 0.001);

	let media_consumer = MoqMediaTrackConsumer::subscribe(
		&broadcast_consumer,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Video {
				id: track_name.clone(),
				config: rendition.clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();

	// Keep feeding the encoder so the subscriber has frames to read after it
	// joins, whatever the group boundary it landed on.
	for i in 5..20u64 {
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 1_001_000 / 30),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected frame");
	assert!(!frame.payload.is_empty(), "frame should carry encoded video");

	video.finish().await.unwrap();
	broadcast.close().unwrap();
}

/// A simulcast rung written while nobody watches it stays in the catalog and publishes nothing;
/// its first viewer starts at the first frame written after it joined, on a keyframe.
#[tokio::test]
async fn an_unwatched_video_rung_publishes_nothing() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-rung-test");
	let media = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let bandwidth = std::sync::Arc::new(crate::bandwidth::MoqAllocator::new(
		moq_net::bandwidth::Allocator::unlimited(),
	));
	let publish = |track: &str, bitrate, lower| {
		MoqVideoProducer::open(
			&media,
			MoqVideoProducerOptions {
				input: MoqVideoEncoderInput {
					format: MoqVideoPixelFormat::rgba(),
					width: 320,
					height: 240,
					framerate: MoqVideoFrameRate {
						numerator: 30,
						denominator: 1,
					},
				},
				output: MoqVideoEncoderOutput {
					codec: MoqVideoCodec::h264(),
					bitrate: Some(bitrate),
					join: None,
					backend: Some(MoqVideoBackend::Software),
				},
				track: Some(track.into()),
				bandwidth: Some(bandwidth.clone()),
				lower,
			},
		)
	};
	let low = publish("low", 500_000, None).await.unwrap();
	let high = publish("high", 1_000_000, Some(low.clone())).await.unwrap();
	let write = async |index: u64| {
		let frame = MoqVideoFrame {
			timestamp: us(index * 33_333),
			data: vec![0x80u8; 320 * 240 * 4],
		};
		high.write(frame).await.unwrap();
	};
	for index in 0..5 {
		write(index).await;
	}

	let consumer = await_announced(&origin.consume(), "video-rung-test").await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");
	assert!(catalog.video["high"].enabled, "an unwatched rung stays advertised");
	let viewer = MoqMediaTrackConsumer::subscribe(
		&consumer,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Video {
				id: "high".into(),
				config: catalog.video["high"].clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();
	kio::clock::timeout(TIMEOUT, high.demand().unwrap().until_wanted())
		.await
		.expect("timed out waiting for video demand")
		.unwrap();
	for index in 5..10 {
		write(index).await;
	}

	let first = kio::clock::timeout(TIMEOUT, next_encoded_frame(&viewer))
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected frame");
	assert_eq!(micros(first.timestamp), 5 * 33_333, "an unwatched frame was published");
	assert!(first.keyframe);

	high.finish().await.unwrap();
	low.finish().await.unwrap();
	broadcast.close().unwrap();
}

/// A decoded frame owns its surface and converts on demand: one frame yields
/// both CPU layouts, a portable decode has no surface view, and the frame stays
/// readable after its consumer is cancelled and dropped and the track is gone.
/// A surface decode keeps the decoder's pixel buffer and still downloads on
/// demand, where the platform has one (macOS) and is refused where it has none.
#[tokio::test]
async fn video_decode_frame_ownership() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-decode-frame");

	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30,
					denominator: 1,
				},
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: None,
				join: None,
				// Software so the encode is deterministic everywhere.
				backend: Some(MoqVideoBackend::Software),
			},
			track: Some("camera".into()),
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();

	// The decoder joins after unwatched writes closed the encoder.
	let rgba = vec![0x80u8; 320 * 240 * 4];
	video.cut().await.unwrap();
	for i in 0..10u64 {
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 33_333),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	let consumer = origin.consume();
	let broadcast_consumer = await_announced(&consumer, "video-decode-frame").await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");
	let (track, rendition) = catalog.video.iter().next().unwrap();

	let portable = crate::video::MoqVideoConsumer::subscribe(
		&broadcast_consumer,
		crate::video::MoqVideoTrackConfig {
			id: track.clone(),
			rendition: rendition.clone(),
			output: MoqVideoDecoderOutput::default(),
		},
	)
	.await
	.unwrap();
	let surface_output = MoqVideoDecoderOutput {
		surface: true,
		..Default::default()
	};
	let retaining = crate::video::MoqVideoConsumer::subscribe(
		&broadcast_consumer,
		crate::video::MoqVideoTrackConfig {
			id: track.clone(),
			rendition: rendition.clone(),
			output: surface_output,
		},
	)
	.await;
	// A platform with no surface variant refuses the opt-in up front, rather than
	// decoding to a surface the caller can neither view nor always download.
	let retaining = if cfg!(any(target_os = "macos", target_os = "ios")) {
		Some(retaining.unwrap())
	} else {
		assert!(matches!(retaining, Err(MoqError::Unsupported)));
		None
	};

	// Keep the encoder fed so both decoders see frames after they joined.
	for i in 10..40u64 {
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 33_333),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	let next = async |decoder: &MoqVideoConsumer| {
		let read = kio::clock::timeout(TIMEOUT, decoder.next())
			.await
			.expect("timed out")
			.unwrap();
		match read {
			Some(MoqVideoRead::Frame { frame }) => frame,
			_ => panic!("expected a frame"),
		}
	};
	let frame = next(&portable).await;
	let retained = match &retaining {
		Some(decoder) => Some(next(decoder).await),
		None => None,
	};

	// Release everything upstream of the frames before reading them.
	portable.cancel();
	if let Some(decoder) = &retaining {
		decoder.cancel();
	}
	drop((portable, retaining));
	video.finish().await.unwrap();
	broadcast.close().unwrap();

	if let Some(retained) = retained {
		assert_eq!((retained.width(), retained.height()), (320, 240));
		assert!(
			matches!(retained.surface().unwrap(), Some(MoqVideoSurface::PixelBuffer { pointer }) if pointer != 0),
			"a surface decode on macOS retains the pixel buffer"
		);
		assert_eq!(
			retained.pixels(MoqVideoPixelFormat::i420()).unwrap().len(),
			320 * 240 * 3 / 2
		);
	}

	assert_eq!((frame.width(), frame.height()), (320, 240));
	assert!(frame.surface().unwrap().is_none(), "a portable decode holds CPU pixels");

	let i420 = frame.pixels(MoqVideoPixelFormat::i420()).unwrap();
	assert_eq!(i420.len(), 320 * 240 * 3 / 2);

	let packed = frame.pixels(MoqVideoPixelFormat::rgba()).unwrap();
	assert_eq!(packed.len(), 320 * 240 * 4);
	// Every fourth byte is alpha, so an opaque frame proves the conversion ran rather than handing back planes.
	assert!(
		packed.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
		"RGBA output should be opaque"
	);

	// Converting again reads the same retained surface.
	assert_eq!(frame.pixels(MoqVideoPixelFormat::i420()).unwrap(), i420);

	// Closing releases the surface, keeping what was read off it.
	frame.close();
	frame.close();
	assert!(matches!(
		frame.pixels(MoqVideoPixelFormat::i420()),
		Err(MoqError::Closed)
	));
	assert!(matches!(frame.surface(), Err(MoqError::Closed)));
	assert_eq!((frame.width(), frame.height()), (320, 240));
}

/// The default start decodes a cached track from its oldest group, while
/// `Latest` skips that backlog and joins at the newest group.
#[tokio::test]
async fn video_decode_start() {
	use crate::media::MoqDecodeStart;
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-decode-start");
	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30,
					denominator: 1,
				},
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: None,
				join: None,
				backend: Some(MoqVideoBackend::Software),
			},
			track: Some("camera".into()),
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();

	let consumer = origin.consume();
	let broadcast_consumer = await_announced(&consumer, "video-decode-start").await;
	// Keep the camera encoding while the two groups accumulate for late decoders.
	let raw = broadcast_consumer.subscribe_track("camera".into(), None).await.unwrap();

	// Two groups, the second starting at frame 10.
	const NEWEST_US: u64 = 10 * 33_333;
	let rgba = vec![0x80u8; 320 * 240 * 4];
	for i in 0..20u64 {
		if i % 10 == 0 {
			video.cut().await.unwrap();
		}
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 33_333),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	// The newest group must be cached before `Latest` subscribes, or it would join the first.
	while kio::clock::timeout(TIMEOUT, raw.recv_group())
		.await
		.expect("timed out")
		.unwrap()
		.expect("the track ended early")
		.start()
		== 0
	{}
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");
	let rendition = catalog.video["camera"].clone();

	let subscribe = async |start| {
		crate::video::MoqVideoConsumer::subscribe(
			&broadcast_consumer,
			crate::video::MoqVideoTrackConfig {
				id: "camera".into(),
				rendition: rendition.clone(),
				output: MoqVideoDecoderOutput {
					start,
					// The track's whole max age, so a slow host does not skip the first group.
					delay: Some(MoqDelay {
						min: Some(Duration::ZERO),
						max: Some(Duration::from_secs(30)),
					}),
					..Default::default()
				},
			},
		)
		.await
		.unwrap()
	};
	let oldest = subscribe(None).await;
	let latest = subscribe(Some(MoqDecodeStart::Latest)).await;
	video.finish().await.unwrap();

	let timestamps = async |decoder: Arc<MoqVideoConsumer>| {
		let mut timestamps = Vec::new();
		while let Some(read) = kio::clock::timeout(TIMEOUT, decoder.next()).await.unwrap().unwrap() {
			match read {
				MoqVideoRead::Frame { frame } => timestamps.push(micros(frame.timestamp())),
				MoqVideoRead::End { .. } => break,
				MoqVideoRead::Gap { .. } | MoqVideoRead::Unknown => panic!("nothing was lost"),
			}
		}
		timestamps
	};
	assert_eq!(
		timestamps(oldest).await.first(),
		Some(&0),
		"the default starts at the oldest group"
	);
	assert_eq!(
		timestamps(latest).await.first(),
		Some(&NEWEST_US),
		"latest joins at the newest group"
	);
	broadcast.close().unwrap();
}

/// Regression: a `MoqVideoProducer` is shared, so its calls land on whichever
/// thread the caller is on, and none of them need be the thread that published.
/// Holding a bare `Encoder` made that unsound on Windows, where the codec's COM
/// apartment is per-thread: it was opened on the publishing thread and closed on
/// whichever thread dropped the object. The confinement itself is asserted in
/// moq-video (`encode::sink`); this pins that the binding supports the usage
/// end to end, including the drain on `finish`.
#[tokio::test]
async fn video_raw_publish_from_many_threads() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-raw-threads");

	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30,
					denominator: 1,
				},
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				// An explicit ceiling so the retunes below stay under the rate the
				// encoder opened at, which openh264 requires.
				bitrate: Some(1_000_000),
				join: None,
				backend: Some(MoqVideoBackend::Software),
			},
			track: None,
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();

	let reader = spawn_subscribe(&broadcast, &video.demand().unwrap().name())
		.await
		.unwrap();
	// A fresh caller thread per frame, never the one that published.
	let rgba = std::sync::Arc::new(vec![0x80u8; 320 * 240 * 4]);
	for i in 0..8u64 {
		let video = video.clone();
		let rgba = rgba.clone();
		// Blocked on there, as a host without an executor does.
		std::thread::spawn(move || {
			if i == 0 {
				pollster::block_on(video.cut()).unwrap();
			}
			pollster::block_on(video.write(MoqVideoFrame {
				timestamp: us(i * 33_333),
				data: rgba.as_ref().clone(),
			}))
			.unwrap();
			pollster::block_on(video.set_bitrate(900_000 - i)).unwrap();
		})
		.join()
		.unwrap();
	}

	// ...and finished, so the encoder is drained and dropped, from yet another.
	let closer = video.clone();
	std::thread::spawn(move || pollster::block_on(closer.finish()))
		.join()
		.unwrap()
		.unwrap();

	next_group(&reader, "video").await;
	broadcast.close().unwrap();
}

/// A raw video producer rejects a buffer that isn't one picture at the
/// configured resolution, rather than reinterpreting it, and rejects any write
/// after `finish`.
#[tokio::test]
async fn video_raw_publish_rejects_bad_frames() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-raw-reject-test");

	let input = |width, height| MoqVideoEncoderInput {
		format: MoqVideoPixelFormat::rgba(),
		width,
		height,
		framerate: crate::video::MoqVideoFrameRate {
			numerator: 30,
			denominator: 1,
		},
	};
	let output = || MoqVideoEncoderOutput {
		codec: MoqVideoCodec::h264(),
		bitrate: None,
		join: None,
		backend: Some(MoqVideoBackend::Software),
	};

	// A zero framerate is rejected before any track is advertised.
	assert!(
		crate::video::MoqVideoProducer::open(
			&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
			crate::video::MoqVideoProducerOptions {
				input: MoqVideoEncoderInput {
					framerate: crate::video::MoqVideoFrameRate {
						numerator: 0,
						denominator: 1
					},
					..input(320, 240)
				},
				output: output(),
				track: None,
				bandwidth: None,
				lower: None,
			}
		)
		.await
		.is_err()
	);

	// So is a zero join, which would open no group.
	assert!(
		crate::video::MoqVideoProducer::open(
			&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
			crate::video::MoqVideoProducerOptions {
				input: input(320, 240),
				output: MoqVideoEncoderOutput {
					join: Some(std::time::Duration::ZERO),
					..output()
				},
				track: None,
				bandwidth: None,
				lower: None,
			}
		)
		.await
		.is_err()
	);

	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: input(320, 240),
			output: output(),
			track: None,
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();

	// A 640x480 buffer against a 320x240 encoder: the frame carries no dimensions
	// of its own, so this is caught as a wrong-sized picture.
	assert!(
		video
			.write(MoqVideoFrame {
				timestamp: us(0),
				data: vec![0x80u8; 640 * 480 * 4],
			})
			.await
			.is_err()
	);

	video.finish().await.unwrap();
	assert!(matches!(
		video
			.write(MoqVideoFrame {
				timestamp: us(0),
				data: vec![0x80u8; 320 * 240 * 4],
			})
			.await,
		Err(MoqError::Closed)
	));

	broadcast.close().unwrap();
}

#[tokio::test]
async fn multiple_frames_ordering() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "ordering-test");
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

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();

	let (track_name, audio) = catalog.audio.iter().next().unwrap();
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

	let timestamps: [u64; 5] = [0, 20_000, 40_000, 60_000, 80_000];
	for (i, &ts) in timestamps.iter().enumerate() {
		let payload = format!("frame-{i}");
		media
			.write_frame(MoqFrame {
				payload: payload.into_bytes(),
				timestamp: us(ts),
			})
			.unwrap();
	}

	for (i, &expected_ts) in timestamps.iter().enumerate() {
		let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
			.await
			.unwrap_or_else(|_| panic!("timed out waiting for frame {i}"))
			.unwrap()
			.unwrap_or_else(|| panic!("expected frame {i}"));

		assert_eq!(micros(frame.timestamp), expected_ts, "frame {i} has wrong timestamp");
		let expected = format!("frame-{i}");
		assert_eq!(frame.payload, expected.as_bytes(), "frame {i} has wrong payload");
	}

	broadcast.close().unwrap();
}

#[tokio::test]
async fn catalog_update_on_new_track() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "catalog-update");
	let init = opus_head();
	let mut first = audio_init(MoqAudioFormat::opus(), init.clone());
	first.label = Some("English".to_string());
	let _media1 = MoqMediaTrackProducer::audio(&broadcast, MoqMediaTarget::Named { name: None }, first).unwrap();

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();

	let catalog1 = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(catalog1.audio.len(), 1);
	assert_eq!(catalog1.audio["0.opus"].label.as_deref(), Some("English"));

	let _media2 = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();

	let catalog2 = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(catalog2.audio.len(), 2);
	assert_eq!(catalog2.audio["0.opus"].label.as_deref(), Some("English"));
	assert_eq!(catalog2.audio["1.opus"].label, None);

	broadcast.close().unwrap();
}

#[test]
fn close_twice_is_a_noop() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let init = opus_head();
	let _media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init.clone()),
	)
	.unwrap();
	broadcast.close().unwrap();
	broadcast.close().unwrap();

	let Err(err) = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	) else {
		panic!("publishing after close succeeded");
	};
	assert!(
		matches!(err, crate::error::MoqError::Closed),
		"expected Closed error, got {err}"
	);
}

/// Closing a typed producer ends its unwanted track there, while the handle still lives, and
/// leaves the handle refusing calls.
#[tokio::test]
async fn closing_a_typed_producer_ends_its_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = |name: &str| broadcast.publish_track(name.into(), Some(timed_info())).unwrap();
	let named = |name: &str| MoqMediaTarget::Named {
		name: Some(name.into()),
	};
	async fn ended(demand: Arc<crate::demand::MoqTrackDemand>) {
		kio::clock::timeout(TIMEOUT, async { while demand.wanted_changed().await.is_ok() {} })
			.await
			.expect("the track outlived its producer's close");
	}

	let config = MoqJsonSnapshotConfig { deltas: true };
	let snapshot = MoqJsonSnapshotProducer::new(&broadcast, &track("snapshot"), config).unwrap();
	let demand = snapshot.demand().unwrap();
	snapshot.close();
	snapshot.close();
	ended(demand).await;
	assert!(matches!(snapshot.update("1".into(), us(0)), Err(MoqError::Closed)));
	assert!(matches!(snapshot.finish(), Err(MoqError::Closed)));

	let stream = MoqJsonStreamProducer::new(&broadcast, &track("stream")).unwrap();
	let demand = stream.demand().unwrap();
	stream.close();
	stream.close();
	ended(demand).await;
	assert!(matches!(stream.append("1".into(), us(0)), Err(MoqError::Closed)));

	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let window = MoqJsonWindowProducer::new(&track("window"), config).unwrap();
	let demand = window.demand().unwrap();
	window.close();
	window.close();
	ended(demand).await;
	assert!(matches!(window.push("1".into(), us(0)), Err(MoqError::Closed)));

	let init = audio_init(MoqAudioFormat::opus(), opus_head());
	let media = MoqMediaTrackProducer::audio(&broadcast, named("media"), init).unwrap();
	let demand = media.demand().unwrap();
	media.close();
	media.close();
	ended(demand).await;
	assert!(matches!(media.write_frame(frame(us(0), b"a")), Err(MoqError::Closed)));

	let init = video_init(MoqVideoFormat::h264(), Vec::new());
	let bytes = MoqMediaTrackStreamProducer::video(&broadcast, named("bytes"), init).unwrap();
	let demand = bytes.demand().unwrap();
	bytes.close();
	bytes.close();
	ended(demand).await;
	assert!(matches!(bytes.write(vec![0]), Err(MoqError::Closed)));
}

/// A closed datagram producer reports `Closed` to a wait it interrupts and to every later call.
#[tokio::test]
async fn a_closed_datagram_producer_reports_closed() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let producer = broadcast.create_datagrams("events".into(), None).unwrap();
	let pending = spawn_parked({
		let producer = producer.clone();
		async move { producer.priority_changed(None).await }
	})
	.await;
	producer.close();
	assert!(matches!(pending.await.unwrap(), Err(MoqError::Closed)));
	assert!(matches!(producer.priority_changed(None).await, Err(MoqError::Closed)));
	assert!(matches!(producer.finish(), Err(MoqError::Closed)));
}

/// Wait for the announcement of `path` to end, failing the test if it doesn't.
async fn await_unannounced(announced: &MoqAnnounceConsumer) {
	match next_event(announced).await {
		MoqAnnounceEvent::Absent { .. } => {}
		other => panic!("expected the announcement to end, got {other:?}"),
	}
}

/// A finished broadcast stays announced and serves its finished tracks to a late subscriber,
/// even once their handles are released, until it closes.
#[tokio::test]
async fn finish_serves_finished_tracks_until_close() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let broadcast = create_announced(&origin, "finish");
	next_announced(&announced).await;

	let audio = broadcast.publish_track("audio".into(), Some(timed_info())).unwrap();
	audio
		.write_frame(MoqFrame {
			payload: b"tail".to_vec(),
			timestamp: us(0),
		})
		.unwrap();
	audio.finish().unwrap();
	// A binding's garbage collector may release a finished handle before the broadcast closes.
	drop(audio);
	let catalog = crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	catalog.finish().unwrap();

	let late = await_announced(&consumer, "finish").await;
	let track = late.subscribe_track("audio".into(), None).await.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, track.read_frame())
		.await
		.expect("timed out reading the finished track")
		.unwrap()
		.expect("expected the finished track's frame");
	assert_eq!(frame.payload, b"tail");

	broadcast.close().unwrap();
	await_unannounced(&announced).await;
	assert!(matches!(catalog.finish(), Err(MoqError::Closed)));
}

/// One raw and one media handle on `broadcast`, each with a subscriber reading it.
async fn children(
	broadcast: &MoqBroadcastProducer,
) -> (
	Arc<MoqTrackProducer>,
	Arc<MoqMediaTrackProducer>,
	[Arc<MoqTrackConsumer>; 2],
) {
	let consumer = broadcast.consume().unwrap();
	let raw = broadcast.publish_track("raw".into(), Some(timed_info())).unwrap();
	let media = MoqMediaTrackProducer::audio(
		broadcast,
		MoqMediaTarget::Named {
			name: Some("media".into()),
		},
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let readers = [
		consumer.subscribe_track("raw".into(), None).await.unwrap(),
		consumer.subscribe_track("media".into(), None).await.unwrap(),
	];
	(raw, media, readers)
}

/// Each reader ends with `Unroutable`, the cause of a publisher leaving.
async fn assert_left<const N: usize>(readers: [Arc<MoqTrackConsumer>; N]) {
	for reader in readers {
		let read = kio::clock::timeout(TIMEOUT, reader.read_frame()).await;
		let Err(err) = read.expect("the track carried on") else {
			panic!("the track ended without a cause");
		};
		assert_protocol(
			&err,
			crate::error::MoqErrorScope::Stream,
			crate::error::MoqProtocolKind::Unroutable,
		);
	}
}

/// Releasing an unfinished producer while the broadcast stays open gives each reader `Dropped`.
async fn assert_released<const N: usize>(readers: [Arc<MoqTrackConsumer>; N]) {
	for reader in readers {
		let read = kio::clock::timeout(TIMEOUT, reader.read_frame()).await;
		let Err(err) = read.expect("the track carried on") else {
			panic!("the track ended cleanly");
		};
		assert!(matches!(err, MoqError::Dropped), "{err:?}");
	}
}

/// Closing a broadcast ends every track handle still open on it the way a publisher leaving
/// does, and the handles refuse later calls.
#[tokio::test(start_paused = true)]
async fn closing_a_broadcast_ends_its_open_tracks() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (raw, media, readers) = children(&broadcast).await;
	broadcast.close().unwrap();
	assert_left(readers).await;

	let frame = MoqFrame {
		payload: b"late".to_vec(),
		timestamp: us(0),
	};
	assert!(matches!(raw.write_frame(frame.clone()), Err(MoqError::Closed)));
	assert!(matches!(raw.finish(), Err(MoqError::Closed)));
	assert!(matches!(media.write_frame(frame), Err(MoqError::Closed)));
	assert!(matches!(media.finish(), Err(MoqError::Closed)));
}

/// Broadcast close ends pending and future fill calls cleanly. Explicit cancellation stays terminal.
#[tokio::test(start_paused = true)]
async fn closing_a_broadcast_ends_its_fill_handlers() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("filled".into(), Some(timed_info())).unwrap();
	let requests = track.requests().unwrap();
	let mut demand = track.track_demand().unwrap();
	let cancelled = track.requests().unwrap();
	cancelled.cancel();
	let mut pending = std::pin::pin!(requests.requested_fill());
	assert!(
		std::future::poll_fn(|cx| std::task::Poll::Ready(pending.as_mut().poll(cx)))
			.await
			.is_pending()
	);
	broadcast.close().unwrap();
	assert!(pending.await.unwrap().is_none());
	assert!(requests.requested_fill().await.unwrap().is_none());
	assert!(matches!(cancelled.requested_fill().await, Err(MoqError::Cancelled)));
	assert!(matches!(track.requests(), Err(MoqError::Closed)));
	let closed = kio::clock::timeout(TIMEOUT, async { while demand.wanted_changed().await.is_ok() {} });
	closed.await.expect("the track stayed open");
}

/// A fill handler held when its track closes unfinished goes on serving the track's history, the
/// groups below where it dropped: a reader past that edge ends `Dropped`, a fetch below it still
/// reaches the handler, and the broadcast closing ends the fill loop with `None`.
#[tokio::test(start_paused = true)]
async fn a_held_fill_handler_serves_its_closed_track_until_the_broadcast_closes() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("filled".into(), Some(unlimited_info()))
		.unwrap();
	let requests = track.requests().unwrap();
	let reader = subscribe(&broadcast, "filled").await;
	// Created through the handler, so the groups below it stay owed rather than skipped.
	requests
		.create_group(MoqFrame {
			payload: b"live".to_vec(),
			timestamp: us(10),
		})
		.unwrap()
		.finish()
		.unwrap();
	track.close();
	let err = ended(&reader, "filled").await;
	assert!(matches!(err, MoqError::Dropped), "{err:?}");

	let consumer = broadcast.consume().unwrap();
	let fetch = tokio::spawn(async move { consumer.fetch_group("filled".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, requests.requested_fill())
		.await
		.expect("the fill loop ended with its track")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.start(), MoqPosition { group: 5, frame: 0 });
	let group = fill.accept(5).unwrap();
	group
		.write_frame(MoqFrame {
			payload: b"history".to_vec(),
			timestamp: us(5),
		})
		.unwrap();
	group.finish().unwrap();
	let fetched = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("timed out waiting for the fetch")
		.unwrap()
		.unwrap();
	let frame = fetched.read_frame().await.unwrap().expect("expected the fetched frame");
	assert_eq!(frame.payload, b"history".to_vec());

	let waiting = {
		let requests = requests.clone();
		tokio::spawn(async move { requests.requested_fill().await })
	};
	broadcast.close().unwrap();
	let loop_end = kio::clock::timeout(TIMEOUT, waiting)
		.await
		.expect("the fill loop outlived its broadcast")
		.unwrap();
	assert!(matches!(loop_end, Ok(None)), "the fill loop ends with its broadcast");
}

/// A track handle released without a finish, as a garbage collector does, ends its track as
/// dropped: its broadcast stays, so no route was lost.
#[tokio::test(start_paused = true)]
async fn dropping_an_unfinished_track_handle_ends_it() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (raw, media, readers) = children(&broadcast).await;
	drop((raw, media));
	assert_released(readers).await;
	broadcast.close().unwrap();
}

/// A track finished before its broadcast closes ends cleanly, even once its handle is released.
#[tokio::test(start_paused = true)]
async fn finishing_before_close_ends_tracks_cleanly() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (raw, media, readers) = children(&broadcast).await;
	raw.finish().unwrap();
	media.finish().unwrap();
	drop(raw);
	broadcast.close().unwrap();
	for reader in readers {
		let read = kio::clock::timeout(TIMEOUT, reader.read_frame()).await;
		assert!(read.expect("the track carried on").unwrap().is_none());
	}
}

/// One writer of each data kind on `broadcast`, each with a subscriber reading its track.
async fn data_children(
	broadcast: &MoqBroadcastProducer,
) -> (
	(
		Arc<MoqJsonSnapshotProducer>,
		Arc<MoqJsonStreamProducer>,
		Arc<MoqJsonWindowProducer>,
	),
	[Arc<MoqTrackConsumer>; 3],
) {
	let consumer = broadcast.consume().unwrap();
	let track = |name: &str| broadcast.publish_track(name.into(), Some(timed_info())).unwrap();
	let writers = (
		MoqJsonSnapshotProducer::new(
			broadcast,
			&track("json-snapshot"),
			MoqJsonSnapshotConfig { deltas: true },
		)
		.unwrap(),
		MoqJsonStreamProducer::new(broadcast, &track("json-stream")).unwrap(),
		MoqJsonWindowProducer::new(
			&track("json-window"),
			MoqJsonWindowConfig {
				checkpoint_records: None,
			},
		)
		.unwrap(),
	);
	let readers = [
		consumer.subscribe_track("json-snapshot".into(), None).await.unwrap(),
		consumer.subscribe_track("json-stream".into(), None).await.unwrap(),
		consumer.subscribe_track("json-window".into(), None).await.unwrap(),
	];
	(writers, readers)
}

/// Closing a broadcast ends its data tracks the way it ends media ones, and their writers
/// refuse later calls.
#[tokio::test(start_paused = true)]
async fn closing_a_broadcast_ends_its_open_data_tracks() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let ((json_snapshot, json_stream, json_window), readers) = data_children(&broadcast).await;
	broadcast.close().unwrap();
	assert_left(readers).await;

	assert!(matches!(json_snapshot.update("1".into(), us(0)), Err(MoqError::Closed)));
	assert!(matches!(json_stream.append("1".into(), us(0)), Err(MoqError::Closed)));
	assert!(matches!(json_window.push("1".into(), us(0)), Err(MoqError::Closed)));
}

/// A data writer released without a finish ends its track as dropped.
#[tokio::test(start_paused = true)]
async fn dropping_an_unfinished_data_writer_ends_it() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (writers, readers) = data_children(&broadcast).await;
	drop(writers);
	assert_released(readers).await;
	broadcast.close().unwrap();
}

/// A track handle goes to one writer: while one is built from it, another is refused, and a
/// construction that fails hands the handle back.
#[tokio::test(start_paused = true)]
async fn a_track_is_adopted_by_one_writer() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("json".into(), Some(timed_info())).unwrap();
	let config = || MoqJsonSnapshotConfig { deltas: false };
	let failed = track.adopt::<MoqJsonSnapshotProducer>(|_, _| {
		assert!(matches!(
			MoqJsonSnapshotProducer::new(&broadcast, &track, config()),
			Err(MoqError::Closed)
		));
		Err(MoqError::JsonTrack {
			reason: "refused".into(),
		})
	});
	assert!(matches!(failed, Err(MoqError::JsonTrack { .. })));
	let writer = MoqJsonSnapshotProducer::new(&broadcast, &track, config()).unwrap();
	assert!(matches!(
		MoqJsonSnapshotProducer::new(&broadcast, &track, config()),
		Err(MoqError::Closed)
	));
	drop(writer);
	broadcast.close().unwrap();
}

/// A media finish that fails gives the track up, rather than ending it as if complete.
#[tokio::test(start_paused = true)]
async fn a_failed_finish_gives_the_track_up() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let stream = MoqMediaTrackStreamProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("video".into()),
		},
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let reader = consumer.subscribe_track("video".into(), None).await.unwrap();

	// A delta slice with no keyframe before it, held by the splitter until the finish flushes it.
	stream.write(vec![0, 0, 0, 1, 0x61, 0xe0, 0x12, 0x34]).unwrap();
	assert!(matches!(stream.finish(), Err(MoqError::Codec { .. })));

	assert_released([reader]).await;
	broadcast.close().unwrap();
}

/// A request accepted after its broadcast closed is refused rather than accepted and released, so
/// its subscriber sees the publisher leave.
#[tokio::test(start_paused = true)]
async fn accepting_a_request_after_close_is_refused() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = tokio::spawn(async move { consumer.subscribe_track("late".into(), None).await });
	let request = dynamic.requested_track().await.unwrap().expect("the requests ended");
	broadcast.close().unwrap();
	assert!(matches!(request.accept(None), Err(MoqError::Closed)));
	let Err(err) = subscribe.await.unwrap() else {
		panic!("a refused request was served");
	};
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);
}

/// A broadcast's request handlers end with `None` once it closes.
#[tokio::test]
async fn request_handlers_end_with_none() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let tracks = broadcast.requests().unwrap();
	let datagrams = tracks.datagrams().unwrap();

	broadcast.close().unwrap();
	assert!(tracks.requested_track().await.unwrap().is_none());
	assert!(datagrams.requested().await.unwrap().is_none());
}

#[tokio::test]
async fn follow() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let _broadcast = create_announced(&origin, "test/broadcast");

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();

	let announcement = next_announced(&announced).await;

	assert_eq!(announcement.prefix, "test/broadcast");
	let _catalog = MoqMediaCatalogConsumer::subscribe(
		await_announced(&consumer, &announcement.prefix).await.as_ref(),
		Duration::ZERO,
	)
	.await
	.unwrap();
	// Finish so consumers observe a deliberate end (the canonical end for a
	// publisher; dropping without finish reads as a failure).
	_broadcast.close().unwrap();
}

fn serve(origin: &MoqOriginProducer, prefix: &str) -> Arc<MoqClaim> {
	origin.claim(prefix.into(), MoqRouteOptions::default()).unwrap()
}

/// The next request beneath a claim, failing the test once it yields none.
async fn requested(claim: &MoqClaim) -> Result<Arc<MoqBroadcastRequest>, MoqError> {
	Ok(claim.requested().await?.expect("the claim ended"))
}

#[tokio::test]
async fn dynamic_broadcast_request() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let consumer = origin.consume();

	let requesting = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.request("dynamic/broadcast".into(), None).await })
	};

	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("timed out waiting for requested broadcast")
		.unwrap();
	assert_eq!(request.path().unwrap(), "dynamic/broadcast");

	let job = request.route(hidden()).unwrap();
	let served = job.broadcast();
	let track = served.publish_track("status".into(), Some(timed_info())).unwrap();
	// Only announce answers the requester, under the job's own identity and after admission.
	let identity = job.identity();
	let routing = dynamic.identity();
	assert_ne!(identity, routing, "the job took the claim's identity");
	job.announce().unwrap();
	// A re-price keeps the identity the answer was announced under.
	job.set_cost(7).unwrap();
	assert_eq!(job.identity(), identity);
	assert!(matches!(request.path(), Err(MoqError::AlreadyResponded)));

	let broadcast = kio::clock::timeout(TIMEOUT, requesting)
		.await
		.expect("timed out waiting for requested broadcast result")
		.expect("request task panicked")
		.unwrap();

	let track_consumer = broadcast.subscribe_track("status".into(), None).await.unwrap();
	let payload = b"served dynamically".to_vec();
	track
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(20_000),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, track_consumer.read_frame())
		.await
		.expect("timed out waiting for dynamic broadcast frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 20_000);

	// The job's end leaves the claim's identity as it is.
	track.finish().unwrap();
	served.close().unwrap();
	job.cancel();
	assert_eq!(job.identity(), identity);
	assert_eq!(dynamic.identity(), routing);
}

/// A prefix serves requests beneath it; cancelling the handle
/// rejects what it parked and later requests are unroutable.
#[tokio::test]
async fn dynamic_serves_a_request_under_a_prefix() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let dynamic = serve(&origin, "live");

	let requesting = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.request("live/cam".into(), None).await })
	};
	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("timed out waiting for the prefix request")
		.unwrap();
	assert_eq!(request.path().unwrap(), "live/cam");
	let job = request.route(MoqRouteOptions::default()).unwrap();
	let served = job.broadcast();
	kio::clock::timeout(TIMEOUT, requesting)
		.await
		.expect("timed out waiting for the request to resolve")
		.expect("request task panicked")
		.expect("the handler served the path");

	dynamic.cancel();
	let err = kio::clock::timeout(TIMEOUT, consumer.request("live/other".into(), None))
		.await
		.expect("timed out waiting for the retraction to reject the request")
		.err()
		.expect("nothing serves the prefix any more");
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);

	served.close().unwrap();
}

/// A dynamic handler keeps its origin alive: dropping (or GC-finalizing) the
/// last `MoqOriginProducer` leaves the route serving, and a consumer made
/// earlier still resolves through it.
#[tokio::test]
async fn dynamic_keeps_the_origin_alive() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let dynamic = serve(&origin, "");
	drop(origin);

	let requesting = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.request("live".into(), None).await })
	};
	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the handler must still receive requests")
		.unwrap();
	let job = request.route(MoqRouteOptions::default()).unwrap();
	let served = job.broadcast();
	kio::clock::timeout(TIMEOUT, requesting)
		.await
		.expect("timed out waiting for the request to resolve")
		.expect("request task panicked")
		.expect("the handler served the path");

	served.close().unwrap();
}

/// Cancelling a handler retracts its route before returning.
#[tokio::test]
async fn cancel_retracts_the_route_synchronously() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let inner = origin.inner().consume();

	let mut queued = inner.request("x", None).into_inner();
	assert!(
		queued.poll_ok(&kio::Waiter::noop()).is_pending(),
		"the route must serve while the handler lives"
	);
	drop(queued);

	dynamic.cancel();
	let mut verdict = inner.request("y", None).into_inner();
	match verdict.poll_ok(&kio::Waiter::noop()) {
		std::task::Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))) => {}
		std::task::Poll::Ready(Err(err)) => panic!("unexpected error: {err}"),
		std::task::Poll::Ready(Ok(_)) => panic!("resolved through a retracted route"),
		std::task::Poll::Pending => panic!("queued on a route that cancel should have retracted"),
	}
}

/// The ordered cursor commits on first use, so every later read has to reach the same
/// converted handle. Repeating the conversion (or dropping it on the way through) leaves
/// the track in its transient state and panics the next read.
#[tokio::test]
async fn raw_track_next_group_is_repeatable() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("commands".into(), Some(timed_info())).unwrap();
	let consumer = broadcast
		.consume()
		.unwrap()
		.subscribe_track("commands".into(), None)
		.await
		.unwrap();

	for (at, payload) in [b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
		.into_iter()
		.enumerate()
	{
		// Each group starts at its frame's time, and starts strictly increase.
		track
			.write_frame(MoqFrame {
				payload: payload.clone(),
				timestamp: us(at as u64),
			})
			.unwrap();

		let group = kio::clock::timeout(TIMEOUT, consumer.next_group())
			.await
			.expect("timed out waiting for a group")
			.unwrap()
			.expect("expected a group");
		let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("timed out waiting for a frame")
			.unwrap()
			.expect("expected a frame");
		assert_eq!(frame.payload, payload);
	}

	// The arrival cursor is gone once the track committed to start order.
	assert!(matches!(consumer.recv_group().await, Err(MoqError::AlreadyCommitted)));
}

/// The first group read commits the cursor either way: mixing arrival and start
/// reads on one track is refused rather than silently interleaving two cursors.
#[tokio::test]
async fn raw_track_group_order_commits_on_first_read() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("commands".into(), Some(timed_info())).unwrap();
	let consumer = broadcast
		.consume()
		.unwrap()
		.subscribe_track("commands".into(), None)
		.await
		.unwrap();

	track
		.write_frame(MoqFrame {
			payload: b"one".to_vec(),
			timestamp: us(0),
		})
		.unwrap();

	// An arrival read commits the track to arrival order.
	let group = kio::clock::timeout(TIMEOUT, consumer.recv_group())
		.await
		.expect("timed out waiting for a group")
		.unwrap()
		.expect("expected a group");
	assert_eq!(group.start(), 0);
	assert!(matches!(consumer.next_group().await, Err(MoqError::AlreadyCommitted)));
	assert!(matches!(consumer.read_frame().await, Err(MoqError::AlreadyCommitted)));

	// The commitment refuses the other cursor without poisoning this one.
	track
		.write_frame(MoqFrame {
			payload: b"two".to_vec(),
			timestamp: us(1),
		})
		.unwrap();
	let group = kio::clock::timeout(TIMEOUT, consumer.recv_group())
		.await
		.expect("timed out waiting for a group")
		.unwrap()
		.expect("expected a group");
	assert_eq!(group.start(), 1);
}

fn raw_track() -> (
	Arc<MoqBroadcastProducer>,
	Arc<crate::producer::MoqTrackProducer>,
	Arc<crate::consumer::MoqTrackConsumer>,
) {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let consumer = track.consume(None).unwrap();
	(broadcast, track, consumer)
}

fn group_frame(payload: &[u8]) -> MoqFrame {
	MoqFrame {
		payload: payload.to_vec(),
		timestamp: us(0),
	}
}

/// `largest` follows the newest group and its newest frame.
#[test]
fn raw_track_largest_follows_writes() {
	let (_broadcast, track, _consumer) = raw_track();
	assert_eq!(track.largest().unwrap(), None);

	// Created, as an append would skip the older keys.
	let requests = track.requests().unwrap();
	let group = requests.create_group(frame(us(3), b"one")).unwrap();
	assert_eq!(track.largest().unwrap(), Some(MoqPosition { group: 3, frame: 0 }));
	group.write_frame(frame(us(3), b"two")).unwrap();
	assert_eq!(track.largest().unwrap(), Some(MoqPosition { group: 3, frame: 1 }));

	// An older group never moves it back.
	requests.create_group(frame(us(1), b"old")).unwrap();
	assert_eq!(track.largest().unwrap(), Some(MoqPosition { group: 3, frame: 1 }));
}

/// A broadcast consumer's `closed` resolves once its producer closes.
#[tokio::test]
async fn broadcast_consumer_closed_resolves_on_close() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();

	let closed = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.closed().await }).await
	};
	assert!(!closed.is_finished(), "closed resolved while the broadcast is live");

	broadcast.close().unwrap();
	kio::clock::timeout(TIMEOUT, closed)
		.await
		.expect("timed out waiting for closed")
		.expect("closed panicked")
		.unwrap();
}

/// A group a hop reset as expired is skipped, as a locally expired group is
/// (`test_a_pending_timer_waits_for_advance` in py covers that).
#[tokio::test]
async fn raw_read_frame_skips_a_group_reset_as_old() {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"status",
			Some(moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)),
		)
		.unwrap();
	let consumer = MoqTrackConsumer::new(
		track.subscribe(None),
		true,
		Default::default(),
		crate::ffi::Background::default(),
	);

	let expired = open_frame(&track, 0, 1);
	// The read holds the group when the reset lands, as one arriving over the wire does.
	let read = spawn_parked(async move { consumer.read_frame().await }).await;
	expired.abort();
	let _later = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"later".as_slice(),
		))
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("timed out skipping the expired group")
		.expect("read task panicked")
		.unwrap()
		.expect("expected the later group's first frame");
	assert_eq!(frame.payload, b"later");
}

/// A foreign cancel only stops polling a read; uniffi drops it later, at `rust_future_free`.
/// Until then the cancelled read must not take the frame the next read is waiting for.
#[tokio::test]
async fn raw_read_frame_cancelled_before_free_leaves_the_frame() {
	let (_broadcast, track, consumer) = raw_track();

	// Poll once, then stop without dropping, which is all `rust_future_cancel` does.
	let mut cancelled = Box::pin(consumer.read_frame());
	let first = std::future::poll_fn(|cx| std::task::Poll::Ready(cancelled.as_mut().poll(cx))).await;
	assert!(first.is_pending());

	track.write_frame(group_frame(b"next")).unwrap();
	// Give anything still driving the cancelled read the chance to take the frame.
	ffi_caught_up().await;

	let next = consumer.read_frame();
	drop(cancelled);
	let frame = kio::clock::timeout(TIMEOUT, next)
		.await
		.expect("the cancelled read took the frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, b"next".to_vec());
}

/// Cancelling `read_frame` after it has taken the next group must not drop that
/// group: the next read still returns its first frame.
#[tokio::test]
async fn raw_read_frame_keeps_group_across_cancelled_call() {
	let (_broadcast, track, consumer) = streaming_track();

	let payload = b"kept".to_vec();
	let mut first = open_frame(&track, 3, payload.len() as u64);
	cancel_parked_read_frame(&consumer, first.group().demand()).await;

	first.write(payload.clone()).unwrap();
	first.finish().unwrap().finish().unwrap();
	let _finished = track.finish().unwrap();

	let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
		.await
		.expect("timed out reading the preserved group")
		.unwrap()
		.expect("cancelled read_frame must not lose the group's first frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 3_000);

	assert!(
		kio::clock::timeout(TIMEOUT, consumer.read_frame())
			.await
			.expect("timed out waiting for track EOF")
			.unwrap()
			.is_none()
	);
}

/// `next_group` and `read_frame` share one ordered cursor. A cancelled
/// `read_frame` leaves its group for `next_group`; a group `next_group` has
/// already returned is not also read as a first frame.
#[tokio::test]
async fn raw_read_frame_and_next_group_share_the_cursor() {
	let (_broadcast, mut track, consumer) = streaming_track();

	let mut first = open_frame(&track, 0, 5);
	cancel_parked_read_frame(&consumer, first.group().demand()).await;
	first.write(b"first".as_slice()).unwrap();
	first.finish().unwrap().finish().unwrap();

	let group = kio::clock::timeout(TIMEOUT, consumer.next_group())
		.await
		.expect("timed out taking the pending group")
		.unwrap()
		.expect("next_group should return the group read_frame acquired");
	let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("timed out reading the handed-off group")
		.unwrap()
		.expect("expected the first group's frame");
	assert_eq!(frame.payload, b"first".to_vec());

	track
		.write_frame(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"second".as_slice(),
		))
		.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
		.await
		.expect("timed out reading the next group")
		.unwrap()
		.expect("read_frame should skip the group next_group already returned");
	assert_eq!(frame.payload, b"second".to_vec());
}

/// Terminal cancel drops the pending group and releases subscription demand.
#[tokio::test]
async fn raw_read_frame_terminal_cancel_releases_demand() {
	let (_broadcast, track, consumer) = streaming_track();
	let demand = crate::demand::MoqTrackDemand::new(track.demand());

	kio::clock::timeout(TIMEOUT, demand.until_wanted())
		.await
		.expect("timed out waiting for the subscriber")
		.unwrap();

	let open = open_frame(&track, 0, 1);
	let read = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.read_frame().await }).await
	};
	wait_group_acquired(open.group().demand()).await;

	consumer.cancel();
	let err = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("timed out waiting for the cancelled read")
		.expect("read task panicked");
	match err {
		Err(MoqError::Cancelled) => {}
		Err(other) => panic!("unexpected error: {other:?}"),
		Ok(Some(_)) => panic!("cancelled read returned a frame"),
		Ok(None) => panic!("cancelled read returned EOF"),
	}

	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for demand to drop")
		.unwrap();

	assert!(matches!(consumer.read_frame().await, Err(MoqError::Cancelled)));
}

#[tokio::test]
async fn dynamic_broadcast_request_can_reject() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let consumer = origin.consume();

	let requesting = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.request("missing".into(), None).await })
	};

	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("timed out waiting for requested broadcast")
		.unwrap();
	assert_eq!(request.path().unwrap(), "missing");

	request.reject(404).unwrap();
	assert!(matches!(request.path(), Err(MoqError::AlreadyResponded)));

	let result = kio::clock::timeout(TIMEOUT, requesting)
		.await
		.expect("timed out waiting for rejected broadcast")
		.expect("request task panicked");
	assert!(result.is_err(), "request for a rejected broadcast should fail");
}

#[tokio::test]
async fn cancelling_dynamic_broadcasts_unregisters_the_handler() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let consumer = origin.consume();

	dynamic.cancel();
	assert!(matches!(dynamic.requested().await, Err(MoqError::Cancelled)));

	let result = kio::clock::timeout(TIMEOUT, consumer.request("missing".into(), None))
		.await
		.expect("request stayed pending after the dynamic handler was cancelled");
	let err = match result {
		Err(err) => err,
		Ok(_) => panic!("expected Unroutable, got a broadcast"),
	};
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);
}

#[test]
fn without_runtime() {
	std::thread::spawn(|| {
		let origin = MoqOriginProducer::new(MoqOriginConfig::default());
		let consumer = origin.consume();

		let broadcast = create_announced(&origin, "test");
		let init = opus_head();
		let media = MoqMediaTrackProducer::audio(
			&broadcast,
			MoqMediaTarget::Named { name: None },
			audio_init(MoqAudioFormat::opus(), init),
		)
		.unwrap();
		media
			.write_frame(MoqFrame {
				payload: b"hello".to_vec(),
				timestamp: us(1000),
			})
			.unwrap();

		let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
		let announcement = match pollster::block_on(announced.next()).unwrap().unwrap() {
			MoqAnnounceEvent::Present { announce } => announce,
			other => panic!("expected an announcement, got {other:?}"),
		};
		assert_eq!(announcement.prefix, "test");
		let _bc = pollster::block_on(consumer.request("test".into(), None)).unwrap();

		let client = MoqClient::new(MoqClientConfig {
			tls: insecure_tls(),
			consume: Some(origin),
			..Default::default()
		})
		.unwrap();

		announced.cancel();
		client.cancel();
		media.finish().unwrap();
		broadcast.close().unwrap();
		drop(client);
		drop(consumer);
		drop(announcement);
		drop(announced);
	})
	.join()
	.expect("client thread panicked, FFI method missing runtime guard");
}

#[tokio::test]
async fn server_client_roundtrip() {
	server_client_run_end("moq-lite-07").await;
}

#[tokio::test]
async fn server_client_run_end_draft18() {
	server_client_run_end("moq-transport-18").await;
}

#[tokio::test]
async fn server_client_run_end_draft20() {
	server_client_run_end("moq-transport-20").await;
}

#[tokio::test]
async fn server_client_run_end_draft22() {
	server_client_run_end("moq-transport-22").await;
}

/// Finished media ends cleanly. Withdrawing the broadcast ends the unfinished track with
/// a protocol-specific error. The follower finds the next run through its announcement.
async fn server_client_run_end(version: &str) {
	crate::ffi::start_host_clock();
	// Server side: bind, set a publish origin, accept incoming sessions.
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		versions: vec![version.into()],
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		publish: Some(server_origin.clone()),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}/test?foo=bar");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		assert_eq!(request.path(), "/test");
		assert_eq!(request.query().as_deref(), Some("foo=bar"));
		let core = format!("moq-ffi/{} {}", env!("CARGO_PKG_VERSION"), moq_net::IMPLEMENTATION);
		assert_eq!(request.peer_implementation(), Some(format!("app/1 wrapper/2 {core}")));
		request.accept(None, None).await.expect("handshake failed")
	});

	// Client side: connect, subscribe via a consume origin.
	let client_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		versions: vec![version.into()],
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		consume: Some(client_origin.clone()),
		implementation: Some("app/1 wrapper/2".into()),
		..Default::default()
	})
	.unwrap();
	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	// Publish a broadcast on the server side.
	let broadcast = create_announced(&server_origin, "hello");
	let init = opus_head();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();

	// Receive the announcement on the client side via the consume origin.
	let consumer = client_origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;
	assert_eq!(announcement.prefix, "hello");

	// Follow the path as a player does, then subscribe and verify a frame round-trips.
	let following = consumer.follow("hello".into(), None).unwrap();
	let bc = kio::clock::timeout(TIMEOUT, following.available())
		.await
		.expect("timed out waiting for the first run")
		.unwrap()
		.unwrap();
	let unfinished = broadcast
		.publish_track("unfinished".into(), Some(timed_info()))
		.unwrap();
	let unfinished_consumer = bc.subscribe_track("unfinished".into(), None).await.unwrap();
	let group = unfinished.append_group(group_frame(b"still live")).unwrap();
	group.finish().unwrap();
	assert_eq!(
		kio::clock::timeout(TIMEOUT, unfinished_consumer.read_frame())
			.await
			.expect("unfinished track read timed out")
			.unwrap()
			.unwrap()
			.payload,
		b"still live"
	);
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&bc, Duration::ZERO).await.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");
	let (track_name, audio) = catalog.audio.iter().next().unwrap();
	let media_consumer = MoqMediaTrackConsumer::subscribe(
		&bc,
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

	let payload = b"hello over the wire".to_vec();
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

	media.finish().unwrap();
	assert!(
		kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
			.await
			.expect("media end timed out")
			.unwrap()
			.is_none(),
		"{version}: finished media did not end cleanly"
	);
	broadcast.close().unwrap();
	let Err(error) = kio::clock::timeout(TIMEOUT, unfinished_consumer.read_frame())
		.await
		.expect("unfinished track end timed out")
	else {
		panic!("withdrawal falsely declared the unfinished track complete");
	};
	if version == "moq-lite-07" {
		assert_protocol(&error, crate::error::MoqErrorScope::Stream, MoqProtocolKind::Unroutable);
	} else {
		// The IETF PUBLISH_DONE registry has no Unroutable, so the publisher sends INTERNAL_ERROR
		// and the reader keeps it. Neither TRACK_ENDED nor an EOF fits withdrawn content.
		assert!(matches!(error, MoqError::Internal { .. }), "{version}: {error:?}");
	}
	while kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("catalog end timed out")
		.unwrap()
		.is_some()
	{}
	kio::clock::timeout(TIMEOUT, bc.closed())
		.await
		.expect("broadcast end timed out")
		.unwrap();

	// The announcement, not the track's error, ends the run.
	match next_event(&announced).await {
		MoqAnnounceEvent::Absent { announce } => assert_eq!(announce.prefix, "hello"),
		other => panic!("{version}: expected the run's end, got {other:?}"),
	}

	// The follower reports the run's end, then hands out a replacement run at the same path.
	let ended = kio::clock::timeout(TIMEOUT, following.available())
		.await
		.unwrap_or_else(|_| panic!("{version}: the run's end never reached the follower"))
		.unwrap();
	assert!(ended.is_none(), "{version}: expected the run's end");
	let replacement = create_announced(&server_origin, "hello");
	let replacement_media = MoqMediaTrackProducer::audio(
		&replacement,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let next = kio::clock::timeout(TIMEOUT, following.available())
		.await
		.unwrap_or_else(|_| panic!("{version}: the next run was never handed out"))
		.unwrap()
		.expect("the next run, not an end");
	let next_track = subscribe_audio(&next).await;
	roundtrip(&replacement_media, &next_track, b"next run", 2_000_000).await;
	replacement_media.finish().unwrap();
	replacement.close().unwrap();
	following.cancel();

	// Exercise both shutdown paths after content ended with the session still open.
	cs.shutdown();
	cs.closed().await.unwrap();
	server_session.cancel(0);
	server.cancel();
}

/// Subscribe to the first audio rendition in `broadcast`'s catalog.
async fn subscribe_audio(broadcast: &MoqBroadcastConsumer) -> Arc<MoqMediaTrackConsumer> {
	let catalogs = MoqMediaCatalogConsumer::subscribe(broadcast, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalogs.next())
		.await
		.expect("timed out waiting for the catalog")
		.unwrap()
		.expect("expected a catalog");
	let (id, config) = catalog.audio.iter().next().expect("an audio rendition");
	MoqMediaTrackConsumer::subscribe(
		broadcast,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Audio {
				id: id.clone(),
				config: config.clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap()
}

/// Write `payload` and read through `track` until it arrives, past what a new subscription
/// starts with.
async fn roundtrip(media: &MoqMediaTrackProducer, track: &MoqMediaTrackConsumer, payload: &[u8], timestamp_us: u64) {
	media
		.write_frame(MoqFrame {
			payload: payload.to_vec(),
			timestamp: us(timestamp_us),
		})
		.unwrap();
	loop {
		let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(track))
			.await
			.expect("timed out waiting for a frame")
			.unwrap()
			.expect("the track ended");
		if frame.payload == payload {
			return;
		}
	}
}

/// A server publishing `path` and a client following it over `versions`, the defaults when
/// empty: the server's broadcast, the client's view of it, the client's session,
/// and what keeps the server side alive.
async fn datagram_connection(
	path: &str,
	versions: Vec<String>,
) -> (Announced, Arc<MoqBroadcastConsumer>, Arc<MoqSession>, impl Sized) {
	crate::ffi::start_host_clock();
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		versions: versions.clone(),
		publish: Some(server_origin.clone()),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let accepting = server.clone();
	let accept = tokio::spawn(async move {
		let request = accepting.accept().await.unwrap().expect("a session");
		request.accept(None, None).await.expect("handshake failed")
	});
	let broadcast = create_announced(&server_origin, path);

	let viewer = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		versions,
		bind: Some("127.0.0.1:0".into()),
		consume: Some(viewer.clone()),
		..Default::default()
	})
	.unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(format!("https://{addr}")))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept).await.unwrap().unwrap();
	let followed = viewer.consume().follow(path.into(), None).unwrap();
	let remote = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the broadcast")
		.unwrap()
		.unwrap();
	(broadcast, remote, session, (server, server_origin, server_session))
}

/// Freezes the clock of each datagram track created while held. A track ages its datagrams
/// on the clock it captured when created and drops them past 20 ms, so a loaded host slow to
/// schedule a session or the reader would lose the only one a test writes. Hold it only around
/// creating tracks: a timer armed under it never fires. A remote reader's track is created
/// under it only when its broadcast is already available, so its consumer opens at once.
fn frozen_datagram_clock() -> impl Sized {
	kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter()
}

/// A native datagram-only reader reaches a publisher over the lite-06 bridge.
#[tokio::test]
async fn datagrams_cross_lite06() {
	let (broadcast, remote, session, _server) = datagram_connection("sensor", vec!["moq-lite-06".into()]).await;
	let (producer, consumer) = {
		let _clock = frozen_datagram_clock();
		let producer = broadcast
			.create_datagrams(
				"events".into(),
				Some(MoqDatagramInfo {
					timescale: Some(90_000),
					priority: 7,
				}),
			)
			.unwrap();
		(producer, remote.datagrams("events".into()).unwrap())
	};
	// A lite-06 receiver drops the wire's timestamps, so the track is scale-less and a datagram
	// carries its sequence, the sender's key.
	assert_eq!(consumer.info().await.unwrap().timescale, None);
	producer.priority_changed(None).await.unwrap();
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp {
				value: 1,
				scale: Some(90_000),
			},
			payload: b"tick".to_vec(),
		})
		.unwrap();
	let datagram = kio::clock::timeout(TIMEOUT, consumer.recv())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(datagram.payload, b"tick");
	assert_eq!(datagram.timestamp, MoqTimestamp { value: 1, scale: None });
	assert!(matches!(session.state().phase, MoqConnectionPhase::Connected { version } if version == "moq-lite-06"));
}

/// An on-demand datagram-only track reaches a reader over the lite-06 bridge while a
/// stream handler leaves the name unanswered: the datagram handler's answer serves it.
#[tokio::test]
async fn requested_datagrams_cross_lite06() {
	requested_datagrams_cross(vec!["moq-lite-06".into()], "moq-lite-06").await;
}

#[tokio::test]
async fn requested_datagrams_cross_a_default_connection() {
	requested_datagrams_cross(vec![], "moq-lite-07").await;
}

#[tokio::test]
async fn requested_datagrams_cross_lite07() {
	requested_datagrams_cross(vec!["moq-lite-07".into()], "moq-lite-07").await;
}

/// Reads a datagram track a datagram handler accepts over `versions`, which negotiate
/// `negotiated`, while the broadcast's stream handler stays alive and never answers.
async fn requested_datagrams_cross(versions: Vec<String>, negotiated: &str) {
	let (broadcast, remote, session, _server) = datagram_connection("sensor", versions).await;
	let requests = broadcast.requests().unwrap();
	let datagrams = requests.datagrams().unwrap();
	// A local reader asks first, so the request the remote reader joins was created on the
	// frozen clock rather than by the server session on the host clock.
	let (_local, consumer) = {
		let _clock = frozen_datagram_clock();
		let local = broadcast.consume().unwrap().datagrams("events".into()).unwrap();
		(local, remote.datagrams("events".into()).unwrap())
	};
	let request = kio::clock::timeout(TIMEOUT, datagrams.requested())
		.await
		.unwrap()
		.unwrap()
		.expect("the requests ended");
	let producer = request.accept(None).unwrap();
	consumer.info().await.unwrap();
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(0),
			payload: b"only".to_vec(),
		})
		.unwrap();
	let datagram = kio::clock::timeout(TIMEOUT, consumer.recv())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(datagram.payload, b"only");
	assert!(matches!(session.state().phase, MoqConnectionPhase::Connected { version } if version == negotiated));
}

/// A replacement session from the same publisher re-announces every route while the old one
/// is still open, as a GOAWAY drain does. Below lite-07 the receiver mints each session's
/// identity, so that is another identity: the next `available()` hands it out, and reading it
/// carries on past the old session's close. Lite-07 carries the publisher's own identity, so
/// there the replacement is the same broadcast.
#[tokio::test]
async fn follow_follows_a_minted_replacement() {
	crate::ffi::start_host_clock();
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		publish: Some(server_origin.clone()),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");
	let accepting = server.clone();
	let accept = tokio::spawn(async move {
		let mut sessions = Vec::new();
		while let Ok(Some(request)) = accepting.accept().await {
			sessions.push(request.accept(None, None).await.expect("handshake failed"));
		}
		sessions
	});

	let broadcast = create_announced(&server_origin, "cam");
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();

	let viewer = MoqOriginProducer::new(MoqOriginConfig::default());
	let connect = || async {
		let client = MoqClient::new(MoqClientConfig {
			tls: insecure_tls(),
			bind: Some("127.0.0.1:0".into()),
			consume: Some(viewer.clone()),
			versions: vec!["moq-lite-06".into()],
			..Default::default()
		})
		.unwrap();
		kio::clock::timeout(TIMEOUT, client.connect(url.clone()))
			.await
			.expect("connect timed out")
			.expect("connect failed")
	};

	let first = connect().await;
	let followed = viewer.consume().follow("cam".into(), None).unwrap();
	let old = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the broadcast")
		.unwrap()
		.unwrap();
	let old_track = subscribe_audio(&old).await;
	roundtrip(&media, &old_track, b"before", 1_000_000).await;

	let second = connect().await;
	let fresh = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("the replacement was never handed out")
		.unwrap()
		.unwrap();
	first.shutdown();
	first.closed().await.unwrap();

	let fresh_track = subscribe_audio(&fresh).await;
	roundtrip(&media, &fresh_track, b"after", 2_000_000).await;

	media.finish().unwrap();
	broadcast.close().unwrap();
	second.shutdown();
	second.closed().await.unwrap();
	server.cancel();
	drop(accept.await.unwrap());
}

/// A foreign cancel only drops the `available()` future, so a caller retrying after a timeout
/// keeps the same handle. Dropped while the identity is covered but not yet served, the retry
/// must still hand that identity out rather than wait for another.
#[tokio::test]
async fn follow_retries_a_dropped_wait() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let followed = origin.consume().follow("live".into(), None).unwrap();

	let waiting = followed.clone();
	let dropped = tokio::spawn(async move { waiting.available().await });
	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the wait never asked for the broadcast")
		.unwrap();
	dropped.abort();
	assert!(matches!(dropped.await, Err(err) if err.is_cancelled()));

	let retry = tokio::spawn(async move { followed.available().await });
	let served = request.route(MoqRouteOptions::default()).unwrap();
	kio::clock::timeout(TIMEOUT, retry)
		.await
		.expect("the retry waited for another identity")
		.unwrap()
		.unwrap();
	served.broadcast().close().unwrap();
}

/// Another identity taking over while `available()` resolves is the one it hands out, and
/// nothing follows it. `dynamic_at` is where the route the wait first resolves through covers
/// the path: above it, the takeover's restart lands while resolving; at it, the origin holds
/// that restart. The hold runs on the FFI driver's clock, so moq-net's follow tests prove on a
/// simulated clock that the held restart never hands it out again.
async fn follow_hands_out_a_takeover_once(dynamic_at: &str) {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, dynamic_at);
	let followed = origin.consume().follow("live".into(), None).unwrap();

	let waiting = followed.clone();
	let first = tokio::spawn(async move { waiting.available().await });
	// The wait is on the dynamic route's answer when the exact path takes over under another identity.
	let _unanswered = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the wait never asked for the broadcast")
		.unwrap();
	let takeover = create_announced(&origin, "live");
	let _held = kio::clock::timeout(TIMEOUT, first)
		.await
		.expect("the takeover never resolved")
		.unwrap()
		.unwrap();

	let next = std::pin::pin!(followed.available());
	assert!(
		next.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending(),
		"the takeover was handed out twice"
	);
	takeover.close().unwrap();
}

#[tokio::test]
async fn follow_hands_out_a_takeover_once_while_resolving() {
	follow_hands_out_a_takeover_once("").await;
}

#[tokio::test]
async fn follow_hands_out_a_held_takeover_once() {
	follow_hands_out_a_takeover_once("live").await;
}

/// An end is a gap that ended every request on the old route, even when a claim above the path
/// answers under the same identity. So the stream serving the path afterwards is handed out
/// again, though its identity is the one the caller still holds.
#[tokio::test]
async fn follow_hands_out_the_identity_again_after_an_end() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let followed = origin.consume().follow("live".into(), None).unwrap();
	let options = MoqRouteOptions {
		identity: Some(MoqStableIdentity {
			id: MoqIdentity::wrap(moq_net::Identity::random()),
			epoch: 0,
		}),
		..Default::default()
	};
	let first_route = origin.route("live".into(), options.clone()).unwrap();
	let first = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the broadcast")
		.unwrap()
		.unwrap();

	// The path goes unserved, then a covering claim answers under the same identity.
	first_route.withdraw().unwrap();
	let end = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the end")
		.unwrap();
	assert!(end.is_none(), "the end comes first");
	let dynamic = serve(&origin, "");
	let again = tokio::spawn(async move { followed.available().await });
	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the identity never asked the route above the path")
		.unwrap();
	let served = request.route(options).unwrap();

	let again = kio::clock::timeout(TIMEOUT, again)
		.await
		.expect("the identity was never handed out again")
		.unwrap()
		.unwrap()
		.expect("the identity, not an end");
	assert_eq!(
		again.inner().info().identity,
		first.inner().info().identity,
		"the claim above did not answer the same identity"
	);
	drop((served, dynamic));
	first_route.broadcast().close().unwrap();
}

/// An identity pins both resolutions to one publisher identity: a request for another one is
/// unroutable, and a follower never hands out another one taking over.
#[tokio::test]
async fn an_identity_pins_request_and_follow() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let identity = MoqIdentity::wrap(moq_net::Identity::random());
	let first = origin
		.route(
			"live".into(),
			MoqRouteOptions {
				identity: Some(MoqStableIdentity {
					id: identity.clone(),
					epoch: 0,
				}),
				..Default::default()
			},
		)
		.unwrap();

	let pinned = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), Some(identity.clone())))
		.await
		.expect("timed out requesting the pinned identity")
		.unwrap();
	assert_eq!(pinned.inner().info().identity.as_ref(), Some(&identity.0));
	let err = kio::clock::timeout(
		TIMEOUT,
		consumer.request("live".into(), Some(MoqIdentity::wrap(moq_net::Identity::random()))),
	)
	.await
	.expect("timed out requesting another identity")
	.err()
	.expect("another identity is unroutable");
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);
	let followed = consumer.follow("live".into(), Some(identity.clone())).unwrap();
	kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out following the pinned identity")
		.unwrap()
		.unwrap();
	let second = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	// An unpinned request resolves the takeover and holds it, so a follower resolving it joins
	// that answer at once: one poll, which applies the takeover first, would hand it out.
	let takeover = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("timed out requesting the takeover")
		.unwrap();
	assert_ne!(takeover.inner().info().identity.as_ref(), Some(&identity.0));
	// Another identity taking over ends the pinned follow, which hands out nothing else.
	let ended = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the pinned follow's end")
		.unwrap();
	assert!(ended.is_none(), "the follower handed out another identity");
	let next = std::pin::pin!(followed.available());
	assert!(
		next.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending(),
		"the follower handed out another identity"
	);
	drop(takeover);
	first.broadcast().close().unwrap();
	second.broadcast().close().unwrap();
}

/// A route that crossed lite-06 carries an identity its session minted. The announcement
/// reports it minted, and passing that identity back pins request and follow to its stream,
/// while its text names another, named identity that nothing serves.
#[tokio::test]
async fn a_minted_identity_pins_request_and_follow() {
	crate::ffi::start_host_clock();
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let versions = vec!["moq-lite-06".to_string()];
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		versions: versions.clone(),
		publish: Some(server_origin.clone()),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let accepting = server.clone();
	let accept = tokio::spawn(async move {
		let request = accepting.accept().await.unwrap().expect("a session");
		request.accept(None, None).await.expect("handshake failed")
	});
	let broadcast = create_announced(&server_origin, "live");

	let viewer = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		versions,
		bind: Some("127.0.0.1:0".into()),
		consume: Some(viewer.clone()),
		..Default::default()
	})
	.unwrap();
	let _session = kio::clock::timeout(TIMEOUT, client.connect(format!("https://{addr}")))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let _server_session = kio::clock::timeout(TIMEOUT, accept).await.unwrap().unwrap();

	let consumer = viewer.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let minted = next_announced(&announced).await.route.identity;
	assert!(minted.is_minted());

	let pinned = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), Some(minted.clone())))
		.await
		.expect("timed out requesting the minted identity")
		.unwrap();
	assert_eq!(pinned.inner().info().identity.as_ref(), Some(&minted.0));
	let followed = consumer.follow("live".into(), Some(minted.clone())).unwrap();
	let resolved = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out following the minted identity")
		.unwrap()
		.expect("the minted identity");
	assert_eq!(resolved.inner().info().identity.as_ref(), Some(&minted.0));

	let named = MoqIdentity::parse(minted.text()).unwrap();
	assert_ne!(named, minted);
	let err = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), Some(named)))
		.await
		.expect("timed out requesting the named text")
		.err()
		.expect("the same text, named, is another identity");
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);
	drop(broadcast);
}

/// Dropping a handed-out handle changes nothing about the path, so the follower hands out
/// nothing until another identity takes it over. moq-net's follow tests prove on a simulated
/// clock that nothing comes past the origin's update hold either.
#[tokio::test]
async fn follow_waits_for_another_identity_after_a_dropped_takeover() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "live");
	let followed = origin.consume().follow("live".into(), None).unwrap();

	let waiting = followed.clone();
	let first = tokio::spawn(async move { waiting.available().await });
	let _unanswered = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the wait never asked for the broadcast")
		.unwrap();
	let takeover = create_announced(&origin, "live");
	drop(
		kio::clock::timeout(TIMEOUT, first)
			.await
			.expect("the takeover never resolved")
			.unwrap()
			.unwrap(),
	);

	let mut available = std::pin::pin!(followed.available());
	assert!(
		available
			.as_mut()
			.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending(),
		"the dropped takeover was handed out again"
	);

	let next = create_announced(&origin, "live");
	kio::clock::timeout(TIMEOUT, available)
		.await
		.expect("the next identity was never handed out")
		.unwrap()
		.unwrap();
	takeover.close().unwrap();
	next.close().unwrap();
}

/// A server relaying through one `proxy` origin forwards one client's broadcast to another
/// over moq-lite-07, which forwards only an origin's own broadcasts without it.
#[tokio::test]
async fn a_proxy_origin_relays_between_sessions() {
	crate::ffi::start_host_clock();
	const LITE_07: &str = "moq-lite-07";
	let relay = MoqOriginProducer::new(MoqOriginConfig {
		proxy: true,
		..Default::default()
	});
	let server = MoqServer::new(MoqServerConfig {
		versions: vec![LITE_07.into()],
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		publish: Some(relay.clone()),
		consume: Some(relay.clone()),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let mut sessions = Vec::new();
		for _ in 0..2 {
			let request = accept_server
				.accept()
				.await
				.expect("accept errored")
				.expect("accept returned None");
			sessions.push(request.accept(None, None).await.expect("handshake failed"));
		}
		sessions
	});

	let connect = |publish: Option<Arc<MoqOriginProducer>>, consume: Option<Arc<MoqOriginProducer>>| {
		MoqClient::new(MoqClientConfig {
			versions: vec![LITE_07.into()],
			tls: insecure_tls(),
			bind: Some("127.0.0.1:0".into()),
			publish,
			consume,
			..Default::default()
		})
		.unwrap()
	};
	let source = MoqOriginProducer::new(MoqOriginConfig::default());
	let publisher = kio::clock::timeout(TIMEOUT, connect(Some(source.clone()), None).connect(url.clone()))
		.await
		.expect("publisher connect timed out")
		.expect("publisher connect failed");
	let sink = MoqOriginProducer::new(MoqOriginConfig::default());
	let viewer = kio::clock::timeout(TIMEOUT, connect(None, Some(sink.clone())).connect(url))
		.await
		.expect("viewer connect timed out")
		.expect("viewer connect failed");
	let sessions = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	let broadcast = create_announced(&source, "relayed");
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();

	let following = sink.consume().follow("relayed".into(), None).unwrap();
	let relayed = kio::clock::timeout(TIMEOUT, following.available())
		.await
		.expect("the relay never forwarded the broadcast")
		.unwrap()
		.unwrap();
	let consumer = relayed.subscribe_track("events".into(), None).await.unwrap();
	track.append_group(group_frame(b"relayed")).unwrap().finish().unwrap();
	let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
		.await
		.expect("relayed frame timed out")
		.unwrap()
		.unwrap();
	assert_eq!(frame.payload, b"relayed");

	following.cancel();
	broadcast.close().unwrap();
	for session in [&publisher, &viewer] {
		session.shutdown();
		session.closed().await.unwrap();
	}
	for session in sessions {
		session.cancel(0);
	}
	server.cancel();
}

#[tokio::test]
async fn server_client_roundtrip_auto_origin() {
	crate::ffi::start_host_clock();
	// Same shape as `server_client_roundtrip` but the client config omits
	// origins: the auto-created origin sides on
	// `MoqClientSession` are what drive publishing and subscribing.
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		publish: Some(server_origin.clone()),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request.accept(None, None).await.expect("handshake failed")
	});

	// No configured origins, so this uses the auto-origin path.
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		..Default::default()
	})
	.unwrap();
	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let publisher = cs.publish();
	let consumer = cs.consume();

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	// Server publishes; client receives via the auto consumer.
	let broadcast = create_announced(&server_origin, "hello");
	let init = opus_head();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();

	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;
	assert_eq!(announcement.prefix, "hello");

	// With neither side wired, both share one origin, so a broadcast announced on this
	// session's publisher is discoverable through its own consumer.
	let local_broadcast = create_announced(&publisher, "local-only");
	// Visibility is asynchronous, so wait for the announcement rather than requesting.
	let local_announced = consumer.follow("local-only".into(), None).unwrap();
	kio::clock::timeout(TIMEOUT, local_announced.available())
		.await
		.expect("timed out waiting for the loopback broadcast")
		.expect("an auto-origin session should discover its own announcement")
		.unwrap();
	local_broadcast.close().unwrap();

	media.finish().unwrap();
	broadcast.close().unwrap();
	cs.shutdown();
	cs.closed().await.unwrap();
	server_session.cancel(0);
	server.cancel();
}

#[tokio::test]
async fn server_new_validates_the_config() {
	let server = |bind: &str| {
		MoqServer::new(MoqServerConfig {
			bind: Some(bind.into()),
			..Default::default()
		})
	};
	assert!(server("127.0.0.1:0").is_ok());
	assert!(server("[::]:443").is_ok());
	assert!(server("localhost:4443").is_ok());
	assert!(matches!(server("localhost:443:8443"), Err(MoqError::Config { .. })));
	assert!(matches!(server("not-an-address"), Err(MoqError::Config { .. })));

	let version = MoqServer::new(MoqServerConfig {
		versions: vec!["moq-lite-99".into()],
		..Default::default()
	});
	assert!(matches!(version, Err(MoqError::Config { .. })));
}

/// The defaults convert back to moq-net's own, so they mean the same as no subscription.
#[test]
fn subscription_defaults_are_moq_net_defaults() {
	let defaults = moq_net::track::Subscription::try_from(moq_subscription_defaults()).unwrap();
	assert_eq!(defaults, moq_net::track::Subscription::default());
	assert_eq!(moq_subscription_defaults().delay.min, None);
	assert_eq!(
		defaults.ranges,
		[moq_net::track::Range::from(moq_net::track::Start::LATEST)]
	);
}

/// A settings UI shows these, so each must be what an unset knob actually dials with.
#[tokio::test]
async fn client_defaults_are_what_an_unset_config_dials_with() {
	let defaults = moq_client_defaults();

	let connect = moq_tokio::connect::Config::default().resolve();
	assert_eq!(defaults.timeout, connect.timeout);
	assert_eq!(defaults.race, Some(connect.race));
	assert_eq!(defaults.resolution_delay, Some(connect.resolution_delay));

	// Reading the defaults back through the conversion `new` uses lands on the same values.
	let quic = moq_tokio::quic::Config::try_from(defaults.quic.clone())
		.unwrap()
		.resolve();
	let unset = moq_tokio::quic::Config::default().resolve();
	assert_eq!(quic.max_streams, unset.max_streams);
	// Passed back, the defaults leave each transport at its own idle timeout, which
	// `moq_idle_timeout_defaults` reports.
	assert_eq!(
		(defaults.quic.idle_timeout, defaults.quic.idle_timeout_unlimited),
		(None, false)
	);
	let idle = crate::session::moq_idle_timeout_defaults();
	assert_eq!(quic.idle_timeout, Some(idle.quic));
	assert_eq!(idle.qmux, Duration::from_secs(30));
	assert_eq!(quic.ping_interval, unset.ping_interval);
	assert_eq!(defaults.websocket.enabled, Some(true));
	let backoff = moq_tokio::connection::Backoff::default();
	assert_eq!(defaults.backoff.initial, Some(backoff.initial()));
	assert_eq!(defaults.backoff.max, backoff.max());
	assert!(!defaults.backoff.max_unlimited);
	assert_eq!(defaults.backoff.timeout, backoff.timeout());
	let mut reapplied = moq_tokio::connection::Backoff::default();
	defaults.backoff.clone().apply(&mut reapplied).unwrap();
	assert_eq!(
		(reapplied.initial(), reapplied.max(), reapplied.timeout()),
		(backoff.initial(), backoff.max(), backoff.timeout())
	);

	// The backend picks these, so there is no single value to report.
	assert_eq!(defaults.tls.system_roots, None);
	assert_eq!(defaults.quic.gso, None);
	assert_eq!(defaults.quic.mtu_discovery, None);
	assert_eq!(defaults.quic.congestion_control, None);
	assert_eq!(defaults.quic.qlog, None);
	assert_eq!(defaults.quic.keylog, None);

	assert!(MoqClient::new(defaults).is_ok());
}

/// `max` and `timeout` each read unset as the default, off as no bound, and zero as zero,
/// resolving to what moq-tokio's flags `none` and `0s` do.
#[test]
fn a_backoff_bound_is_unset_off_zero_or_a_value() {
	let resolve = |backoff: MoqBackoff| {
		let mut out = moq_tokio::connection::Backoff::default();
		backoff.apply(&mut out).map(|()| (out.max(), out.timeout()))
	};
	let defaults = moq_tokio::connection::Backoff::default();
	let three = Duration::from_secs(3);
	for (backoff, expected) in [
		(MoqBackoff::default(), (defaults.max(), defaults.timeout())),
		(
			MoqBackoff {
				max_unlimited: true,
				..Default::default()
			},
			(None, None),
		),
		(
			MoqBackoff {
				max: Some(Duration::ZERO),
				timeout: Some(Duration::ZERO),
				..Default::default()
			},
			(Some(Duration::ZERO), Some(Duration::ZERO)),
		),
		(
			MoqBackoff {
				max: Some(three),
				timeout: Some(three),
				..Default::default()
			},
			(Some(three), Some(three)),
		),
	] {
		assert_eq!(resolve(backoff.clone()).unwrap(), expected, "{backoff:?}");
	}
	assert!(defaults.timeout().is_none(), "unset is already off");

	let both = MoqBackoff {
		max: Some(three),
		max_unlimited: true,
		..Default::default()
	};
	assert!(matches!(resolve(both), Err(MoqError::Config { .. })));
}

/// The connect timeout and QUIC idle timeout read unset as the default and `*_unlimited` as
/// off, and refuse a zero, which once meant off, or both at once.
#[test]
fn a_timeout_is_unset_unlimited_or_a_nonzero_value() {
	let quic = |quic: MoqQuicConfig| {
		moq_tokio::quic::Config::try_from(quic).map(|config| config.validate().map(|()| config.resolve().idle_timeout))
	};
	let unset = moq_tokio::quic::Config::default().resolve().idle_timeout;
	assert_eq!(quic(MoqQuicConfig::default()).unwrap().unwrap(), unset);
	let off = MoqQuicConfig {
		idle_timeout_unlimited: true,
		..Default::default()
	};
	assert_eq!(quic(off).unwrap().unwrap(), None);
	let zero = MoqQuicConfig {
		idle_timeout: Some(Duration::ZERO),
		..Default::default()
	};
	assert!(quic(zero).unwrap().is_err());
	let zero_ping = MoqQuicConfig {
		ping_interval: Some(Duration::ZERO),
		..Default::default()
	};
	assert!(quic(zero_ping).unwrap().is_err());
	let both = MoqQuicConfig {
		idle_timeout: Some(Duration::from_secs(1)),
		idle_timeout_unlimited: true,
		..Default::default()
	};
	assert!(matches!(quic(both), Err(MoqError::Config { .. })));

	let client = |timeout, timeout_unlimited| {
		MoqClient::new(MoqClientConfig {
			timeout,
			timeout_unlimited,
			..Default::default()
		})
	};
	assert!(client(None, true).is_ok());
	assert!(client(Some(Duration::from_secs(1)), false).is_ok());
	assert!(matches!(
		client(Some(Duration::ZERO), false),
		Err(MoqError::Config { .. })
	));
	assert!(matches!(
		client(Some(Duration::from_secs(1)), true),
		Err(MoqError::Config { .. })
	));
}

/// Every listed version is one `versions` accepts.
#[tokio::test]
async fn versions_are_accepted_by_the_client() {
	let versions = moq_versions();
	assert!(!versions.is_empty());
	let client = MoqClient::new(MoqClientConfig {
		versions,
		..Default::default()
	});
	assert!(client.is_ok());
}

#[tokio::test]
async fn client_new_validates_the_connection_knobs() {
	let client = |tls: MoqClientTls, quic: MoqQuicConfig| {
		MoqClient::new(MoqClientConfig {
			tls,
			quic,
			..Default::default()
		})
	};

	let host_name = MoqClientTls {
		host_name: Some("not a host".into()),
		..Default::default()
	};
	assert!(matches!(
		client(host_name, MoqQuicConfig::default()),
		Err(MoqError::Config { .. })
	));

	let qlog = MoqQuicConfig {
		qlog: Some(std::env::temp_dir().display().to_string()),
		..Default::default()
	};
	assert!(client(MoqClientTls::default(), qlog).is_ok());
}

/// A client with `quic.keylog` on, dialing `localhost` pinned to `fingerprints`.
fn keylog_client(fingerprints: Vec<String>) -> Result<Arc<MoqClient>, MoqError> {
	MoqClient::new(MoqClientConfig {
		tls: MoqClientTls {
			host_name: Some("localhost".into()),
			fingerprints,
			..Default::default()
		},
		quic: MoqQuicConfig {
			keylog: Some(true),
			..Default::default()
		},
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			delay: None,
		},
		..Default::default()
	})
}

/// `quic.keylog` reaches the backend, which refuses it without `SSLKEYLOGFILE`.
#[test]
fn client_keylog_requires_sslkeylogfile() {
	if !test_env::Env::without(&["SSLKEYLOGFILE"]).isolate() {
		return;
	}
	assert!(matches!(keylog_client(Vec::new()), Err(MoqError::Config { .. })));
}

/// `quic.keylog` writes the client's session secrets to the file `SSLKEYLOGFILE` names.
#[tokio::test]
async fn client_keylog_writes_session_keys() {
	crate::ffi::start_host_clock();
	let path = std::env::temp_dir().join(format!("moq-ffi-keylog-{}.log", std::process::id()));
	if !test_env::Env::default().set("SSLKEYLOGFILE", &path).isolate() {
		return;
	}
	// A child's process id, and so the path it would pick, is not its parent's.
	let path = std::env::var_os("SSLKEYLOGFILE").expect("isolate sets SSLKEYLOGFILE");
	let _ = std::fs::remove_file(&path);

	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request.accept(None, None).await.expect("handshake failed")
	});

	let client = keylog_client(server.cert_fingerprints().unwrap()).unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(format!("https://{addr}")))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	let log = std::fs::read_to_string(&path).unwrap_or_default();
	let _ = std::fs::remove_file(&path);
	assert!(
		log.lines().any(|line| line.starts_with("CLIENT_TRAFFIC_SECRET_0 ")),
		"quic.keylog wrote no session keys: {log:?}"
	);

	session.cancel(0);
	server_session.cancel(0);
	client.cancel();
	server.cancel();
}

/// Every connection knob set at once still dials, so none of them is refused or misapplied.
#[tokio::test]
async fn client_connects_with_every_knob_set() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	// Pinned by fingerprint, with the SNI override naming the certificate's host.
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request.accept(None, None).await.expect("handshake failed")
	});

	let client = MoqClient::new(MoqClientConfig {
		bind: Some("127.0.0.1:0".into()),
		timeout: Some(Duration::from_secs(5)),
		race: Some(Duration::ZERO),
		resolution_delay: Some(Duration::ZERO),
		tls: MoqClientTls {
			host_name: Some("localhost".into()),
			fingerprints: server.cert_fingerprints().unwrap(),
			..Default::default()
		},
		quic: MoqQuicConfig {
			max_streams: Some(64),
			idle_timeout: Some(Duration::from_secs(5)),
			idle_timeout_unlimited: false,
			ping_interval: None,
			gso: Some(false),
			mtu_discovery: Some(true),
			congestion_control: Some(MoqCongestionControl::cubic()),
			qlog: None,
			keylog: Some(false),
		},
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			delay: None,
		},
		..Default::default()
	})
	.unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	session.cancel(0);
	server_session.cancel(0);
	client.cancel();
	server.cancel();
}

#[tokio::test]
async fn server_cert_fingerprints_available_after_listen() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	// Not available before listen().
	assert!(matches!(
		server.cert_fingerprints(),
		Err(crate::error::MoqError::Bind { .. })
	));

	kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");

	let fps = server.cert_fingerprints().expect("fingerprints available");
	assert_eq!(fps.len(), 1, "one generated cert => one fingerprint");
	// Hex-encoded SHA-256 is 64 chars.
	assert_eq!(fps[0].len(), 64, "fingerprint should be hex SHA-256");
	assert!(fps[0].chars().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn server_cert_fingerprints_rejected_after_cancel() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	server.cert_fingerprints().expect("fingerprints available");

	// Cancel is terminal the moment it returns. `Cancelled`, not `Bind`: the wrappers'
	// `is_shutdown` helpers read the variant to tell a teardown from a real bind failure.
	server.cancel();
	assert!(matches!(
		server.cert_fingerprints(),
		Err(crate::error::MoqError::Cancelled)
	));
}

/// Cancelling a listening server releases its socket before it returns, so the
/// same address binds again without a retry. The accept is parked first on this
/// thread, so cancel has to close the listener without the lock that accept holds.
#[tokio::test]
async fn server_cancel_releases_the_bound_port() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = server.listen().await.expect("listen failed");

	// Park an accept on the queue, the state a live server is closed in.
	let accepting = server.clone();
	let accept = tokio::spawn(async move { accepting.accept().await });
	wait_until_accepting(&server).await;

	server.cancel();

	// A raw bind from this thread races the teardown directly rather than
	// queueing behind it on the FFI runtime, so it only succeeds if cancel
	// released the socket before returning.
	std::net::UdpSocket::bind(&addr).expect("cancel should release the socket before it returns");

	// No retry: the socket is already closed, so this must succeed on the first try.
	let rebound = MoqServer::new(MoqServerConfig {
		bind: Some(addr.clone()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	rebound.listen().await.expect("the port should rebind immediately");

	let accept = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept task timed out")
		.expect("accept task panicked");
	assert!(matches!(accept, Err(MoqError::Cancelled)));

	rebound.cancel();
}

/// A cancel racing an in-flight listen still releases the port before it returns. The listen is
/// polled once and then left unpolled, as a foreign cancel leaves it until `rust_future_free`.
#[tokio::test]
async fn server_cancel_during_listen_releases_the_port() {
	crate::ffi::start_host_clock();
	let addr = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some(addr.to_string()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let waker = std::task::Waker::noop();
	let mut listen = Box::pin(server.listen());
	let _ = listen.as_mut().poll(&mut std::task::Context::from_waker(waker));
	assert!(
		std::net::UdpSocket::bind(addr).is_err(),
		"the polled listen should have bound the port"
	);

	server.cancel();
	std::net::UdpSocket::bind(addr).expect("cancel should release the socket before it returns");
	drop(listen);
}

/// A listen dropped before it reports its address leaves the server idle, not stranded listening:
/// the next listen waits out the dropped one's socket and binds the same address.
#[tokio::test]
async fn server_listen_dropped_mid_start_rolls_back() {
	crate::ffi::start_host_clock();
	let addr = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some(addr.to_string()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	// Hold the FFI runtime's one background driver, so the accept loop cannot report its address
	// before the listen is dropped.
	let (entered, held) = std::sync::mpsc::channel();
	let (release, released) = std::sync::mpsc::channel::<()>();
	let _blocker = crate::ffi::spawn(async move {
		entered.send(()).unwrap();
		let _ = released.recv();
	});
	held.recv().unwrap();

	let waker = std::task::Waker::noop();
	let mut listen = Box::pin(server.listen());
	assert!(
		listen
			.as_mut()
			.poll(&mut std::task::Context::from_waker(waker))
			.is_pending()
	);
	drop(listen);
	assert!(matches!(server.cert_fingerprints(), Err(MoqError::Bind { .. })));
	drop(release);

	let rebound = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("the dropped listen should leave the server idle");
	assert_eq!(rebound, addr.to_string());
	server.cancel();
	std::net::UdpSocket::bind(addr).expect("cancel should release the socket before it returns");
}

/// A cancelled server lets go of its configured origins, though its handle lives on.
#[tokio::test]
async fn server_cancel_releases_its_origins() {
	crate::ffi::start_host_clock();
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		publish: Some(origin.clone()),
		consume: Some(origin.clone()),
		..Default::default()
	})
	.unwrap();
	server.listen().await.expect("listen failed");
	assert!(Arc::strong_count(&origin) > 1);

	// Parked, then left unpolled, as a foreign cancel leaves it until `rust_future_free`.
	let mut accept = Box::pin(server.accept());
	let waker = std::task::Waker::noop();
	assert!(
		accept
			.as_mut()
			.poll(&mut std::task::Context::from_waker(waker))
			.is_pending()
	);

	server.cancel();
	assert_eq!(
		Arc::strong_count(&origin),
		1,
		"the cancelled server still holds the origin"
	);
	drop(accept);
}

/// A listen that fails to bind leaves the server idle, so it can listen again once the
/// address frees up.
#[tokio::test]
async fn server_listen_retries_after_a_failed_bind() {
	crate::ffi::start_host_clock();
	let config = |bind: String| MoqServerConfig {
		bind: Some(bind),
		tls: localhost_tls(),
		..Default::default()
	};
	let holder = MoqServer::new(config("127.0.0.1:0".into())).unwrap();
	let addr = holder.listen().await.expect("listen failed");

	let server = MoqServer::new(config(addr.clone())).unwrap();
	assert!(matches!(server.listen().await, Err(MoqError::Bind { .. })));
	assert!(matches!(server.cert_fingerprints(), Err(MoqError::Bind { .. })));

	holder.cancel();
	assert_eq!(server.listen().await.expect("the retry should bind"), addr);
	server.cancel();
}

/// A foreign cancel only stops polling an accept; uniffi drops it later, at `rust_future_free`.
/// Until then the cancelled accept must not take the session the next accept is waiting for.
#[tokio::test]
async fn server_accept_cancelled_before_free_leaves_the_session() {
	crate::ffi::start_host_clock();
	struct Woken(tokio::sync::Notify);
	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.notify_one();
		}
	}

	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = server.listen().await.expect("listen failed");

	// Poll once, then stop without dropping, which is all `rust_future_cancel` does.
	let woken = Arc::new(Woken(tokio::sync::Notify::new()));
	let waker = std::task::Waker::from(woken.clone());
	let mut cancelled = Box::pin(server.accept());
	assert!(
		cancelled
			.as_mut()
			.poll(&mut std::task::Context::from_waker(&waker))
			.is_pending()
	);

	// Dial once: a redial would hand the next accept a fresh session and hide the lost one.
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		once: true,
		..Default::default()
	})
	.unwrap();
	let connect = tokio::spawn(async move { client.connect(format!("https://{addr}")).await });

	// The wake means the session is ready for the cancelled accept, wherever it now sits.
	kio::clock::timeout(TIMEOUT, woken.0.notified())
		.await
		.expect("the session never reached the cancelled accept");
	drop(cancelled);

	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("the cancelled accept took the session")
		.expect("accept errored")
		.expect("accept returned None");
	let server_session = request.accept(None, None).await.expect("accept the session");
	let _client_session = kio::clock::timeout(TIMEOUT, connect)
		.await
		.expect("connect timed out")
		.expect("connect task panicked")
		.expect("connect failed");

	server_session.cancel(0);
	server.cancel();
}

/// An accept queued behind a foreign-cancelled one, which keeps the queue until freed, still
/// resolves on `cancel`.
#[tokio::test]
async fn server_cancel_wakes_an_accept_queued_behind_an_unfreed_one() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	server.listen().await.expect("listen failed");

	// Parked, then left unpolled, as a foreign cancel leaves it until `rust_future_free`.
	let mut unfreed = Box::pin(server.accept());
	let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
	assert!(unfreed.as_mut().poll(&mut cx).is_pending());

	let queued = server.clone();
	let queued = tokio::spawn(async move { queued.accept().await });
	tokio::task::yield_now().await;

	server.cancel();
	let queued = kio::clock::timeout(TIMEOUT, queued)
		.await
		.expect("the queued accept never saw the cancel")
		.expect("accept task panicked");
	assert!(matches!(queued, Err(MoqError::Cancelled)));
	drop(unfreed);
}

#[tokio::test]
async fn request_double_respond_returns_already_responded() {
	crate::ffi::start_host_clock();
	use crate::error::MoqError;

	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = server.listen().await.expect("listen failed");

	let url = format!("https://{addr}");
	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");

		// Accept once, then try a second response. It must error.
		let session = request.accept(None, None).await.expect("first ok succeeds");
		let second_ok = request.accept(None, None).await;
		assert!(
			matches!(second_ok, Err(MoqError::AlreadyResponded)),
			"second ok() must fail"
		);
		let second_close = request.reject(403).await;
		assert!(
			matches!(second_close, Err(MoqError::AlreadyResponded)),
			"close after ok must fail"
		);
		session
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		..Default::default()
	})
	.unwrap();
	let _session = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept timed out")
		.expect("accept task panicked");

	server_session.cancel(0);
	server.cancel();
}

#[tokio::test]
async fn request_per_session_publish_override() {
	crate::ffi::start_host_clock();
	// The server's publish origin is empty; a per-request override is used instead.
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let addr = server.listen().await.expect("listen failed");
	let url = format!("https://{addr}");

	let override_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let override_for_task = override_origin.clone();

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		// Override publish on a per-request basis.
		request
			.accept(Some(override_for_task), None)
			.await
			.expect("ok succeeds")
	});

	let client_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		consume: Some(client_origin.clone()),
		..Default::default()
	})
	.unwrap();
	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept timed out")
		.expect("accept task panicked");

	// Publishing on the override origin must reach the client.
	let broadcast = create_announced(&override_origin, "override-only");

	let consumer = client_origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;
	assert_eq!(announcement.prefix, "override-only");

	broadcast.close().unwrap();
	cs.cancel(0);
	server_session.cancel(0);
	server.cancel();
}

/// Wait for a state whose phase passes `reached`.
async fn wait_phase(
	session: &MoqSession,
	reached: fn(&MoqConnectionPhase) -> bool,
) -> Result<crate::session::MoqConnectionState, MoqError> {
	let mut state = session.state();
	while !reached(&state.phase) {
		state = session.state_changed(state.revision).await?;
	}
	Ok(state)
}

/// A failing first dial ends the connect with its error rather than retrying: nothing has ever
/// connected, so the cause is likely setup.
#[tokio::test]
async fn connect_names_a_failing_first_dial() {
	// Nextest runs each test in its own process, so this one starts the runtime on a clock
	// only it moves: the dial times out when the test says, not when the host is slow.
	assert!(
		crate::ffi::start_test_clock(),
		"the runtime already started: run under nextest"
	);
	let clock = crate::ffi::test_clock().unwrap();
	let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let addr = silent.local_addr().unwrap();
	const DIAL: Duration = Duration::from_millis(100);
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		timeout: Some(DIAL),
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			..Default::default()
		},
		..Default::default()
	})
	.unwrap();
	let url = format!("https://{addr}");
	let connecting = tokio::spawn(async move { client.connect(url).await.err() });
	// The dial fixes its deadline before it sends, so once its first packet lands, passing
	// the timeout fails it.
	kio::clock::timeout(TIMEOUT, silent.recv_from(&mut [0; 2048]))
		.await
		.unwrap()
		.unwrap();
	clock.advance(DIAL).unwrap();
	let err = kio::clock::timeout(TIMEOUT, connecting).await.unwrap().unwrap();
	assert!(matches!(err, Some(MoqError::Connect { .. })), "{err:?}");
}

/// Connects on one client dial side by side: one whose peer never answers holds up no other.
#[tokio::test]
async fn a_pending_connect_blocks_no_other_on_its_client() {
	crate::ffi::start_host_clock();
	let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen()).await.unwrap().unwrap();
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			..Default::default()
		},
		..Default::default()
	})
	.unwrap();
	let hanging = tokio::spawn({
		let client = client.clone();
		let url = format!("https://{}", silent.local_addr().unwrap());
		async move { client.connect(url).await.err() }
	});
	kio::clock::timeout(TIMEOUT, silent.recv_from(&mut [0; 2048]))
		.await
		.unwrap()
		.unwrap();

	let connecting = tokio::spawn({
		let client = client.clone();
		let url = format!("https://{addr}");
		async move { client.connect(url).await }
	});
	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("the second dial waited on the first")
		.unwrap()
		.unwrap();
	let _accepted = kio::clock::timeout(TIMEOUT, request.accept(None, None))
		.await
		.unwrap()
		.unwrap();
	kio::clock::timeout(TIMEOUT, connecting)
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert!(!hanging.is_finished(), "the silent peer's connect resolved");

	client.cancel();
	let err = kio::clock::timeout(TIMEOUT, hanging).await.unwrap().unwrap();
	assert!(matches!(err, Some(MoqError::Cancelled)), "{err:?}");
}

/// A WebSocket-only listener forces the HTTP dial to fall back from WebTransport.
#[tokio::test]
async fn session_transport_reports_websocket_fallback() {
	crate::ffi::start_host_clock();
	let websocket = moq_tokio::websocket::Listener::bind("127.0.0.1:0".parse().unwrap())
		.await
		.unwrap();
	let addr = websocket.local_addr().unwrap();
	let mut config = moq_tokio::server::Config::default();
	config.websocket = Some(websocket);
	let mut listener = config.init_streams().unwrap().listen().await.unwrap();
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		websocket: MoqWebSocketConfig {
			delay: Some(Duration::ZERO),
			..Default::default()
		},
		once: true,
		..Default::default()
	})
	.unwrap();
	let accept = async {
		let request = listener.accept().await.unwrap();
		assert_eq!(request.transport(), moq_tokio::Transport::WebSocket);
		request.ok().await.unwrap()
	};
	let (session, _peer) = kio::clock::timeout(TIMEOUT, async {
		tokio::join!(client.connect(format!("http://{addr}")), accept)
	})
	.await
	.expect("WebSocket fallback timed out");
	let session = session.unwrap();
	assert_eq!(session.transport(), Some(MoqTransport::WebSocket));
	session.cancel(0);
}

/// The accepting side of a session reports its own lifecycle, and the client reads the
/// peer's close of a connected session as an outage it redials.
#[tokio::test]
async fn session_state_reports_an_accepted_session() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen()).await.unwrap().unwrap();
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			..Default::default()
		},
		backoff: fast_backoff(),
		..Default::default()
	})
	.unwrap();
	let url = format!("https://{addr}");
	let connecting = tokio::spawn({
		let client = client.clone();
		async move { client.connect(url).await }
	});
	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let accepted = kio::clock::timeout(TIMEOUT, request.accept(None, None))
		.await
		.unwrap()
		.unwrap();
	// Connect resolves only once the session is established.
	let session = kio::clock::timeout(TIMEOUT, connecting)
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let connected = session.state();
	assert!(matches!(connected.phase, MoqConnectionPhase::Connected { .. }));
	assert_eq!(connected.connects, 1);
	assert_eq!(session.transport(), Some(MoqTransport::WebTransport));
	let initial_accepted = accepted.state();
	assert!(matches!(initial_accepted.phase, MoqConnectionPhase::Connected { .. }));
	assert_eq!(initial_accepted.connects, 1);
	assert_eq!(accepted.transport(), Some(request.transport()));
	assert_eq!(accepted.transport(), session.transport());
	let ending = accepted.state_changed(initial_accepted.revision);
	tokio::pin!(ending);
	assert!(
		std::future::poll_fn(|cx| std::task::Poll::Ready(ending.as_mut().poll(cx)))
			.await
			.is_pending()
	);
	accepted.cancel(0);
	let terminal = kio::clock::timeout(TIMEOUT, ending).await.unwrap().unwrap();
	assert_eq!(accepted.transport(), None);
	assert!(matches!(
		terminal.phase,
		MoqConnectionPhase::Closed { failure: Some(_) }
	));
	assert_eq!(accepted.state().revision, terminal.revision);
	assert!(accepted.state_changed(terminal.revision).await.is_err());
	// The client reported the session connected, so the peer had accepted it, and its end is
	// an outage the client redials rather than a refusal.
	let dropped = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&session, |phase| {
			matches!(phase, MoqConnectionPhase::Disconnected { .. })
		}),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(dropped.connects, 1);
	assert_eq!(session.transport(), None);
	session.cancel(0);
	kio::clock::timeout(TIMEOUT, session.closed())
		.await
		.expect("client close timed out")
		.expect("client close failed");
	assert_eq!(session.transport(), None);
	accepted.cancel(0);
	server.cancel();
}

/// The #2609 regression: a client session must ride out a transport drop on its
/// own. The server kills the first session; after the automatic redial, a
/// broadcast published on the server still reaches the client's consume origin.
/// With the old one-shot dial this stalled silently forever.
#[tokio::test]
async fn client_reconnects_and_resumes_announcements() {
	crate::ffi::start_host_clock();
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		publish: Some(server_origin.clone()),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	// Hand the first session back to the test body (so the kill happens only after
	// the client observed the connect), and gate the second accept so the
	// disconnected state is observable: until the gate opens, the client's redial
	// has no session to complete against.
	let (first_tx, first_rx) = tokio::sync::oneshot::channel();
	let (regate_tx, regate_rx) = tokio::sync::oneshot::channel::<()>();
	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let first = accept_server
			.accept()
			.await
			.expect("first accept errored")
			.expect("first accept returned None");
		let first = first.accept(None, None).await.expect("first handshake failed");
		if first_tx.send(first).is_err() {
			panic!("test body gone");
		}
		regate_rx.await.expect("regate dropped");

		let second = accept_server
			.accept()
			.await
			.expect("second accept errored")
			.expect("second accept returned None");
		second.accept(None, None).await.expect("second handshake failed")
	});

	let client_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		consume: Some(client_origin.clone()),
		// Fast retries so the test doesn't wait out the default backoff.
		backoff: fast_backoff(),
		..Default::default()
	})
	.unwrap();

	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	// Observe the first successful connect through the same state as its initial dial.
	let status = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&cs, |phase| matches!(phase, MoqConnectionPhase::Connected { .. })),
	)
	.await
	.expect("status timed out")
	.expect("status errored");
	assert_eq!(status.connects, 1);
	let MoqConnectionPhase::Connected { version } = status.phase else {
		panic!("waited for a connect, got {:?}", status.phase);
	};
	crate::session::parse_versions(&[version]).expect("the version is spelled like the config's");

	// Kill the transport under the client, simulating a relay restart.
	// Nothing accepts the redial until the gate opens.
	let first = kio::clock::timeout(TIMEOUT, first_rx)
		.await
		.expect("first session timed out")
		.expect("accept task gone");
	// Connected means the peer accepted the session, so the drop redials rather than ending it.
	first.cancel(0);

	let status = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&cs, |phase| matches!(phase, MoqConnectionPhase::Disconnected { .. })),
	)
	.await
	.expect("disconnect status timed out")
	.expect("disconnect status errored");
	// Recorded before the status moved, so the watcher woken by the drop finds why.
	assert!(
		matches!(status.phase, MoqConnectionPhase::Disconnected { failure: Some(_) }),
		"the drop must report its reason"
	);
	assert!(cs.stats().version.is_none(), "nothing is live to report a version");

	// Open the gate; the redial completes.
	regate_tx.send(()).expect("accept task gone");
	let status = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&cs, |phase| matches!(phase, MoqConnectionPhase::Connected { .. })),
	)
	.await
	.expect("reconnect status timed out")
	.expect("reconnect status errored");
	assert!(cs.stats().version.is_some(), "the reconnect reports its version");
	assert_eq!(cs.transport(), Some(MoqTransport::WebTransport));

	assert_eq!(status.connects, 2, "phase and count come from one observation");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	// A broadcast published only after the reconnect must reach the client.
	let broadcast = create_announced(&server_origin, "after-reconnect");

	let consumer = client_origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;
	assert_eq!(announcement.prefix, "after-reconnect");

	broadcast.close().unwrap();
	cs.cancel(0);
	server_session.cancel(0);
	server.cancel();
}

/// With reconnecting disabled the old contract holds: the transport's close ends
/// the session, surfacing through `closed()` instead of a redial.
#[tokio::test]
async fn one_shot_client_close_surfaces_through_closed() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request.accept(None, None).await.expect("handshake failed")
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		once: true,
		..Default::default()
	})
	.unwrap();

	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	server_session.cancel(7);
	kio::clock::timeout(TIMEOUT, cs.closed())
		.await
		.expect("closed timed out")
		.expect_err("a severed one-shot session must surface as an error");

	server.cancel();
}

/// A rejection at the MoQ layer refuses the first session before it is established, so connect
/// returns it; mirrors py test_server_request_close, which drives the same path through the
/// bindings.
#[tokio::test]
async fn rejected_session_fails_the_connect() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let reject = tokio::spawn(async move {
		loop {
			let Ok(Some(request)) = accept_server.accept().await else {
				return;
			};
			request.reject_unauthorized().await.expect("reject failed");
		}
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		once: true,
		..Default::default()
	})
	.unwrap();

	let err = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.err()
		.expect("a rejected session must fail the connect");
	assert!(err.is_auth(), "an unauthorized rejection read as {err:?}");

	reject.abort();
	server.cancel();
}

/// `MoqClient::cancel` must abort connects even when called first, reconnect
/// loop or not; the kt BindingsSmokeTest relies on this to fail fast.
#[tokio::test]
async fn cancel_before_connect_fails_fast() {
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		..Default::default()
	})
	.unwrap();
	client.cancel();
	let result = kio::clock::timeout(
		Duration::from_secs(5),
		client.connect("https://localhost:0/test".into()),
	)
	.await
	.expect("connect did not fail fast");
	let Err(err) = result else {
		panic!("connect must fail after cancel");
	};
	assert!(matches!(err, MoqError::Cancelled), "unexpected error: {err}");
}

/// A caller that stops waiting must not swallow the event it gave up on.
/// Dropping the future returned by a `Task::run` call used to leave the spawned
/// closure detached and still holding the state lock, so it consumed the next
/// transition into its own cursor and the retry blocked behind it, missing the
/// edge. Session `status` still sits on that path; the poll-native reads have their
/// own cancelled-call tests.
#[tokio::test]
async fn cancelled_state_wait_does_not_swallow_the_next_transition() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	// Accept exactly once. Nothing serves the redial, so `Disconnected` is the
	// only transition left after the kill: if it gets eaten, nothing replaces it.
	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request.accept(None, None).await.expect("handshake failed")
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		backoff: fast_backoff(),
		..Default::default()
	})
	.unwrap();

	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	let status = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&cs, |phase| matches!(phase, MoqConnectionPhase::Connected { .. })),
	)
	.await
	.expect("status timed out")
	.expect("status errored");

	// Give up on a status that isn't coming, once the call has parked on it: a call that
	// never reached its await would pass either way.
	let abandoned = {
		let cs = cs.clone();
		let revision = status.revision;
		spawn_parked(async move { cs.state_changed(revision).await }).await
	};
	abandoned.abort();
	match abandoned.await {
		Err(err) => assert!(err.is_cancelled()),
		Ok(status) => panic!("no transition was pending, got {status:?}"),
	}

	// The transition the abandoned call would have eaten: a disconnect, since the session was
	// accepted and so redials rather than ends.
	server_session.cancel(0);

	let status = kio::clock::timeout(TIMEOUT, cs.state_changed(status.revision))
		.await
		.expect("the cancelled waiter swallowed the disconnect")
		.expect("status errored");
	assert!(matches!(status.phase, MoqConnectionPhase::Disconnected { .. }));

	cs.cancel(0);
	server.cancel();
}

/// The built-in encoder's applied bitrate follows a shrinking grant.
#[tokio::test]
async fn video_encoder_follows_a_shrinking_grant() {
	use crate::bandwidth::MoqAllocator;
	use crate::video::*;

	let estimate = moq_net::bandwidth::Producer::new();
	let bandwidth = std::sync::Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
		estimate.consume(),
	)));

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30,
					denominator: 1,
				},
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: Some(4_000_000),
				join: None,
				backend: Some(MoqVideoBackend::Software),
			},
			track: Some("camera".into()),
			bandwidth: Some(bandwidth),
			lower: None,
		},
	)
	.await
	.unwrap();

	let reservation = video.reservation().expect("published against an allocator");
	assert_eq!(reservation.rate(), None, "no estimate yet");

	let consumer = broadcast.consume().unwrap();
	let _sub = consumer.subscribe_track("camera".into(), None).await.unwrap();

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	assert_eq!(reservation.rate(), Some(4_000_000));

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(1_000_000)))
		.unwrap();
	assert_eq!(reservation.rate(), Some(1_000_000));

	// A drop applies at once, on the next frame written.
	video.write(gray_frame(0)).await.unwrap();
	assert_eq!(video.applied_bitrate(), 1_000_000);

	video.finish().await.unwrap();
	broadcast.close().unwrap();
}

/// One mid-gray 320x240 RGBA picture at `micros`.
fn gray_frame(micros: u64) -> crate::video::MoqVideoFrame {
	crate::video::MoqVideoFrame {
		timestamp: crate::media::MoqTimestamp {
			value: micros,
			scale: Some(1_000_000),
		},
		data: vec![0x80; 320 * 240 * 4],
	}
}

fn software_camera(bitrate: u64) -> (crate::video::MoqVideoEncoderInput, crate::video::MoqVideoEncoderOutput) {
	use crate::video::*;
	(
		MoqVideoEncoderInput {
			format: MoqVideoPixelFormat::rgba(),
			width: 320,
			height: 240,
			framerate: crate::video::MoqVideoFrameRate {
				numerator: 30,
				denominator: 1,
			},
		},
		MoqVideoEncoderOutput {
			codec: MoqVideoCodec::h264(),
			bitrate: Some(bitrate),
			join: None,
			backend: Some(MoqVideoBackend::Software),
		},
	)
}

/// `set_bitrate` is the manual ceiling: a later grant cannot retune above it.
#[tokio::test]
async fn set_bitrate_caps_a_later_bandwidth_grant() {
	use crate::bandwidth::MoqAllocator;

	let estimate = moq_net::bandwidth::Producer::new();
	let bandwidth = std::sync::Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
		estimate.consume(),
	)));
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (input, output) = software_camera(4_000_000);
	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input,
			output,
			track: Some("camera".into()),
			bandwidth: Some(bandwidth),
			lower: None,
		},
	)
	.await
	.unwrap();
	let reservation = video.reservation().expect("published against an allocator");

	let consumer = broadcast.consume().unwrap();
	let _sub = consumer.subscribe_track("camera".into(), None).await.unwrap();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	assert_eq!(reservation.rate(), Some(4_000_000));

	video.set_bitrate(1_000_000).await.unwrap();
	assert_eq!(reservation.rate(), Some(1_000_000));
	assert_eq!(video.applied_bitrate(), 1_000_000);

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	assert_eq!(reservation.rate(), Some(1_000_000));
	video.write(gray_frame(0)).await.unwrap();
	assert_eq!(video.applied_bitrate(), 1_000_000);

	video.finish().await.unwrap();
	broadcast.close().unwrap();
}

/// `finish` releases the producer's claim even while the caller keeps its reservation handle,
/// so a sibling gets the room back.
#[tokio::test]
async fn finish_releases_a_reservation_the_caller_keeps() {
	use crate::bandwidth::MoqAllocator;

	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	let bandwidth = std::sync::Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
		estimate.consume(),
	)));
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (input, output) = software_camera(4_000_000);
	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input,
			output,
			track: Some("camera".into()),
			bandwidth: Some(bandwidth.clone()),
			lower: None,
		},
	)
	.await
	.unwrap();
	let reservation = video.reservation().expect("published against an allocator");

	let consumer = broadcast.consume().unwrap();
	let _sub = consumer.subscribe_track("camera".into(), None).await.unwrap();
	let sibling = broadcast.publish_track("sibling".into(), None).unwrap();
	let _sibling_sub = sibling.consume(None).unwrap();
	let sibling = bandwidth.reserve(&sibling.demand().unwrap(), 4_000_000);
	// Video outranks a default track, so its tier takes the whole estimate.
	assert_eq!(reservation.rate(), Some(4_000_000));
	assert_eq!(sibling.rate(), Some(0));

	video.finish().await.unwrap();
	assert_eq!(sibling.rate(), Some(4_000_000));
	assert_eq!(reservation.rate(), None);
	reservation.update(1_000_000);

	broadcast.close().unwrap();
}

/// The audio producer's claim goes with its `finish` too, whatever handles the caller keeps.
#[tokio::test]
async fn audio_finish_releases_a_reservation_the_caller_keeps() {
	use crate::audio::*;
	use crate::bandwidth::MoqAllocator;

	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	let bandwidth = std::sync::Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
		estimate.consume(),
	)));
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let audio = MoqAudioProducer::new(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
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
				frame_duration: None,
			},
			track: Some("microphone".into()),
			bandwidth: Some(bandwidth.clone()),
		},
	)
	.unwrap();
	let reservation = audio.reservation().expect("published against an allocator");

	let consumer = broadcast.consume().unwrap();
	let _sub = consumer.subscribe_track("microphone".into(), None).await.unwrap();
	let sibling = broadcast.publish_track("sibling".into(), None).unwrap();
	let _sibling_sub = sibling.consume(None).unwrap();
	let sibling = bandwidth.reserve(&sibling.demand().unwrap(), 4_000_000);
	let claimed = reservation.rate().expect("an estimate");
	assert!(claimed > 0);
	assert_eq!(sibling.rate(), Some(4_000_000 - claimed));

	audio.finish().unwrap();
	assert_eq!(sibling.rate(), Some(4_000_000));
	assert_eq!(reservation.rate(), None);

	broadcast.close().unwrap();
}

async fn one_shot_peers() -> (Arc<MoqSession>, Arc<MoqSession>, Arc<MoqServer>) {
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request.accept(None, None).await.expect("handshake failed")
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		once: true,
		..Default::default()
	})
	.unwrap();
	let client_session = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");
	(client_session, server_session, server)
}

fn protocol(err: MoqError) -> crate::error::MoqProtocolError {
	match err {
		MoqError::Protocol { details: protocol } => protocol,
		other => panic!("expected Protocol, got {other:?}"),
	}
}

/// A peer's session code survives the FFI: known, application, and unknown.
#[tokio::test]
async fn session_protocol_codes_cross_the_ffi() {
	crate::ffi::start_host_clock();
	use crate::error::{MoqErrorScope, MoqProtocolKind};

	for (code, kind) in [
		(0x2, MoqProtocolKind::Unauthorized),
		(64 + 404, MoqProtocolKind::App),
		(0x1f, MoqProtocolKind::Unknown),
	] {
		let (client, server_session, server) = one_shot_peers().await;
		server_session.cancel(code);
		let err = match kio::clock::timeout(TIMEOUT, client.closed())
			.await
			.expect("closed timed out")
		{
			Err(err) => err,
			Ok(()) => panic!("a session close with a code is an error"),
		};
		let protocol = protocol(err);
		assert_eq!(protocol.scope, MoqErrorScope::Session, "code {code:#x}");
		assert_eq!(protocol.code, code, "code {code:#x}");
		assert_eq!(protocol.kind, kind, "code {code:#x}");
		server.cancel();
	}
}
/// Cancelling the client aborts a connect whose first dial is still running.
#[tokio::test]
async fn cancelling_the_client_aborts_its_first_dial() {
	crate::ffi::start_host_clock();
	let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let addr = silent.local_addr().unwrap();
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		once: true,
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			delay: None,
		},
		..Default::default()
	})
	.unwrap();
	let url = format!("https://{addr}");
	let connecting = tokio::spawn({
		let client = client.clone();
		async move { client.connect(url).await.err() }
	});
	// Its first packet shows the dial is under way.
	kio::clock::timeout(TIMEOUT, async {
		silent.set_nonblocking(true).unwrap();
		let silent = tokio::net::UdpSocket::from_std(silent).unwrap();
		silent.recv_from(&mut [0; 2048]).await.unwrap();
	})
	.await
	.unwrap();
	client.cancel();
	let err = kio::clock::timeout(TIMEOUT, connecting).await.unwrap().unwrap();
	assert!(matches!(err, Some(MoqError::Cancelled)), "{err:?}");
}

#[tokio::test]
async fn server_cert_fingerprints_during_accept_and_cancelled_after() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	server.listen().await.expect("listen failed");
	server
		.cert_fingerprints()
		.expect("fingerprints available between accepts");

	let accepting = server.clone();
	let accept = tokio::spawn(async move { accepting.accept().await });

	wait_until_accepting(&server).await;
	server
		.cert_fingerprints()
		.expect("fingerprints available while an accept is parked");

	server.cancel();
	assert!(matches!(server.cert_fingerprints(), Err(MoqError::Cancelled)));

	let accept_err = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept task timed out")
		.expect("accept task panicked");
	assert!(matches!(accept_err, Err(MoqError::Cancelled)));
}

// Queue accept behind another operation so the origin arguments must survive the
// caller releasing its handles before the handshake starts on the FFI runtime.
#[tokio::test]
async fn request_accept_inherits_overrides_and_captures_origins() {
	crate::ffi::start_host_clock();
	for (override_publish, override_consume) in [(false, false), (true, false), (false, true), (true, true)] {
		let default_publish = MoqOriginProducer::new(MoqOriginConfig::default());
		let default_consume = MoqOriginProducer::new(MoqOriginConfig::default());
		let fresh = MoqOriginProducer::new(MoqOriginConfig::default());
		let publish = override_publish.then(|| fresh.clone());
		let consume = override_consume.then(|| fresh.clone());
		let expected_publish = publish.as_ref().unwrap_or(&default_publish).inner().node();
		let expected_consume = consume.as_ref().unwrap_or(&default_consume).consume();
		let captured = Arc::downgrade(&fresh);
		let server = MoqServer::new(MoqServerConfig {
			bind: Some("127.0.0.1:0".into()),
			tls: localhost_tls(),
			publish: Some(default_publish),
			consume: Some(default_consume),
			..Default::default()
		})
		.unwrap();
		let addr = server.listen().await.unwrap();
		let client = MoqClient::new(MoqClientConfig {
			tls: insecure_tls(),
			bind: Some("127.0.0.1:0".into()),
			once: true,
			..Default::default()
		})
		.unwrap();
		let connecting = client.clone();
		let connect = tokio::spawn(async move { connecting.connect(format!("https://{addr}")).await });
		let request = kio::clock::timeout(TIMEOUT, server.accept())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let (held_tx, held_rx) = tokio::sync::oneshot::channel();
		let (release_tx, release_rx) = tokio::sync::oneshot::channel();
		let holding = request.clone();
		let hold = tokio::spawn(async move {
			holding
				.hold_lock(|| async move {
					let _ = held_tx.send(());
					let _ = release_rx.await;
				})
				.await
		});
		kio::clock::timeout(TIMEOUT, held_rx).await.unwrap().unwrap();
		let accepting = request.clone();
		let accept = spawn_parked(async move { accepting.accept(publish, consume).await }).await;
		drop(fresh);
		if override_publish || override_consume {
			assert!(
				captured.upgrade().is_some(),
				"accept must own the origin arguments while queued"
			);
		}
		release_tx.send(()).unwrap();
		kio::clock::timeout(TIMEOUT, hold).await.unwrap().unwrap().unwrap();
		let session = kio::clock::timeout(TIMEOUT, accept).await.unwrap().unwrap().unwrap();
		let client_session = kio::clock::timeout(TIMEOUT, connect).await.unwrap().unwrap().unwrap();
		assert_eq!(session.publish().inner().node(), expected_publish);

		// Incoming broadcasts reach the selected consume origin, independently
		// of which publish side was selected.
		let announced = expected_consume.announced(MoqAnnounceConfig::default()).unwrap();
		let broadcast = create_announced(&client_session.publish(), "incoming");
		assert_eq!(next_announced(&announced).await.prefix, "incoming");
		if override_publish && override_consume {
			// Both explicit arguments referred to one fresh origin, so the
			// publish handle must see broadcasts arriving on the consume side.
			let shared = session
				.publish()
				.consume()
				.announced(MoqAnnounceConfig::default())
				.unwrap();
			assert_eq!(next_announced(&shared).await.prefix, "incoming");
		}
		assert!(matches!(
			request.accept(None, None).await,
			Err(MoqError::AlreadyResponded)
		));
		broadcast.close().unwrap();
		client_session.cancel(0);
		session.cancel(0);
		server.cancel();
	}
}

#[tokio::test]
async fn request_accept_cancelled_after_cancel() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = server.listen().await.expect("listen failed");

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		once: true,
		..Default::default()
	})
	.unwrap();

	let connecting = client.clone();
	let connect = tokio::spawn(async move { connecting.connect(format!("https://{addr}")).await });

	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("accept timed out")
		.expect("accept errored")
		.expect("accept returned None");

	let (held_tx, held_rx) = tokio::sync::oneshot::channel();
	let (_release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
	let holding = request.clone();
	let hold = tokio::spawn(async move {
		holding
			.hold_lock(|| async move {
				let _ = held_tx.send(());
				let _ = release_rx.await;
			})
			.await
	});
	kio::clock::timeout(TIMEOUT, held_rx).await.unwrap().unwrap();
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let captured = Arc::downgrade(&origin);
	let accepting = request.clone();
	let accept = spawn_parked(async move { accepting.accept(Some(origin), None).await }).await;
	assert!(captured.upgrade().is_some());

	request.cancel();
	assert!(matches!(request.accept(None, None).await, Err(MoqError::Cancelled)));
	assert!(matches!(request.reject(403).await, Err(MoqError::Cancelled)));

	let result = kio::clock::timeout(TIMEOUT, accept).await.unwrap().unwrap();
	assert!(matches!(result, Err(MoqError::Cancelled)));
	let result = kio::clock::timeout(TIMEOUT, hold).await.unwrap().unwrap();
	assert!(matches!(result, Err(MoqError::Cancelled)));
	assert!(
		captured.upgrade().is_none(),
		"cancel must release the queued origin arguments"
	);

	client.cancel();
	let _ = kio::clock::timeout(TIMEOUT, connect).await;
	server.cancel();
}

/// Stopping the runtime is process-wide, so a shutdown scenario runs in a child test process.
///
/// Returns true in the child. In the parent, re-runs this binary filtered to `test` with a
/// marker set, judges its exit, and returns false.
fn shutdown_child(test: &str) -> bool {
	const MARKER: &str = "MOQ_FFI_TEST_SHUTDOWN_CHILD";
	if std::env::var_os(MARKER).is_some() {
		return true;
	}
	let status = std::process::Command::new(std::env::current_exe().unwrap())
		.args(["--exact", &format!("test::{test}")])
		.env(MARKER, "1")
		.status()
		.expect("failed to spawn the child test process");
	assert!(status.success(), "child test process failed: {status}");
	false
}

/// The test host must drain the runtime even when the test never calls shutdown.
#[cfg(unix)]
#[test]
fn test_exit_drains_the_runtime() {
	if !shutdown_child("test_exit_drains_the_runtime") {
		return;
	}

	static TASK: std::sync::OnceLock<tokio::task::JoinHandle<()>> = std::sync::OnceLock::new();
	extern "C" fn check() {
		assert!(TASK.get().unwrap().is_finished(), "runtime still alive at exit");
	}

	// Exit handlers run in reverse order, so register the check before starting the runtime.
	// SAFETY: the callback and the task handle live for the rest of the process.
	assert_eq!(unsafe { libc::atexit(check) }, 0);
	crate::ffi::start_host_clock();
	TASK.set(crate::ffi::runtime().spawn(std::future::pending())).unwrap();
}

#[tokio::test]
async fn shutdown_cancels_and_drops_cleanly() {
	crate::ffi::start_host_clock();
	if !shutdown_child("shutdown_cancels_and_drops_cleanly") {
		return;
	}

	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		publish: Some(server_origin.clone()),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server.accept().await.unwrap().expect("accept returned None");
		request.accept(None, None).await.expect("handshake failed")
	});

	let client_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		consume: Some(client_origin.clone()),
		..Default::default()
	})
	.unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(format!("https://{addr}")))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept timed out")
		.expect("accept task panicked");

	// A track with no frames, so the read parks on the runtime.
	let broadcast = create_announced(&server_origin, "hello");
	let track = broadcast.publish_track("data".into(), None).unwrap();
	let consumer = client_origin.consume();
	let bc = await_announced(&consumer, "hello").await;
	let subscriber = kio::clock::timeout(TIMEOUT, bc.subscribe_track("data".into(), None))
		.await
		.expect("subscribe timed out")
		.expect("subscribe failed");
	let parked = spawn_parked({
		let subscriber = subscriber.clone();
		async move { subscriber.read_frame().await }
	})
	.await;

	crate::moq_ffi_shutdown();
	// Idempotent: the thread is already gone.
	crate::moq_ffi_shutdown();

	// A synchronous call fails like the parked asynchronous ones, on a driver shutdown dropped
	// and on one created after it, which never ran.
	let late = MoqOriginProducer::new(MoqOriginConfig::default());
	let routed = server_origin
		.route("late".into(), MoqRouteOptions::default())
		.map(|_| ());
	let unrun = late.route("late".into(), MoqRouteOptions::default()).map(|_| ());
	assert!(
		matches!(routed, Err(MoqError::Cancelled)) && matches!(unrun, Err(MoqError::Cancelled)),
		"{routed:?} {unrun:?}"
	);

	let parked = kio::clock::timeout(TIMEOUT, parked)
		.await
		.expect("the parked read never resolved")
		.expect("the read task panicked");
	assert!(matches!(parked, Err(MoqError::Cancelled)));
	assert!(matches!(subscriber.read_frame().await, Err(MoqError::Cancelled)));
	let closed = session.closed().await;
	assert!(matches!(closed, Err(MoqError::Cancelled)), "{closed:?}");

	// The interpreter frees these in an arbitrary order during finalization. The session's
	// transport close spawns onto the dead runtime, which must be dropped rather than a panic.
	drop(track);
	drop(broadcast);
	drop(subscriber);
	drop(bc);
	drop(consumer);
	drop(session);
	drop(server_session);
	drop(client);
	drop(server);
	drop(client_origin);
	drop(server_origin);
}

/// A `Task::run` polled in place on a host thread must finish its poll before shutdown stops
/// the drivers: a tokio timer polled after its driver is gone panics.
#[test]
fn shutdown_waits_for_an_in_place_poll() {
	if !shutdown_child("shutdown_waits_for_an_in_place_poll") {
		return;
	}

	crate::ffi::start_host_clock();
	let (entered, entered_rx) = std::sync::mpsc::channel();
	let (release, release_rx) = std::sync::mpsc::channel::<()>();
	let poller = std::thread::spawn(move || -> Result<(), MoqError> {
		let task = crate::ffi::Task::new(());
		let run = task.run(|_| async move {
			entered.send(()).unwrap();
			// Holds this poll open while shutdown starts on another thread.
			release_rx.recv().unwrap();
			// Arms a timer on tokio's host driver, which shutdown must not stop under this poll.
			// The clock never reaches its last instant, so only the shutdown finishes this call.
			kio::clock::sleep_until(kio::clock::now().saturating_add(Duration::MAX)).await;
			unreachable!("the clock reached its last instant")
		});
		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(run)
	});
	entered_rx.recv().unwrap();

	let shutdown = std::thread::spawn(|| crate::moq_ffi_shutdown());

	// A fresh call resolves `Cancelled` on its first poll once shutdown has begun.
	let probe = crate::ffi::Task::new(());
	loop {
		let mut call = std::pin::pin!(probe.run(|_| std::future::pending::<Result<(), MoqError>>()));
		let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
		match call.as_mut().poll(&mut cx) {
			std::task::Poll::Ready(result) => {
				assert!(matches!(result, Err(MoqError::Cancelled)), "{result:?}");
				break;
			}
			std::task::Poll::Pending => std::thread::yield_now(),
		}
	}

	// Shutdown has begun: the held poll now polls its timer.
	release.send(()).unwrap();
	let result = poller.join().expect("the in-place poll panicked");
	assert!(matches!(result, Err(MoqError::Cancelled)), "{result:?}");
	shutdown.join().unwrap();
}

/// A panic under a broadcast's lock fails its later calls rather than panicking again, and a
/// close still ends the broadcast and its tracks for readers.
#[tokio::test]
async fn a_poisoned_broadcast_reports_the_panic_and_still_closes() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("data".into(), None).unwrap();
	let consumer = broadcast.consume_inner().unwrap();

	std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		broadcast.with_state(|_| -> Result<(), MoqError> { panic!("injected panic under the lock") })
	}))
	.unwrap_err();

	let refused = broadcast.publish_track("late".into(), None).map(|_| ());
	assert!(matches!(refused, Err(MoqError::Task { .. })), "{refused:?}");

	let closed = broadcast.close();
	assert!(matches!(closed, Err(MoqError::Task { .. })), "{closed:?}");
	kio::clock::timeout(TIMEOUT, consumer.closed())
		.await
		.expect("the broadcast outlived its close");
	assert!(matches!(track.finish(), Err(MoqError::Closed)));
	broadcast.close().expect("closing again is a no-op");
}

/// The broadcast's current catalog, read on the publish side.
fn published_catalog(
	broadcast: &MoqBroadcastProducer,
) -> moq_mux::catalog::hang::Catalog<moq_mux::catalog::hang::Extra> {
	broadcast.with_state(|state| Ok(state.catalog.snapshot())).unwrap()
}

/// JSON tracks are advertised in the catalog (no `set_catalog_section` needed) and retired on finish.
#[tokio::test]
async fn json_tracks_are_advertised_in_the_catalog() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let snapshot = MoqJsonSnapshotProducer::new(
		&broadcast,
		&broadcast.publish_track("status".into(), Some(timed_info())).unwrap(),
		MoqJsonSnapshotConfig { deltas: true },
	)
	.unwrap();
	let stream = MoqJsonStreamProducer::new(
		&broadcast,
		&broadcast.publish_track("events".into(), Some(timed_info())).unwrap(),
	)
	.unwrap();

	let catalog = published_catalog(&broadcast);
	let entry = catalog.json.tracks.get("status").expect("snapshot track advertised");
	assert_eq!(entry.mode, hang::catalog::Mode::Snapshot);
	let entry = catalog.json.tracks.get("events").expect("stream track advertised");
	assert_eq!(entry.mode, hang::catalog::Mode::Stream);

	snapshot.finish().unwrap();
	let catalog = published_catalog(&broadcast);
	assert!(
		!catalog.json.tracks.contains_key("status"),
		"finished track still advertised"
	);
	assert!(catalog.json.tracks.contains_key("events"));
	stream.finish().unwrap();
	assert!(published_catalog(&broadcast).json.tracks.is_empty());
}

/// A data track from another broadcast is refused, even under a name the catalog already
/// carries, leaving the first entry. The refused track's handle stays open for the caller.
#[tokio::test]
async fn data_tracks_from_another_broadcast_are_refused() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let first = MoqJsonSnapshotProducer::new(
		&broadcast,
		&broadcast.publish_track("state".into(), Some(timed_info())).unwrap(),
		MoqJsonSnapshotConfig { deltas: false },
	)
	.unwrap();
	let other = MoqBroadcastProducer::new().unwrap();
	let track = other.publish_track("state".into(), Some(timed_info())).unwrap();
	for result in [
		MoqJsonStreamProducer::new(&broadcast, &track).map(drop),
		MoqJsonSnapshotProducer::new(&broadcast, &track, MoqJsonSnapshotConfig { deltas: false }).map(drop),
	] {
		assert!(
			matches!(&result, Err(MoqError::Codec { reason }) if reason.contains("another broadcast")),
			"{:?}",
			result.err()
		);
	}
	// A finished track has left its broadcast, so its owner can't be checked.
	let finished = broadcast.publish_track("done".into(), Some(timed_info())).unwrap();
	finished.finish().unwrap();
	assert!(matches!(
		MoqJsonStreamProducer::new(&broadcast, &finished),
		Err(MoqError::Codec { reason }) if reason.contains("finished")
	));
	assert_eq!(track.demand().unwrap().name(), "state");
	assert_eq!(
		published_catalog(&broadcast)
			.json
			.tracks
			.get("state")
			.map(|e| e.mode.clone()),
		Some(hang::catalog::Mode::Snapshot)
	);
	first.finish().unwrap();
}

/// In-memory sessions on `version` whose protocol and origin drivers use the paused test clock.
async fn memory_pair(version: &str) -> (Arc<MoqSession>, Arc<MoqSession>) {
	fn origin() -> crate::origin::Origin {
		let mut config = moq_net::origin::Config::default();
		config.pool = moq_net::cache::Pool::unbounded();
		let (inner, driver) = moq_net::origin::Producer::new(config);
		tokio::spawn(moq_net::clock::run(driver));
		crate::origin::Origin {
			inner,
			driver: Default::default(),
		}
	}
	let a = origin();
	let b = origin();
	let version: moq_net::Version = version.parse().unwrap();
	let mut transport = moq_net::transport::memory::Config::default();
	transport.protocol = Some(version.alpn().into());
	transport.stream_buffer = 1024;
	let (client, server) = moq_net::transport::memory::pair(transport);
	let connect = async {
		let (session, driver) = moq_net::Client::new()
			.with_publisher(&a.inner)
			.with_subscriber(a.inner.clone())
			.with_versions(version.into())
			.connect(kio::clock::Instant::now(), client)
			.await
			.unwrap();
		tokio::spawn(moq_net::clock::run(driver));
		Arc::new(MoqSession::accepted(session, MoqTransport::Unknown, a.clone(), a))
	};
	let accept = async {
		let (session, driver) = moq_net::Server::new()
			.with_publisher(&b.inner)
			.with_subscriber(b.inner.clone())
			.with_versions(version.into())
			.accept(kio::clock::Instant::now(), server)
			.await
			.unwrap();
		tokio::spawn(moq_net::clock::run(driver));
		Arc::new(MoqSession::accepted(session, MoqTransport::Unknown, b.clone(), b))
	};
	tokio::join!(connect, accept)
}

#[tokio::test(start_paused = true)]
async fn shutdown_without_waiter_survives_session_disposal() {
	let (publisher, subscriber) = memory_pair("moq-lite-07").await;
	let broadcast = create_announced(&publisher.publish(), "tail");
	let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
	let remote = await_announced(&subscriber.consume(), "tail").await;
	let reader = remote.subscribe_track("data".into(), None).await.unwrap();
	shutdown_ready(&track, &reader).await;
	let group = track
		.append_group(MoqFrame {
			timestamp: us(1),
			payload: vec![42; 64 * 1024],
		})
		.unwrap();
	group.finish().unwrap();
	track.finish().unwrap();
	// The foreign caller neither polls the result nor retains the session handle.
	publisher.shutdown();
	drop(publisher);
	let frame = reader.read_frame().await.expect("finished tail").expect("last frame");
	assert_eq!(frame.payload, vec![42; 64 * 1024]);
	assert!(reader.read_frame().await.expect("clean end").is_none());
	subscriber.cancel(0);
}

#[tokio::test(start_paused = true)]
async fn shutdown_failure_survives_a_discarded_waiter() {
	let (publisher, subscriber) = memory_pair("moq-lite-07").await;
	let broadcast = create_announced(&publisher.publish(), "live");
	let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
	let remote = await_announced(&subscriber.consume(), "live").await;
	let reader = remote.subscribe_track("data".into(), None).await.unwrap();
	shutdown_ready(&track, &reader).await;
	publisher.shutdown();
	publisher.shutdown();
	let mut waiter = Box::pin(publisher.closed());
	assert!(
		waiter
			.as_mut()
			.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending()
	);
	drop(waiter);
	for _ in 0..2 {
		let error = publisher.closed().await.expect_err("unfinished track must time out");
		assert!(matches!(error, MoqError::Protocol { details } if details.kind == MoqProtocolKind::DeliveryTimeout));
	}
	subscriber.cancel(0);
}

/// A track's reader sees `Closed` when the session under it closes, whichever side closed it.
#[tokio::test(start_paused = true)]
async fn a_closed_session_ends_its_tracks_as_closed() {
	for version in ["moq-lite-07", "moq-transport-18"] {
		for publisher_closes in [false, true] {
			let (publisher, subscriber) = memory_pair(version).await;
			let broadcast = create_announced(&publisher.publish(), "live");
			let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
			let remote = await_announced(&subscriber.consume(), "live").await;
			let reader = remote.subscribe_track("data".into(), None).await.unwrap();
			shutdown_ready(&track, &reader).await;
			match publisher_closes {
				true => publisher.cancel(0),
				false => subscriber.cancel(0),
			}
			let Err(error) = reader.read_frame().await else {
				panic!("{version}: the track outlived its session");
			};
			assert!(
				matches!(error, MoqError::Closed),
				"{version}, publisher_closes={publisher_closes}: {error:?}"
			);
		}
	}
}

/// An accepted session's grant watch ends as a shutdown when the session closes cleanly,
/// whichever side closed it.
#[tokio::test(start_paused = true)]
async fn a_clean_close_ends_the_grant_watch_as_a_shutdown() {
	for closes_watched in [false, true] {
		let (a, b) = memory_pair("moq-lite-07").await;
		let grants = a.grants();
		// The watch reports whatever the session grants first, then ends with the session.
		let ended = tokio::spawn(async move {
			loop {
				if let Err(error) = grants.changed().await {
					return error;
				}
			}
		});
		tokio::task::yield_now().await;
		match closes_watched {
			true => a.cancel(0),
			false => b.cancel(0),
		}
		let error = kio::clock::timeout(TIMEOUT, ended)
			.await
			.expect("the watch ends")
			.unwrap();
		assert!(error.is_shutdown(), "closes_watched={closes_watched}: {error:?}");
	}
}

/// A group read cut by a clean session close is a shutdown too, whichever side closed it.
#[tokio::test(start_paused = true)]
async fn a_closed_session_ends_an_open_group_as_a_shutdown() {
	for version in ["moq-lite-07", "moq-transport-18"] {
		for publisher_closes in [false, true] {
			let (publisher, subscriber) = memory_pair(version).await;
			let broadcast = create_announced(&publisher.publish(), "live");
			let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
			let remote = await_announced(&subscriber.consume(), "live").await;
			let reader = remote.subscribe_track("data".into(), None).await.unwrap();
			let open = track
				.append_group(MoqFrame {
					timestamp: us(1_000),
					payload: b"first".to_vec(),
				})
				.unwrap();
			let group = kio::clock::timeout(TIMEOUT, reader.recv_group())
				.await
				.expect("the open group arrives")
				.expect("recv_group")
				.expect("a group");
			let first = kio::clock::timeout(TIMEOUT, group.read_frame())
				.await
				.expect("first frame")
				.expect("read")
				.expect("frame");
			assert_eq!(first.payload, b"first");
			match publisher_closes {
				true => publisher.cancel(0),
				false => subscriber.cancel(0),
			}
			let read = kio::clock::timeout(TIMEOUT, group.read_frame())
				.await
				.expect("the read ends");
			let Err(error) = read else {
				panic!("{version}: the open group outlived its session");
			};
			assert!(
				error.is_shutdown(),
				"{version}, publisher_closes={publisher_closes}: {error:?}"
			);
			drop(open);
		}
	}
}

/// Real sockets exercise the FFI runtime and both accepted/client session handles.
async fn shutdown_pair() -> (Arc<MoqServer>, Arc<MoqSession>, Arc<MoqSession>) {
	session_pair("moq-lite-07").await
}

/// A server, a client session connected to it on `version`, and the session it accepted.
async fn session_pair(version: &str) -> (Arc<MoqServer>, Arc<MoqSession>, Arc<MoqSession>) {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		versions: vec![version.into()],
		..Default::default()
	})
	.unwrap();
	let addr = server.listen().await.unwrap();
	let accepting = server.clone();
	let accepted = tokio::spawn(async move {
		accepting
			.accept()
			.await
			.unwrap()
			.unwrap()
			.accept(None, None)
			.await
			.unwrap()
	});
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		versions: vec![version.into()],
		bind: Some("127.0.0.1:0".into()),
		once: true,
		..Default::default()
	})
	.unwrap();
	let connected = client.connect(format!("https://{addr}")).await.unwrap();
	(server, connected, accepted.await.unwrap())
}

/// TRACK_INFO holds demand before SUBSCRIBE; receiving a frame proves live delivery started.
async fn shutdown_ready(track: &MoqTrackProducer, reader: &MoqTrackConsumer) {
	let group = track
		.append_group(MoqFrame {
			timestamp: us(0),
			payload: b"ready".to_vec(),
		})
		.unwrap();
	group.finish().unwrap();
	let ready = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("subscription ready")
		.expect("priming read")
		.expect("priming frame");
	assert_eq!(ready.payload, b"ready");
}

#[tokio::test]
async fn shutdown_delivers_the_finished_track() {
	for client_publishes in [false, true] {
		let (server, client, accepted) = kio::clock::timeout(TIMEOUT, shutdown_pair()).await.expect("pair");
		let (publisher, subscriber) = if client_publishes {
			(&client, &accepted)
		} else {
			(&accepted, &client)
		};
		let broadcast = create_announced(&publisher.publish(), "tail");
		let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
		let remote = await_announced(&subscriber.consume(), "tail").await;
		let reader = kio::clock::timeout(TIMEOUT, remote.subscribe_track("data".into(), None))
			.await
			.expect("subscribe")
			.unwrap();
		shutdown_ready(&track, &reader).await;
		let receiving = tokio::spawn(async move {
			let frame = reader.read_frame().await?;
			let end = reader.read_frame().await?;
			Ok::<_, MoqError>((frame, end))
		});
		let closing = publisher.clone();
		kio::clock::timeout(
			TIMEOUT,
			crate::ffi::run(async move {
				let group = track.append_group(MoqFrame {
					timestamp: us(1),
					payload: b"last".to_vec(),
				})?;
				group.finish()?;
				track.finish()?;
				closing.shutdown();
				closing.closed().await?;
				Ok::<(), MoqError>(())
			}),
		)
		.await
		.expect("shutdown")
		.unwrap();
		let (frame, end) = kio::clock::timeout(TIMEOUT, receiving)
			.await
			.expect("read")
			.unwrap()
			.unwrap_or_else(|err| panic!("client_publishes={client_publishes}: tail/end: {err:?}"));
		assert_eq!(frame.unwrap().payload, b"last");
		assert!(end.is_none());
		client.cancel(0);
		accepted.cancel(0);
		server.cancel();
	}
}

#[tokio::test]
async fn shutdown_times_out_on_an_unfinished_track() {
	for client_publishes in [false, true] {
		let (server, client, accepted) = kio::clock::timeout(TIMEOUT, shutdown_pair()).await.expect("pair");
		let (publisher, subscriber) = if client_publishes {
			(&client, &accepted)
		} else {
			(&accepted, &client)
		};
		let broadcast = create_announced(&publisher.publish(), "live");
		let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
		let remote = await_announced(&subscriber.consume(), "live").await;
		let reader = kio::clock::timeout(TIMEOUT, remote.subscribe_track("data".into(), None))
			.await
			.expect("subscribe")
			.unwrap();
		shutdown_ready(&track, &reader).await;
		let receiving = tokio::spawn(async move { reader.read_frame().await });
		let start = kio::clock::Instant::now();
		let mut closed = Box::pin(publisher.closed());
		assert!(
			closed
				.as_mut()
				.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
				.is_pending()
		);
		publisher.shutdown();
		let err = kio::clock::timeout(TIMEOUT, closed)
			.await
			.expect("shutdown")
			.expect_err("unfinished track must time out");
		// The FFI runtime owns real sockets and cannot share a paused test clock.
		// A lower bound still rejects an immediate bail without depending on scheduler latency.
		assert!(
			start.elapsed() >= Duration::from_secs(1),
			"gave up draining after {:?}",
			start.elapsed()
		);
		assert!(
			matches!(err, MoqError::Protocol { details } if details.kind == crate::error::MoqProtocolKind::DeliveryTimeout)
		);
		let _ = kio::clock::timeout(TIMEOUT, receiving).await.unwrap().unwrap();
		client.cancel(0);
		accepted.cancel(0);
		server.cancel();
	}
}

/// An ascending subscription reaching back over a cached backlog reads it oldest first,
/// and the order and ranges reach moq-net as asked.
#[tokio::test]
async fn ascending_subscription_reads_a_cached_backlog_oldest_first() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	for timestamp_us in [0, 1_000, 2_000] {
		let group = track
			.append_group(MoqFrame {
				payload: b"x".to_vec(),
				timestamp: us(timestamp_us),
			})
			.unwrap();
		group.finish().unwrap();
	}

	let subscription = MoqSubscription {
		delay: MoqDelay {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(10)),
		},
		ranges: Some(vec![MoqRange {
			start: Some(MoqTimestamp::unscaled(0)),
			order: Some(MoqOrder::Ascending),
			..Default::default()
		}]),
	};
	let converted = moq_net::track::Subscription::try_from(subscription.clone()).unwrap();
	assert_eq!(
		converted.ranges,
		vec![moq_net::track::Range::from(moq_net::track::Start::Time(0)).with_order(moq_net::track::Order::Ascending)]
	);

	let consumer = track.consume(Some(subscription)).unwrap();
	let mut starts = Vec::new();
	for _ in 0..3 {
		let group = kio::clock::timeout(TIMEOUT, consumer.recv_group())
			.await
			.expect("timed out waiting for a cached group")
			.unwrap()
			.expect("expected a group");
		starts.push(group.start());
	}
	assert_eq!(starts, vec![0, 1_000, 2_000]);
}

/// A range with no start is placed by the delay: a stated zero `min` joins at the latest group,
/// and an unstated one reaches back as far as `max` allows.
#[tokio::test]
async fn delay_min_places_a_range_with_no_start() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	for timestamp_us in [0, 1_000, 2_000] {
		let group = track
			.append_group(MoqFrame {
				payload: b"x".to_vec(),
				timestamp: us(timestamp_us),
			})
			.unwrap();
		group.finish().unwrap();
	}

	let first = async |min| {
		let consumer = track
			.consume(Some(MoqSubscription {
				delay: MoqDelay { min, max: None },
				ranges: Some(vec![MoqRange {
					order: Some(MoqOrder::Ascending),
					..Default::default()
				}]),
			}))
			.unwrap();
		kio::clock::timeout(TIMEOUT, consumer.recv_group())
			.await
			.expect("timed out waiting for a cached group")
			.unwrap()
			.expect("expected a group")
			.start()
	};
	assert_eq!(first(Some(Duration::ZERO)).await, 2_000, "a live join");
	assert_eq!(first(None).await, 0, "everything still fresh");
}

/// Wait until `session` grants `want`, following its changes.
async fn await_grant(session: &MoqSession, want: crate::auth::MoqGrant) {
	// A fresh consumer starts from the grant as it is now, so `changed` follows from there.
	let grants = session.grants();
	let mut current = grants.grant();
	kio::clock::timeout(TIMEOUT, async {
		while current.as_ref() != Some(&want) {
			current = grants.changed().await.expect("grant watch ended");
		}
	})
	.await
	.unwrap_or_else(|_| panic!("timed out waiting for {want:?}, last {current:?}"));
}

fn grant(publish: &[&str], subscribe: &[&str]) -> crate::auth::MoqGrant {
	let patterns = |patterns: &[&str]| patterns.iter().map(|p| p.to_string()).collect();
	crate::auth::MoqGrant {
		publish: patterns(publish),
		subscribe: patterns(subscribe),
		expires: None,
	}
}

/// The peer's answer to the tokens set last.
async fn answered(session: &MoqSession) -> Result<(), MoqError> {
	let tokens = session.tokens().expect("a client session has tokens");
	kio::clock::timeout(TIMEOUT, tokens.answered())
		.await
		.expect("the tokens were never answered")
}

/// Both sides of a lite-07 session read the grant their peer gave them, and a peer that verifies
/// no tokens of its own refuses another one as unsupported.
#[tokio::test]
async fn auth_reads_the_peer_grant() {
	let (server, client, accepted) = kio::clock::timeout(TIMEOUT, session_pair("moq-lite-07"))
		.await
		.expect("pair");

	// Each side's origins span the root, so its peer grants it everything.
	await_grant(&client, grant(&[""], &[""])).await;
	await_grant(&accepted, grant(&[""], &[""])).await;
	assert!(accepted.tokens().is_none(), "an accepted session presents no tokens");

	// The live session was dialed without a credential, so this one rides AUTH.
	let tokens = client.tokens().unwrap();
	tokens.set(vec!["extra".into()]).unwrap();
	let err = answered(&client)
		.await
		.expect_err("the default acceptor refuses a token");
	assert!(matches!(err, MoqError::Unsupported), "refusal: {err:?}");
	assert_eq!(
		client.grants().grant(),
		Some(grant(&[""], &[""])),
		"a refusal leaves the union"
	);

	client.cancel(0);
	accepted.cancel(0);
	server.cancel();
}

/// A live session without AUTH (moq-lite before 07) has nothing to carry a new token on, so the
/// answer is that the session cannot carry it.
#[tokio::test]
async fn auth_refuses_a_token_nothing_carries() {
	let (server, client, accepted) = kio::clock::timeout(TIMEOUT, session_pair("moq-lite-06"))
		.await
		.expect("pair");
	client.tokens().unwrap().set(vec!["extra".into()]).unwrap();
	let err = answered(&client).await.expect_err("a token nothing carries is refused");
	assert!(matches!(err, MoqError::Unsupported), "refusal: {err:?}");
	for session in [&client, &accepted] {
		assert_eq!(session.grants().grant(), None, "no AUTH, no grant");
	}

	client.cancel(0);
	accepted.cancel(0);
	server.cancel();
}

/// A replacement token joins the union once answered, leaves it when replaced, and a
/// refusal carries the peer's code. Each grant consumer follows the changes on its own.
#[tokio::test]
async fn auth_tokens_join_and_leave_the_union() {
	crate::ffi::start_host_clock();
	let version: moq_net::Version = "moq-lite-07".parse().unwrap();
	let mut config = moq_tokio::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.version = vec![version];
	let mut listener = config.init(Default::default()).unwrap().listen().await.unwrap();
	let addr = listener.tcp_local_addr().unwrap();

	let publish = |prefix: &str| {
		let mut grant = moq_net::auth::Grant::default();
		grant.publish = prefix.parse::<moq_net::Prefix>().unwrap().into();
		grant
	};
	let serving = tokio::spawn(async move {
		let mut request = listener.accept().await.expect("accept");
		let mut requests = request.requests();
		let session = request.ok().await.unwrap();
		let mut issued = Vec::new();
		while let Some(request) = requests.next().await {
			match request.token().as_ref() {
				b"" => issued.push(request.accept(publish("setup"))),
				b"extra" => issued.push(request.accept(publish("extra"))),
				_ => request.reject(moq_net::SessionError::Unauthorized, "unknown token"),
			}
		}
		drop((session, issued));
	});

	let client = MoqClient::new(MoqClientConfig {
		versions: vec!["moq-lite-07".into()],
		bind: Some("127.0.0.1:0".into()),
		once: true,
		..Default::default()
	})
	.unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(format!("tcp://{addr}")))
		.await
		.expect("connect timed out")
		.unwrap();
	await_grant(&session, grant(&["setup"], &[])).await;
	// A second consumer watches on its own and starts from the grant it was made with.
	let watcher = session.grants();
	// The session was dialed without a credential, so the empty set is already answered.
	answered(&session).await.expect("no tokens to refuse");

	let tokens = session.tokens().unwrap();
	tokens.set(vec!["extra".into()]).unwrap();
	answered(&session).await.expect("the extra token was refused");
	// Prefixes are kept sorted.
	await_grant(&session, grant(&["extra", "setup"], &[])).await;
	let seen = kio::clock::timeout(TIMEOUT, watcher.changed())
		.await
		.expect("the second consumer sees the change")
		.unwrap();
	assert_eq!(seen, Some(grant(&["extra", "setup"], &[])));

	// A refused replacement still withdraws the token it replaces.
	tokens.set(vec!["bogus".into()]).unwrap();
	let refused = answered(&session).await.expect_err("refused");
	assert_protocol(
		&refused,
		crate::error::MoqErrorScope::Session,
		MoqProtocolKind::Unauthorized,
	);
	await_grant(&session, grant(&["setup"], &[])).await;

	session.cancel(0);
	kio::clock::timeout(TIMEOUT, serving)
		.await
		.expect("server ended")
		.unwrap();
}

/// A TCP server for one session on `version` whose test answers every non-empty token the
/// client presents, in band or on a request. Declines Solicit, so on moq-transport only
/// requests carry tokens.
async fn token_server(
	version: &str,
) -> (
	std::net::SocketAddr,
	tokio::sync::mpsc::UnboundedReceiver<moq_net::auth::Request>,
	tokio::task::JoinHandle<()>,
	tokio::sync::oneshot::Receiver<()>,
) {
	let version: moq_net::Version = version.parse().unwrap();
	let mut config = moq_tokio::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.version = vec![version];
	config.decline_solicit = true;
	let mut listener = config.init(Default::default()).unwrap().listen().await.unwrap();
	let addr = listener.tcp_local_addr().unwrap();
	let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
	let (accepted_tx, accepted) = tokio::sync::oneshot::channel();
	let serving = tokio::spawn(async move {
		let mut request = listener.accept().await.expect("accept");
		let mut requests = request.requests();
		let (sink, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		let session = request.with_subscriber(sink).ok().await.unwrap();
		let _ = accepted_tx.send(());
		let mut setup = Vec::new();
		while let Some(request) = requests.next().await {
			if request.token().is_empty() {
				setup.push(request.accept(moq_net::auth::Grant::all()));
			} else if tx.send(request).is_err() {
				break;
			}
		}
		drop((session, setup));
	});
	(addr, rx, serving, accepted)
}

/// Dial `addr` once over TCP on `version`.
async fn token_client(addr: std::net::SocketAddr, version: &str) -> Arc<MoqSession> {
	crate::ffi::start_host_clock();
	let client = MoqClient::new(MoqClientConfig {
		versions: vec![version.into()],
		bind: Some("127.0.0.1:0".into()),
		once: true,
		..Default::default()
	})
	.unwrap();
	kio::clock::timeout(TIMEOUT, client.connect(format!("tcp://{addr}")))
		.await
		.expect("connect timed out")
		.unwrap()
}

/// The next token the client presented.
async fn next_token(
	tokens: &mut tokio::sync::mpsc::UnboundedReceiver<moq_net::auth::Request>,
) -> moq_net::auth::Request {
	kio::clock::timeout(TIMEOUT, tokens.recv())
		.await
		.expect("no token presented")
		.expect("the server ended")
}

/// A refusal or revocation belongs only to the token the peer answered.
#[tokio::test]
async fn token_watch_follows_individual_verdicts() {
	use crate::auth::MoqTokenVerdict;

	let (addr, mut requests, serving, _) = token_server("moq-lite-07").await;
	let session = token_client(addr, "moq-lite-07").await;
	let tokens = session.tokens().unwrap();
	assert!(matches!(tokens.watch(String::new()), Err(MoqError::Config { .. })));
	let first = tokens.watch("first".into()).unwrap();
	let second = tokens.watch("second".into()).unwrap();
	let refused = tokens.watch("refused".into()).unwrap();
	let idle = tokens.watch("idle".into()).unwrap();
	let cancelled = tokens.watch("first".into()).unwrap();
	cancelled.cancel();
	assert!(matches!(cancelled.changed().await, Err(MoqError::Cancelled)));
	for watch in [&first, &refused, &idle] {
		assert!(matches!(watch.status().verdict, MoqTokenVerdict::Pending));
	}
	assert_eq!(first.status().grant, None);

	let mut configured = Vec::new();
	let mut issue = async |name: &str| {
		configured.push(name.to_owned());
		tokens.set(configured.clone()).unwrap();
		let request = next_token(&mut requests).await;
		assert_eq!(request.token().as_ref(), name.as_bytes());
		request
	};
	let mut limited = moq_net::auth::Grant::default();
	limited.publish = "one".parse::<moq_net::Prefix>().unwrap().into();
	let issued = issue("first").await.accept(limited);
	answered(&session).await.unwrap();
	assert_eq!(first.status().grant, Some(grant(&["one"], &[])));
	let granted = kio::clock::timeout(TIMEOUT, first.changed()).await.unwrap().unwrap();
	assert!(matches!(granted.verdict, MoqTokenVerdict::Granted));
	assert_eq!(granted.grant, Some(grant(&["one"], &[])));
	let _other = issue("second").await.accept(moq_net::auth::Grant::all());
	answered(&session).await.unwrap();
	// Start after the answer. The next call below must park instead of replaying the grant.
	assert_eq!(second.status().grant, Some(grant(&[""], &[""])));
	let granted = kio::clock::timeout(TIMEOUT, second.changed()).await.unwrap().unwrap();
	assert!(matches!(granted.verdict, MoqTokenVerdict::Granted));

	issue("refused").await.reject(moq_net::SessionError::Unauthorized, "no");
	let denied = kio::clock::timeout(TIMEOUT, refused.changed()).await.unwrap().unwrap();
	let MoqTokenVerdict::Refused { error } = denied.verdict else {
		panic!("expected refusal: {denied:?}");
	};
	assert_protocol(
		&error,
		crate::error::MoqErrorScope::Session,
		MoqProtocolKind::Unauthorized,
	);
	assert_eq!(denied.grant, None);
	assert_eq!(first.status().grant, Some(grant(&["one"], &[])));

	issued.revoke(moq_net::SessionError::Expired, "expired");
	// AUTH_ERROR removes the grant before the stream driver records its terminal verdict.
	let mut revoked = kio::clock::timeout(TIMEOUT, first.changed()).await.unwrap().unwrap();
	if matches!(revoked.verdict, MoqTokenVerdict::Granted) {
		assert_eq!(revoked.grant, None);
		revoked = kio::clock::timeout(TIMEOUT, first.changed()).await.unwrap().unwrap();
	}
	let MoqTokenVerdict::Refused { error } = revoked.verdict else {
		panic!("expected revocation: {revoked:?}");
	};
	assert_protocol(&error, crate::error::MoqErrorScope::Session, MoqProtocolKind::Expired);
	assert_eq!(revoked.grant, None);
	assert!(matches!(second.status().verdict, MoqTokenVerdict::Granted));

	let parked = spawn_parked({
		let second = second.clone();
		async move { second.changed().await }
	})
	.await;
	second.cancel();
	assert!(matches!(
		kio::clock::timeout(TIMEOUT, parked).await.unwrap().unwrap(),
		Err(MoqError::Cancelled)
	));
	assert!(matches!(second.changed().await, Err(MoqError::Cancelled)));
	assert_eq!(second.status().grant, Some(grant(&[""], &[""])));

	session.cancel(0);
	assert!(matches!(
		kio::clock::timeout(TIMEOUT, idle.changed()).await.unwrap(),
		Err(MoqError::Closed)
	));
	kio::clock::timeout(TIMEOUT, serving).await.unwrap().unwrap();
}

/// On moq-lite 07 a credential's answer is the peer's AUTH verdict, and cancelling one the
/// peer holds withdraws it and ends the wait.
#[tokio::test]
async fn a_credential_is_answered_over_auth_and_cancelled_while_held() {
	let (addr, mut tokens, serving, _) = token_server("moq-lite-07").await;
	let session = token_client(addr, "moq-lite-07").await;
	assert!(matches!(
		session.credential(String::new()),
		Err(MoqError::Config { .. })
	));

	let granted = session.credential("granted".into()).unwrap();
	let request = next_token(&mut tokens).await;
	assert_eq!(request.token().as_ref(), b"granted");
	let _issued = request.accept(moq_net::auth::Grant::all());
	kio::clock::timeout(TIMEOUT, granted.answered()).await.unwrap().unwrap();

	let refused = session.credential("refused".into()).unwrap();
	next_token(&mut tokens)
		.await
		.reject(moq_net::SessionError::Unauthorized, "no");
	let err = kio::clock::timeout(TIMEOUT, refused.answered())
		.await
		.unwrap()
		.expect_err("refused");
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Session,
		MoqProtocolKind::Unauthorized,
	);

	let held = session.credential("held".into()).unwrap();
	let request = next_token(&mut tokens).await;
	let waiting = tokio::spawn({
		let held = held.clone();
		async move { held.answered().await }
	});
	held.cancel();
	let result = kio::clock::timeout(TIMEOUT, waiting).await.unwrap().unwrap();
	assert!(matches!(result, Err(MoqError::Cancelled)), "{result:?}");
	kio::clock::timeout(TIMEOUT, request.closed())
		.await
		.expect("cancelling withdraws the token");
	let route = session
		.publish()
		.route(
			"room/x".into(),
			MoqRouteOptions {
				hidden: true,
				..Default::default()
			},
		)
		.unwrap();
	assert!(matches!(route.set_auth(Some(held.clone())), Err(MoqError::Cancelled)));

	session.cancel(0);
	kio::clock::timeout(TIMEOUT, serving)
		.await
		.expect("server ended")
		.unwrap();
}

/// On moq-lite before 07 nothing can carry a credential.
#[tokio::test]
async fn a_credential_without_auth_is_unsupported() {
	let (addr, _tokens, serving, accepted) = token_server("moq-lite-06").await;
	let session = token_client(addr, "moq-lite-06").await;
	// The verdict is local and the client's Connected precedes its SETUP reaching the server,
	// so wait for the server's accept: cancelling earlier leaves it waiting to accept.
	kio::clock::timeout(TIMEOUT, accepted)
		.await
		.expect("server accepted")
		.unwrap();
	let credential = session.credential("token".into()).unwrap();
	let err = kio::clock::timeout(TIMEOUT, credential.answered())
		.await
		.unwrap()
		.expect_err("unsupported");
	assert!(matches!(err, MoqError::Unsupported), "{err:?}");
	session.cancel(0);
	kio::clock::timeout(TIMEOUT, serving)
		.await
		.expect("server ended")
		.unwrap();
}

/// On moq-transport a route's and a claim's credentials ride their announcements, and
/// swapping one renews the request, withdrawing the old token.
#[tokio::test]
async fn route_and_claim_credentials_ride_the_moq_transport_announce() {
	let (addr, mut tokens, serving, _) = token_server("moq-transport-18").await;
	let session = token_client(addr, "moq-transport-18").await;
	let hidden = || MoqRouteOptions {
		hidden: true,
		..Default::default()
	};

	let first = session.credential("first".into()).unwrap();
	kio::clock::timeout(TIMEOUT, first.answered()).await.unwrap().unwrap();
	let route = session.publish().route("room/x".into(), hidden()).unwrap();
	route.set_auth(Some(first.clone())).unwrap();
	first.cancel();
	route.announce().unwrap();
	let presented = next_token(&mut tokens).await;
	assert_eq!(
		presented.token().as_ref(),
		b"first",
		"the route keeps its own reference"
	);
	let presented = presented.accept(moq_net::auth::Grant::all());

	let second = session.credential("second".into()).unwrap();
	route.set_auth(Some(second)).unwrap();
	let renewed = next_token(&mut tokens).await;
	assert_eq!(renewed.token().as_ref(), b"second");
	let _renewed = renewed.accept(moq_net::auth::Grant::all());
	kio::clock::timeout(TIMEOUT, presented.closed())
		.await
		.expect("the old token is withdrawn");

	let claimed = session.credential("claimed".into()).unwrap();
	let claim = session.publish().claim("live".into(), hidden()).unwrap();
	claim.set_auth(Some(claimed)).unwrap();
	claim.announce().unwrap();
	let presented = next_token(&mut tokens).await;
	assert_eq!(presented.token().as_ref(), b"claimed");
	let presented = presented.accept(moq_net::auth::Grant::all());
	claim.set_auth(None).unwrap();
	kio::clock::timeout(TIMEOUT, presented.closed())
		.await
		.expect("None announces under the session's scope");

	route.cancel();
	claim.cancel();
	session.cancel(0);
	kio::clock::timeout(TIMEOUT, serving)
		.await
		.expect("server ended")
		.unwrap();
}

/// A time start is the group containing it and a time end includes the groups starting at or
/// before it, so a former exclusive end at `t` is `Time(t - 1)`. A scale-less track
/// compares a time with bare starts. Its time is unscaled, in the track's timescale: a scaled
/// one is refused rather than read in units the subscription can't check.
#[tokio::test]
async fn range_times_select_the_containing_groups() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	for timestamp_us in [0, 1_000, 2_000, 3_000] {
		// Each group starts at its frame's time, in the track's microseconds.
		let group = track
			.append_group(MoqFrame {
				payload: b"x".to_vec(),
				timestamp: us(timestamp_us),
			})
			.unwrap();
		group.finish().unwrap();
	}

	let time = |timestamp_us| Some(MoqTimestamp::unscaled(timestamp_us));
	let subscription = |ranges| MoqSubscription {
		delay: MoqDelay {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(10)),
		},
		ranges,
	};
	let between = |start, end: Option<u64>| {
		subscription(Some(vec![MoqRange {
			start: time(start),
			end: end.and_then(time),
			order: Some(MoqOrder::Ascending),
			..Default::default()
		}]))
	};
	let scaled = MoqRange {
		start: Some(us(1_500)),
		end: None,
		..Default::default()
	};
	assert!(matches!(
		scaled.resolve(),
		Err(MoqError::Protocol { details }) if details.kind == MoqProtocolKind::TimestampMismatch
	));
	let scaled_end = MoqRange {
		start: None,
		end: Some(us(1_500)),
		..Default::default()
	};
	assert!(matches!(
		scaled_end.resolve(),
		Err(MoqError::Protocol { details }) if details.kind == MoqProtocolKind::TimestampMismatch
	));
	// No start is the range a subscription's delay places.
	let joined = MoqRange {
		start: None,
		end: None,
		..Default::default()
	};
	assert_eq!(joined.resolve().unwrap(), moq_net::track::Range::ALL);

	// Every group a read hands out before it ends, by start. Start order ends at the first
	// group past the range, where arrival order waits for a straggler until it ages out.
	let starts = async |subscription| {
		let consumer = track.consume(Some(subscription)).unwrap();
		let mut starts = Vec::new();
		while let Some(group) = kio::clock::timeout(TIMEOUT, consumer.next_group())
			.await
			.expect("timed out waiting for a cached group")
			.unwrap()
		{
			starts.push(group.start());
		}
		starts
	};
	assert_eq!(starts(between(1_500, Some(2_000))).await, vec![1_000, 2_000]);
	// What a former exclusive end at 2000 becomes: every group starting before 2000.
	let migrated = MoqRange {
		start: time(1_500),
		end: time(1_999),
		..Default::default()
	};
	assert_eq!(
		migrated.resolve().unwrap(),
		moq_net::track::Range::from(moq_net::track::Start::Time(1_500)).with_end(1_999)
	);
	// An exclusive end at 0 asked for nothing: an empty list, unlike the omitted default.
	assert_eq!(starts(subscription(Some(Vec::new()))).await, Vec::<u64>::new());

	let open = track.consume(Some(subscription(None))).unwrap();
	kio::clock::timeout(TIMEOUT, open.next_group())
		.await
		.expect("timed out waiting for a cached group")
		.unwrap()
		.expect("omitted ranges read the track");

	let untimed = broadcast
		.publish_track(
			"status".into(),
			Some(MoqTrackInfo {
				timescale: None,
				..timed_info()
			}),
		)
		.unwrap();
	let consumer = untimed.consume(None).unwrap();
	consumer.update(between(0, None)).unwrap();
}

// Frame-only controls keep checking payloads independently of the breaks between frames.
async fn next_encoded_frame(consumer: &MoqMediaTrackConsumer) -> Result<Option<MoqMediaFrame>, MoqError> {
	loop {
		match consumer.next().await? {
			Some(MoqMediaRead::Frame { frame }) => return Ok(Some(frame)),
			Some(MoqMediaRead::Gap { .. } | MoqMediaRead::End { .. } | MoqMediaRead::Unknown) => continue,
			None => return Ok(None),
		}
	}
}

/// Drives reads through uniffi's `RustFuture` the way a foreign binding does.
mod rust_future {
	use std::sync::{Condvar, Mutex};

	use uniffi::{Handle, LiftArgsError, RustFuturePoll};

	use crate::error::MoqError;
	use crate::media::MoqFrame;

	/// Each continuation uniffi called, by the `data` its poll was given.
	static CONTINUATIONS: Mutex<Vec<(u64, RustFuturePoll)>> = Mutex::new(Vec::new());
	/// Notified on each continuation.
	static CALLED: Condvar = Condvar::new();

	extern "C" fn continuation(data: u64, poll: RustFuturePoll) {
		CONTINUATIONS.lock().unwrap().push((data, poll));
		CALLED.notify_all();
	}

	/// Wait for a continuation for `data`, then take every one called for it.
	fn wait_called(data: u64) -> Vec<RustFuturePoll> {
		let continuations = CONTINUATIONS.lock().unwrap();
		let (continuations, timeout) = CALLED
			.wait_timeout_while(continuations, super::TIMEOUT, |continuations| {
				!continuations.iter().any(|(d, _)| *d == data)
			})
			.unwrap();
		assert!(!timeout.timed_out(), "the read never woke");
		drop(continuations);
		called(data)
	}

	/// Take the continuations called for `data`.
	fn called(data: u64) -> Vec<RustFuturePoll> {
		let mut continuations = CONTINUATIONS.lock().unwrap();
		let (called, rest) = continuations.drain(..).partition(|(d, _)| *d == data);
		*continuations = rest;
		called.into_iter().map(|(_, poll)| poll).collect::<Vec<_>>()
	}

	/// A read as a foreign future, resolving to the frame's payload.
	pub(super) struct Read {
		handle: Handle,
		data: u64,
	}

	impl Read {
		pub(super) fn start<F>(read: F, data: u64) -> Self
		where
			F: Future<Output = Result<Option<MoqFrame>, MoqError>> + Send + 'static,
		{
			let handle = uniffi::rust_future_new(
				async move {
					let frame = read.await.expect("read failed").expect("read ended");
					Ok::<u8, LiftArgsError>(frame.payload[0])
				},
				crate::UniFfiTag,
			);
			let read = Self { handle, data };
			read.poll();
			read
		}

		fn poll(&self) {
			// SAFETY: the handle is live until `Drop` frees it.
			unsafe { uniffi::rust_future_poll::<u8>(self.handle.clone(), continuation, self.data) }
		}

		/// Whether the read is still parked: no continuation since its last poll.
		pub(super) fn parked(&self) -> bool {
			called(self.data).is_empty()
		}

		/// Stop polling without freeing, which is all `rust_future_cancel` does: Kotlin and Swift
		/// leave this window open until they free the future.
		pub(super) fn cancel(&self) {
			// SAFETY: the handle is live until `Drop` frees it.
			unsafe { uniffi::rust_future_cancel::<u8>(self.handle.clone()) };
			assert_eq!(
				called(self.data),
				[RustFuturePoll::Ready],
				"cancel resolves the continuation"
			);
		}

		/// Poll on every wake until ready, then complete the read.
		pub(super) fn finish(&self) -> u8 {
			while !wait_called(self.data).contains(&RustFuturePoll::Ready) {
				self.poll();
			}
			let mut status = uniffi::RustCallStatus::default();
			// SAFETY: the handle is live, and its continuation reported it ready.
			let value = unsafe { uniffi::rust_future_complete::<u8>(self.handle.clone(), &mut status) };
			assert_eq!(status.code, uniffi::RustCallStatusCode::Success);
			value
		}
	}

	impl Drop for Read {
		fn drop(&mut self) {
			// SAFETY: freed once, here.
			unsafe { uniffi::rust_future_free::<u8>(self.handle.clone()) };
		}
	}
}

/// A read the foreign side cancelled but has not freed yet holds nothing the next read on the
/// same handle needs, so the next read resolves while the first is still allocated.
fn cancelled_unfreed_read_does_not_block_the_next<F, Fut>(read: F, write: impl FnOnce(), data: u64)
where
	F: Fn() -> Fut,
	Fut: Future<Output = Result<Option<MoqFrame>, MoqError>> + Send + 'static,
{
	let first = rust_future::Read::start(read(), data);
	assert!(first.parked(), "the first read parks");
	first.cancel();

	let second = rust_future::Read::start(read(), data + 1);
	write();
	assert_eq!(
		second.finish(),
		7,
		"the second read gets the frame written after the cancel"
	);
	drop(second);
	drop(first);
}

#[test]
fn raw_read_frame_cancelled_unfreed_does_not_block_the_next() {
	let (_broadcast, track, consumer) = raw_track();
	cancelled_unfreed_read_does_not_block_the_next(
		|| {
			let consumer = consumer.clone();
			async move { consumer.read_frame().await }
		},
		|| track.write_frame(group_frame(&[7])).unwrap(),
		100,
	);
}

#[test]
fn raw_group_read_frame_cancelled_unfreed_does_not_block_the_next() {
	let (_broadcast, track, _consumer) = raw_track();
	let group = track.append_group(group_frame(&[7])).unwrap();
	let consumer = group.consume().unwrap();
	let read = || {
		let consumer = consumer.clone();
		async move { consumer.read_frame().await }
	};
	assert_eq!(
		rust_future::Read::start(read(), 199).finish(),
		7,
		"frame 0 reads at once"
	);
	cancelled_unfreed_read_does_not_block_the_next(read, || group.write_frame(group_frame(&[7])).unwrap(), 200);
}

/// A `read_frame` parked on a group whose first frame is still arriving moves on when
/// `next_group` takes that group from it, rather than waiting for a frame it no longer reads.
#[tokio::test]
async fn raw_read_frame_moves_on_when_next_group_takes_its_group() {
	let (_broadcast, track, consumer) = streaming_track_with(Some(MoqSubscription {
		delay: MoqDelay { min: None, max: None },
		..moq_subscription_defaults()
	}));

	let open = open_frame(&track, 0, 1);
	let read = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.read_frame().await }).await
	};
	wait_group_acquired(open.group().demand()).await;
	assert!(!read.is_finished(), "the open group has no whole frame yet");

	let taken = kio::clock::timeout(TIMEOUT, consumer.next_group())
		.await
		.expect("next_group timed out")
		.unwrap()
		.expect("expected the open group");
	assert_eq!(taken.start(), 0);

	let later = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"later".as_slice(),
		))
		.unwrap();
	later.finish().unwrap();
	let frame = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("the parked read_frame never moved on")
		.expect("read task panicked")
		.unwrap()
		.expect("expected the later group's frame");
	assert_eq!(frame.payload, b"later");
	drop(open);
}

/// An unconfined host can resume a parked read on the thread closing the broadcast.
#[test]
fn broadcast_close_allows_inline_reader_reentry() {
	struct Inline(std::sync::Mutex<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>>);
	impl std::task::Wake for Inline {
		fn wake(self: Arc<Self>) {
			// Ignore a self-wake while the read completes.
			if let Ok(mut read) = self.0.try_lock() {
				let waker = std::task::Waker::from(self.clone());
				let _ = read.as_mut().poll(&mut std::task::Context::from_waker(&waker));
			}
		}
	}

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("data".into(), None).unwrap();
	let reader = track.consume(None).unwrap();
	let callback = broadcast.clone();
	let (done, resumed) = std::sync::mpsc::channel();
	let inline = Arc::new(Inline(std::sync::Mutex::new(Box::pin(async move {
		assert!(reader.read_frame().await.is_err());
		assert!(callback.state.try_lock().is_ok(), "broadcast locked during reader wake");
		assert!(matches!(callback.consume(), Err(MoqError::Closed)));
		callback.close().unwrap();
		done.send(std::thread::current().id()).unwrap();
	}))));
	let waker = std::task::Waker::from(inline.clone());
	assert!(
		inline
			.0
			.lock()
			.unwrap()
			.as_mut()
			.poll(&mut std::task::Context::from_waker(&waker))
			.is_pending()
	);
	broadcast.close().unwrap();
	assert_eq!(resumed.try_recv().unwrap(), std::thread::current().id());
}

/// UniFFI's waker runs the foreign continuation on the waking thread, and a binding may poll
/// the woken call right there. `next_group` taking a parked `read_frame`'s group wakes that
/// read, so it must have released the track's state by then, or the inline poll deadlocks.
#[tokio::test]
async fn raw_next_group_wakes_read_frame_after_unlocking() {
	type Read = std::pin::Pin<Box<dyn Future<Output = Result<Option<MoqFrame>, MoqError>> + Send>>;

	/// Polls its read inline on every wake, as an unconfined coroutine would.
	struct Inline {
		read: std::sync::Mutex<Read>,
		polls: std::sync::atomic::AtomicUsize,
	}
	impl Inline {
		fn poll(self: &Arc<Self>) -> std::task::Poll<Result<Option<MoqFrame>, MoqError>> {
			// The read wakes itself while it ends; that wake has nothing left to poll.
			let Ok(mut read) = self.read.try_lock() else {
				return std::task::Poll::Pending;
			};
			self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			let waker = std::task::Waker::from(self.clone());
			read.as_mut().poll(&mut std::task::Context::from_waker(&waker))
		}
	}
	impl std::task::Wake for Inline {
		fn wake(self: Arc<Self>) {
			let _ = self.poll();
		}
	}

	let (_broadcast, track, consumer) = streaming_track_with(Some(MoqSubscription {
		delay: MoqDelay { min: None, max: None },
		..moq_subscription_defaults()
	}));
	let open = open_frame(&track, 0, 1);

	let reader = consumer.clone();
	let inline = Arc::new(Inline {
		read: std::sync::Mutex::new(Box::pin(async move { reader.read_frame().await })),
		polls: Default::default(),
	});
	assert!(inline.poll().is_pending(), "the open group has no frame yet");

	let taken = kio::clock::timeout(TIMEOUT, consumer.next_group())
		.await
		.expect("next_group timed out")
		.unwrap()
		.expect("expected the open group");
	assert_eq!(taken.start(), 0);
	assert_eq!(
		inline.polls.load(std::sync::atomic::Ordering::SeqCst),
		2,
		"next_group should wake the parked read once"
	);
	drop(open);
}

/// Reads parked together on one track each wake, and between them take every group once,
/// whether they go through `read_frame` or `next_group`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn raw_track_concurrent_reads_take_every_group_once() {
	const GROUPS: u64 = 200;
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	// No age limit, so a group nobody has read yet is never skipped for a newer one.
	let consumer = track
		.consume(Some(MoqSubscription {
			delay: MoqDelay { min: None, max: None },
			..moq_subscription_defaults()
		}))
		.unwrap();

	// Each reader returns the group starts it took: a frame's payload names its group.
	let frames = |consumer: Arc<MoqTrackConsumer>| {
		tokio::spawn(async move {
			let mut taken = Vec::new();
			while let Some(frame) = consumer.read_frame().await.unwrap() {
				taken.push(u64::from_be_bytes(frame.payload.try_into().unwrap()));
			}
			taken
		})
	};
	let groups = |consumer: Arc<MoqTrackConsumer>| {
		tokio::spawn(async move {
			let mut taken = Vec::new();
			while let Some(group) = consumer.next_group().await.unwrap() {
				taken.push(group.start());
			}
			taken
		})
	};
	let readers = [
		frames(consumer.clone()),
		frames(consumer.clone()),
		groups(consumer.clone()),
		groups(consumer.clone()),
	];
	ffi_caught_up().await;

	for start in 0..GROUPS {
		let group = track.append_group(frame(us(start), &start.to_be_bytes())).unwrap();
		group.finish().unwrap();
		if start % 8 == 0 {
			tokio::task::yield_now().await;
		}
	}
	track.finish().unwrap();

	let mut taken = Vec::new();
	let mut each = Vec::new();
	for reader in readers {
		let reader = kio::clock::timeout(TIMEOUT, reader)
			.await
			.expect("a parked read never woke")
			.expect("reader panicked");
		each.push(reader.len());
		taken.extend(reader);
	}
	taken.sort_unstable();
	assert_eq!(taken, (0..GROUPS).collect::<Vec<_>>(), "per reader: {each:?}");
}

/// A poll in flight when shutdown starts finishes before shutdown returns, a call parked
/// across it resolves `Cancelled`, and so does every later call.
#[test]
fn shutdown_waits_for_a_polled_call() {
	if !shutdown_child("shutdown_waits_for_a_polled_call") {
		return;
	}

	let polled = Arc::new(crate::ffi::Polled::new(()));
	let block_on = |future: std::pin::Pin<Box<dyn Future<Output = Result<u8, MoqError>> + Send>>| {
		std::thread::spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.build()
				.unwrap()
				.block_on(future)
		})
	};

	// Parked with no item coming: only the shutdown can end it.
	let parked = block_on(Box::pin({
		let polled = polled.clone();
		async move { polled.wait(|_, _| std::task::Poll::Pending).await }
	}));

	let (entered, entered_rx) = std::sync::mpsc::channel();
	let (release, release_rx) = std::sync::mpsc::channel::<()>();
	let holding = block_on(Box::pin({
		let polled = polled.clone();
		async move {
			polled
				.wait(move |_, _| {
					entered.send(()).unwrap();
					// Holds this poll open while shutdown starts on another thread.
					release_rx.recv().unwrap();
					std::task::Poll::Ready(Ok(7))
				})
				.await
		}
	}));
	entered_rx.recv().unwrap();

	let shutdown = std::thread::spawn(|| crate::moq_ffi_shutdown());

	// A fresh call resolves `Cancelled` on its first poll once shutdown has begun. On another
	// handle, since the held poll holds this one's state.
	let probe = crate::ffi::Polled::new(());
	loop {
		let mut call = std::pin::pin!(probe.wait(|_, _| std::task::Poll::Ready(Ok(0u8))));
		let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
		match call.as_mut().poll(&mut cx) {
			std::task::Poll::Ready(Err(MoqError::Cancelled)) => break,
			std::task::Poll::Ready(result) => assert!(matches!(result, Ok(0)), "{result:?}"),
			std::task::Poll::Pending => unreachable!("the call is ready or cancelled"),
		}
		std::thread::yield_now();
	}
	assert!(!shutdown.is_finished(), "shutdown returned with a poll in flight");

	release.send(()).unwrap();
	// It began before the shutdown, so it delivers; the shutdown waited for it.
	assert!(matches!(holding.join().unwrap(), Ok(7)));
	shutdown.join().unwrap();
	let parked = parked.join().unwrap();
	assert!(matches!(parked, Err(MoqError::Cancelled)), "{parked:?}");
}

/// A cancelled foreign wait can remain allocated until the host frees it. It must neither
/// consume another demand change nor prevent a second call from observing that change.
#[tokio::test]
async fn demand_cancelled_before_free_leaves_the_change() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let demand = track.demand().unwrap();
	assert!(!demand.wanted_changed().await.unwrap());
	let mut abandoned = Box::pin(demand.wanted_changed());
	assert!(
		abandoned
			.as_mut()
			.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending()
	);
	ffi_caught_up().await;
	let consumer = track.consume(None).unwrap();
	let wanted = kio::clock::timeout(TIMEOUT, demand.wanted_changed())
		.await
		.expect("the abandoned wait stole the change")
		.unwrap();
	assert!(wanted);
	drop(abandoned);
	drop(consumer);
}

/// The decoder resolves native PCM from the codec configuration before the first read.
#[tokio::test(start_paused = true)]
async fn audio_resolved_format() {
	use crate::audio::*;
	for (bytes, channels) in [
		(
			include_bytes!("../../moq-audio/src/decode/test_data/opus-speech.mp4").as_slice(),
			1,
		),
		(
			include_bytes!("../../moq-audio/src/decode/test_data/aac-48000-stereo.mp4").as_slice(),
			2,
		),
		#[cfg(any(target_os = "macos", target_os = "windows"))]
		(
			include_bytes!("../../moq-audio/src/decode/test_data/aac-he-v1.mp4").as_slice(),
			2,
		),
		#[cfg(any(target_os = "macos", target_os = "windows"))]
		(
			include_bytes!("../../moq-audio/src/decode/test_data/aac-he-v2.mp4").as_slice(),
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

#[tokio::test]
async fn video_subscribe_configuration_boundary() {
	use crate::video::{MoqVideoBackend, MoqVideoConsumer, MoqVideoDecoderOutput};
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let _track = broadcast.publish_track("video".into(), None).unwrap();
	let consumer = broadcast.consume().unwrap();
	for (codec, description, supported) in [
		("avc1.42001e", None, true),
		// An empty description is no description: Annex-B framing.
		("avc1.42001e", Some(vec![]), true),
		("avc1.42001e", Some(vec![1, 0x42, 0, 0x1e]), false),
		// A malformed hvcC is refused before any backend is opened, even on HEVC-capable hosts.
		("hvc1.1.6.L93.B0", Some(vec![1, 2, 3]), false),
		("vp09.02.10.10", None, false),
		("avc1.invalid", None, false),
		("unknown", None, false),
	] {
		let config = MoqVideo {
			codec: codec.into(),
			description,
			enabled: true,
			container: MoqContainer::Legacy,
			preference: 0,
			label: None,
			broadcast: None,
			track: None,
			coded: None,
			display_aspect: None,
			bitrate: None,
			framerate: None,
		};
		let result = MoqVideoConsumer::subscribe(
			&consumer,
			crate::video::MoqVideoTrackConfig {
				id: "video".into(),
				rendition: config.clone(),
				output: MoqVideoDecoderOutput::default(),
			},
		)
		.await;
		if supported {
			result.unwrap().cancel();
			// The named choice must reach the decoder even when automatic selection would work.
			let named = MoqVideoConsumer::subscribe(
				&consumer,
				crate::video::MoqVideoTrackConfig {
					id: "video".into(),
					rendition: config.clone(),
					output: MoqVideoDecoderOutput {
						backend: Some(MoqVideoBackend::Named {
							name: "unknown-decoder".into(),
						}),
						..Default::default()
					},
				},
			)
			.await;
			assert!(matches!(named, Err(MoqError::Video { .. })), "{codec}");
			let missing = MoqVideoConsumer::subscribe(
				&consumer,
				crate::video::MoqVideoTrackConfig {
					id: "missing".into(),
					rendition: config,
					output: MoqVideoDecoderOutput::default(),
				},
			)
			.await;
			assert!(matches!(missing, Err(MoqError::NotFound)), "{:?}", missing.err());
		} else {
			assert!(matches!(result, Err(MoqError::UnsupportedConfig { .. })), "{codec}");
		}
	}
	broadcast.close().unwrap();
}

#[tokio::test]
async fn datagram_demand_is_independent_and_aggregates_priority() {
	// The track captures the FFI runtime's clock at creation. Host scheduling
	// must not expire the datagrams while we check priority and stream demand.
	assert!(
		crate::ffi::start_test_clock(),
		"the runtime already started: run under nextest"
	);
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let stream = broadcast.publish_track("events".into(), None).unwrap();
	let demand = stream.demand().unwrap();
	let producer = broadcast.create_datagrams("events".into(), None).unwrap();
	assert_eq!(producer.priority().unwrap(), None);
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(0),
			payload: b"before".to_vec(),
		})
		.unwrap();
	let first = broadcast.consume().unwrap().datagrams("events".into()).unwrap();
	let second = producer.consume().unwrap();
	first.set_priority(-5).unwrap();
	second.set_priority(10).unwrap();
	assert_eq!(producer.priority().unwrap(), Some(10));
	assert!(!demand.wanted());
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(7),
			payload: b"seven".to_vec(),
		})
		.unwrap();
	let received = first.recv().await.unwrap().unwrap();
	assert_eq!(received.timestamp, MoqTimestamp::unscaled(7));
	assert_eq!(received.payload, b"seven");
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(8),
			payload: b"eight".to_vec(),
		})
		.unwrap();
	second.cancel();
	assert_eq!(producer.priority_changed(Some(10)).await.unwrap(), Some(-5));
	stream.finish().unwrap();
	assert_eq!(first.recv().await.unwrap().unwrap().payload, b"eight");
	producer.finish().unwrap();
	assert!(first.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn datagram_cancel_releases_demand_and_wakes_reads() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let producer = broadcast.create_datagrams("events".into(), None).unwrap();
	let consumer = producer.consume().unwrap();
	let pending = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.recv().await }).await
	};
	consumer.cancel();
	assert!(matches!(pending.await.unwrap(), Err(MoqError::Cancelled)));
	assert_eq!(producer.priority_changed(Some(0)).await.unwrap(), None);
}

/// One MiB of frame, so a few dozen run past a group's 32 MiB cache.
const MIB: usize = 1024 * 1024;

/// Write `frames` MiB frames into a fresh group behind a reader that took only the first,
/// waiting on `ready` before each later one when `paced`. Returns the writer's progress, its task, and
/// the reader.
async fn write_ahead_of_a_slow_reader(
	frames: usize,
	paced: bool,
) -> (
	Arc<std::sync::atomic::AtomicUsize>,
	tokio::task::JoinHandle<Result<(), MoqError>>,
	Arc<MoqGroupConsumer>,
	Arc<MoqBroadcastProducer>,
	Arc<MoqTrackProducer>,
) {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();
	let frame = move || MoqFrame {
		payload: vec![7; MIB],
		timestamp: MoqTimestamp::unscaled(0),
	};
	let group = track.append_group(frame()).unwrap();
	let reader = group.consume().unwrap();

	// The reader holds the group and takes the first frame, then stalls.
	let first = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("no first frame")
		.unwrap();
	assert_eq!(first.map(|frame| frame.payload.len()), Some(MIB));

	let written = Arc::new(std::sync::atomic::AtomicUsize::new(1));
	let writer = {
		let group = group.clone();
		let written = written.clone();
		tokio::spawn(async move {
			for _ in 1..frames {
				if paced {
					group.ready(MIB as u64).await?;
				}
				group.write_frame(frame())?;
				written.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			}
			group.finish()
		})
	};
	(written, writer, reader, broadcast, track)
}

/// A writer awaiting `ready` stops a window ahead of a stalled reader instead of running
/// past the cache, and the reader then takes every frame, as TCP backpressure would.
#[tokio::test(start_paused = true)]
async fn ready_paces_a_writer_behind_a_slow_reader() {
	const FRAMES: usize = 48;
	let (written, writer, reader, _broadcast, _track) = write_ahead_of_a_slow_reader(FRAMES, true).await;

	// The writer polls in place on this runtime, whose paused clock moves only once it parks:
	// it has run as far as it can while the reader stalls.
	kio::clock::sleep(Duration::from_millis(1)).await;
	let ahead = written.load(std::sync::atomic::Ordering::SeqCst);
	assert!(!writer.is_finished(), "the writer never waited");
	assert!(
		ahead > 1 && ahead < 32,
		"{ahead} MiB written past a reader one frame in"
	);

	let mut read = 1;
	while let Some(frame) = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("the read stalled")
		.expect("a paced reader is never evicted")
	{
		assert_eq!(frame.payload.len(), MIB);
		read += 1;
	}
	assert_eq!(read, FRAMES);
	kio::clock::timeout(TIMEOUT, writer)
		.await
		.expect("the writer stalled")
		.unwrap()
		.unwrap();
}

/// Without `ready`, the same writer runs past the cache and the stalled reader is evicted.
#[tokio::test]
async fn an_unpaced_writer_evicts_a_slow_reader() {
	let (_written, writer, reader, _broadcast, _track) = write_ahead_of_a_slow_reader(48, false).await;
	kio::clock::timeout(TIMEOUT, writer)
		.await
		.expect("the writer stalled")
		.unwrap()
		.unwrap();
	let failed = kio::clock::timeout(TIMEOUT, async {
		loop {
			match reader.read_frame().await {
				Ok(Some(_)) => continue,
				Ok(None) => return None,
				Err(err) => return Some(err),
			}
		}
	})
	.await
	.expect("the read stalled");
	assert!(failed.is_some(), "the stalled reader kept every frame");
}

/// `ready` fails once the group is aborted through its handle.
#[tokio::test]
async fn ready_after_abort_is_closed() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();
	let group = track.append_group(frame(MoqTimestamp::unscaled(0), b"")).unwrap();
	group.abort().unwrap();
	assert!(matches!(group.ready(1).await, Err(MoqError::Closed)));
}

/// Two calls waiting on the same group both wake once the reader drains, though the group
/// keeps only one writer waker.
#[tokio::test]
async fn concurrent_ready_calls_all_wake() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();
	let frame = move || MoqFrame {
		payload: vec![7; MIB],
		timestamp: MoqTimestamp::unscaled(0),
	};
	let group = track.append_group(frame()).unwrap();
	let reader = group.consume().unwrap();
	assert!(
		kio::clock::timeout(TIMEOUT, reader.read_frame())
			.await
			.unwrap()
			.unwrap()
			.is_some()
	);
	// Run the window full while the reader stalls one frame in.
	for _ in 0..24 {
		group.write_frame(frame()).unwrap();
	}

	let waits = [
		spawn_parked(ready(group.clone())).await,
		spawn_parked(ready(group.clone())).await,
	];
	assert!(waits.iter().all(|wait| !wait.is_finished()), "the window was not full");

	// A read that makes room wakes both calls, which run when this task yields. Read no
	// more than was written: the group never ends, so a read past its last frame waits forever.
	for _ in 0..24 {
		if waits.iter().all(|wait| wait.is_finished()) {
			break;
		}
		kio::clock::timeout(TIMEOUT, reader.read_frame())
			.await
			.expect("the read stalled")
			.unwrap()
			.expect("the group ended early");
		tokio::task::yield_now().await;
	}
	for wait in waits {
		kio::clock::timeout(TIMEOUT, wait)
			.await
			.expect("a ready call was stranded")
			.unwrap()
			.unwrap();
	}

	async fn ready(group: Arc<MoqGroupProducer>) -> Result<(), MoqError> {
		group.ready(MIB as u64).await
	}
}

/// A call waiting for room ends with `Closed` once the group is aborted.
#[tokio::test]
async fn a_waiting_ready_ends_on_abort() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();
	let group = track.append_group(frame(MoqTimestamp::unscaled(0), b"")).unwrap();
	// No reader holds the group, so the call waits.
	let wait = {
		let group = group.clone();
		spawn_parked(async move { group.ready(1).await }).await
	};
	assert!(!wait.is_finished());
	group.abort().unwrap();
	let result = kio::clock::timeout(TIMEOUT, wait)
		.await
		.expect("ready stranded")
		.unwrap();
	assert!(matches!(result, Err(MoqError::Closed)), "{result:?}");
}

/// UniFFI's waker runs the foreign continuation on the waking thread, and a binding may poll
/// the woken call right there. A group call that wakes a parked `ready` must release the group
/// first, or that inline poll deadlocks on it.
#[tokio::test]
async fn group_calls_wake_ready_after_unlocking() {
	type Ready = std::pin::Pin<Box<dyn Future<Output = Result<(), MoqError>> + Send>>;

	/// Polls its call inline on every wake, as an unconfined coroutine would.
	struct Inline {
		ready: std::sync::Mutex<Ready>,
		result: std::sync::Mutex<Option<Result<(), MoqError>>>,
	}
	impl Inline {
		fn park(group: &Arc<MoqGroupProducer>) -> Arc<Self> {
			let group = group.clone();
			let inline = Arc::new(Self {
				ready: std::sync::Mutex::new(Box::pin(async move { group.ready(1).await })),
				result: Default::default(),
			});
			inline.poll();
			assert!(inline.result.lock().unwrap().is_none(), "no reader holds the group yet");
			inline
		}
		fn poll(self: &Arc<Self>) {
			// The call wakes itself while it ends; that wake has nothing left to poll.
			let Ok(mut ready) = self.ready.try_lock() else { return };
			let waker = std::task::Waker::from(self.clone());
			if let std::task::Poll::Ready(result) = ready.as_mut().poll(&mut std::task::Context::from_waker(&waker)) {
				*self.result.lock().unwrap() = Some(result);
			}
		}
	}
	impl std::task::Wake for Inline {
		fn wake(self: Arc<Self>) {
			self.poll();
		}
	}

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();

	let group = track.append_group(frame(MoqTimestamp::unscaled(0), b"")).unwrap();
	let parked = Inline::park(&group);
	let _reader = group.consume().unwrap();
	let result = parked.result.lock().unwrap().take();
	assert!(matches!(result, Some(Ok(()))), "{result:?}");

	let group = track.append_group(frame(MoqTimestamp::unscaled(1), b"")).unwrap();
	let parked = Inline::park(&group);
	group.abort().unwrap();
	let result = parked.result.lock().unwrap().take();
	assert!(matches!(result, Some(Err(MoqError::Closed))), "{result:?}");

	let group = track.append_group(frame(MoqTimestamp::unscaled(2), b"")).unwrap();
	let parked = Inline::park(&group);
	group.skip().unwrap();
	let result = parked.result.lock().unwrap().take();
	assert!(matches!(result, Some(Err(MoqError::Closed))), "{result:?}");
}

/// A metadata subscription reads each frame's declared size and timestamp, an empty frame as
/// size 0, and ends the group and the track where the payload reads would.
#[tokio::test]
async fn subscribe_meta_reads_headers() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("video".into(), Some(timed_info())).unwrap();
	let meta = broadcast
		.consume()
		.unwrap()
		.subscribe_meta("video".into(), None)
		.await
		.unwrap();
	let group = track.append_group(frame(us(0), b"key")).unwrap();
	group.write_frame(frame(us(1), b"")).unwrap();
	group.finish().unwrap();

	let read = kio::clock::timeout(TIMEOUT, meta.recv_group())
		.await
		.unwrap()
		.unwrap()
		.expect("a group");
	assert_eq!(read.start(), 0);
	let mut headers = Vec::new();
	while let Some(header) = kio::clock::timeout(TIMEOUT, read.next_header()).await.unwrap().unwrap() {
		headers.push((header.size, micros(header.timestamp)));
	}
	assert_eq!(headers, [(3, 0), (0, 1)]);

	track.finish().unwrap();
	let end = kio::clock::timeout(TIMEOUT, meta.recv_group()).await.unwrap().unwrap();
	assert!(end.is_none(), "the track finished");
}

/// A drain requested after `cancel` reports the cancel, however far the abort got first.
#[tokio::test]
async fn shutdown_after_cancel_reports_the_cancel() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = server.listen().await.expect("listen failed");
	let url = format!("https://{addr}");
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		..Default::default()
	})
	.unwrap();

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request.accept(None, None).await.expect("accept failed")
	});
	let session = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept timed out")
		.expect("accept task panicked");

	let client_code = 0;
	let server_code = 7;
	session.cancel(client_code);
	server_session.cancel(server_code);
	for session in [&session, &server_session] {
		session.shutdown();
	}
	for _ in 0..2 {
		let closed = kio::clock::timeout(TIMEOUT, session.closed())
			.await
			.expect("closed timed out");
		// Code 0 is a clean close, which reads as `Closed`, a shutdown.
		assert!(matches!(closed, Err(MoqError::Closed)), "{closed:?}");
		let closed = kio::clock::timeout(TIMEOUT, server_session.closed())
			.await
			.expect("closed timed out");
		assert!(
			matches!(&closed, Err(MoqError::Protocol { details }) if details.code == server_code),
			"{closed:?}"
		);
	}
	server.cancel();
}

/// Raw reads of a broadcast a peer resolved through a cold on-demand claim follow the claim onto
/// the job it starts, then stay on that job: once it ends, a read neither follows the path nor
/// starts another job.
#[tokio::test(start_paused = true)]
async fn raw_reads_follow_a_cold_claim_onto_its_job_and_stay() {
	let (worker, viewer) = memory_pair("moq-lite-07").await;
	let claim = worker
		.publish()
		.claim("live".into(), MoqRouteOptions::default())
		.unwrap();
	let (started, mut jobs) = tokio::sync::mpsc::unbounded_channel();
	let _handler = {
		let claim = claim.clone();
		tokio::spawn(async move {
			let mut number = 0;
			while let Ok(Some(request)) = claim.requested().await {
				let job = request.route(hidden()).unwrap();
				let track = job
					.broadcast()
					.publish_track("data".into(), Some(timed_info()))
					.unwrap();
				number += 1;
				let number = number - 1;
				let group = track
					.append_group(frame(us(0), format!("job{number}").as_bytes()))
					.unwrap();
				group.finish().unwrap();
				job.announce().unwrap();
				if started.send((job, track)).is_err() {
					return;
				}
			}
		})
	};

	let broadcast = kio::clock::timeout(TIMEOUT, viewer.consume().request("live/cam".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();
	let fetched = kio::clock::timeout(TIMEOUT, broadcast.fetch_group("data".into(), 0, None))
		.await
		.expect("the fetch answers")
		.expect("the fetch follows onto the job");
	let read = fetched.read_frame().await.unwrap().expect("the group's frame");
	assert_eq!(read.payload, b"job0".to_vec());
	let reader = kio::clock::timeout(TIMEOUT, broadcast.subscribe_track("data".into(), None))
		.await
		.expect("the subscription answers")
		.expect("the subscription reads the same job");
	let read = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("the job's frame arrives")
		.unwrap()
		.expect("the job's frame");
	assert_eq!(read.payload, b"job0".to_vec());

	let (job, track) = jobs.recv().await.expect("one job started");
	track.finish().unwrap();
	job.broadcast().close().unwrap();
	job.cancel();
	drop((reader, fetched));
	kio::clock::timeout(TIMEOUT, broadcast.closed())
		.await
		.expect("the broadcast ends with the job its reads settled on")
		.unwrap();
	let again = kio::clock::timeout(TIMEOUT, broadcast.subscribe_track("data".into(), None))
		.await
		.expect("the read settles rather than waiting on the path");
	assert!(again.is_err(), "a read after the job ended followed the path");
	assert!(jobs.try_recv().is_err(), "a read after the job ended started another");
	claim.cancel();
}

/// Calling `datagrams()` or answering a request with `serve()` on a cold claim does not lock the
/// broadcast handle onto the claim: both datagrams and stream reads still follow onto the job.
///
/// Each datagram track ages its datagrams on the clock it captured when created, here on this
/// runtime (the sessions) or the FFI runtime (`create_datagrams`, `datagrams`): both run on
/// frozen manual clocks, so a slow host can't expire a datagram. Its timeouts wait on the
/// frozen clock too, so a hang ends at nextest's terminate-after instead.
#[tokio::test]
async fn datagrams_and_serve_do_not_settle_a_cold_claim() {
	// Nextest runs each test in its own process, so this one starts the FFI runtime.
	assert!(
		crate::ffi::start_test_clock(),
		"the runtime already started: run under nextest"
	);
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (worker, viewer) = memory_pair("moq-lite-07").await;
	let claim = worker
		.publish()
		.claim("live".into(), MoqRouteOptions::default())
		.unwrap();
	let (started, mut jobs) = tokio::sync::mpsc::unbounded_channel();
	let _handler = {
		let claim = claim.clone();
		tokio::spawn(async move {
			while let Ok(Some(request)) = claim.requested().await {
				let job = request.route(hidden()).unwrap();
				let track = job
					.broadcast()
					.publish_track("data".into(), Some(timed_info()))
					.unwrap();
				let group = track.append_group(frame(us(0), b"job")).unwrap();
				group.finish().unwrap();
				let datagrams = job.broadcast().create_datagrams("events".into(), None).unwrap();
				job.announce().unwrap();
				if started.send((job, track, datagrams)).is_err() {
					return;
				}
			}
		})
	};

	let broadcast = kio::clock::timeout(TIMEOUT, viewer.consume().request("live/cam".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();

	// Opening datagrams before any stream read must neither settle the cold claim nor fail.
	let datagrams = broadcast.datagrams("events".into()).unwrap();

	// Serving the handle through another claim must also leave its provisional pin movable.
	let local = MoqOriginProducer::new(MoqOriginConfig::default());
	let local_claim = local.claim("proxy".into(), MoqRouteOptions::default()).unwrap();
	let local_consumer = local.consume();
	let serve_task = {
		let local_claim = local_claim.clone();
		let broadcast = broadcast.clone();
		tokio::spawn(async move {
			let request = local_claim.requested().await.unwrap().unwrap();
			request.serve(&broadcast).unwrap();
		})
	};
	let _proxied = kio::clock::timeout(TIMEOUT, local_consumer.request("proxy/cam".into(), None))
		.await
		.expect("proxy resolves")
		.unwrap();
	serve_task.await.unwrap();

	// Stream reads still follow the cold claim onto its job.
	let reader = kio::clock::timeout(TIMEOUT, broadcast.subscribe_track("data".into(), None))
		.await
		.expect("the subscription answers")
		.expect("stream read follows the cold claim onto its job");
	let read = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("the job's frame arrives")
		.unwrap()
		.expect("the job's frame");
	assert_eq!(read.payload, b"job".to_vec());

	// And the datagram consumer opened before the handoff also reads from the job.
	kio::clock::timeout(TIMEOUT, datagrams.info())
		.await
		.expect("datagrams info resolves")
		.expect("datagrams follow onto the job");
	let (job, track, dg_producer) = jobs.recv().await.expect("one job started");
	dg_producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(1),
			payload: b"ping".to_vec(),
		})
		.unwrap();
	let received = kio::clock::timeout(TIMEOUT, datagrams.recv())
		.await
		.expect("datagram arrives")
		.unwrap()
		.expect("a datagram");
	assert_eq!(received.payload, b"ping");

	drop((reader, datagrams, track, dg_producer));
	job.broadcast().close().unwrap();
	job.cancel();
	claim.cancel();
	local_claim.cancel();
}

/// Constructing a routed JSON snapshot consumer starts its subscription immediately so publisher
/// demand becomes visible before `next()` or `latest()` is awaited.
#[tokio::test(start_paused = true)]
async fn routed_json_snapshot_starts_demand_at_construction() {
	let (publisher, viewer) = memory_pair("moq-lite-07").await;
	let route = publisher
		.publish()
		.route("live".into(), MoqRouteOptions::default())
		.unwrap();
	let catalog = MoqMediaCatalogProducer::new(route.broadcast()).unwrap();
	let track = route
		.broadcast()
		.publish_track("status".into(), Some(timed_info()))
		.unwrap();
	let demand = track.demand().unwrap();
	let _snapshot =
		MoqJsonSnapshotProducer::new(&route.broadcast(), &track, MoqJsonSnapshotConfig { deltas: true }).unwrap();
	let _ = catalog;

	let remote = kio::clock::timeout(TIMEOUT, viewer.consume().request("live".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();
	let _consumer = MoqJsonSnapshotConsumer::new(&remote, "status".into(), None).unwrap();

	// Demand must turn true from construction alone, without calling `next()` or `latest()`.
	while !demand.wanted() {
		kio::clock::timeout(TIMEOUT, demand.wanted_changed())
			.await
			.expect("publisher demand did not activate on construction")
			.unwrap();
	}
}

/// Sibling references resolved through a long-lived broadcast handle are not permanently pinned on
/// the parent handle, so a sibling that republishes under a new identity is reached on the next
/// resolution instead of staying stuck on the old one.
#[tokio::test(start_paused = true)]
async fn sibling_resolution_does_not_pin_stale_siblings_on_parent() {
	let (publisher, viewer) = memory_pair("moq-lite-07").await;
	let origin = publisher.publish();
	let consumer = viewer.consume();

	let catalog = origin.route("a/pub".into(), MoqRouteOptions::default()).unwrap();
	let first_sibling = origin.route("a/source".into(), MoqRouteOptions::default()).unwrap();
	let _first_audio = first_sibling
		.broadcast()
		.publish_track("audio".into(), Some(timed_info()))
		.unwrap();

	let broadcast = kio::clock::timeout(TIMEOUT, consumer.request("a/pub".into(), None))
		.await
		.expect("catalog resolves")
		.unwrap();

	let resolved_first = kio::clock::timeout(TIMEOUT, broadcast.resolve(referencing(Some("./source"))))
		.await
		.expect("first resolve")
		.unwrap();
	let first_id = resolved_first.inner().info().identity.clone();
	kio::clock::timeout(TIMEOUT, resolved_first.subscribe_track("audio".into(), None))
		.await
		.expect("first subscribe")
		.unwrap();
	drop(resolved_first);

	// Retire the first sibling and announce a replacement at the same sibling path.
	first_sibling.broadcast().close().unwrap();
	first_sibling.cancel();
	let second_sibling = origin.route("a/source".into(), MoqRouteOptions::default()).unwrap();
	let _second_audio = second_sibling
		.broadcast()
		.publish_track("audio2".into(), Some(timed_info()))
		.unwrap();
	let following = consumer.follow("a/source".into(), None).unwrap();
	loop {
		let next = kio::clock::timeout(TIMEOUT, following.available())
			.await
			.expect("replacement sibling announces")
			.unwrap();
		if next.is_some_and(|b| b.inner().info().identity != first_id) {
			break;
		}
	}

	let resolved_second = kio::clock::timeout(TIMEOUT, broadcast.resolve(referencing(Some("./source"))))
		.await
		.expect("second resolve")
		.unwrap();
	kio::clock::timeout(TIMEOUT, resolved_second.subscribe_track("audio2".into(), None))
		.await
		.expect("second subscribe")
		.expect("parent handle should resolve the replacement sibling, not a stale pin");

	catalog.broadcast().close().unwrap();
	catalog.cancel();
	second_sibling.broadcast().close().unwrap();
	second_sibling.cancel();
}

/// On a routed local broadcast with an on-demand datagram handler, `set_priority` before the
/// handler accepts the request updates the in-flight consumer immediately so the handler sees it.
#[tokio::test(start_paused = true)]
async fn routed_datagrams_apply_priority_before_handler_accepts() {
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let _driver = tokio::spawn(moq_net::clock::run(driver));
	let route = origin.route("live", Default::default()).unwrap();
	let requests = route.broadcast().requests();
	let mut datagrams = requests.datagrams();
	let consumer = origin.consume();
	let raw = kio::clock::timeout(TIMEOUT, consumer.request("live", None))
		.await
		.expect("route resolves")
		.unwrap();
	let routed = MoqBroadcastConsumer::routed(raw, consumer, crate::ffi::Background::default());

	let sub = routed.datagrams("events".into()).unwrap();
	sub.set_priority(10).unwrap();

	let request = kio::clock::timeout(TIMEOUT, datagrams.requested())
		.await
		.expect("handler receives datagram request")
		.unwrap();
	assert_eq!(
		request.priority(),
		Some(10),
		"handler should see priority change made before acceptance"
	);
	let _producer = request.accept(Default::default());
	kio::clock::timeout(TIMEOUT, sub.info())
		.await
		.expect("info resolves")
		.unwrap();
	assert_eq!(sub.priority().unwrap(), 10);
}

/// On a local broadcast obtained through `follow()`, opening a missing datagram track with no
/// request handler returns `NotFound` synchronously from `datagrams()`.
#[tokio::test(start_paused = true)]
async fn routed_local_datagrams_returns_not_found_synchronously() {
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let _driver = tokio::spawn(moq_net::clock::run(driver));
	let _route = origin.route("live", Default::default()).unwrap();
	let consumer = origin.consume();
	let raw = kio::clock::timeout(TIMEOUT, consumer.follow("live", None).unwrap().available())
		.await
		.expect("route announces")
		.unwrap()
		.expect("broadcast available");
	let followed = MoqBroadcastConsumer::pinned(raw, consumer, crate::ffi::Background::default());

	assert!(
		matches!(followed.datagrams("missing".into()), Err(MoqError::NotFound)),
		"missing local datagram track without handler should fail synchronously with NotFound"
	);
}

/// A broadcast requested without an identity ends only once nothing serves its path: when the
/// identity it resolved closes, as a cold claim's does once its job announces through a relay, it
/// follows the identity that took the path over. One requested by identity ends with it.
#[tokio::test(start_paused = true)]
async fn closed_follows_a_routed_broadcast_onto_its_replacement() {
	let (publisher, viewer) = memory_pair("moq-lite-07").await;
	let origin = publisher.publish();
	let old = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let consumer = viewer.consume();
	let routed = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();
	let pinned = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), Some(old.identity())))
		.await
		.expect("the identity resolves")
		.unwrap();
	let new = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let track = new
		.broadcast()
		.publish_track("data".into(), Some(timed_info()))
		.unwrap();

	old.broadcast().close().unwrap();
	old.cancel();
	kio::clock::timeout(TIMEOUT, pinned.closed())
		.await
		.expect("a broadcast requested by identity ends with it")
		.unwrap();
	assert!(
		kio::clock::timeout(TIMEOUT, routed.closed()).await.is_err(),
		"the identity that took the path over still serves"
	);
	// Reads follow it too.
	let reader = kio::clock::timeout(TIMEOUT, routed.subscribe_track("data".into(), None))
		.await
		.expect("the subscription answers")
		.expect("the subscription reads the replacement");

	track.finish().unwrap();
	new.broadcast().close().unwrap();
	new.cancel();
	kio::clock::timeout(TIMEOUT, routed.closed())
		.await
		.expect("nothing serves the path any more")
		.unwrap();
	drop(reader);
}

/// `MoqSession::consume_broadcast` subscribes directly over one session without waiting for announcements.
#[tokio::test(start_paused = true)]
async fn session_consume_broadcast_subscribes_directly() {
	for version in ["moq-lite-07", "moq-transport-22"] {
		let (publisher, viewer) = memory_pair(version).await;
		let origin = publisher.publish();
		let route = origin.route("direct/live".into(), MoqRouteOptions::default()).unwrap();
		let track = route
			.broadcast()
			.publish_track("data".into(), Some(timed_info()))
			.unwrap();
		let group = track.append_group(frame(us(0), b"ffi-direct")).unwrap();
		group.finish().unwrap();

		let broadcast = viewer.consume_broadcast("direct/live".into()).unwrap();
		let consumer = kio::clock::timeout(TIMEOUT, broadcast.subscribe_track("data".into(), None))
			.await
			.expect("subscribe timed out")
			.expect("subscribe succeeded");
		let received = kio::clock::timeout(TIMEOUT, consumer.read_frame())
			.await
			.expect("read_frame timed out")
			.expect("read_frame succeeded")
			.expect("frame present");
		assert_eq!(received.payload, b"ffi-direct", "{version}");

		consumer.cancel();
		track.finish().unwrap();
		route.broadcast().close().unwrap();
		route.cancel();
	}
}
