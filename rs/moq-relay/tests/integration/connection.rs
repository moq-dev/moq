//! A relay [`Connection`](moq_relay::Connection) over the in-memory transport: admission,
//! the cluster origin, and stats, with no socket and on kio's simulator.

use moq_net::frame::Frame;
use std::time::Duration;

use moq_net::stats;
use moq_relay::sim;

use crate::memory::{self, connect, connect_as, newest};

/// Long enough that only a hang reaches it; simulated time skips straight there.
const TIMEOUT: Duration = Duration::from_secs(60);

/// A session an embedder hands to `Connection::accepted` reaches the decider with the
/// transport and the peer identity the embedder's handshake verified.
#[kio::test]
async fn an_accepted_sessions_identity_reaches_the_decider() {
	let (auth, mut admissions) = moq_relay::auth::Auth::embedded("test");
	let cluster = memory::cluster();
	let decided = kio::clock::sim::spawn(async move {
		let admission = admissions.next().await.expect("an admission");
		let request = admission.request.clone();
		admission.grant(moq_auth::lease::Consumer::fixed(moq_auth::Grant::new(
			moq_auth::Prefix::all(),
			moq_auth::Prefix::all(),
		)));
		request
	});
	let _session = kio::clock::timeout(
		TIMEOUT,
		connect_as(
			moq_net::Client::new(),
			newest(),
			&cluster,
			&auth,
			moq_auth::Transport::Embedded,
			Some("ed25519:9c41".into()),
		),
	)
	.await
	.expect("connected in time")
	.expect("admitted");
	let request = kio::clock::timeout(TIMEOUT, decided)
		.await
		.expect("decided in time")
		.expect("the decider task");
	assert_eq!(request.transport, moq_auth::Transport::Embedded);
	assert_eq!(request.identity.as_deref(), Some("ed25519:9c41"));
}

/// The relay preserves every legal QUIC-varint sequence, including values beyond
/// JavaScript's exact number range, on each flavour used by the browser bindings.
#[kio::test]
async fn largest_quic_sequence_reaches_the_subscriber() {
	for alpn in ["moq-lite-02", "moq-lite-06", "moq-transport-22"] {
		let version = alpn.parse().unwrap();
		let auth = memory::public(&[""], &[], &[]);
		let cluster = memory::cluster();
		let publisher = sim::origin();
		let broadcast = publisher
			.route("ladder", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		// moq-transport carries a frame's time as its Group ID, which a sequence past a
		// timestamp's range can't be, so that track is untimed.
		let untimed = alpn.starts_with("moq-transport");
		let info = match untimed {
			true => moq_net::track::Info::default(),
			false => moq_net::track::Info::default().with_timescale(moq_net::Timescale::MICRO),
		};
		let track = broadcast.broadcast().create_track("data", info).unwrap();
		broadcast.announce().unwrap();
		let _publisher = connect(
			moq_net::Client::new().with_publisher(publisher.consume()),
			version,
			&cluster,
			&auth,
		)
		.await
		.unwrap();
		let subscriber = sim::origin();
		let _subscriber = connect(
			moq_net::Client::new().with_subscriber(subscriber.clone()),
			version,
			&cluster,
			&auth,
		)
		.await
		.unwrap();
		let remote = subscriber
			.consume()
			.follow("ladder", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut sub = remote.track("data").unwrap().subscribe(None).await.unwrap();
		for sequence in [5, 1 << 32, (1 << 53) - 1, (1 << 53) + 1, (1 << 62) - 1] {
			// Timestamps stop at 2^61 - 1, the most lite-05/06 can zigzag as a first frame.
			let timestamp = match untimed {
				true => moq_net::Timestamp::unscaled(sequence),
				false => moq_net::Timestamp::from_micros(sequence.min((1 << 61) - 1)).unwrap(),
			};
			let key = timestamp.value();
			let group = track.append_group(Frame::new(timestamp, b"ladder".as_ref())).unwrap();
			group.finish().unwrap();
			let mut got = kio::clock::timeout(TIMEOUT, sub.recv_group())
				.await
				.unwrap_or_else(|_| panic!("{alpn} sequence={sequence} hung"))
				.unwrap()
				.unwrap();
			assert_eq!(got.start, key, "{alpn}");
			let frame = got.read_frame().await.unwrap().unwrap();
			assert_eq!(frame.payload, b"ladder".as_ref());
			// Lite-02 carries no timestamps and lite-06 drops them, so their frames arrive scale-less at
			// their group key.
			let expected = match alpn {
				"moq-lite-02" | "moq-lite-06" => moq_net::Timestamp::unscaled(key),
				_ => timestamp,
			};
			assert_eq!(frame.timestamp, expected, "{alpn}");
		}
	}
}

/// A publisher of one broadcast holding one frame, kept alive by the returned handles.
fn publish(
	name: &str,
) -> (
	moq_net::origin::Producer,
	moq_net::origin::Route,
	moq_net::track::Producer,
) {
	let origin = sim::origin();
	let broadcast = origin
		.route(name, moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = broadcast.broadcast().create_track("video", info).expect("create track");
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			name.as_bytes(),
		))
		.expect("append group");
	group.finish().expect("finish group");
	(origin, broadcast, track)
}

/// The next active route's prefix.
async fn next_active(announced: &mut moq_net::origin::Routes) -> String {
	loop {
		match kio::clock::timeout(TIMEOUT, announced.next())
			.await
			.expect("announcement timeout")
			.expect("origin closed")
		{
			moq_net::origin::RouteEvent {
				kind:
					moq_net::origin::RouteKind::Start
					| moq_net::origin::RouteKind::Update
					| moq_net::origin::RouteKind::Restart,
				announce: route,
				..
			} => return route.prefix.to_string(),
			moq_net::origin::RouteEvent {
				kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
				..
			} => {}
			other => panic!("unexpected route event {other:?}"),
		}
	}
}

/// A session the relay refuses closes with the refusal, whether or not its SETUP
/// was answered first.
async fn assert_refused(result: Result<moq_net::Session, moq_net::Error>) {
	let err = match result {
		Ok(session) => kio::clock::timeout(TIMEOUT, session.closed())
			.await
			.expect("the relay must close a refused session, not leave it open"),
		Err(err) => err,
	};
	assert_eq!(moq_net::SessionError::from(&err), moq_net::SessionError::Unauthorized);
}

/// A session declaring the relay's own Hop ID is the relay reaching itself, so it is
/// refused instead of served with every route it sends dropped as reflected. A session
/// declaring any other is served. From lite-07 a session that only publishes forwards
/// nothing and declares no identity; `a_relay_dialing_itself_on_lite07_is_refused` covers
/// the relay that dials itself as a peer.
#[kio::test]
async fn a_session_declaring_the_relays_own_hop_is_refused() {
	for alpn in ["moq-lite-05", "moq-lite-06", "moq-lite-07"] {
		let version: moq_net::Version = alpn.parse().unwrap();
		let auth = memory::public(&[""], &[], &[]);
		let cluster = memory::cluster();
		if alpn != "moq-lite-07" {
			let client = moq_net::Client::new().with_publisher(cluster.origin.consume());
			let err = match connect(client, version, &cluster, &auth).await {
				Ok(session) => kio::clock::timeout(TIMEOUT, session.closed())
					.await
					.expect("the relay must close a session declaring its own identity"),
				Err(err) => err,
			};
			assert_eq!(
				moq_net::SessionError::from(&err),
				moq_net::SessionError::Internal,
				"{alpn}"
			);
		}

		let client = moq_net::Client::new().with_publisher(sim::origin().consume());
		let session = connect(client, version, &cluster, &auth)
			.await
			.expect("another hop connects");
		assert!(
			kio::clock::timeout(TIMEOUT, session.closed()).await.is_err(),
			"{alpn}: a session declaring another identity stays open"
		);
	}
}

#[test]
fn a_relay_dialing_itself_on_lite07_is_refused() {
	memory::run(a_relay_dialing_itself_on_lite07_is_refused_inner);
}

/// A relay whose cluster peer URL reaches itself under a spelling its self filter
/// misses, as an IP does for its hostname, refuses that lite-07 session from its own
/// SETUP, so its dialer redials instead of holding a session with itself.
async fn a_relay_dialing_itself_on_lite07_is_refused_inner() {
	use futures_util::StreamExt;

	let net = sim::Net::new();
	let auth = memory::public(&[""], &[], &[]);
	let cluster = memory::spawn_cluster(net.options("self", &["self"]));
	let (_trigger, shutdown) = moq_relay::shutdown::Observer::new(TIMEOUT);
	let mut accepts = net.relay("self", &cluster, &auth, &shutdown);
	let mut connect = moq_tokio::connect::Config::default();
	connect.version = vec!["moq-lite-07".parse().unwrap()];
	memory::start(cluster, connect).await;

	for attempt in ["dial", "redial after the refusal"] {
		kio::clock::timeout(TIMEOUT, accepts.next())
			.await
			.unwrap_or_else(|_| panic!("no {attempt}: the relay held a session with itself"))
			.expect("the relay stopped accepting");
	}
}

/// A publisher whose grant covers only subscribing is refused during the handshake,
/// instead of accepted to stream into a dropped session forever. Its SETUP's role
/// says it publishes.
#[kio::test]
async fn subscribe_only_public_rejects_publisher_role() {
	let auth = memory::public(&[], &[], &[""]);
	let (origin, _broadcast, _track) = publish("cam");
	let client = moq_net::Client::new().with_publisher(origin.consume());
	assert_refused(connect(client, newest(), &memory::cluster(), &auth).await).await;
}

/// The same grant keeps a subscriber: the role gate refuses only the mismatched direction.
#[kio::test]
async fn subscribe_only_public_accepts_subscriber_role() {
	let auth = memory::public(&[], &[], &[""]);
	let client = moq_net::Client::new().with_subscriber(sim::origin());
	let session = connect(client, newest(), &memory::cluster(), &auth)
		.await
		.expect("subscriber connects");
	assert!(
		kio::clock::timeout(TIMEOUT, session.closed()).await.is_err(),
		"subscribe-only relay should keep a subscriber session open"
	);
}

/// The mirror: a subscriber whose grant covers only publishing is refused.
#[kio::test]
async fn publish_only_public_rejects_subscriber_role() {
	let auth = memory::public(&[], &[""], &[]);
	let client = moq_net::Client::new().with_subscriber(sim::origin());
	assert_refused(connect(client, newest(), &memory::cluster(), &auth).await).await;
}

/// Two publish-only clients share one relay, and a subscriber sees both broadcasts:
/// neither tears the other down.
#[kio::test]
async fn two_publish_only_clients_coexist() {
	let auth = memory::public(&[""], &[], &[]);
	let cluster = memory::cluster();

	let (alpha, _alpha_broadcast, _alpha_track) = publish("alpha");
	let (beta, _beta_broadcast, _beta_track) = publish("beta");
	let _alpha = connect(
		moq_net::Client::new().with_publisher(alpha.consume()),
		newest(),
		&cluster,
		&auth,
	)
	.await
	.expect("alpha connects");
	let _beta = connect(
		moq_net::Client::new().with_publisher(beta.consume()),
		newest(),
		&cluster,
		&auth,
	)
	.await
	.expect("beta connects");

	let origin = sim::origin();
	let mut announced = origin.consume().routes();
	let _subscriber = connect(
		moq_net::Client::new().with_subscriber(origin),
		newest(),
		&cluster,
		&auth,
	)
	.await
	.expect("subscriber connects");

	let mut seen = [next_active(&mut announced).await, next_active(&mut announced).await];
	seen.sort();
	assert_eq!(seen, ["alpha", "beta"]);
}

/// The decider is asked about the path, query, and role the SETUP carried, and the
/// grant it answers is rooted at that path: a publisher's broadcast reaches a root
/// subscriber under it, frames and all.
#[kio::test]
async fn the_setup_path_reaches_the_decider_and_roots_the_grant() {
	let (auth, mut admissions) = moq_relay::auth::Auth::embedded("test");
	let decider = kio::clock::sim::spawn(async move {
		let mut seen = Vec::new();
		while let Some(admission) = admissions.next().await {
			seen.push(admission.request.clone());
			let all = moq_auth::Prefixes::all();
			admission.grant(moq_auth::lease::Consumer::fixed(moq_auth::Grant::new(all.clone(), all)));
			if seen.len() == 2 {
				return seen;
			}
		}
		seen
	});
	let cluster = memory::cluster();

	let (origin, _broadcast, _track) = publish("cam");
	let publisher = moq_net::Client::new()
		.with_publisher(origin.consume())
		.with_url("moql://relay.example.com/room?jwt=token".parse().unwrap());
	let _publisher = connect(publisher, newest(), &cluster, &auth)
		.await
		.expect("publisher connects");

	let origin = sim::origin();
	let consumer = origin.consume();
	let mut announced = consumer.routes();
	let _subscriber = connect(
		moq_net::Client::new().with_subscriber(origin),
		newest(),
		&cluster,
		&auth,
	)
	.await
	.expect("subscriber connects");
	assert_eq!(next_active(&mut announced).await, "room/cam");

	let broadcast = consumer
		.request("room/cam", None)
		.await
		.expect("announced broadcast resolves");
	let mut track = broadcast
		.track("video")
		.expect("track")
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = kio::clock::timeout(TIMEOUT, track.recv_group())
		.await
		.expect("group timeout")
		.expect("recv group")
		.expect("track open");
	let frame = group.read_frame().await.expect("read frame").expect("a frame");
	assert_eq!(&frame.payload[..], b"cam");

	let seen = decider.await.expect("decider");
	// Both handshakes can be in flight before the decider runs.
	let by_role = |role| {
		seen.iter()
			.find(|request| request.role == Some(role))
			.expect("admission")
	};
	let publisher = by_role(moq_auth::Role::Publisher);
	assert_eq!(publisher.transport, moq_auth::Transport::Quic);
	assert_eq!(publisher.path, "/room");
	assert_eq!(publisher.query.as_deref(), Some("jwt=token"));
	let subscriber = by_role(moq_auth::Role::Subscriber);
	assert_eq!(subscriber.path, "/");
	assert_eq!(subscriber.query, None);
}

/// The relay's stats count an admitted session while it is open and a refused one
/// by its reason, under the default tier.
#[kio::test]
async fn stats_count_admitted_and_refused_sessions() {
	let mut config = moq_relay::stats::Config::default();
	config.mode = Some(moq_relay::stats::Mode::Full);
	let cluster = memory::spawn_cluster(moq_relay::cluster::Options::default().with_stats(config));
	let registry = cluster.stats.clone();
	let presence = || {
		registry
			.snapshot()
			.sessions()
			.into_iter()
			.find(|(tier, _)| *tier == stats::Tier::default())
			.map_or(stats::Presence::default(), |(_, presence)| presence)
	};
	let auth = memory::public(&[], &[], &[""]);

	let client = moq_net::Client::new().with_subscriber(sim::origin());
	let session = connect(client, newest(), &cluster, &auth)
		.await
		.expect("subscriber connects");
	kio::clock::timeout(TIMEOUT, async {
		while presence().active() != 1 {
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
	})
	.await
	.expect("the admitted session is counted");

	let (origin, _broadcast, _track) = publish("cam");
	let client = moq_net::Client::new().with_publisher(origin.consume());
	assert_refused(connect(client, newest(), &cluster, &auth).await).await;
	assert_eq!(presence().sessions_refused.forbidden, 1);

	drop(session);
	kio::clock::timeout(TIMEOUT, async {
		while presence().active() != 0 {
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
	})
	.await
	.expect("the closed session is no longer counted");
	let presence = presence();
	assert_eq!(presence.sessions_started, 1);
	assert_eq!(presence.sessions_ended, 1);
}
