use super::*;
use std::time::Duration;

/// A link's byte totals are left out where its transport measures none, and zero where it did.
#[test]
fn a_link_reports_only_bytes_it_counts() {
	use kixel_net::transport::Wire;
	let bytes = |wire: &Wire| {
		let stats = Stats::crossed(wire);
		(stats.bytes_sent, stats.bytes_received)
	};
	assert_eq!(bytes(&Wire::without_bytes()), (None, None));
	assert_eq!(bytes(&Wire::new()), (Some(0), Some(0)));
}

fn request(id: &str, path: &str, remote: &str) -> Request {
	let mut request = Request::new("relay-1", Transport::Quic, path);
	request.id = id.to_owned();
	request.remote = Some(remote.parse().unwrap());
	request.query = Some("jwt=secret".into());
	request
}

#[test]
fn an_empty_filter_matches_every_session() {
	let filter = Filter::from_query(None).unwrap();
	assert!(filter.matches(&request("a", "/room", "203.0.113.9:4433")));
}

#[test]
fn query_and_unknown_fields_are_refused() {
	for (query, expected) in [
		("query=jwt", Error::Unknown("query".into())),
		("foo=bar", Error::Unknown("foo".into())),
		("id=a&id=a", Error::Repeated("id".into())),
		("tls.name=a&node=b&tls.name=c", Error::Repeated("tls.name".into())),
	] {
		assert_eq!(Filter::from_query(Some(query)), Err(expected));
	}
}

#[test]
fn every_transport_spelling_filters() {
	for transport in [
		Transport::Quic,
		Transport::Http,
		Transport::Rtmp,
		Transport::Srt,
		Transport::WebRtc,
		Transport::WebTransport,
		Transport::Embedded,
		Transport::Unknown,
	] {
		let filter = Filter::from_query(Some(&format!("transport={transport}"))).unwrap();
		assert_eq!(filter.transport, Some(transport));
	}
	assert!(Filter::from_query(Some("transport=carrier-pigeon")).is_err());
}

#[test]
fn path_and_cidr_select_the_right_subset() {
	let a = request("a", "/demo/one", "203.0.113.9:1");
	let b = request("b", "/demo/two", "198.51.100.2:1");
	let c = request("c", "/other", "203.0.113.10:1");

	let prefix = Filter::from_query(Some("prefix=demo")).unwrap();
	assert!(prefix.matches(&a) && prefix.matches(&b) && !prefix.matches(&c));
	assert_eq!(Filter::from_query(Some("path=demo")), Err(Error::Path));
	assert!(Filter::from_query(Some("prefix=demo/**")).is_err());

	let cidr = Filter::from_query(Some("remote=203.0.113.0/24")).unwrap();
	assert!(cidr.matches(&a) && !cidr.matches(&b) && cidr.matches(&c));

	let mapped = request("m", "/demo/one", "[::ffff:203.0.113.9]:1");
	assert!(cidr.matches(&mapped));
	assert!(Filter::from_query(Some("remote=203.0.113.9")).unwrap().matches(&mapped));
}

#[test]
fn mapped_cidr_prefix_folds_to_ipv4() {
	let mapped: Remote = "::ffff:203.0.113.0/120".parse().unwrap();
	assert_eq!(
		mapped,
		Remote::Cidr {
			addr: "203.0.113.0".parse().unwrap(),
			prefix: 24,
		}
	);
	let a = request("a", "/demo/one", "203.0.113.9:1");
	let b = request("b", "/demo/two", "198.51.100.2:1");
	let filter = Filter {
		remote: Some(mapped),
		..Filter::default()
	};
	assert!(filter.matches(&a));
	assert!(!filter.matches(&b));

	assert!("::ffff:203.0.113.0/80".parse::<Remote>().is_err());
	assert!("::ffff:203.0.113.0/129".parse::<Remote>().is_err());
}

#[kio::test]
async fn list_omits_credentials() {
	let registry = Registry::new();
	let mut session = request("abc", "/room", "127.0.0.1:1");
	session.query = Some("jwt=secret".into());
	session.token = Some(moq_auth::Token::new(moq_auth::Token::OUT_OF_BAND, b"secret".to_vec()));
	let _reg = registry.register(session);
	let list = registry.list(&Filter::default());
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].id, "abc");
	let json = serde_json::to_value(&list[0]).unwrap();
	assert!(json.get("query").is_none());
	assert!(json.get("token").is_none());
}

/// A verified identity an embedder reported is listed and filterable, like a
/// certificate's name.
#[kio::test]
async fn list_shows_and_filters_the_verified_identity() {
	let registry = Registry::new();
	let mut embedded = Request::new("relay-1", Transport::Embedded, "/room");
	embedded.id = "a".into();
	embedded.identity = Some("ed25519:9c41".into());
	let _a = registry.register(embedded);
	let _b = registry.register(request("b", "/room", "127.0.0.1:1"));

	let filter = Filter::from_query(Some("identity=ed25519:9c41")).unwrap();
	let list = registry.list(&filter);
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].id, "a");
	let json = serde_json::to_value(&list[0]).unwrap();
	assert_eq!(json["identity"], "ed25519:9c41");

	let all = registry.list(&Filter::default());
	let unverified = all.iter().find(|view| view.id == "b").unwrap();
	assert!(serde_json::to_value(unverified).unwrap().get("identity").is_none());
}

/// Two live sessions sharing an id are both listed and nudged, and ending one
/// leaves the other registered.
#[kio::test]
async fn a_shared_id_keeps_each_registration_apart() {
	let registry = Registry::new();
	let first = registry.register(request("abc", "/one", "127.0.0.1:1"));
	let second = registry.register(request("abc", "/two", "127.0.0.1:2"));
	assert_eq!(registry.list(&Filter::default()).len(), 2);
	assert_eq!(registry.revalidate(&Filter::default()), ["abc", "abc"]);

	drop(first);
	let list = registry.list(&Filter::default());
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].path, "/two");
	drop(second);
	assert!(registry.list(&Filter::default()).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_push_wakes_the_registration_once() {
	use futures::FutureExt;

	let registry = Registry::new();
	let request = request("abc", "/room", "127.0.0.1:1");
	let reg = registry.register(request);
	let ids = registry.revalidate(&Filter::from_query(Some("id=abc")).unwrap());
	assert_eq!(ids, ["abc"]);
	kio::clock::timeout(Duration::from_secs(1), reg.nudged())
		.await
		.expect("the registration woke");
	assert!(reg.nudged().now_or_never().is_none(), "a single push wakes once");
}

/// A push while the decider is still being asked waits for the session, which lists once admitted.
#[kio::test]
async fn a_push_during_admission_reaches_the_admitted_session() {
	use futures::FutureExt;

	let registry = Registry::new();
	let registration = registry.admitting(request("abc", "/room", "127.0.0.1:1"));
	assert!(registry.list(&Filter::default()).is_empty());
	assert_eq!(registry.revalidate(&Filter::default()), ["abc"]);

	registration.admitted();
	assert_eq!(registry.list(&Filter::default()).len(), 1);
	assert!(registration.nudged().now_or_never().is_some());

	drop(registry.admitting(request("refused", "/room", "127.0.0.1:1")));
	assert_eq!(registry.revalidate(&Filter::default()), ["abc"]);
}

/// An in-memory session accepted at `root`, with its undriven accepting half.
async fn accepted(
	root: &str,
) -> (
	crate::auth::Lease,
	Arc<moq_net::Session>,
	impl moq_net::clock::Driver + Unpin,
	moq_net::Session,
) {
	use moq_auth::{Grant, Prefixes, lease};
	use moq_net::transport::memory;

	let grant = Grant::new(Prefixes::all(), Prefixes::all());
	let lease = crate::auth::Lease::new(root, lease::Consumer::fixed(grant)).unwrap();
	let mut config = memory::Config::default();
	config.protocol = Some(moq_net::ALPNS[0].to_string());
	let (client, server) = memory::pair(config);
	let now = moq_net::clock::Instant::now();
	let dial = moq_net::Client::new();
	let accept = moq_net::Server::new();
	// Lite can return the client before the server finishes SETUP.
	let dialing = async {
		let (client, driver) = dial.connect(now, client).await.unwrap();
		tokio::spawn(moq_net::clock::run(driver));
		client
	};
	let (client, server) = tokio::join!(dialing, accept.accept(now, server));
	let (session, driver) = server.unwrap();
	(lease, Arc::new(session), driver, client)
}

/// No `Relay::activity` here, as on every standalone relay.
#[tokio::test]
async fn list_samples_only_established_sessions() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let registry = Registry::new();
	let stats = || registry.list(&Filter::default()).remove(0).stats;

	let registration = registry.register(request("abc", "/room", "127.0.0.1:1"));
	assert_eq!(stats(), None, "admitted");

	let (lease, session, driver, _client) = accepted("room").await;
	registration.established(&session, &lease);
	assert_eq!(stats().expect("established").age, Duration::ZERO);

	// Nothing drives the session yet, so its sample only ages.
	clock.advance(Duration::from_secs(2)).unwrap();
	assert_eq!(stats().unwrap().age, Duration::from_secs(2));
	let json = serde_json::to_value(registry.list(&Filter::default()).remove(0)).unwrap();
	assert_eq!(json["stats"]["sampled_seconds_ago"], 2.0);

	// The reads above asked for a fresh sample, which the driver takes once it runs.
	tokio::spawn(moq_net::clock::run(driver));
	while stats().unwrap().age > Duration::ZERO {
		tokio::task::yield_now().await;
	}

	registration.closed();
	assert_eq!(stats(), None, "closed");
}

/// The table never keeps a session open: its owner's drop ends it while still listed.
#[tokio::test]
async fn a_registration_holds_no_session() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let registry = Registry::new();
	let registration = registry.register(request("abc", "/room", "127.0.0.1:1"));
	let (lease, session, driver, client) = accepted("room").await;
	registration.established(&session, &lease);
	assert!(registry.list(&Filter::default())[0].stats.is_some());

	let weak = Arc::downgrade(&session);
	drop(session);
	assert!(weak.upgrade().is_none());
	tokio::spawn(moq_net::clock::run(driver));
	client.closed().await;

	let list = registry.list(&Filter::default());
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].stats, None);
	drop(registration);
}

/// `None` is "not reported", which must stay apart from zero for a reader.
#[test]
fn stats_omit_what_the_transport_does_not_report() {
	let mut sample = moq_net::session::Stats::default();
	sample.rtt = Some(Duration::from_millis(25));
	sample.estimated_send_rate = Some(moq_net::bandwidth::Rate::from_mbps(8));
	sample.bytes_lost = Some(0);
	sample.credit_stalled = Some(Duration::from_millis(1500));
	let mut stats = Stats::new(sample);
	stats.age = Duration::from_millis(500);
	let json = serde_json::to_value(&stats).unwrap();
	assert_eq!(
		json,
		serde_json::json!({
			"sampled_seconds_ago": 0.5,
			"rtt_seconds": 0.025,
			"estimated_send_rate": 8_000_000,
			"bytes_lost": 0,
			"credit_stalled_seconds": 1.5,
		})
	);
	assert_eq!(serde_json::from_value::<Stats>(json).unwrap(), stats);
}

#[tokio::test]
async fn scoped_activity_matches_filtered_inventory() {
	use futures::FutureExt;
	use moq_net::{Path, origin};

	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let registry = Registry::new();
	let (origin, driver) = origin::Producer::new(Default::default());

	// Established before anything observed the relay, so listed but never in the activity.
	let early = registry.register(request("early", "/a", "127.0.0.1:1"));
	let (lease, session, _early_driver, _early_client) = accepted("a").await;
	early.established(&session, &lease);
	assert!(registry.list(&Filter::default())[0].stats.is_some());

	let mut handle = activity::Handle::new(&registry, &driver.inspection());
	let mut live = Vec::new();
	for root in ["", "a", "a/b", "a/b", "a/b/c", "a/b!", "a/bc", "z"] {
		let registration = registry.register(request("same", "/alias", "127.0.0.1:1"));
		let (lease, session, driver, client) = accepted(root).await;
		registration.established(&session, &lease);
		let route = origin.route(root, Default::default()).unwrap();
		live.push((registration, route, session, driver, client));
	}
	let check = |handle: &mut activity::Handle| {
		let full = handle.snapshot();
		for path in ["", "a", "a/b", "a/b/c", "a/b/missing", "other"] {
			let prefix = Path::new(path).unwrap();
			let overlaps = |p: &Path| p.has_prefix(&prefix) || prefix.has_prefix(p);
			let mut scoped = handle.snapshot_prefix(&prefix);
			let mut connections: Vec<_> = full.connections.iter().filter(|c| overlaps(&c.root)).cloned().collect();
			let routes: Vec<_> = full.routes.iter().filter(|r| overlaps(&r.prefix)).cloned().collect();
			scoped.connections.sort_by_key(|c| c.id);
			connections.sort_by_key(|c| c.id);
			assert_eq!(scoped.connections, connections, "{path}");
			assert_eq!(scoped.routes, routes, "{path}");
		}
	};
	assert_eq!(handle.snapshot().connections.len(), live.len());
	check(&mut handle);
	assert!(handle.changed().now_or_never().is_none());
	live[2].1.withdraw();
	live[2].0.closed();
	drop(live.pop());
	assert!(handle.changed().await);
	check(&mut handle);
	assert_eq!(handle.snapshot().connections.len(), live.len() - 1);
	handle.snapshot_prefix(&Path::from_static("a/b"));
	drop(live.pop());
	assert!(handle.changed().await);
	assert!(handle.changed().now_or_never().is_none());
	check(&mut handle);
}
