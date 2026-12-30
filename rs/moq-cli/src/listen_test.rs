//! What a listening `moq` admits, and what it tells and serves each client.

use super::*;
use futures_util::FutureExt;
use moq_net::frame::Frame;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

const IMPORT: Directions = Directions {
	publish: true,
	consume: false,
};
const EXPORT: Directions = Directions {
	publish: false,
	consume: true,
};
const BOTH: Directions = Directions {
	publish: true,
	consume: true,
};

struct Listening {
	tasks: JoinSet<anyhow::Result<()>>,
	admissions: moq_relay::auth::Admissions,
	/// The listening process's own origin.
	origin: moq_net::origin::Producer,
	connection: moq_tokio::Connecting,
	consumer: moq_net::origin::Consumer,
	/// What the client publishes.
	publisher: moq_net::origin::Producer,
	accepted: Accepted,
	_shutdown: Shutdown,
	_broadcast: moq_net::origin::Route,
	track: moq_net::track::Producer,
}

impl Listening {
	/// An importing listener.
	async fn new(timeout: &str) -> Self {
		Self::start(timeout, IMPORT, None).await
	}

	/// A listener serving `directions` to a client that both publishes and subscribes, over
	/// `version` alone if set.
	async fn start(timeout: &str, directions: Directions, version: Option<&str>) -> Self {
		moq_tokio::crypto::install_default();
		let cli = Invocation::try_parse_from([
			"moq",
			"--listen-tcp-bind",
			"127.0.0.1:0",
			"--listen-timeout",
			timeout,
			"import",
			"ts",
		])
		.unwrap();
		let mut server = moq_tokio::server::Config::default();
		server.listen = cli.moq.server_config();
		// As with a third-party peer, which announces unasked.
		server.decline_solicit = version.is_some();
		let listener = server.init_streams().unwrap().listen().await.unwrap();
		let addr = listener.tcp_local_addr().unwrap();
		let (cluster, driver) = moq_relay::cluster::Cluster::new(Default::default()).unwrap();
		tokio::spawn(driver.run());
		let broadcast = cluster
			.origin
			.route("probe", moq_net::origin::RouteOptions::default())
			.unwrap();
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let track = broadcast.broadcast().create_track("status", info).unwrap();
		let group = track
			.append_group(Frame::new(moq_net::Timestamp::ZERO, b"admitted".as_ref()))
			.unwrap();
		group.finish().unwrap();
		let (auth, admissions) = moq_relay::auth::Auth::embedded("test-cli");
		let (trigger, observer) = moq_relay::shutdown::Observer::new(TIMEOUT);
		let served = cluster.origin.clone();
		let accepted = Accepted::default();
		let serving = Serving {
			cluster,
			auth,
			directions,
			shutdown: observer.clone(),
			lan: false,
			public_quic: false,
			inbound: None,
			accepted: accepted.clone(),
		};
		let mut tasks = JoinSet::new();
		spawn_serve(&mut tasks, listener, serving);
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let publisher = moq_tokio::origin::spawn();
		let mut client = moq_tokio::client::Config::default();
		// Only the listener's deadline may end the undecided admission.
		client.connect.timeout = Some(moq_tokio::cli::Bound::NONE);
		client.connect.version = version.into_iter().map(|version| version.parse().unwrap()).collect();
		client.decline_solicit = version.is_some();
		let client = client
			.init()
			.unwrap()
			.with_subscriber(origin)
			.with_publisher(publisher.consume())
			.with_reconnect(false);
		let connection = client.connect(format!("tcp://{addr}/").parse::<url::Url>().unwrap());
		Self {
			tasks,
			admissions,
			origin: served,
			connection,
			consumer,
			publisher,
			accepted,
			_shutdown: Shutdown { trigger, observer },
			_broadcast: broadcast,
			track,
		}
	}
}

#[tokio::test]
async fn an_unanswered_admission_closes_at_the_listen_deadline() {
	let mut listening = Listening::new("1s").await;
	let admission = listening.admissions.next().await.unwrap();
	// Loopback establishes the request first; only admission runs on controlled time.
	tokio::time::pause();
	tokio::time::advance(Duration::from_millis(500)).await;
	assert!(
		listening.connection.clone().into_future().now_or_never().is_none(),
		"admission ended before its deadline"
	);
	tokio::time::advance(Duration::from_secs(1)).await;
	tokio::time::resume();
	let error = kio::clock::timeout(TIMEOUT, listening.connection.clone())
		.await
		.unwrap()
		.unwrap_err();
	assert!(
		matches!(&error, moq_tokio::Error::MoqNet(error) if moq_net::SessionError::from(error) == moq_net::SessionError::Timeout),
		"expected the listener's timeout close, got {error:?}"
	);
	drop(admission);
	listening.tasks.shutdown().await;
}

#[tokio::test]
async fn a_late_admission_within_the_deadline_or_without_one_serves() {
	for timeout in ["12s", "none"] {
		let mut listening = Listening::new(timeout).await;
		let admission = listening.admissions.next().await.unwrap();
		tokio::time::pause();
		// Past the former ten-second admission cap, but inside the listener's bound.
		tokio::time::advance(Duration::from_secs(11)).await;
		// Poll already-woken deadlines before making the decision ready.
		tokio::task::yield_now().await;
		assert!(
			listening.connection.clone().into_future().now_or_never().is_none(),
			"{timeout}: decided before the grant"
		);
		admission.grant(moq_auth::lease::Consumer::fixed(moq_auth::Grant::new(
			moq_auth::Prefixes::all(),
			moq_auth::Prefixes::all(),
		)));
		tokio::time::resume();
		let connection = kio::clock::timeout(TIMEOUT, listening.connection.clone())
			.await
			.unwrap()
			.unwrap();
		// Media proves the CLI admitted the session, even on a transport that establishes early.
		let payload = kio::clock::timeout(TIMEOUT, async {
			let broadcast = listening
				.consumer
				.follow("probe", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let mut track = broadcast
				.track("status")
				.unwrap()
				.subscribe(None)
				.await
				.unwrap()
				.ordered();
			let mut group = track.next_group().await.unwrap().unwrap();
			group.read_frame().await.unwrap().unwrap().payload
		})
		.await
		.unwrap();
		assert_eq!(&payload[..], b"admitted", "{timeout}: grant did not serve the media");
		connection.close().await.unwrap();
		listening.tasks.shutdown().await;
	}
}

/// Once the stages end, a client still gets the tail its session had queued, and the finish that
/// tells it the track ended rather than the publisher dying.
#[tokio::test]
async fn a_client_gets_the_finished_tail_before_the_listener_leaves() {
	kio::clock::host_time(); // real sockets
	let mut listening = Listening::new("10s").await;
	let (_connection, _lease) = listening.admit(grant((&[], &[""]))).await;
	let read = |group: Option<moq_net::group::Consumer>| async {
		let frame = group.expect("a group").read_frame().await.unwrap().expect("a frame");
		frame.payload
	};
	let mut track = kio::clock::timeout(TIMEOUT, async {
		let mut broadcast = listening.consumer.follow("probe", None).unwrap();
		let broadcast = broadcast.available().await.unwrap().unwrap();
		let track = broadcast.track("status").unwrap().subscribe(None).await.unwrap();
		track.ordered()
	})
	.await
	.unwrap();
	assert_eq!(&read(track.next_group().await.unwrap()).await[..], b"admitted");

	// More than the socket and the client's window hold, so most of it is still queued.
	let tail = bytes::Bytes::from(vec![7; 8 << 20]);
	let timestamp = moq_net::Timestamp::from_millis(1).unwrap();
	let group = listening
		.track
		.append_group(Frame::new(timestamp, tail.clone()))
		.unwrap();
	group.finish().unwrap();
	let _finished = listening.track.finish().unwrap();

	let leave = async {
		listening.accepted.close().await;
		listening.tasks.shutdown().await;
	};
	let received = async {
		let payload = read(track.next_group().await.unwrap()).await;
		assert!(payload == tail, "the tail arrived damaged");
		assert!(track.next_group().await.unwrap().is_none(), "the track goes on");
	};
	kio::clock::timeout(TIMEOUT, async { tokio::join!(leave, received) })
		.await
		.expect("the listener never left");
}

fn prefixes(paths: &[&str]) -> moq_net::Prefixes {
	paths
		.iter()
		.map(|path| path.parse::<moq_net::Prefix>().unwrap())
		.collect()
}

/// What a session may publish, then subscribe to.
type Scope = (&'static [&'static str], &'static [&'static str]);

fn grant((publish, subscribe): Scope) -> moq_auth::Grant {
	moq_auth::Grant::new(prefixes(publish), prefixes(subscribe))
}

impl Listening {
	/// Admit the client under `grant`, returning its connection and the live lease.
	async fn admit(&mut self, grant: moq_auth::Grant) -> (moq_tokio::Connection, moq_auth::lease::Producer) {
		let admission = self.admissions.next().await.unwrap();
		let (lease, consumer) = moq_auth::lease::Producer::new(grant);
		admission.grant(consumer);
		let connection = kio::clock::timeout(TIMEOUT, self.connection.clone())
			.await
			.unwrap()
			.unwrap();
		(connection, lease)
	}
}

/// A client hears its grant less any direction the listener does not serve, at admission and
/// after every re-check.
#[tokio::test]
async fn a_client_hears_what_the_listener_serves() {
	const ALL: Scope = (&[""], &[""]);
	const OTHER: Scope = (&["other"], &["other"]);
	const NARROW: Scope = (&["other/a"], &["other/a"]);
	const READ: Scope = (&[], &["other"]);
	// What the listener serves, the grant at admission and its re-check, and what is heard of each.
	let cases: [(Directions, [Scope; 2], [Scope; 2]); 6] = [
		(IMPORT, [ALL, OTHER], [(&[], ALL.1), (&[], OTHER.1)]),
		(IMPORT, [OTHER, NARROW], [(&[], OTHER.1), (&[], NARROW.1)]),
		(EXPORT, [ALL, OTHER], [(ALL.0, &[]), (OTHER.0, &[])]),
		(EXPORT, [OTHER, NARROW], [(OTHER.0, &[]), (NARROW.0, &[])]),
		(BOTH, [OTHER, NARROW], [OTHER, NARROW]),
		// A re-check that adds a direction the session was admitted without adds nothing.
		(BOTH, [READ, NARROW], [READ, (&[], NARROW.1)]),
	];
	for (index, (directions, [admitted, rechecked], heard)) in cases.into_iter().enumerate() {
		let mut listening = Listening::start("10s", directions, None).await;
		let (connection, lease) = listening.admit(grant(admitted)).await;
		let mut watch = connection.auth().grant();
		for (step, (publish, subscribe)) in heard.into_iter().enumerate() {
			if step == 1 {
				lease.update(grant(rechecked));
			}
			let expected = (prefixes(publish), prefixes(subscribe));
			let reached = kio::clock::timeout(TIMEOUT, async {
				let mut current = watch.read();
				loop {
					if let Some(current) = current
						&& (&current.publish, &current.subscribe) == (&expected.0, &expected.1)
					{
						return;
					}
					current = watch.changed().await.unwrap();
				}
			})
			.await;
			assert!(
				reached.is_ok(),
				"case {index} step {step}: heard {:?}, expected {expected:?}",
				watch.peek()
			);
		}
		listening.tasks.shutdown().await;
	}
}

/// The paths `routes` lists, up to and including `last`.
async fn listed_until(mut routes: moq_net::origin::Routes, last: &str) -> Vec<String> {
	let mut paths = Vec::new();
	kio::clock::timeout(TIMEOUT, async {
		while paths.last().is_none_or(|path| path != last) {
			let event = routes.next().await.unwrap();
			paths.push(event.announce.prefix.as_str().to_string());
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{last} never arrived"));
	paths
}

/// A listener scopes a session by its whole grant, as the relay does.
#[tokio::test]
async fn a_session_is_scoped_by_its_whole_grant() {
	let announce = |origin: &moq_net::origin::Producer, path: &str| {
		let route = origin.route(path, moq_net::origin::RouteOptions::default()).unwrap();
		route.announce().unwrap();
		route
	};
	let mut listening = Listening::start("10s", BOTH, None).await;
	let _held =
		["site/robot/config/a", "platform/config/b", "site/robot/z"].map(|path| announce(&listening.origin, path));
	let _published =
		["robot/.camera", "robot/config/camera", "robot/open"].map(|path| announce(&listening.publisher, path));
	let published = listening.origin.consume().with_hidden(true).routes();

	let mut grant = grant((&["robot"], &["robot"]));
	grant.root = Some("site".into());
	grant.publish.exclude_hidden = prefixes(&["robot"]);
	grant.mounts.insert("robot/config".into(), "platform/config".into());
	let (_connection, _lease) = listening.admit(grant).await;

	let mut published = listed_until(published, "site/robot/open").await;
	published.sort();
	assert_eq!(
		published,
		[
			"platform/config/b",
			"probe",
			"site/robot/config/a",
			"site/robot/open",
			"site/robot/z"
		]
	);
	let mut read = listed_until(listening.consumer.routes(), "robot/z").await;
	read.retain(|path| path != "robot/open");
	assert_eq!(read, ["robot/config/b", "robot/z"]);
	listening.tasks.shutdown().await;
}

/// Each log line, sent as it is written.
struct Lines(tokio::sync::mpsc::UnboundedSender<String>);

impl std::io::Write for Lines {
	fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
		let _ = self.0.send(String::from_utf8_lossy(line).into_owned());
		Ok(line.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

/// A moq-transport publisher may repeat its token on the announce itself. The listener verifies
/// none beyond the connection's, so the announce stands on the session's grant.
#[tokio::test]
async fn a_token_on_an_announce_is_not_refused() {
	// The client also lists the broadcast when the listener asks, so only its log tells whether
	// the announce itself was taken.
	let (sender, mut lines) = tokio::sync::mpsc::unbounded_channel();
	let subscriber = tracing_subscriber::fmt()
		.with_max_level(tracing::Level::DEBUG)
		.with_writer(move || Lines(sender.clone()))
		.finish();
	let _logging = tracing::subscriber::set_default(subscriber);
	for directions in [EXPORT, BOTH] {
		let mut listening = Listening::start("10s", directions, Some("moq-transport-18")).await;
		let (connection, _lease) = listening.admit(grant((&["live"], &["live"]))).await;
		let token = connection.auth().add("secret").unwrap();
		let options = moq_net::origin::RouteOptions::default().with_auth(token);
		let route = listening.publisher.route("live", options).unwrap();
		route.announce().unwrap();
		let answer = kio::clock::timeout(TIMEOUT, async {
			loop {
				let line = lines.recv().await.unwrap();
				if line.contains("publish_namespace ok") || line.contains("publish_namespace error") {
					return line;
				}
			}
		})
		.await
		.expect("no answer");
		assert!(answer.contains("publish_namespace ok"), "{answer}");
		listening.tasks.shutdown().await;
	}
}
