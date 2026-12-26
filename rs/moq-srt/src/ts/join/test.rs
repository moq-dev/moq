use bytes::Bytes;
use kio::clock::{sleep, timeout};
use moq_net::frame::Frame;
use moq_net::origin::RouteOptions;
use moq_net::track::Position;
use moq_net::{Timestamp, group};

use super::*;
use crate::ts::{ImportMode, Join, Options, Publisher, Subscriber};

/// Real 5s captures: H.264 and AAC with cues to demux, and one at a constant rate to carry whole.
const SEMANTIC: &[u8] = include_bytes!("../../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
const PASSTHROUGH: &[u8] = include_bytes!("../../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");

const LINGER: Duration = Duration::from_secs(30);
/// Long past the linger and every wait of the probe.
const FOREVER: Duration = Duration::from_secs(120);

fn produce_origin(proxy: bool) -> origin::Producer {
	let mut config = origin::Config::default();
	config.proxy = proxy;
	let (origin, driver) = origin::Producer::new(config);
	tokio::spawn(moq_net::clock::run(driver));
	origin
}

/// A broadcast at a path whose tracks the test drives group by group.
struct Feed {
	route: origin::Route,
	catalog: moq_mux::catalog::Producer<ts::Ext>,
}

impl Feed {
	fn new(origin: &origin::Producer, path: &str, options: RouteOptions) -> Self {
		let route = origin.route(path, options).unwrap();
		let catalog = moq_mux::catalog::Producer::new(
			&mut route.broadcast().clone(),
			moq_mux::catalog::Config::default().with_catalog(hang::Catalog::<ts::Ext>::default()),
		)
		.unwrap();
		Self { route, catalog }
	}

	fn live(origin: &origin::Producer) -> Self {
		Self::new(origin, "live", RouteOptions::default())
	}

	/// List audio rendition `name`.
	fn list(&mut self, name: &str, enabled: bool) {
		let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
		config.container = hang::catalog::Container::Legacy;
		config.enabled = enabled;
		let mut catalog = self.catalog.modify(None).unwrap();
		catalog.audio.renditions.insert(name.to_string(), config);
	}

	/// List audio rendition `name` and create its track.
	fn track(&mut self, name: &str) -> track::Producer {
		self.list(name, true);
		let info = hang::container::track_info(hang::catalog::PRIORITY.audio);
		self.route.broadcast().create_track(name, info).unwrap()
	}
}

fn frame(at: u64) -> Frame {
	Frame::new(Timestamp::from_millis(at).unwrap(), Bytes::from_static(&[0; 64]))
}

/// Open a group at `at` milliseconds.
fn open(track: &track::Producer, at: u64) -> group::Producer {
	track.append_group(frame(at)).unwrap()
}

/// End a group at its last frame.
fn close(group: group::Producer) {
	let end = group.latest().unwrap();
	group.finish_at(end.value()).unwrap();
}

/// Append a whole group at `at` milliseconds.
fn append(track: &track::Producer, at: u64) {
	close(open(track, at));
}

/// A play of `live` on `origin`: the identity it joins, and when.
fn join(origin: &origin::Producer) -> tokio::task::JoinHandle<Result<Option<moq_net::Identity>>> {
	let consumer = origin.consume();
	tokio::spawn(async move {
		let mut following = consumer.follow("live", None).unwrap();
		let live = live(&consumer, &mut following, false).await?;
		Ok(live.map(|live| live.source.broadcast().info().identity.clone().unwrap()))
	})
}

/// The play stays waiting for `wait`.
async fn waits<T: std::fmt::Debug>(play: &mut tokio::task::JoinHandle<T>, wait: Duration) {
	if let Ok(joined) = timeout(wait, play).await {
		panic!("the play joined: {joined:?}");
	}
}

/// The play joins `identity` within a second.
async fn joins(play: tokio::task::JoinHandle<Result<Option<moq_net::Identity>>>, identity: moq_net::Identity) {
	let joined = timeout(Duration::from_secs(1), play).await.expect("still waiting");
	assert_eq!(joined.unwrap().unwrap(), Some(identity));
}

fn publisher(origin: &origin::Producer, passthrough: bool) -> (Publisher, &'static [u8]) {
	let (mode, clip) = match passthrough {
		true => (ImportMode::Passthrough, PASSTHROUGH),
		false => (ImportMode::Semantic(None), SEMANTIC),
	};
	(Publisher::new(origin, "live", Default::default(), mode).unwrap(), clip)
}

/// The issue: a player reconnecting while the finished ingest lingers gets nothing of it, past
/// the linger too, and then plays the next publisher from its live edge to its end.
#[tokio::test(start_paused = true)]
async fn a_play_waits_past_a_lingering_ingest_for_the_next_publisher() {
	for passthrough in [false, true] {
		for wait in [LINGER / 2, LINGER * 2] {
			let origin = produce_origin(false);
			let (mut first, clip) = publisher(&origin, passthrough);
			first.feed(Bytes::from_static(clip), None).unwrap();
			let linger = tokio::spawn(first.finish(LINGER).unwrap().wait());

			let consumer = origin.consume();
			let options = Options {
				passthrough,
				latency: Duration::from_secs(1),
				join: Join::Live,
				..Default::default()
			};
			let mut play = tokio::spawn(async move {
				let mut subscriber = Subscriber::new(&consumer, "live", options).await.unwrap().unwrap();
				let mut output = Vec::new();
				while let Some(frame) = subscriber.next().await.unwrap() {
					output.extend_from_slice(&frame.payload);
				}
				output
			});
			waits(&mut play, wait).await;
			assert_eq!(linger.is_finished(), wait > LINGER);

			let (mut second, clip) = publisher(&origin, passthrough);
			for chunk in clip.chunks(clip.len() / 188 / 50 * 188) {
				second.feed(Bytes::from_static(chunk), None).unwrap();
				sleep(Duration::from_millis(100)).await;
			}
			let _finished = second.finish(LINGER).unwrap();
			let output = timeout(FOREVER, play).await.expect("never ended").unwrap();
			assert!(output.len() > clip.len() / 4, "only {} of {}", output.len(), clip.len());
			if passthrough {
				assert!(clip.ends_with(&output), "not the second publisher's packets");
			}
		}
	}
}

/// The same finished identity announced again is still finished.
#[tokio::test(start_paused = true)]
async fn a_finished_identity_announced_again_is_still_skipped() {
	let origin = produce_origin(false);
	let identity = moq_net::Identity::random();
	let finished = |epoch| {
		let mut feed = Feed::new(
			&origin,
			"live",
			RouteOptions::default().with_identity(identity.clone(), epoch),
		);
		let track = feed.track("audio");
		append(&track, 0);
		append(&track, 1000);
		let track = track.finish().unwrap();
		feed.catalog.finish().unwrap();
		(feed, track)
	};
	let first = finished(1);
	let mut play = join(&origin);
	waits(&mut play, LINGER).await;
	first.0.route.broadcast().close();
	drop(first);
	waits(&mut play, LINGER).await;
	let second = finished(2);
	waits(&mut play, LINGER).await;

	let mut feed = Feed::live(&origin);
	let track = feed.track("audio");
	append(&track, 0);
	waits(&mut play, Duration::from_secs(1)).await;
	append(&track, 1000);
	joins(play, feed.route.identity()).await;
	drop(second);
}

/// A track that declared an end ahead of its live edge is still producing up to it.
#[tokio::test(start_paused = true)]
async fn a_declared_end_ahead_is_live() {
	let origin = produce_origin(false);
	let mut feed = Feed::live(&origin);
	let mut track = feed.track("audio");
	append(&track, 0);
	track.finish_at(Position::group(60_000_000)).unwrap();
	joins(join(&origin), feed.route.identity()).await;
}

/// One live track is enough, whatever became of the others and of the catalog.
#[tokio::test(start_paused = true)]
async fn one_live_track_plays_the_broadcast() {
	for finished_catalog in [false, true] {
		let origin = produce_origin(false);
		let mut feed = Feed::live(&origin);
		// Disabled, so never asked for: nothing serves it.
		feed.list("disabled", false);
		let (ended, aborted, _empty) = (feed.track("ended"), feed.track("aborted"), feed.track("empty"));
		let live = feed.track("live");
		append(&ended, 0);
		append(&aborted, 0);
		append(&live, 0);
		let _ended = ended.finish().unwrap();
		drop(aborted);
		if finished_catalog {
			feed.catalog.finish().unwrap();
		}
		let mut play = join(&origin);
		waits(&mut play, LINGER).await;
		append(&live, 1000);
		joins(play, feed.route.identity()).await;
	}
}

/// A disabled rendition nothing serves does not keep a finished broadcast from reading so.
#[tokio::test(start_paused = true)]
async fn a_disabled_rendition_does_not_fail_a_finished_broadcast() {
	let origin = produce_origin(false);
	let mut feed = Feed::live(&origin);
	feed.list("disabled", false);
	let track = feed.track("audio");
	append(&track, 0);
	let _track = track.finish().unwrap();
	feed.catalog.finish().unwrap();
	waits(&mut join(&origin), FOREVER).await;
}

/// More frames of the group joined prove nothing: a finished group still arriving looks alike.
#[tokio::test(start_paused = true)]
async fn only_a_new_group_is_live() {
	let origin = produce_origin(false);
	let mut feed = Feed::live(&origin);
	let track = feed.track("audio");
	let mut group = open(&track, 0);
	let mut play = join(&origin);
	for at in 1..10 {
		waits(&mut play, Duration::from_millis(100)).await;
		group.write_frame(frame(at * 100)).unwrap();
	}
	waits(&mut play, Duration::from_secs(1)).await;
	close(group);
	append(&track, 1000);
	joins(play, feed.route.identity()).await;
}

/// Tracks reset by a publisher that keeps serving fail the play rather than hold it, once the
/// publisher had time to leave; one that does leave, or is replaced, is waited past.
#[tokio::test(start_paused = true)]
async fn a_reset_track_fails_the_play_unless_the_publisher_leaves() {
	let failing = |origin: &origin::Producer| {
		let mut feed = Feed::live(origin);
		let track = feed.track("audio");
		append(&track, 0);
		drop(track);
		feed
	};

	let origin = produce_origin(false);
	let _feed = failing(&origin);
	let mut play = join(&origin);
	waits(&mut play, SETTLE - Duration::from_millis(100)).await;
	let failed = timeout(Duration::from_secs(1), play).await.expect("held the player");
	failed.unwrap().unwrap_err();

	let origin = produce_origin(false);
	let feed = failing(&origin);
	let mut play = join(&origin);
	waits(&mut play, SETTLE / 2).await;
	drop(feed);
	waits(&mut play, FOREVER).await;
}

/// A catalog readers reject fails at once: no wait fixes it.
#[tokio::test(start_paused = true)]
async fn a_rejected_catalog_fails_at_once() {
	let origin = produce_origin(false);
	let route = origin.route("live", RouteOptions::default()).unwrap();
	let info = hang::Catalog::default_track_info();
	let catalog = route
		.broadcast()
		.create_track(hang::Catalog::DEFAULT_NAME, info)
		.unwrap();
	// The reference walks above the root.
	let escaping = br#"{"audio":{"renditions":{"a":{"codec":"opus","sampleRate":48000,"numberOfChannels":2,"broadcast":"../../a"}}}}"#;
	let snapshot = Frame::new(Timestamp::from_millis(0).unwrap(), Bytes::from_static(escaping));
	close(catalog.append_group(snapshot).unwrap());
	let failed = timeout(Duration::from_secs(1), join(&origin))
		.await
		.expect("held the player");
	failed.unwrap().unwrap_err();
}

/// A rendition may name a track other than its ID.
#[tokio::test(start_paused = true)]
async fn a_rendition_is_probed_on_the_track_it_names() {
	let origin = produce_origin(false);
	let mut feed = Feed::live(&origin);
	let track = feed.track("audio");
	{
		let mut catalog = feed.catalog.modify(None).unwrap();
		let mut config = catalog.audio.renditions.remove("audio").unwrap();
		config.track = Some("audio".to_string());
		catalog.audio.renditions.insert("english".to_string(), config);
	}
	append(&track, 0);
	let mut play = join(&origin);
	waits(&mut play, Duration::from_secs(1)).await;
	append(&track, 1000);
	joins(play, feed.route.identity()).await;
}

/// A catalog refused for good fails the play, while one nothing serves there is waited past, as is
/// a publisher that leaves naming no cause.
#[tokio::test(start_paused = true)]
async fn only_a_permanent_refusal_fails_at_once() {
	let origin = produce_origin(false);
	let feed = Feed::live(&origin);
	let source = Source::new(origin.consume(), feed.route.broadcast().consume());
	let verdict = |err: moq_net::Error, cataloged| failed(&source, err.into(), cataloged);
	for cataloged in [false, true] {
		assert!(verdict(StreamError::Unauthorized.into(), cataloged).is_err());
		assert!(matches!(
			verdict(moq_net::Error::Remote(0), cataloged),
			Ok(Verdict::Failed(_))
		));
		assert!(matches!(
			verdict(StreamError::Cancel.into(), cataloged),
			Ok(Verdict::Failed(_))
		));
	}
	assert!(matches!(
		verdict(StreamError::NotFound.into(), false),
		Ok(Verdict::Absent)
	));
	assert!(verdict(StreamError::NotFound.into(), true).is_err());
}

/// A passthrough play of a demultiplexed broadcast reports the mismatch while it is live, and
/// waits past one that finished.
#[tokio::test(start_paused = true)]
async fn a_passthrough_play_refuses_a_demultiplexed_broadcast() {
	let origin = produce_origin(false);
	let options = Options {
		passthrough: true,
		join: Join::Live,
		..Default::default()
	};
	let play = || {
		let consumer = origin.consume();
		tokio::spawn(async move {
			let mut subscriber = Subscriber::new(&consumer, "live", options).await?.unwrap();
			subscriber.next().await.map(|frame| frame.map(|frame| frame.payload))
		})
	};
	let (mut publisher, clip) = publisher(&origin, false);
	publisher.feed(Bytes::from_static(clip), None).unwrap();
	let refused = timeout(Duration::from_secs(1), play()).await.expect("held the player");
	let err = refused.unwrap().unwrap_err();
	assert!(err.to_string().contains("demultiplexed"), "{err}");

	let _finished = publisher.finish(FOREVER * 2).unwrap();
	waits(&mut play(), FOREVER).await;
}

const VERSIONS: [&str; 6] = [
	"moq-lite-05",
	"moq-lite-06",
	"moq-lite-07",
	"moq-transport-18",
	"moq-transport-20",
	"moq-transport-22",
];

/// Forward `from` to `to` over one session of `version`, each message `latency` in flight.
async fn link(
	from: &origin::Producer,
	to: &origin::Producer,
	version: &str,
	latency: Duration,
) -> (moq_net::Session, moq_net::Session) {
	let version: moq_net::Version = version.parse().unwrap();
	let mut config = moq_net::transport::memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	config.latency = latency;
	let (client, server) = moq_net::transport::memory::pair(config);
	let publish = moq_net::Client::new()
		.with_versions(version.into())
		.with_publisher(from.consume());
	let subscribe = moq_net::Server::new()
		.with_versions(version.into())
		.with_subscriber(to.clone());
	tokio::join!(
		async {
			let (session, driver) = publish.connect(kio::clock::now(), client).await.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		},
		async {
			let (session, driver) = subscribe.accept(kio::clock::now(), server).await.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		}
	)
}

/// Behind a relay, a broadcast that finished reads so whatever order its last group and its end
/// arrive in, and the next publisher plays through the same wait.
#[tokio::test(start_paused = true)]
async fn a_relayed_broadcast_that_finished_is_skipped() {
	for version in VERSIONS {
		for latency in [Duration::ZERO, Duration::from_millis(150)] {
			let (source, relay, edge) = (produce_origin(false), produce_origin(true), produce_origin(false));
			let _up = link(&source, &relay, version, latency).await;
			let _down = link(&relay, &edge, version, latency).await;

			let mut feed = Feed::live(&source);
			let (video, audio) = (feed.track("video"), feed.track("audio"));
			for at in 0..3 {
				let mut group = open(&video, at * 1000);
				for frame in 1..50 {
					group.write_frame(self::frame(at * 1000 + frame * 20)).unwrap();
				}
				close(group);
				append(&audio, at * 1000);
			}
			let _finished = (video.finish().unwrap(), audio.finish().unwrap());
			feed.catalog.finish().unwrap();

			let mut play = join(&edge);
			waits(&mut play, LINGER).await;
			// Another play finds the relay's copy already warm.
			let mut warm = join(&edge);
			waits(&mut warm, LINGER).await;
			feed.route.broadcast().close();
			drop(feed);
			waits(&mut play, LINGER).await;

			let mut next = Feed::live(&source);
			let track = next.track("audio");
			for at in 0..5 {
				append(&track, at * 1000);
				sleep(Duration::from_secs(1)).await;
			}
			for play in [play, warm] {
				let joined = timeout(Duration::from_secs(1), play).await;
				let joined = joined.unwrap_or_else(|_| panic!("{version} at {latency:?}: still waiting"));
				assert!(joined.unwrap().unwrap().is_some(), "{version} at {latency:?}");
			}
		}
	}
}

/// A parent's route covers a nested path without serving it, so its refusal keeps the play
/// waiting rather than ending it.
#[tokio::test(start_paused = true)]
async fn a_nested_path_waits_under_a_live_parent() {
	for version in VERSIONS {
		let (source, edge) = (produce_origin(false), produce_origin(false));
		let _link = link(&source, &edge, version, Duration::from_millis(20)).await;
		let mut parent = Feed::new(&source, "cam", RouteOptions::default());
		let track = parent.track("audio");
		tokio::spawn(async move {
			for at in 0..1_000 {
				append(&track, at * 1000);
				sleep(Duration::from_secs(1)).await;
			}
		});

		let consumer = edge.consume();
		let mut play = tokio::spawn(async move {
			let mut following = consumer.follow("cam/transcode", None).unwrap();
			live(&consumer, &mut following, false).await.map(|live| live.is_some())
		});
		let nested = |finished| {
			let mut feed = Feed::new(&source, "cam/transcode", RouteOptions::default());
			let track = feed.track("audio");
			append(&track, 0);
			if finished {
				feed.catalog.finish().unwrap();
			}
			(feed, track)
		};
		// Only the parent covers the path, then the finished child does, then the parent again.
		waits(&mut play, LINGER).await;
		let (feed, track) = nested(true);
		let track = track.finish().unwrap();
		waits(&mut play, LINGER).await;
		feed.route.broadcast().close();
		drop((feed, track));
		waits(&mut play, LINGER).await;

		let (_feed, track) = nested(false);
		waits(&mut play, Duration::from_secs(1)).await;
		append(&track, 1000);
		let joined = timeout(Duration::from_secs(1), play).await;
		assert!(joined.expect("still waiting").unwrap().unwrap(), "{version}");
	}
}

/// The origin closing ends the wait.
#[tokio::test(start_paused = true)]
async fn a_closed_origin_ends_the_wait() {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	let driver = tokio::spawn(moq_net::clock::run(driver));
	let mut play = join(&origin);
	waits(&mut play, LINGER).await;
	driver.abort();
	let ended = timeout(Duration::from_secs(1), play).await.expect("still waiting");
	assert_eq!(ended.unwrap().unwrap(), None);
}
