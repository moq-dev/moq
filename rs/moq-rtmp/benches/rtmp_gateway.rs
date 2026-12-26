//! RTMP over in-memory byte streams on kio's simulator, each call one deterministic run with no
//! sockets or host clock.
//!
//! - `rtmp_ingest`: encoders publish into the gateway ([`Client::forward`] into
//!   [`moq_rtmp::Publish::accept`]), swept over concurrent streams (1, 8, 32) by payload profile
//!   (`audio`: AAC alone, or `720p30`: H.264 and AAC). Each stream's broadcast must match, group for
//!   group and byte for byte, the same messages imported straight into an origin with no RTMP
//!   between, which a setup run does outside the measure.
//! - `rtmp_play`: broadcasts fanned out to RTMP players ([`moq_rtmp::Play::accept`] to
//!   [`Client::pull`]), swept over broadcasts (1, 4) by players per broadcast (1, 16, 64). Every
//!   player's copy must carry every group of its source from the one it joined at.
//!
//! Every message is paced at its timestamp, as an encoder sends it. Beside swole's compute and
//! memory measures, each call records `delivery_*` from a group's arrival at its source (or the
//! direct import) to its copy's, `delivered_groups`, and `joined_late_groups`.
//!
//! Run with `cargo bench -p moq-rtmp --bench rtmp_gateway`.

#[path = "../../moq-mux/benches/gateway/mod.rs"]
mod gateway;

use std::{fmt, net::SocketAddr, time::Duration};

use bytes::Bytes;
use futures_util::future::join_all;
use gateway::{Read, Verified, read, verify};
use kio::clock::{Instant, sim};
use moq_net::origin;
use moq_rtmp::{Client, Export, Import, Message, MessageKind, Pull, Request};
use swole::Counter;

/// The simulator's seed. Nothing here draws from it but the schedule.
const SEED: u64 = 0;
/// What each side of a connection buffers, as a socket's would.
const PIPE: usize = 64 * 1024;
/// How long each stream publishes.
const DURATION: Duration = Duration::from_secs(4);
/// How long players have to connect before the sources start.
const SETUP: Duration = Duration::from_secs(1);
/// How long a run may take, in simulated time, before it counts as stalled.
const TIMEOUT: Duration = Duration::from_secs(60);

/// AAC-LC at 48 kHz: 1024 samples a frame, about 128 kbps.
const AUDIO_FRAME: usize = 340;
const AUDIO_RATE: u64 = 48_000;
const AUDIO_SAMPLES: u64 = 1024;
/// H.264 at 30 fps with a two-second GOP, about 2.5 Mbps: a keyframe and its deltas.
const KEYFRAME: usize = 60_000;
const DELTA: usize = 8_500;
const FPS: u64 = 30;
const GOP: u64 = 60;

/// What a stream carries.
#[derive(Clone, Copy)]
enum Profile {
	Audio,
	Hd,
}

impl fmt::Display for Profile {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Audio => "audio",
			Self::Hd => "720p30",
		})
	}
}

/// A deterministic payload of `size` bytes for frame `index` of `stream`.
fn payload(stream: usize, index: u64, size: usize) -> impl Iterator<Item = u8> {
	let mut state = (stream as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ index.wrapping_add(1);
	(0..size).map(move |_| {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		state as u8
	})
}

/// Every message an encoder of `profile` sends for `stream`, in send order: the sequence
/// headers, then media interleaved by timestamp.
fn messages(profile: Profile, stream: usize) -> Vec<Message> {
	let mut messages = Vec::new();
	// AAC-LC, 48 kHz, stereo.
	messages.push(Message::new(
		MessageKind::Audio,
		Bytes::from_static(&[0xaf, 0x00, 0x11, 0x90]),
		0,
	));
	if let Profile::Hd = profile {
		// An avcC with a baseline SPS and PPS.
		let mut header = vec![0x17, 0x00, 0x00, 0x00, 0x00];
		header.extend_from_slice(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, 0x1f]);
		header.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
		messages.push(Message::new(MessageKind::Video, header.into(), 0));
	}

	let mut media = Vec::new();
	let frames = DURATION.as_secs() * AUDIO_RATE / AUDIO_SAMPLES;
	for index in 0..frames {
		let timestamp = index * AUDIO_SAMPLES * 1000 / AUDIO_RATE;
		let mut data = vec![0xaf, 0x01];
		data.extend(payload(stream, index, AUDIO_FRAME));
		media.push((
			timestamp,
			Message::new(MessageKind::Audio, data.into(), timestamp as u32),
		));
	}
	if let Profile::Hd = profile {
		for index in 0..DURATION.as_secs() * FPS {
			let timestamp = index * 1000 / FPS;
			let key = index % GOP == 0;
			let size = if key { KEYFRAME } else { DELTA };
			// A frame header, no composition offset, then one length-prefixed NAL unit.
			let mut data = vec![if key { 0x17 } else { 0x27 }, 0x01, 0, 0, 0];
			data.extend_from_slice(&(size as u32 + 1).to_be_bytes());
			data.push(if key { 0x65 } else { 0x41 });
			data.extend(payload(stream, index | 1 << 32, size));
			media.push((
				timestamp,
				Message::new(MessageKind::Video, data.into(), timestamp as u32),
			));
		}
	}
	// Stable, so audio stays ahead of video at a shared timestamp.
	media.sort_by_key(|(timestamp, _)| *timestamp);
	messages.extend(media.into_iter().map(|(_, message)| message));
	messages
}

/// When `message` is due, from the stream's start.
fn due(message: &Message) -> Duration {
	Duration::from_millis(u64::from(message.timestamp))
}

fn spawn_origin() -> origin::Producer {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	drop(sim::spawn(moq_net::clock::run(driver)));
	origin
}

fn path(name: &str) -> moq_net::Path {
	moq_net::Path::new(name).expect("path")
}

fn peer() -> SocketAddr {
	"127.0.0.1:1935".parse().expect("address")
}

fn url() -> url::Url {
	"rtmp://localhost/live".parse().expect("url")
}

/// Import `messages` into `origin` at `name` directly, each at its time from `start`.
async fn import(origin: origin::Producer, name: String, messages: Vec<Message>, start: Instant) {
	let mut import = Import::new(&origin, path(&name));
	import.ingest.linger = TIMEOUT;
	let mut importer = import.open().expect("import");
	for message in &messages {
		kio::clock::sleep_until(start.saturating_add(due(message))).await;
		importer.push(message).expect("push");
	}
	importer.finish().await.expect("finish");
}

/// Publish `messages` to the gateway over `stream` as an encoder would, each at its time from
/// `start`, then unpublish.
async fn encode(stream: tokio::io::DuplexStream, key: String, messages: Vec<Message>, start: Instant) {
	let client = Client::with_stream(stream, &url()).await.expect("connect");
	let mut forward = client.forward(&key).await.expect("publish");
	for message in &messages {
		let at = start.saturating_add(due(message));
		// Answer the gateway's acknowledgements while waiting for the next message.
		loop {
			tokio::select! {
				biased;
				() = kio::clock::sleep_until(at) => break,
				read = forward.read() => {
					read.expect("read");
					forward.flush().await.expect("flush");
				}
			}
		}
		forward.send(message).await.expect("send");
		forward.flush().await.expect("flush");
	}
	forward.finish().await.expect("unpublish");
}

/// Answer one connection on `stream` as the gateway does.
async fn serve(stream: tokio::io::DuplexStream, publisher: origin::Producer, subscriber: origin::Consumer) {
	match Request::handshake(stream, peer()).await.expect("handshake") {
		Some(Request::Publish(publish)) => {
			let name = publish.stream_key().to_string();
			let mut import = Import::new(&publisher, path(&name));
			import.ingest.linger = TIMEOUT;
			publish.accept(import).await.expect("ingest");
		}
		Some(Request::Play(play)) => {
			let name = play.stream_key().to_string();
			play.accept(Export::new(&subscriber, path(&name))).await.expect("play");
		}
		Some(_) => panic!("an unknown request"),
		None => panic!("the client left before publishing or playing"),
	}
}

/// Record what `verified` found.
fn report(verified: Verified) {
	static P50: Counter = Counter::new("delivery_p50_us");
	static P99: Counter = Counter::new("delivery_p99_us");
	static DELIVERED: Counter = Counter::new("delivered_groups");
	static JOINED_LATE: Counter = Counter::new("joined_late_groups");
	let mut delivery = verified.delivery;
	delivery.sort_unstable();
	let percentile = |p: usize| {
		let rank = (delivery.len() * p).div_ceil(100);
		delivery.get(rank.saturating_sub(1)).map_or(0, |d| d.as_micros() as u64)
	};
	P50.add(percentile(50));
	P99.add(percentile(99));
	DELIVERED.add(delivery.len() as u64);
	JOINED_LATE.add(verified.joined_late);
}

mod ingest {
	use super::*;

	#[derive(Clone, Copy)]
	pub struct Case {
		streams: usize,
		profile: Profile,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			write!(f, "{}streams-{}", self.streams, self.profile)
		}
	}

	pub fn cases() -> Vec<Case> {
		[1, 8, 32]
			.into_iter()
			.flat_map(|streams| [Profile::Audio, Profile::Hd].map(|profile| Case { streams, profile }))
			.collect()
	}

	/// Each stream's messages, and what importing them directly gives.
	pub struct Fixture {
		case: Case,
		streams: Vec<(Vec<Message>, Read)>,
	}

	/// Import every stream's messages straight into an origin, on the same schedule a call
	/// publishes them, so its broadcasts and arrival times are the reference a call checks
	/// against.
	pub fn setup(case: Case) -> Fixture {
		let streams = (0..case.streams)
			.map(|stream| messages(case.profile, stream))
			.collect::<Vec<_>>();
		let references = sim::run_seeded(SEED, {
			let streams = streams.clone();
			async move {
				let origin = spawn_origin();
				let start = Instant::now();
				for (stream, messages) in streams.into_iter().enumerate() {
					drop(sim::spawn(import(
						origin.clone(),
						format!("stream{stream}"),
						messages,
						start,
					)));
				}
				let reads =
					(0..case.streams).map(|stream| read::<()>(origin.consume(), path(&format!("stream{stream}"))));
				kio::clock::timeout(TIMEOUT, join_all(reads))
					.await
					.expect("the direct import stalled")
			}
		});
		Fixture {
			case,
			streams: streams.into_iter().zip(references).collect(),
		}
	}

	#[swole::bench(args = cases(), setup = setup)]
	fn rtmp_ingest(Fixture { case, streams }: Fixture) {
		sim::run_seeded(SEED, async move {
			let origin = spawn_origin();
			let start = Instant::now();
			let mut references = Vec::new();
			for (stream, (messages, reference)) in streams.into_iter().enumerate() {
				let (encoder, gateway) = tokio::io::duplex(PIPE);
				drop(sim::spawn(serve(gateway, origin.clone(), origin.consume())));
				drop(sim::spawn(encode(encoder, format!("stream{stream}"), messages, start)));
				references.push(reference);
			}
			let reads = (0..case.streams).map(|stream| read::<()>(origin.consume(), path(&format!("stream{stream}"))));
			let reads = kio::clock::timeout(TIMEOUT, join_all(reads))
				.await
				.expect("the ingest stalled");
			let mut verified = Verified::default();
			for (stream, (reference, received)) in references.iter().zip(&reads).enumerate() {
				verify(&format!("stream {stream}"), reference, received, &mut verified);
			}
			assert_eq!(verified.joined_late, 0, "an ingest dropped its first groups");
			report(verified);
		})
	}
}

mod play {
	use super::*;

	#[derive(Clone, Copy)]
	pub struct Case {
		broadcasts: usize,
		players: usize,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			write!(f, "{}broadcasts-{}players", self.broadcasts, self.players)
		}
	}

	pub fn cases() -> Vec<Case> {
		[1, 4]
			.into_iter()
			.flat_map(|broadcasts| [1, 16, 64].map(|players| Case { broadcasts, players }))
			.collect()
	}

	/// Each broadcast's messages.
	pub struct Fixture {
		case: Case,
		broadcasts: Vec<Vec<Message>>,
	}

	pub fn setup(case: Case) -> Fixture {
		sim::run_seeded(SEED, async {});
		Fixture {
			case,
			broadcasts: (0..case.broadcasts)
				.map(|broadcast| messages(Profile::Hd, broadcast))
				.collect(),
		}
	}

	/// Play `key` from the gateway over `stream`, importing what it receives into `origin` as
	/// `name`.
	async fn player(stream: tokio::io::DuplexStream, key: String, origin: origin::Producer, name: String) {
		let client = Client::with_stream(stream, &url()).await.expect("connect");
		let mut pull = Pull::new(&key, &origin, path(&name));
		pull.ingest.linger = TIMEOUT;
		client.pull(pull).await.expect("pull");
	}

	#[swole::bench(args = cases(), setup = setup)]
	fn rtmp_play(Fixture { case, broadcasts }: Fixture) {
		sim::run_seeded(SEED, async move {
			// The sources start once every player has had time to connect, so each joins at the
			// first group.
			let (sources, players) = (spawn_origin(), spawn_origin());
			let start = Instant::now().saturating_add(SETUP);
			for (broadcast, messages) in broadcasts.into_iter().enumerate() {
				drop(sim::spawn(import(
					sources.clone(),
					format!("broadcast{broadcast}"),
					messages,
					start,
				)));
				for player in 0..case.players {
					let (client, gateway) = tokio::io::duplex(PIPE);
					drop(sim::spawn(serve(gateway, sources.clone(), sources.consume())));
					drop(sim::spawn(super::play::player(
						client,
						format!("broadcast{broadcast}"),
						players.clone(),
						format!("broadcast{broadcast}/player{player}"),
					)));
				}
			}
			let reads = (0..case.broadcasts).map(|broadcast| {
				let (sources, players) = (sources.consume(), players.consume());
				async move {
					let source = read::<()>(sources, path(&format!("broadcast{broadcast}")));
					let copies = join_all((0..case.players).map(|player| {
						read::<()>(players.clone(), path(&format!("broadcast{broadcast}/player{player}")))
					}));
					futures_util::future::join(source, copies).await
				}
			});
			let reads = kio::clock::timeout(TIMEOUT, join_all(reads))
				.await
				.expect("the players stalled");
			let mut verified = Verified::default();
			for (broadcast, (source, copies)) in reads.iter().enumerate() {
				for (player, copy) in copies.iter().enumerate() {
					verify(
						&format!("broadcast {broadcast} player {player}"),
						source,
						copy,
						&mut verified,
					);
				}
			}
			report(verified);
		})
	}
}

fn main() {
	swole::main();
}
