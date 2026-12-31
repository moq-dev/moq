use super::origin::*;
use super::producer::*;
use super::server::{
	MoqServer, MoqServerConfig, MoqServerTls, MoqTransport, abandoned_bind_count, prune_all_abandoned,
	record_abandoned, settle_abandoned_binds,
};
use crate::consumer::MoqBroadcastConsumer;
use crate::consumer::MoqFetchGroupOptions;
use crate::consumer::MoqGroupConsumer;
use crate::consumer::MoqMetaConsumer;
use crate::consumer::MoqOrderedTrackConsumer;
use crate::consumer::{MoqDelay, MoqOrder, MoqRange, MoqSubscription, moq_subscription_defaults};
use crate::datagram::*;
use crate::error::{MoqError, MoqProtocolKind};
use crate::identity::MoqIdentity;
use crate::json::{
	MoqJsonSnapshotConfig, MoqJsonSnapshotConsumer, MoqJsonSnapshotProducer, MoqJsonStreamConsumer,
	MoqJsonStreamProducer, MoqJsonWindowConfig, MoqJsonWindowConsumer, MoqJsonWindowEvent, MoqJsonWindowProducer,
	MoqJsonWindowTimed,
};
use crate::media::*;
use crate::session::{
	MoqBackoff, MoqBound, MoqClientTrust, MoqCongestionControl, MoqConnectionPhase, MoqQuicConfig, MoqSessionOrigins,
	MoqWebSocketConfig, moq_client_defaults, moq_versions,
};
use crate::session::{MoqClient, MoqClientConfig, MoqClientTls, MoqSession};
use moq_net::frame::Frame;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

mod announce;
mod audio;
mod auth;
mod bitrate;
mod close;
mod concurrent_reads;
mod config;
mod connection;
mod datagrams;
mod demand;
mod fetch;
mod follow;
mod json;
mod media;
mod on_demand;
mod ownership;
mod pacing;
mod raw_tracks;
mod requests;
mod retention;
mod routed;
mod rung;
mod server;
mod shutdown;
mod video;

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
		trust: MoqClientTrust::Insecure,
		..Default::default()
	}
}

/// A self-signed identity for `localhost`.
fn localhost_tls() -> MoqServerTls {
	MoqServerTls::Generate {
		hostnames: vec!["localhost".into()],
	}
}

fn localhost_server() -> MoqServerConfig {
	MoqServerConfig {
		bind: None,
		versions: Vec::new(),
		tls: localhost_tls(),
		quic: MoqQuicConfig::default(),
		implementation: None,
		origins: MoqSessionOrigins::default(),
	}
}

/// Wait until `read_frame` has taken `group` off the ordered cursor.
async fn wait_group_acquired(mut demand: moq_net::group::Demand) {
	kio::clock::timeout(TIMEOUT, async { while !demand.wanted_changed().await.unwrap() {} })
		.await
		.expect("timed out waiting for the group to be acquired");
}

/// [`streaming_track`], read with `subscription`.
fn streaming_track_with(
	subscription: Option<MoqSubscription>,
) -> (
	moq_net::broadcast::Producer,
	moq_net::track::Producer,
	Arc<MoqOrderedTrackConsumer>,
) {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"status",
			Some(moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)),
		)
		.unwrap();
	let subscription = subscription.map(|subscription| moq_net::track::Subscription::try_from(subscription).unwrap());
	let consumer = Arc::new(MoqOrderedTrackConsumer::new(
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

fn assert_protocol(err: &MoqError, scope: crate::error::MoqErrorScope, kind: crate::error::MoqProtocolKind) {
	match err {
		MoqError::Protocol { details: protocol } => {
			assert_eq!(protocol.scope, scope, "{err:?}");
			assert_eq!(protocol.kind, kind, "{err:?}");
		}
		other => panic!("expected Protocol {kind:?}/{scope:?}, got {other:?}"),
	}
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
			start: None,
			end: None,
			timescale: 1000,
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
			jitter: None,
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

/// An Opus rendition whose catalog `broadcast` field names `reference`.
fn sibling_audio(reference: &str) -> crate::media::MoqAudio {
	use crate::media::{MoqAudio, MoqContainer};

	MoqAudio {
		start: None,
		end: None,
		timescale: 1000,
		label: None,
		broadcast: Some(reference.to_string()),
		track: None,
		codec: "opus".to_string(),
		description: None,
		sample_rate: 48_000,
		channel_count: 2,
		bitrate: None,
		enabled: true,
		autoselect: true,
		preference: 0,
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

/// Subscribe to `name` on `broadcast` as a raw track, for a typed consumer to take over.
async fn subscribe(broadcast: &MoqBroadcastProducer, name: &str) -> Arc<MoqOrderedTrackConsumer> {
	broadcast
		.consume()
		.unwrap()
		.subscribe_track_ordered(name.into(), None)
		.await
		.unwrap()
}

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
async fn ended(reader: &MoqOrderedTrackConsumer, name: &str) -> MoqError {
	loop {
		match kio::clock::timeout(TIMEOUT, reader.next_group())
			.await
			.unwrap_or_else(|_| panic!("timed out waiting for {name} to end"))
		{
			Ok(Some(_)) => continue,
			Ok(None) => panic!("{name} ended cleanly"),
			Err(err) => return err,
		}
	}
}

/// Subscribe to `name` without waiting, for a track a request handler has yet to serve.
fn spawn_subscribe(
	broadcast: &MoqBroadcastProducer,
	name: &str,
) -> tokio::task::JoinHandle<Arc<MoqOrderedTrackConsumer>> {
	let consumer = broadcast.consume().unwrap();
	let name = name.to_string();
	tokio::spawn(async move { consumer.subscribe_track_ordered(name, None).await.unwrap() })
}

/// Wait for the next group `reader` reads, which must come.
async fn next_group(reader: &MoqOrderedTrackConsumer, name: &str) {
	let group = kio::clock::timeout(TIMEOUT, reader.next_group())
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for {name}'s group"))
		.unwrap();
	assert!(group.is_some(), "{name} ended under a reader");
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

fn serve(origin: &MoqOriginProducer, prefix: &str) -> Arc<MoqClaim> {
	origin.claim(prefix.into(), MoqRouteOptions::default()).unwrap()
}

/// The next request beneath a claim, failing the test once it yields none.
async fn requested(claim: &MoqClaim) -> Result<Arc<MoqBroadcastRequest>, MoqError> {
	Ok(claim.requested().await?.expect("the claim ended"))
}

fn raw_track() -> (
	Arc<MoqBroadcastProducer>,
	Arc<crate::producer::MoqTrackProducer>,
	Arc<crate::consumer::MoqOrderedTrackConsumer>,
) {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let consumer = track.consume_ordered(None).unwrap();
	(broadcast, track, consumer)
}

fn group_frame(payload: &[u8]) -> MoqFrame {
	MoqFrame {
		payload: payload.to_vec(),
		timestamp: us(0),
	}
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

/// The broadcast's current catalog, read on the publish side.
fn published_catalog(
	broadcast: &MoqBroadcastProducer,
) -> moq_mux::catalog::hang::Catalog<moq_mux::catalog::hang::Extra> {
	broadcast.with_state(|state| Ok(state.catalog.snapshot())).unwrap()
}

/// In-memory sessions on `version` whose protocol and origin drivers use the paused test clock.
async fn memory_pair(version: &str) -> (Arc<MoqSession>, Arc<MoqSession>) {
	memory_pair_with(version, None).await
}

/// [`memory_pair`], each side granted `uni_streams` unidirectional streams at once.
async fn memory_pair_with(version: &str, uni_streams: Option<usize>) -> (Arc<MoqSession>, Arc<MoqSession>) {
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
	transport.max_concurrent_uni_streams = uni_streams;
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

/// A server, a client session connected to it on `version`, and the session it accepted.
async fn session_pair(version: &str) -> (Arc<MoqServer>, Arc<MoqSession>, Arc<MoqSession>) {
	crate::ffi::start_host_clock();
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		versions: vec![version.into()],
		..localhost_server()
	})
	.await
	.unwrap();
	let addr = server.local_addr();
	let accepting = server.clone();
	let accepted = tokio::spawn(async move {
		accepting
			.accept()
			.await
			.unwrap()
			.unwrap()
			.accept(MoqSessionOrigins::default())
			.await
			.unwrap()
	});
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		versions: vec![version.into()],
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();
	let connected = client.connect(format!("https://{addr}")).await.unwrap();
	(server, connected, accepted.await.unwrap())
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
