#![cfg(feature = "async")]

//! In-band AUTH over the in-memory mock transport: both sides learn their grant,
//! tokens union, and a publication outside the grant is withheld, on moq-lite-07.
//! moq-transport carries the session credential on its requests instead.

use crate::WithMax as _;
use crate::logs::Errors;
use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use futures_util::StreamExt;
use moq_net::{
	Client, Error, Prefix, Prefixes, Server, Session, SessionError, StreamError, Version,
	auth::{self, Grant},
	origin,
};
use support::harness::{now, spawn};
use support::lite07::{ANNOUNCE_END, ANNOUNCE_START, sent};
use support::mock::{MockSession, create_mock_session_pair};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Maximum time any single test may run before being treated as a deadlock.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The first lite version with the Auth Stream, still work-in-progress.
const LITE_07: &str = "moq-lite-07";
/// The newest published lite version, which has no Auth Stream.
const LITE_06: &str = "moq-lite-06";
/// The lite Auth Stream's type byte.
const AUTH_STREAM: u8 = 0x7;
/// The oldest draft we speak, and the newest.
const MOQT_18: &str = "moq-transport-18";
const MOQT_22: &str = "moq-transport-22";

/// Run each case on the version that exchanges AUTH.
macro_rules! cases {
	($($case:ident),* $(,)?) => {
		mod lite_07 {
			$(#[kio::test] async fn $case() { super::$case(super::LITE_07).await })*
		}
	};
}

cases!(
	both_sides_learn_their_grant_from_scoped_origins,
	a_publish_only_session_allows_direct_reads,
	an_out_of_scope_announce_is_withheld_without_closing,
	a_cluster_link_withholds_what_its_grant_leaves_out,
	a_broadcast_published_before_the_grant_is_checked,
	an_unanswered_token_holds_the_check,
	a_wider_grant_announces_a_withheld_broadcast,
	a_withheld_broadcast_is_logged_once,
	a_broadcast_withdrawn_while_its_token_waits_is_not_refused,
	tokens_union_and_withdrawing_one_shrinks_it,
	an_update_replaces_one_tokens_grant,
	a_revoked_grant_withdraws_and_can_be_restored,
	a_refused_token_reports_the_code,
	a_refused_setup_token_grants_nothing,
	the_setup_token_is_the_connection_credential,
	dropping_the_requests_refuses_queued_tokens,
	a_closed_session_holds_no_grant,
	an_issued_grant_ends_with_its_session,
	a_reset_auth_stream_reports_unsupported,
	a_revoked_grant_cancels_its_subscriptions,
	a_live_subscription_survives_union_renewal,
	a_grant_update_too_large_for_one_message_is_unsupported,
	nothing_outside_the_grant_reaches_the_peer,
	a_shared_handle_presents_its_token_on_every_session,
	a_handle_backs_one_active_session,
	a_token_queued_before_our_goaway_rides_only_the_successor,
	a_broadcast_received_from_the_peer_is_not_ours_to_check,
	a_broadcast_relayed_from_another_client_is_not_ours_to_check,
	a_prefix_grant_admits_its_broadcast,
	prefix_grants_arrive_exactly,
	a_prefix_grant_is_enforced_by_segment,
);

#[kio::test]
async fn lite_07_presents_a_transiently_refused_token_again() {
	a_transient_refusal_is_presented_again(LITE_07).await
}

#[kio::test]
async fn lite_06_has_no_grant() {
	older_versions_have_no_grant(LITE_06).await
}

#[kio::test]
async fn moqt_18_has_no_grant() {
	older_versions_have_no_grant(MOQT_18).await
}

#[kio::test]
async fn moqt_22_has_no_grant() {
	older_versions_have_no_grant(MOQT_22).await
}

/// The control for the lite versions without AUTH: on the same barrier, lite-07 has
/// opened an Auth Stream on each side, which is what makes its absence on them mean
/// something.
#[kio::test]
async fn lite_07_opens_an_auth_stream_per_side() {
	within(async {
		let (pair, _broadcast) = connect_announced(LITE_07).await;
		for transport in [&pair.client_transport, &pair.server_transport] {
			assert!(
				transport.bidi_types().contains(&AUTH_STREAM),
				"{:x?}",
				transport.bidi_types()
			);
		}
	})
	.await
	.expect("timed out");
}

/// Floors certify withdrawals only on lite-07.
#[kio::test]
async fn lite_07_a_scoped_withdrawal_ends() {
	a_scoped_withdrawal_ends(LITE_07).await
}

#[kio::test]
async fn lite_07_a_scope_change_edits_without_letting_go() {
	a_scope_change_edits_without_letting_go(LITE_07).await
}

#[kio::test]
async fn lite_07_a_scope_change_at_the_announce_cap_keeps_the_session() {
	a_scope_change_at_the_announce_cap_keeps_the_session(LITE_07).await
}

#[kio::test]
async fn lite_05_has_no_grant() {
	older_versions_have_no_grant("moq-lite-05").await
}

#[kio::test]
async fn moqt_22_route_auth_renews_its_announce() {
	a_route_auth_renews_its_announce(MOQT_22).await
}

#[kio::test]
async fn moqt_22_route_auth_survives_a_reconnect() {
	a_route_auth_survives_a_reconnect(MOQT_22).await
}

#[kio::test]
async fn moqt_22_renewing_a_cancelled_announce_keeps_the_session() {
	within(async {
		let (mut pair, client_origin, _server_origin) = connect_route_auth(MOQT_22).await;
		let mut tokens = serve(pair.requests.take().unwrap(), |_| Some(Grant::all()));
		let first = added(&pair.client.auth(), "first").await.expect("kept for requests");
		let broadcast = client_origin
			.route("room/x", origin::RouteOptions::default().with_auth(first))
			.unwrap();
		let (_, first) = tokens.next().await.expect("the announce's token");

		// Ending the grant cancels the announcement, or refuses it if the server had yet to
		// accept it. Either way the retry offers it again under the token the route still
		// holds, so the swap renews the new request.
		drop(first);
		let (token, _again) = tokens.next().await.expect("offered again after the cancel");
		assert_eq!(token, b"first");
		kio::clock::sleep(Duration::from_secs(1)).await;
		let second = added(&pair.client.auth(), "second").await.expect("kept for requests");
		broadcast.set_auth(Some(second)).unwrap();
		let (token, _second) = tokens.next().await.expect("announced again");
		assert_eq!(token, b"second");
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

#[kio::test]
async fn moqt_22_a_cancelled_renewal_keeps_the_session() {
	within(async {
		let (mut pair, client_origin, _server_origin) = connect_route_auth(MOQT_22).await;
		// The renewal's token goes unanswered, so its update is still in flight when the
		// first grant ends and the server cancels the announcement.
		let mut tokens = serve(pair.requests.take().unwrap(), |token| {
			(token == b"first").then(Grant::all)
		});
		let first = added(&pair.client.auth(), "first").await.expect("kept for requests");
		let broadcast = client_origin
			.route("room/x", origin::RouteOptions::default().with_auth(first))
			.unwrap();
		let (_, first) = tokens.next().await.expect("the announce's token");

		let second = added(&pair.client.auth(), "second").await.expect("kept for requests");
		broadcast.set_auth(Some(second)).unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(first);
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// An acceptor that accepts a renewal and drops the grant it replaces in one step keeps the
/// announcement: the old grant ending is not the request ending once its replacement is in.
/// The replacement then holds it, so an update that stops covering it ends it.
#[kio::test]
async fn moqt_22_dropping_the_old_grant_with_its_renewal_keeps_the_announce() {
	within(async {
		let (mut pair, client_origin, server_origin) = connect_route_auth(MOQT_22).await;
		let mut requests = pair.requests.take().unwrap();
		let first = added(&pair.client.auth(), "first").await.expect("kept for requests");
		let broadcast = client_origin
			.route("room/x", origin::RouteOptions::default().with_auth(first))
			.unwrap();
		let first = requests
			.next()
			.await
			.expect("the announce's token")
			.accept(Grant::all());
		wait_announced(&server_origin.consume(), "room/x", true).await;

		let second = added(&pair.client.auth(), "second").await.expect("kept for requests");
		broadcast.set_auth(Some(second)).unwrap();
		let renewal = requests.next().await.expect("the renewal's token");
		assert_eq!(renewal.token().as_ref(), b"second");
		let second = renewal.accept(Grant::all());
		drop(first);

		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(
			futures_util::FutureExt::now_or_never(second.closed()).is_none(),
			"the request ended with the grant its renewal replaced"
		);

		second.update(Grant::default());
		second.closed().await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A moq-transport pair: every token the server sees rode a request, and the server
/// declines MoQ Solicit, so the client announces with PUBLISH_NAMESPACE rather than
/// answering a SUBSCRIBE_NAMESPACE.
async fn connect_route_auth(version: &'static str) -> (Pair, origin::Producer, origin::Producer) {
	let client_origin = produce_origin(2);
	let server_origin = produce_origin(1);
	let pair = connect_route_auth_on(version, &client_origin, &server_origin, None).await;
	(pair, client_origin, server_origin)
}

/// [`connect_route_auth`] between existing origins, optionally on a shared client handle.
async fn connect_route_auth_on(
	version: &'static str,
	client_origin: &origin::Producer,
	server_origin: &origin::Producer,
	client_auth: Option<auth::Handle>,
) -> Pair {
	connect(Options {
		version: Some(version),
		client_publish: Some(client_origin.clone()),
		server_subscribe: Some(server_origin.clone()),
		server_requests: true,
		server_declines_solicit: true,
		client_auth,
		..Default::default()
	})
	.await
}

/// A route naming a shared handle's auth carries it on the next session too, with no
/// re-add or re-announce from the application.
async fn a_route_auth_survives_a_reconnect(version: &'static str) {
	within(async {
		let handle = auth::Handle::new();
		let client_origin = produce_origin(2);
		let server_origin = produce_origin(1);
		let mut first = connect_route_auth_on(version, &client_origin, &server_origin, Some(handle.clone())).await;
		let mut tokens = serve(first.requests.take().unwrap(), |_| Some(Grant::all()));
		let token = added(&handle, "first").await.expect("kept for requests");
		let _route = client_origin
			.route("room/x", origin::RouteOptions::default().with_auth(token))
			.unwrap();
		let (token, _first) = tokens.next().await.expect("the announce's token");
		assert_eq!(token, b"first");

		first.server.abort(Error::Stream(StreamError::Cancel));
		first.client.closed().await;

		let mut second = connect_route_auth_on(version, &client_origin, &server_origin, Some(handle)).await;
		let mut tokens = serve(second.requests.take().unwrap(), |_| Some(Grant::all()));
		let (token, _second) = tokens.next().await.expect("the announce's token on the new session");
		assert_eq!(token, b"first");
		wait_announced(&server_origin.consume(), "room/x", true).await;
	})
	.await
	.expect("timed out");
}

/// A route's auth reaches the peer's acceptor on the announcement, and swapping it
/// renews the announcement with the new token, keeping it live.
async fn a_route_auth_renews_its_announce(version: &'static str) {
	within(async {
		let (mut pair, client_origin, server_origin) = connect_route_auth(version).await;
		let mut tokens = serve(pair.requests.take().unwrap(), |_| Some(Grant::all()));

		let first = added(&pair.client.auth(), "first").await.expect("kept for requests");
		let route = client_origin
			.route("room/x", origin::RouteOptions::default().with_auth(first))
			.unwrap();
		let (token, _first) = tokens.next().await.expect("the announce's token");
		assert_eq!(token, b"first");
		wait_announced(&server_origin.consume(), "room/x", true).await;

		let second = added(&pair.client.auth(), "second").await.expect("kept for requests");
		route.set_auth(Some(second)).unwrap();
		let (token, _second) = tokens.next().await.expect("the renewal's token");
		assert_eq!(token, b"second");
		wait_announced(&server_origin.consume(), "room/x", true).await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// Build an origin producer, spawning its driver on the ambient runtime.
fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	spawn(driver);
	producer
}

fn prefixes(prefixes: &[&str]) -> Prefixes {
	prefixes
		.iter()
		.map(|prefix| Prefix::try_from(*prefix).unwrap())
		.collect()
}

fn grant(publish: &[&str], subscribe: &[&str]) -> Grant {
	grant_of(prefixes(publish), prefixes(subscribe))
}

/// A grant of exactly these paths that never expires.
fn grant_of(publish: Prefixes, subscribe: Prefixes) -> Grant {
	let mut grant = Grant::default();
	grant.publish = publish;
	grant.subscribe = subscribe;
	grant
}

/// Wait for a watch to hold a grant satisfying `f`.
async fn wait_for(mut watch: auth::Watch, f: impl Fn(&Option<Grant>) -> bool) -> Option<Grant> {
	loop {
		let current = watch.peek();
		if f(&current) {
			return current;
		}
		watch.changed().await.expect("grant watch ended");
	}
}

/// The union, once the peer has answered anything.
async fn granted(session: &Session) -> Grant {
	wait_for(session.auth().grant(), Option::is_some).await.unwrap()
}

/// Wait until `path` is announced (`true`) or retracted (`false`) in `origin`.
async fn wait_announced(origin: &origin::Consumer, path: &str, active: bool) {
	let mut announced = origin.routes();
	let mut live = std::collections::HashSet::new();
	let apply = |live: &mut std::collections::HashSet<String>, event: moq_net::origin::RouteEvent| match event {
		moq_net::origin::RouteEvent {
			kind:
				moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update | moq_net::origin::RouteKind::Restart,
			announce: update,
			..
		} => {
			live.insert(update.prefix.to_string());
		}
		moq_net::origin::RouteEvent {
			kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
			announce: update,
			..
		} => {
			live.remove(update.prefix.as_str());
		}
		other => panic!("unexpected route event {other:?}"),
	};
	// Take in the replay first, so a retraction is judged against what is announced now
	// rather than against an empty start.
	while let Some(update) = futures_util::FutureExt::now_or_never(announced.next()).flatten() {
		apply(&mut live, update);
	}
	loop {
		if live.contains(path) == active {
			return;
		}
		apply(&mut live, announced.next().await.expect("origin closed"));
	}
}

/// Give `path` a simulated second to cross, then check that `origin` never heard of it.
async fn assert_withheld(origin: &origin::Consumer, path: &str) {
	kio::clock::sleep(Duration::from_secs(1)).await;
	let mut routes = origin.routes();
	let live = std::iter::from_fn(|| routes.try_next()).any(|event| event.announce.prefix.as_str() == path);
	assert!(!live, "{path} crossed outside the grant");
}

#[derive(Default)]
struct Options {
	client_publish: Option<origin::Producer>,
	client_subscribe: Option<origin::Producer>,
	server_publish: Option<origin::Producer>,
	server_subscribe: Option<origin::Producer>,
	/// Take the server's AUTH requests before its driver runs.
	server_requests: bool,
	/// The server acts as a moq-transport peer without MoQ Solicit.
	server_declines_solicit: bool,
	version: Option<&'static str>,
	/// The connection credential the client's SETUP presents.
	client_token: Option<&'static [u8]>,
	/// The handle the client builds its session on, when not its own.
	client_auth: Option<auth::Handle>,
	/// The URL the client dials, which may bring its own `?jwt=` credential.
	client_url: Option<&'static str>,
	/// The server's session limits, when not the defaults.
	server_limits: Option<moq_net::session::Limits>,
}

struct Pair {
	client: Session,
	server: Session,
	client_transport: MockSession,
	server_transport: MockSession,
	requests: Option<auth::Requests>,
	/// The SETUP token the server's handshake read.
	setup_token: Option<moq_net::setup::Token>,
	/// Aborting it drops the server's driver without letting it finish.
	server_driver: kio::clock::sim::JoinHandle<Error>,
	/// How the client's driver ended.
	client_driver: kio::clock::sim::JoinHandle<Error>,
}

async fn connect(opts: Options) -> Pair {
	let version: Version = opts.version.unwrap_or(LITE_07).parse().unwrap();
	let mut mock = moq_net::transport::memory::Config::default();
	mock.protocol = Some(version.alpn().to_string());
	let (client_transport, server_transport) = create_mock_session_pair(mock);

	let mut client = Client::new().with_versions(version.into());
	if let Some(token) = opts.client_token {
		client = client.with_token(moq_net::setup::Token {
			kind: moq_net::setup::Token::OUT_OF_BAND,
			value: token.to_vec(),
		});
	}
	if let Some(publish) = &opts.client_publish {
		client = client.with_publisher(publish);
	}
	if let Some(subscribe) = opts.client_subscribe {
		client = client.with_subscriber(subscribe);
	}
	if let Some(handle) = opts.client_auth {
		client = client.with_auth(handle);
	}
	if let Some(url) = opts.client_url {
		client = client.with_url(url.parse().unwrap());
	}

	let mut server = Server::new()
		.with_versions(version.into())
		.with_solicit(!opts.server_declines_solicit);
	if let Some(publish) = &opts.server_publish {
		server = server.with_publisher(publish);
	}
	if let Some(subscribe) = opts.server_subscribe {
		server = server.with_subscriber(subscribe);
	}
	if let Some(limits) = opts.server_limits {
		server = server.with_limits(limits);
	}

	let observe = client_transport.clone();
	let observe_server = server_transport.clone();
	let client_fut = async {
		let (session, mut driver) = client.connect(now(), client_transport).await.expect("client handshake");
		let driver = kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| {
			moq_net::clock::Driver::poll(&mut driver, now, waiter)
		}));
		(session, driver)
	};
	let server_fut = async {
		let mut handshake = server
			.handshake(now(), server_transport)
			.await
			.expect("server handshake");
		let setup_token = handshake.token().cloned();
		// Taken before the session starts, the way a relay verifying tokens would.
		let requests = opts.server_requests.then(|| handshake.requests());
		let (session, mut driver) = handshake.ok().await.expect("server accept");
		let driver = kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| {
			moq_net::clock::Driver::poll(&mut driver, now, waiter)
		}));
		(session, requests, setup_token, driver)
	};
	let ((client, client_driver), (server, requests, setup_token, server_driver)) =
		futures_util::future::join(client_fut, server_fut).await;

	Pair {
		client,
		server,
		client_transport: observe,
		server_transport: observe_server,
		requests,
		setup_token,
		server_driver,
		client_driver,
	}
}

/// Answer the peer's tokens from a table, holding every grant (and any request the
/// table leaves unanswered) for as long as the returned task lives.
fn serve(
	mut requests: auth::Requests,
	answer: impl Fn(&[u8]) -> Option<Grant> + 'static,
) -> futures_channel::mpsc::UnboundedReceiver<(Vec<u8>, auth::Issued)> {
	let (tx, rx) = futures_channel::mpsc::unbounded();
	kio::clock::sim::spawn(async move {
		let mut unanswered = Vec::new();
		while let Some(request) = requests.next().await {
			let token = request.token().to_vec();
			match answer(&token) {
				Some(grant) => {
					let _ = tx.unbounded_send((token, request.accept(grant)));
				}
				None => unanswered.push(request),
			}
		}
	});
	rx
}

fn within<F: std::future::Future>(f: F) -> impl std::future::Future<Output = Result<F::Output, kio::clock::Elapsed>> {
	kio::clock::timeout(TEST_TIMEOUT, f)
}

/// Each side's default grant is what the other side's origin handles allow:
/// its subscribe half bounds what we may publish, its publish half what we may
/// subscribe to.
async fn both_sides_learn_their_grant_from_scoped_origins(version: &'static str) {
	within(async {
		let relay = produce_origin(1);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			client_subscribe: Some(produce_origin(3)),
			server_publish: Some(relay.scope("", &prefixes(&["room"])).unwrap()),
			server_subscribe: Some(relay.scope("", &prefixes(&["room/alice"])).unwrap()),
			..Default::default()
		})
		.await;

		assert_eq!(granted(&pair.client).await, grant(&["room/alice"], &["room"]));
		// The empty prefix: an unscoped origin grants everything.
		assert_eq!(granted(&pair.server).await, grant(&[""], &[""]));
	})
	.await
	.expect("timed out");
}

/// The publish origin limits peer subscriptions independently of direct reads.
async fn a_publish_only_session_allows_direct_reads(version: &'static str) {
	within(async {
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2).scope("", &prefixes(&["room"])).unwrap()),
			server_subscribe: Some(produce_origin(1)),
			..Default::default()
		})
		.await;

		assert_eq!(granted(&pair.server).await, grant(&[""], &["room"]));
		assert_eq!(granted(&pair.client).await, grant(&[""], &[]));
	})
	.await
	.expect("timed out");
}

/// A broadcast outside the grant is withheld while covered siblings cross and the
/// session remains available for later grant changes.
async fn an_out_of_scope_announce_is_withheld_without_closing(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.scope("", &prefixes(&["baz"])).unwrap()),
			..Default::default()
		})
		.await;

		// In scope: served, and nothing aborts.
		let ok = publisher
			.route("baz/ok", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		ok.announce().unwrap();
		wait_announced(&relay.consume(), "baz/ok", true).await;
		assert_eq!(pair.client_transport.close_reason(), None);

		let bad = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		bad.announce().unwrap();
		assert_withheld(&relay.consume(), "foo/bar").await;
		assert!(
			relay.consume().request("foo/bar", None).await.is_err(),
			"a direct request reached an uncovered broadcast"
		);
		assert_eq!(pair.client_transport.close_reason(), None);

		let later = publisher
			.route("baz/later", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		later.announce().unwrap();
		wait_announced(&relay.consume(), "baz/later", true).await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A cluster link serves every broadcast its origin holds, so a grant narrower than that
/// only bounds what crosses: a broadcast outside it stays here, and the session stays up.
async fn a_cluster_link_withholds_what_its_grant_leaves_out(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let outside = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		outside.announce().unwrap();
		// The relay accepts anything; only the grant it tells the client is narrow, so
		// whatever stays out is the client's doing.
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone().with_link(origin::Link::Peer)),
			server_subscribe: Some(relay.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		let _issued = requests.next().await.expect("setup token").accept(grant(&["baz"], &[]));

		let inside = publisher
			.route("baz/ok", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		inside.announce().unwrap();
		wait_announced(&relay.consume(), "baz/ok", true).await;
		let late = publisher
			.route("foo/late", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		late.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(pair.client_transport.close_reason(), None);
		use futures_util::FutureExt;
		assert!(pair.server.closed().now_or_never().is_none(), "the link closed");
		let mut routes = relay.consume().routes();
		let crossed: Vec<_> = std::iter::from_fn(|| routes.try_next())
			.map(|event| event.announce.prefix.as_str().to_string())
			.collect();
		assert_eq!(crossed, ["baz/ok"]);
	})
	.await
	.expect("timed out");
}

/// A broadcast published before the grant arrives is withheld at admission too.
async fn a_broadcast_published_before_the_grant_is_checked(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let early = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		early.announce().unwrap();

		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.scope("", &prefixes(&["baz"])).unwrap()),
			..Default::default()
		})
		.await;

		assert_withheld(&relay.consume(), "foo/bar").await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A publication waits on a presented token, then is judged against the settled union.
async fn an_unanswered_token_holds_the_check(version: &'static str) {
	let errors = Errors::capture();
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		let _setup = requests.next().await.unwrap().accept(grant(&["baz"], &[]));
		assert_eq!(granted(&pair.client).await, grant(&["baz"], &[]));
		let auth = pair.client.auth();
		let pending = kio::clock::sim::spawn(async move { added(&auth, "new").await });
		let unanswered = requests.next().await.unwrap();
		let broadcast = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		broadcast.announce().unwrap();
		let bad = publisher
			.route("still-bad", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		bad.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		use futures_util::FutureExt;
		assert!(
			pair.server.closed().now_or_never().is_none(),
			"publication refused before token answered"
		);
		assert_eq!(errors.outside_grant(), [""; 0], "judged before the token answered");
		let _issued = unanswered.accept(grant(&["foo"], &[]));
		let _token = pending.await.unwrap().unwrap();
		assert_eq!(granted(&pair.client).await, grant(&["baz", "foo"], &[]));
		wait_announced(&relay.consume(), "foo/bar", true).await;
		assert_withheld(&relay.consume(), "still-bad").await;
		assert!(relay.consume().request("still-bad", None).await.is_err());
		bad.set_cost(1u64).unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(errors.outside_grant(), ["still-bad"]);
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A later token that covers a withheld broadcast announces it on the same session, and a
/// grant that shrinks again withdraws it as it would any other, with nothing more logged.
async fn a_wider_grant_announces_a_withheld_broadcast(version: &'static str) {
	let errors = Errors::capture();
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		// The relay accepts anything, so only the client's grant withholds.
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut issued = serve(pair.requests.take().unwrap(), |token| match token {
			b"" => Some(grant(&["baz"], &[])),
			b"wider" => Some(grant(&["foo"], &[])),
			_ => None,
		});
		let (_, _setup) = issued.next().await.unwrap();
		assert_eq!(granted(&pair.client).await, grant(&["baz"], &[]));

		let route = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		route.announce().unwrap();
		let served = relay.consume();
		assert_withheld(&served, "foo/bar").await;
		assert_eq!(errors.outside_grant(), ["foo/bar"]);

		let _wider = added(&pair.client.auth(), "wider").await.expect("granted");
		let (_, wider) = issued.next().await.unwrap();
		wait_announced(&served, "foo/bar", true).await;

		wider.update(grant(&["other"], &[]));
		wait_announced(&served, "foo/bar", false).await;
		route.set_cost(1u64).unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(
			errors.outside_grant(),
			["foo/bar"],
			"a withdrawal was reported as a refusal"
		);

		wider.update(grant(&["foo"], &[]));
		wait_announced(&served, "foo/bar", true).await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// The error names a withheld broadcast once however often its route is updated, and again
/// only when it is published anew.
async fn a_withheld_broadcast_is_logged_once(version: &'static str) {
	let errors = Errors::capture();
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.scope("", &prefixes(&["baz"])).unwrap()),
			..Default::default()
		})
		.await;
		assert_eq!(granted(&pair.client).await, grant(&["baz"], &[]));

		let route = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		route.announce().unwrap();
		assert_withheld(&relay.consume(), "foo/bar").await;
		for cost in 1..4u64 {
			route.set_cost(cost).unwrap();
			kio::clock::sleep(Duration::from_secs(1)).await;
		}
		assert_eq!(errors.outside_grant(), ["foo/bar"]);

		route.withdraw();
		kio::clock::sleep(Duration::from_secs(1)).await;
		route.announce().unwrap();
		assert_withheld(&relay.consume(), "foo/bar").await;
		assert_eq!(errors.outside_grant(), ["foo/bar", "foo/bar"]);
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A broadcast withdrawn while its token is unanswered is not judged once the token settles.
async fn a_broadcast_withdrawn_while_its_token_waits_is_not_refused(version: &'static str) {
	let errors = Errors::capture();
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		let _setup = requests.next().await.unwrap().accept(grant(&["baz"], &[]));
		assert_eq!(granted(&pair.client).await, grant(&["baz"], &[]));
		let auth = pair.client.auth();
		let pending = kio::clock::sim::spawn(async move { added(&auth, "new").await });
		let unanswered = requests.next().await.unwrap();
		let withdrawn = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		withdrawn.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		withdrawn.withdraw();
		kio::clock::sleep(Duration::from_secs(1)).await;
		let _issued = unanswered.accept(grant(&["other"], &[]));
		let _token = pending.await.unwrap().unwrap();
		assert_eq!(granted(&pair.client).await, grant(&["baz", "other"], &[]));
		// The next uncovered broadcast is the only one named.
		let bad = publisher
			.route("still-bad", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		bad.announce().unwrap();
		assert_withheld(&relay.consume(), "still-bad").await;
		assert_eq!(errors.outside_grant(), ["still-bad"]);
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// Two tokens union; closing one shrinks the union and withdraws only what it alone
/// covered, without disconnecting.
async fn tokens_union_and_withdrawing_one_shrinks_it(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut issued = serve(pair.requests.take().unwrap(), |token| match token {
			b"" => Some(grant(&["a"], &[])),
			b"t1" => Some(grant(&["b"], &[])),
			_ => None,
		});
		let (_, _setup) = issued.next().await.unwrap();

		let t1 = added(&pair.client.auth(), "t1").await.expect("t1 granted");
		let (_, t1_issued) = issued.next().await.unwrap();
		assert_eq!(t1.grant().peek(), Some(grant(&["b"], &[])));
		assert_eq!(granted(&pair.client).await, grant(&["a", "b"], &[]));

		let a = publisher.route("a/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		a.announce().unwrap();
		let b = publisher.route("b/y", moq_net::origin::RouteOptions::hidden()).unwrap();
		b.announce().unwrap();
		let served = relay.consume();
		wait_announced(&served, "a/x", true).await;
		wait_announced(&served, "b/y", true).await;

		drop(t1);
		// The acceptor learns the token is gone, and the presenter withdraws b/y.
		assert!(matches!(t1_issued.closed().await, Error::Stream(StreamError::Cancel)));
		wait_for(pair.client.auth().grant(), |g| g == &Some(grant(&["a"], &[]))).await;
		wait_announced(&served, "b/y", false).await;
		wait_announced(&served, "a/x", true).await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// The route events `routes` delivered for `path` so far.
fn kinds(routes: &mut origin::Routes, path: &str) -> Vec<origin::RouteKind> {
	let mut kinds = Vec::new();
	while let Some(event) = futures_util::FutureExt::now_or_never(routes.next()).flatten() {
		if event.announce.prefix.as_str() == path {
			kinds.push(event.kind);
		}
	}
	kinds
}

/// A relay that limits its publisher to one prefix asks it for that prefix alone, not
/// for everything, so the publisher's floors certify a withdrawal: it ends rather than
/// going offline.
async fn a_scoped_withdrawal_ends(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			..Default::default()
		})
		.await;
		pair.server.auth().authorize(&grant(&["a"], &[]));

		let mut routes = relay.consume().routes();
		let route = publisher.route("a/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		route.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(kinds(&mut routes, "a/x"), [origin::RouteKind::Start]);

		route.withdraw();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(kinds(&mut routes, "a/x"), [origin::RouteKind::End]);
	})
	.await
	.expect("timed out");
}

/// Widening the limit to a second prefix edits what the relay asks for to add it, and
/// narrowing it removes it again, each without letting go of what the limit kept: the
/// prefix both sets hold is never asked for again.
async fn a_scope_change_edits_without_letting_go(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			..Default::default()
		})
		.await;
		pair.server.auth().authorize(&grant(&["a"], &[]));

		let mut routes = relay.consume().routes();
		let a = publisher.route("a/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		a.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(kinds(&mut routes, "a/x"), [origin::RouteKind::Start]);

		// Widened past what the relay asked for: the edit adds `b`.
		pair.server.auth().authorize(&grant(&["a", "b"], &[]));
		kio::clock::sleep(Duration::from_secs(1)).await;
		let b = publisher.route("b/y", moq_net::origin::RouteOptions::hidden()).unwrap();
		b.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(kinds(&mut routes, "b/y"), [origin::RouteKind::Start]);
		assert_eq!(kinds(&mut routes, "a/x"), [], "the widening let go of a/x");

		// Narrowed back to `a`, where a withdrawal is certified again.
		pair.server.auth().authorize(&grant(&["a"], &[]));
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(kinds(&mut routes, "a/x"), [], "the narrowing let go of a/x");
		a.withdraw();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(kinds(&mut routes, "a/x"), [origin::RouteKind::End]);
	})
	.await
	.expect("timed out");
}

/// Widening the limit to the root reopens the relay's request there and files the peer's
/// claims under bare identities, along a route at another prefix. The new request takes
/// `a/x` over in place, with no let go between the two.
#[kio::test]
async fn lite_07_a_scope_widened_to_the_root_reopens_without_letting_go() {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let pair = connect(Options {
			version: Some(LITE_07),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			..Default::default()
		})
		.await;
		pair.server.auth().authorize(&grant(&["a"], &[]));

		let mut routes = relay.consume().routes();
		let a = publisher.route("a/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		a.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(kinds(&mut routes, "a/x"), [origin::RouteKind::Start]);

		pair.server.auth().authorize(&grant(&[""], &[]));
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(
			(kinds(&mut routes, "a/x").iter()).all(|kind| *kind == origin::RouteKind::Update),
			"the widening let go of a/x"
		);
	})
	.await
	.expect("timed out");
}

/// A session holding all the announce slots it may has no room to hear its peer's claims
/// twice, and a scope change sends none again: the edit keeps what both sets cover, so
/// the peer stays within its cap.
async fn a_scope_change_at_the_announce_cap_keeps_the_session(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let mut limits = moq_net::session::Limits::default();
		// One route and its two claims.
		limits.announces = 3;
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			server_limits: Some(limits),
			..Default::default()
		})
		.await;
		pair.server.auth().authorize(&grant(&["a"], &[]));

		let x = publisher.route("a/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		x.announce().unwrap();
		let y = publisher.route("a/y", moq_net::origin::RouteOptions::hidden()).unwrap();
		y.announce().unwrap();
		wait_announced(&relay.consume(), "a/y", true).await;
		let mut routes = relay.consume().routes();
		kinds(&mut routes, "a/x");

		pair.server.auth().authorize(&grant(&["a", "b"], &[]));
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(kinds(&mut routes, "a/x"), [], "the edit let go of a/x");
		assert_eq!(pair.server_transport.close_reason(), None);
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// An update replaces one token's grant and leaves the other alone.
async fn an_update_replaces_one_tokens_grant(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_subscribe: Some(produce_origin(1)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut issued = serve(pair.requests.take().unwrap(), |token| match token {
			b"" => Some(grant(&["a"], &[])),
			b"t1" => Some(grant(&["b"], &[])),
			_ => None,
		});
		let (_, _setup) = issued.next().await.unwrap();
		let t1 = added(&pair.client.auth(), "t1").await.unwrap();
		let (_, t1_issued) = issued.next().await.unwrap();

		t1_issued.update(grant(&["c"], &["c"]));
		wait_for(t1.grant(), |g| g == &Some(grant(&["c"], &["c"]))).await;
		assert_eq!(granted(&pair.client).await, grant(&["a", "c"], &["c"]));
	})
	.await
	.expect("timed out");
}

/// A revocation withdraws what the grant covered, even though the broadcast stays in
/// the shared origin, and an empty union can be authorized again.
async fn a_revoked_grant_withdraws_and_can_be_restored(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut issued = serve(pair.requests.take().unwrap(), |token| match token {
			b"" | b"again" => Some(grant(&["a"], &[])),
			_ => None,
		});
		let (_, setup) = issued.next().await.unwrap();

		let a = publisher.route("a/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		a.announce().unwrap();
		let served = relay.consume();
		wait_announced(&served, "a/x", true).await;

		setup.revoke(SessionError::Unauthorized, "expired");
		wait_for(pair.client.auth().grant(), |g| g == &Some(Grant::default())).await;
		wait_announced(&served, "a/x", false).await;
		// Still published locally, and the session survives the empty union.
		crate::support::announced(&publisher.consume(), "a/x").await;
		assert_eq!(pair.client_transport.close_reason(), None);

		let _again = added(&pair.client.auth(), "again").await.expect("re-authorized");
		wait_announced(&served, "a/x", true).await;
	})
	.await
	.expect("timed out");
}

/// A refused token surfaces the acceptor's code.
async fn a_refused_token_reports_the_code(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		kio::clock::sim::spawn(async move {
			while let Some(request) = requests.next().await {
				match request.token().is_empty() {
					true => {
						std::mem::forget(request.accept(Grant::default()));
					}
					false if request.token() == b"opaque".as_slice() => {
						request.reject(SessionError::Unsupported, "unknown token format")
					}
					false => request.reject(SessionError::Unauthorized, "bad signature"),
				}
			}
		});

		let err = added(&pair.client.auth(), "forged").await.expect_err("refused");
		assert!(matches!(err, Error::Session(SessionError::Unauthorized)), "{err:?}");
		let err = added(&pair.client.auth(), "opaque").await.expect_err("refused");
		assert!(matches!(err, Error::Stream(StreamError::NotSupported)), "{err:?}");
	})
	.await
	.expect("timed out");
}

/// Refusing the setup token grants nothing: the union becomes empty rather than
/// staying unknown, which the gates would read as unrestricted.
async fn a_refused_setup_token_grants_nothing(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		kio::clock::sim::spawn(async move {
			while let Some(request) = requests.next().await {
				request.reject(SessionError::Unauthorized, "bad credential");
			}
		});

		assert_eq!(granted(&pair.client).await, Grant::default());
	})
	.await
	.expect("timed out");
}

/// The token a client's SETUP presents reaches the server's handshake, and the client's
/// empty-token AUTH stream learns the grant the server gives it.
async fn the_setup_token_is_the_connection_credential(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			client_token: Some(b"connection-credential"),
			..Default::default()
		})
		.await;
		assert_eq!(
			pair.setup_token.map(|token| (token.kind, token.value)),
			Some((moq_net::setup::Token::OUT_OF_BAND, b"connection-credential".to_vec()))
		);

		let _issued = serve(pair.requests.take().unwrap(), |token| {
			token.is_empty().then(|| grant(&["room"], &[]))
		});
		assert_eq!(granted(&pair.client).await, grant(&["room"], &[]));
	})
	.await
	.expect("timed out");
}

/// A lite-07 client whose SETUP carries a token sends its first ANNOUNCE_REQUEST only
/// once that token's grant arrives, so it never asks for more than the token earns.
#[kio::test]
async fn lite_07_a_setup_token_holds_the_first_ask_for_its_grant() {
	use support::lite07::{ANNOUNCE_REQUEST, sent};
	within(async {
		let client = produce_origin(2);
		// A reader of the whole tree, so the client has something to ask for.
		let _routes = client.consume().routes();
		let mut pair = connect(Options {
			client_subscribe: Some(client),
			server_publish: Some(produce_origin(1)),
			server_requests: true,
			client_token: Some(b"jwt"),
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		let request = requests.next().await.expect("the setup token's request");
		kio::clock::sleep(Duration::from_millis(100)).await;
		assert_eq!(
			sent(&pair.client_transport, ANNOUNCE_REQUEST),
			0,
			"asked before the grant"
		);

		let _issued = request.accept(grant(&[], &["room"]));
		assert_eq!(granted(&pair.client).await, grant(&[], &["room"]));
		kio::clock::sleep(Duration::from_millis(100)).await;
		assert_eq!(sent(&pair.client_transport, ANNOUNCE_REQUEST), 1);
	})
	.await
	.expect("timed out");
}

/// A lite version without the Token parameter carries none, so the caller's URL query
/// has to.
#[kio::test]
async fn lite_06_sends_no_setup_token() {
	within(async {
		let pair = connect(Options {
			version: Some(LITE_06),
			client_token: Some(b"connection-credential"),
			..Default::default()
		})
		.await;
		assert_eq!(pair.setup_token, None);
	})
	.await
	.expect("timed out");
}

/// Dropping the requests refuses tokens already queued, not only later ones.
async fn dropping_the_requests_refuses_queued_tokens(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		// Wait for the setup token to be queued, then hand it back to the queue's owner.
		let first = requests.next().await.expect("setup token");
		drop(first.accept(Grant::default()));
		let auth = pair.client.auth();
		let pending = kio::clock::sim::spawn(async move { added(&auth, "queued").await.map(drop) });
		// Give the second token time to reach the queue before dropping it.
		kio::clock::sleep(Duration::from_millis(50)).await;
		drop(requests);

		let err = pending.await.unwrap().expect_err("refused");
		assert!(matches!(err, Error::Session(SessionError::Unauthorized)), "{err:?}");
	})
	.await
	.expect("timed out");
}

/// A closed session holds no grant: no session is live, and every token ended with it.
async fn a_closed_session_holds_no_grant(version: &'static str) {
	within(async {
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_subscribe: Some(produce_origin(1)),
			..Default::default()
		})
		.await;
		assert_ne!(granted(&pair.client).await, Grant::default());
		let token = pair.client.auth().grant();

		pair.server.abort(Error::Stream(StreamError::Cancel));
		wait_for(token, Option::is_none).await;
	})
	.await
	.expect("timed out");
}

/// A grant this side issued settles once its session ends, even when the task serving
/// its stream is dropped rather than run to completion.
async fn an_issued_grant_ends_with_its_session(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		let issued = requests.next().await.expect("setup token").accept(Grant::default());
		granted(&pair.client).await;

		pair.server_driver.abort();
		let err = issued.closed().await;
		assert!(matches!(err, Error::Stream(StreamError::Cancel)), "{err:?}");
	})
	.await
	.expect("timed out");
}

/// A peer that takes no tokens in band says so by resetting the stream, which reads as
/// unsupported rather than a refusal: the same as a peer that predates AUTH.
async fn a_reset_auth_stream_reports_unsupported(version: &'static str) {
	within(async {
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_subscribe: Some(produce_origin(1)),
			..Default::default()
		})
		.await;
		granted(&pair.client).await;

		let err = added(&pair.client.auth(), "token").await.expect_err("no acceptor");
		assert!(matches!(err, Error::Stream(StreamError::NotSupported)), "{err:?}");
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// Versions without AUTH never open the stream: no grant. moq-transport keeps an added
/// token, with a grant that stays unknown, for the requests that name it; moq-lite has
/// nothing that could carry one.
async fn older_versions_have_no_grant(version: &'static str) {
	within(async {
		let (pair, _broadcast) = connect_announced(version).await;
		assert_eq!(pair.client.auth().grant().peek(), None);
		match version.starts_with("moq-lite") {
			true => assert!(matches!(
				added(&pair.client.auth(), "token").await,
				Err(Error::Stream(StreamError::NotSupported))
			)),
			false => {
				let auth = added(&pair.client.auth(), "token").await.expect("kept for requests");
				assert_eq!(auth.grant().peek(), None);
				assert_eq!(pair.client.auth().grant().peek(), None);
			}
		}
		// moq-transport's request streams have no stream type to look for.
		if version.starts_with("moq-lite") {
			for transport in [&pair.client_transport, &pair.server_transport] {
				assert!(
					!transport.bidi_types().contains(&AUTH_STREAM),
					"{:x?}",
					transport.bidi_types()
				);
			}
		}
	})
	.await
	.expect("timed out");
}

/// A prefix naming the broadcast and the empty prefix both admit it, and are told as
/// issued wherever AUTH runs.
async fn a_prefix_grant_admits_its_broadcast(version: &'static str) {
	for scope in ["ch1", ""] {
		within(async {
			let relay = produce_origin(1);
			let broadcast = relay.route("ch1", moq_net::origin::RouteOptions::hidden()).unwrap();
			let track = broadcast.broadcast().create_track("video", timed()).unwrap();
			broadcast.announce().unwrap();

			let received = produce_origin(2);
			let scope = prefixes(&[scope]);
			let pair = connect(Options {
				version: Some(version),
				client_subscribe: Some(received.clone()),
				server_publish: Some(relay.scope("", &scope).unwrap()),
				..Default::default()
			})
			.await;

			let _group = track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(0).unwrap(),
					b"frame".as_ref(),
				))
				.unwrap();
			let remote = received
				.consume()
				.follow("ch1", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let prefs = moq_net::track::Subscription::default().with_max(Duration::from_secs(10));
			let mut sub = remote.track("video").unwrap().subscribe(prefs).await.unwrap();
			sub.recv_group().await.unwrap().expect("a group");

			assert_eq!(granted(&pair.client).await.subscribe, scope);
			assert_eq!(pair.client_transport.close_reason(), None);
		})
		.await
		.expect("timed out");
	}
}

/// The moq-transport drafts we speak, each reading a token only from the requests carrying it.
const MOQT_DRAFTS: [&str; 4] = [
	"moq-transport-18",
	"moq-transport-20",
	"moq-transport-22",
	"moq-transport-23",
];

/// A served track the client reads through a moq-transport server that grants only what a
/// token on a request does, with the tokens those requests carried so far.
struct Carried {
	pair: Pair,
	published: moq_net::track::Producer,
	subscription: moq_net::track::Subscriber,
	issued: futures_channel::mpsc::UnboundedReceiver<(Vec<u8>, auth::Issued)>,
	_broadcast: moq_net::origin::Route,
}

async fn connect_carried(version: &'static str, tokens: &auth::Tokens, opts: Options) -> Carried {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("room/x", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let published = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();
	let received = produce_origin(2);
	let mut pair = connect(Options {
		version: Some(version),
		client_subscribe: Some(received.clone()),
		client_auth: Some(tokens.handle()),
		server_publish: Some(publisher),
		server_requests: true,
		..opts
	})
	.await;
	// Nothing reaches the client but what a token grants.
	pair.server.auth().authorize(&Grant::default());
	let issued = serve(pair.requests.take().unwrap(), |_| Some(grant(&[], &["room"])));
	let remote = received
		.consume()
		.follow("room/x", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let _group = published
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(0).unwrap(),
			b"first".as_ref(),
		))
		.unwrap();
	let mut subscription = remote
		.track("video")
		.unwrap()
		.subscribe(moq_net::track::Subscription::default())
		.await
		.unwrap();
	subscription.recv_group().await.unwrap().unwrap();
	Carried {
		pair,
		published,
		subscription,
		issued,
		_broadcast: broadcast,
	}
}

/// Take the server's verdicts until one for `token`, returning every one taken.
async fn issued_until(
	issued: &mut futures_channel::mpsc::UnboundedReceiver<(Vec<u8>, auth::Issued)>,
	token: &[u8],
) -> Vec<(Vec<u8>, auth::Issued)> {
	let mut taken = Vec::new();
	loop {
		let next = issued.next().await.expect("the server stopped verifying");
		let done = next.0 == token;
		taken.push(next);
		if done {
			return taken;
		}
	}
}

/// A moq-transport dialer copies its session credential onto its requests, so a peer reading
/// tokens only there admits it. Once the credential changes, REQUEST_UPDATE carries the new
/// one on every live request: the subscription outlives the old one's revocation.
#[kio::test]
async fn a_moqt_dialer_carries_and_renews_its_session_credential() {
	for version in MOQT_DRAFTS {
		within(async {
			let tokens = auth::Tokens::new(vec!["first".parse().unwrap()]);
			let mut carried = connect_carried(
				version,
				&tokens,
				Options {
					client_token: Some(b"first"),
					..Default::default()
				},
			)
			.await;
			let first = issued_until(&mut carried.issued, b"first").await;

			tokens.set(vec!["second".parse().unwrap()]);
			let mut renewed = issued_until(&mut carried.issued, b"second").await;
			let _second = renewed.pop().expect("the renewal");
			assert!(
				renewed.iter().all(|(token, _)| token == b"first"),
				"{version}: only the renewal reached the server"
			);
			// The old credential lapses: the renewal alone keeps the subscription.
			for (_, issued) in first.into_iter().chain(renewed) {
				issued.revoke(SessionError::Expired, "lapsed");
			}

			let _group = carried
				.published
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(1).unwrap(),
					b"renewed".as_ref(),
				))
				.unwrap();
			carried
				.subscription
				.recv_group()
				.await
				.unwrap_or_else(|err| panic!("{version}: the renewal ended the subscription: {err:?}"))
				.expect("a group");
			assert_eq!(carried.pair.client_transport.close_reason(), None, "{version}");
		})
		.await
		.expect("timed out");
	}
}

/// A server that verifies no request tokens still serves a dialer carrying its credential on
/// every request: one that never takes `requests()`, and one that refuses every token, as a
/// public relay does. A token only adds to the scope, so a request the scope covers is served
/// whatever its verdict.
#[kio::test]
async fn a_moqt_server_verifying_no_tokens_serves_a_carrying_client() {
	for version in MOQT_DRAFTS {
		for refuses in [false, true] {
			within(async {
				let publisher = produce_origin(1);
				let broadcast = publisher
					.route("room/x", moq_net::origin::RouteOptions::hidden())
					.unwrap();
				let published = broadcast.broadcast().create_track("video", timed()).unwrap();
				broadcast.announce().unwrap();
				let received = produce_origin(2);
				let mut pair = connect(Options {
					version: Some(version),
					client_token: Some(b"jwt"),
					client_subscribe: Some(received.clone()),
					server_publish: Some(publisher),
					server_requests: refuses,
					..Default::default()
				})
				.await;
				pair.server.auth().authorize(&Grant::all());
				let consulted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
				if let Some(mut requests) = pair.requests.take() {
					let consulted = consulted.clone();
					drop(kio::clock::sim::spawn(async move {
						while let Some(request) = requests.next().await {
							consulted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
							request.reject(SessionError::Unsupported, "tokens are not verified in band");
						}
					}));
				}
				let remote = received
					.consume()
					.follow("room/x", None)
					.unwrap()
					.available()
					.await
					.unwrap()
					.unwrap();
				let _group = published
					.append_group(Frame::new(
						moq_net::Timestamp::from_millis(0).unwrap(),
						b"first".as_ref(),
					))
					.unwrap();
				let mut subscription = remote
					.track("video")
					.unwrap()
					.subscribe(moq_net::track::Subscription::default())
					.await
					.unwrap_or_else(|err| panic!("{version} refuses={refuses}: refused: {err:?}"));
				subscription
					.recv_group()
					.await
					.unwrap_or_else(|err| panic!("{version} refuses={refuses}: {err:?}"))
					.expect("a group");
				if refuses {
					assert!(
						consulted.load(std::sync::atomic::Ordering::Relaxed) > 0,
						"{version}: the request carried no token"
					);
				}
				assert_eq!(pair.client_transport.close_reason(), None, "{version}");
			})
			.await
			.expect("timed out");
		}
	}
}

/// A dial whose URL brings its own credential, as a cluster peer's does, carries that on its
/// requests and keeps it when the tokens change.
#[kio::test]
async fn a_moqt_dial_keeps_the_credential_its_url_brought() {
	for version in MOQT_DRAFTS {
		within(async {
			let tokens = auth::Tokens::new(vec!["configured".parse().unwrap()]);
			let mut carried = connect_carried(
				version,
				&tokens,
				Options {
					client_url: Some("moqt://relay.example.com/?jwt=peer"),
					..Default::default()
				},
			)
			.await;
			let _peer = issued_until(&mut carried.issued, b"peer").await;

			tokens.set(vec!["rotated".parse().unwrap()]);
			let _group = carried
				.published
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(1).unwrap(),
					b"kept".as_ref(),
				))
				.unwrap();
			carried.subscription.recv_group().await.unwrap().expect("a group");
			let sent: Vec<Vec<u8>> =
				std::iter::from_fn(|| futures_util::FutureExt::now_or_never(carried.issued.next()).flatten())
					.map(|(token, _)| token)
					.collect();
			assert!(sent.iter().all(|token| token == b"peer"), "{version}: {sent:?}");
		})
		.await
		.expect("timed out");
	}
}

/// Connect on `version` and wait for a client announcement to reach the server. Each
/// driver presents its setup token before it handles any other stream, so by then a
/// version with AUTH has opened its Auth Stream on both sides.
async fn connect_announced(version: &'static str) -> (Pair, moq_net::origin::Route) {
	let client_origin = produce_origin(2);
	let broadcast = client_origin
		.route("room/x", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	broadcast.announce().unwrap();
	let server_origin = produce_origin(1);
	let pair = connect(Options {
		version: Some(version),
		client_publish: Some(client_origin),
		server_subscribe: Some(server_origin.clone()),
		..Default::default()
	})
	.await;
	wait_announced(&server_origin.consume(), "room/x", true).await;
	(pair, broadcast)
}

async fn a_live_subscription_survives_union_renewal(version: &'static str) {
	within(async {
		let publisher = produce_origin(1);
		let broadcast = publisher
			.route("room/x", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let published = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		let received = produce_origin(2);
		let mut pair = connect(Options {
			version: Some(version),
			client_subscribe: Some(received.clone()),
			server_publish: Some(publisher),
			server_requests: true,
			..Default::default()
		})
		.await;
		pair.server.auth().authorize(&Grant::default());
		let mut requests = pair.requests.take().unwrap();
		let _setup = requests.next().await.unwrap().accept(Grant::default());
		let auth = pair.client.auth();
		let (first, first_grant) = futures_util::future::join(added(&auth, "first"), async {
			requests.next().await.unwrap().accept(grant(&[], &["room"]))
		})
		.await;
		let first = first.unwrap();
		let remote = received
			.consume()
			.follow("room/x", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let _group = published
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(0).unwrap(),
				b"first".as_ref(),
			))
			.unwrap();
		let mut subscription = remote
			.track("video")
			.unwrap()
			.subscribe(moq_net::track::Subscription::default())
			.await
			.unwrap();
		subscription.recv_group().await.unwrap().unwrap();
		let (renewed, _renewed_grant) = futures_util::future::join(added(&auth, "renewal"), async {
			requests.next().await.unwrap().accept(grant(&[], &["room"]))
		})
		.await;
		let _renewed = renewed.unwrap();
		drop(first);
		first_grant.closed().await;
		let _group = published
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(1).unwrap(),
				b"renewed".as_ref(),
			))
			.unwrap();
		subscription
			.recv_group()
			.await
			.expect("renewal ended the subscription")
			.unwrap();
	})
	.await
	.expect("timed out");
}

/// Losing a grant cancels the subscriptions it covered, in both directions, and
/// leaves the session up.
async fn a_revoked_grant_cancels_its_subscriptions(version: &'static str) {
	within(async {
		let ts = |ms| moq_net::Timestamp::from_millis(ms).unwrap();
		let prefs = || moq_net::track::Subscription::default().with_max(Duration::from_secs(10));

		// The server publishes room/x to the client; the client publishes up/y to the server.
		let server_origin = produce_origin(1);
		let down = server_origin
			.route("room/x", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let down_track = down.broadcast().create_track("video", timed()).unwrap();
		down.announce().unwrap();

		let client_origin = produce_origin(2);
		let up = client_origin
			.route("up/y", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let up_track = up.broadcast().create_track("video", timed()).unwrap();
		up.announce().unwrap();

		let received = produce_origin(3);
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(client_origin.clone()),
			client_subscribe: Some(received.clone()),
			server_publish: Some(server_origin.clone()),
			server_subscribe: Some(server_origin.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut issued = serve(pair.requests.take().unwrap(), |token| {
			token.is_empty().then(|| grant(&["up"], &["room"]))
		});
		let (_, setup) = issued.next().await.unwrap();

		let _group = down_track.append_group(Frame::new(ts(0), b"down".as_ref())).unwrap();
		let _group = up_track.append_group(Frame::new(ts(0), b"up".as_ref())).unwrap();

		let remote = received
			.consume()
			.follow("room/x", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut down_sub = remote.track("video").unwrap().subscribe(prefs()).await.unwrap();
		down_sub.recv_group().await.unwrap().unwrap();

		let remote = server_origin
			.consume()
			.follow("up/y", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut up_sub = remote.track("video").unwrap().subscribe(prefs()).await.unwrap();
		up_sub.recv_group().await.unwrap().unwrap();

		setup.revoke(SessionError::Unauthorized, "expired");
		let err = down_sub
			.recv_group()
			.await
			.err()
			.expect("subscription outlived its grant");
		assert!(matches!(err, Error::Stream(StreamError::Unauthorized)), "{err:?}");
		// The served side ends too: the client stops serving what it may no longer publish.
		let err = loop {
			match up_sub.recv_group().await {
				Ok(Some(_)) => continue,
				Ok(None) => panic!("served subscription finished instead of ending"),
				Err(err) => break err,
			}
		};
		// The relay's own reader learns the peer's code across the origin's splice, not a
		// generic drop.
		assert!(matches!(err, Error::Stream(StreamError::Unauthorized)), "{err:?}");
		assert_eq!(pair.client_transport.close_reason(), None);

		// Neither stream claims the session closed: both reset with UNAUTHORIZED.
		let resets = pair.client_transport.resets();
		let closed = StreamError::Session(SessionError::Unauthorized).to_code();
		assert!(!resets.contains(&closed), "{resets:x?}");
		let unauthorized = StreamError::Unauthorized.to_code();
		let count = resets.iter().filter(|&&code| code == unauthorized).count();
		assert_eq!(count, 2, "both subscriptions reset with UNAUTHORIZED: {resets:x?}");
	})
	.await
	.expect("timed out");
}

/// Losing a grant cancels a datagram track the peer publishes to us, and leaves the session up.
#[kio::test]
async fn lite_07_a_revoked_grant_cancels_its_datagram_subscriptions() {
	within(async {
		let server_origin = produce_origin(1);
		let down = server_origin
			.route("room/x", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let mut audio = down
			.broadcast()
			.create_datagrams(
				"audio",
				moq_net::datagram::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		down.announce().unwrap();

		let received = produce_origin(3);
		let mut pair = connect(Options {
			version: Some(LITE_07),
			client_publish: Some(produce_origin(2)),
			client_subscribe: Some(received.clone()),
			server_publish: Some(server_origin.clone()),
			server_subscribe: Some(server_origin.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut issued = serve(pair.requests.take().unwrap(), |token| {
			token.is_empty().then(|| grant(&["up"], &["room"]))
		});
		let (_, setup) = issued.next().await.unwrap();

		let remote = received
			.consume()
			.follow("room/x", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut reader = remote.datagrams("audio").unwrap();
		reader.info().await.unwrap();
		// Sent until one arrives: a datagram is best-effort.
		let first = loop {
			audio
				.write(moq_net::datagram::Datagram::new(
					moq_net::Timestamp::from_millis(0).unwrap(),
					b"x".as_ref(),
				))
				.unwrap();
			if let Some(Ok(datagram)) = futures_util::FutureExt::now_or_never(reader.recv()) {
				break datagram;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		};
		assert!(first.is_some());

		setup.revoke(SessionError::Unauthorized, "expired");
		let err = loop {
			match reader.recv().await {
				Ok(Some(_)) => continue,
				Ok(None) => panic!("datagram subscription finished instead of ending"),
				Err(err) => break err,
			}
		};
		assert!(matches!(err, Error::Stream(StreamError::Unauthorized)), "{err:?}");
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A grant that fits no single AUTH_OK is withheld, never trimmed: the presenter is told
/// it is unsupported, nothing of the message reaches the wire, and the session and the
/// token that did fit are untouched.
async fn a_grant_update_too_large_for_one_message_is_unsupported(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_subscribe: Some(produce_origin(1)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut issued = serve(pair.requests.take().unwrap(), |token| {
			Some(grant(if token.is_empty() { &["a"] } else { &["b"] }, &[]))
		});
		let (_, _setup) = issued.next().await.unwrap();
		let token = added(&pair.client.auth(), "update").await.unwrap();
		let (_, updated) = issued.next().await.unwrap();
		assert_eq!(granted(&pair.client).await, grant(&["a", "b"], &[]));
		let huge: Prefixes = (0..20)
			.map(|i| Prefix::try_from(format!("{i}{}", "x".repeat(4000))).unwrap())
			.collect();
		updated.update(grant_of(huge, Prefixes::new()));
		let err = token.closed().await;
		assert!(matches!(err, Error::Stream(StreamError::NotSupported)), "{err:?}");
		assert_eq!(token.grant().peek(), None);
		wait_for(pair.client.auth().grant(), |g| g == &Some(grant(&["a"], &[]))).await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// Single, nested, sibling, and root grants reach the presenter exactly as issued, never
/// widened to a covering prefix.
async fn prefix_grants_arrive_exactly(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_subscribe: Some(produce_origin(1)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let table = |token: &[u8]| -> Option<Grant> {
			let (publish, subscribe) = match token {
				b"" => (prefixes(&["a"]), prefixes(&[])),
				b"single" => (prefixes(&["room/alice"]), prefixes(&[])),
				b"nested" => (prefixes(&["room/a/cam", "room/b"]), prefixes(&["demo.hang"])),
				b"siblings" => (prefixes(&["room", "lobby", "cam.hang"]), prefixes(&[])),
				b"root" => (prefixes(&[""]), prefixes(&[""])),
				_ => return None,
			};
			Some(grant_of(publish, subscribe))
		};
		let mut issued = serve(pair.requests.take().unwrap(), table);
		let (_, _setup) = issued.next().await.unwrap();
		assert_eq!(granted(&pair.client).await, table(b"").unwrap());

		let mut held = Vec::new();
		for token in ["single", "nested", "siblings", "root"] {
			let added = added(&pair.client.auth(), token).await.expect(token);
			assert_eq!(added.grant().peek(), table(token.as_bytes()), "{token}");
			held.push(added);
		}
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A prefix grant admits its path and every path beneath it, and a publish that shares
/// only its bytes, not its segments, is withheld.
async fn a_prefix_grant_is_enforced_by_segment(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let relay = produce_origin(1);
		let scope = prefixes(&["room/alice", "b.hang"]);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.scope("", &scope).unwrap()),
			..Default::default()
		})
		.await;
		assert_eq!(granted(&pair.client).await.publish, scope);

		let mut held = Vec::new();
		for path in ["room/alice", "room/alice/cam", "b.hang"] {
			let broadcast = publisher.route(path, moq_net::origin::RouteOptions::hidden()).unwrap();
			broadcast.announce().unwrap();
			wait_announced(&relay.consume(), path, true).await;
			held.push(broadcast);
		}
		assert_eq!(pair.client_transport.close_reason(), None);

		let bad = publisher
			.route("room/alice-mic", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		bad.announce().unwrap();
		assert_withheld(&relay.consume(), "room/alice-mic").await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// The peer never hears a broadcast outside the grant, even one published before
/// the setup token is answered.
async fn nothing_outside_the_grant_reaches_the_peer(version: &'static str) {
	within(async {
		let publisher = produce_origin(2);
		let early = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		early.announce().unwrap();

		// The relay accepts anything; only the grant it tells the client is narrow.
		let relay = produce_origin(1);
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;

		// Hold the answer, so the peer's discovery request is in long before the grant.
		let mut requests = pair.requests.take().unwrap();
		let setup = requests.next().await.expect("setup token");
		let leaked = kio::clock::timeout(
			Duration::from_millis(100),
			wait_announced(&relay.consume(), "foo/bar", true),
		)
		.await;
		assert!(leaked.is_err(), "advertised before the grant was known");

		let _issued = setup.accept(grant(&["baz"], &[]));
		assert_withheld(&relay.consume(), "foo/bar").await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// One origin both publishing and consuming holds what the peer sent us, which is not a
/// publication of ours: only what we publish is judged against the grant.
async fn a_broadcast_received_from_the_peer_is_not_ours_to_check(version: &'static str) {
	within(async {
		let local = produce_origin(2);
		let relay = produce_origin(1);
		let remote = relay
			.route("remote/x", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		remote.announce().unwrap();

		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(local.clone()),
			client_subscribe: Some(local.clone()),
			server_publish: Some(relay.clone()),
			server_subscribe: Some(relay.scope("", &prefixes(&["local"])).unwrap()),
			..Default::default()
		})
		.await;
		assert_eq!(granted(&pair.client).await, grant(&["local"], &[""]));

		wait_announced(&local.consume(), "remote/x", true).await;

		// The broadcast withheld is the one we published, not the one we received.
		let bad = local.route("bad/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		bad.announce().unwrap();
		assert_withheld(&relay.consume(), "bad/x").await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// Run each limit case on every version family: the session enforces its limit itself,
/// so a peer without AUTH (or one that ignores it) cannot keep what it lost.
macro_rules! limit_cases {
	($($case:ident),* $(,)?) => {
		mod limit_lite_05 {
			$(#[kio::test] async fn $case() { super::$case("moq-lite-05").await })*
		}
		mod limit_lite_06 {
			$(#[kio::test] async fn $case() { super::$case(super::LITE_06).await })*
		}
		mod limit_lite_07 {
			$(#[kio::test] async fn $case() { super::$case(super::LITE_07).await })*
		}
		mod limit_moqt_18 {
			$(#[kio::test] async fn $case() { super::$case(super::MOQT_18).await })*
		}
	};
}

limit_cases!(
	a_narrowing_deafens_one_path,
	a_narrowing_aborts_what_the_peer_published,
	a_widening_brings_back_a_deafened_path,
	a_widening_brings_back_what_the_peer_published,
);

#[kio::test]
async fn lite_07_narrowing_resets_a_fetch_in_flight() {
	a_narrowing_resets_a_fetch_in_flight(LITE_07).await
}

/// Whether `version` exchanges AUTH, so the peer also hears of a narrowing.
fn speaks_auth(version: &str) -> bool {
	version == LITE_07
}

/// A revocation as the reader sees it: the local gate's own error, or the peer's
/// UNAUTHORIZED reset relayed across the splice.
fn unauthorized(err: &Error) -> bool {
	matches!(err, Error::Stream(StreamError::Unauthorized))
}

/// Read groups until the subscription ends, returning how it ended.
async fn ended(sub: &mut moq_net::track::Subscriber) -> Error {
	loop {
		match sub.recv_group().await {
			Ok(Some(_)) => continue,
			Ok(None) => panic!("subscription finished instead of ending"),
			Err(err) => return err,
		}
	}
}

/// The deafen case: narrowing a live session away from one audio path resets that
/// subscription and retracts its announcement, while a sibling under the same prefix
/// keeps flowing and the session stays up.
async fn a_narrowing_deafens_one_path(version: &'static str) {
	within(async {
		let ts = |ms| moq_net::Timestamp::from_millis(ms).unwrap();
		let prefs = || moq_net::track::Subscription::default().with_max(Duration::from_secs(10));

		let relay = produce_origin(1);
		let audio = relay
			.route("room/alice/audio", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let audio_track = audio.broadcast().create_track("opus", timed()).unwrap();
		audio.announce().unwrap();
		let video = relay
			.route("room/alice/video", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let video_track = video.broadcast().create_track("h264", timed()).unwrap();
		video.announce().unwrap();

		let received = produce_origin(3);
		let pair = connect(Options {
			version: Some(version),
			client_subscribe: Some(received.clone()),
			server_publish: Some(relay.scope("", &prefixes(&["room"])).unwrap()),
			..Default::default()
		})
		.await;

		let _group = audio_track.append_group(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let _group = video_track.append_group(Frame::new(ts(0), b"v".as_ref())).unwrap();

		let remote = received
			.consume()
			.follow("room/alice/audio", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut audio_sub = remote.track("opus").unwrap().subscribe(prefs()).await.unwrap();
		audio_sub.recv_group().await.unwrap().unwrap();
		let remote = received
			.consume()
			.follow("room/alice/video", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut video_sub = remote.track("h264").unwrap().subscribe(prefs()).await.unwrap();
		video_sub.recv_group().await.unwrap().unwrap();

		pair.server.auth().authorize(&grant(&[], &["room/alice/video"]));

		let err = ended(&mut audio_sub).await;
		assert!(unauthorized(&err), "{err:?}");
		wait_announced(&received.consume(), "room/alice/audio", false).await;

		// The sibling keeps flowing.
		let _group = video_track.append_group(Frame::new(ts(1), b"v".as_ref())).unwrap();
		let group = video_sub.recv_group().await.unwrap().expect("video still flows");
		assert_eq!(group.start, 1);

		// The relay enforced it, not the client: moq-lite resets the subscription with
		// UNAUTHORIZED, even on a version without the Auth Stream, and neither side
		// closed the session.
		if version.starts_with("moq-lite") {
			let resets = pair.server_transport.resets();
			assert!(resets.contains(&StreamError::Unauthorized.to_code()), "{resets:x?}");
		}
		assert_eq!(pair.client_transport.close_reason(), None);

		// A peer that speaks AUTH is told what it may still subscribe to.
		if speaks_auth(version) {
			let narrowed = wait_for(pair.client.auth().grant(), |grant| {
				grant
					.as_ref()
					.is_some_and(|grant| grant.subscribe == prefixes(&["room/alice/video"]))
			})
			.await;
			assert_eq!(narrowed, Some(grant(&[], &["room/alice/video"])));
		}
	})
	.await
	.expect("timed out");
}

/// Narrowing what the peer may publish aborts the broadcasts it published outside,
/// so the relay's own readers see `Unauthorized`, and retracts their routes, while
/// what it may still publish keeps flowing.
async fn a_narrowing_aborts_what_the_peer_published(version: &'static str) {
	within(async {
		let ts = |ms| moq_net::Timestamp::from_millis(ms).unwrap();
		let prefs = || moq_net::track::Subscription::default().with_max(Duration::from_secs(10));

		let client_origin = produce_origin(2);
		let mic = client_origin
			.route("room/bob/mic", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let mic_track = mic.broadcast().create_track("opus", timed()).unwrap();
		mic.announce().unwrap();
		let cam = client_origin
			.route("room/bob/cam", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let cam_track = cam.broadcast().create_track("h264", timed()).unwrap();
		cam.announce().unwrap();

		let relay = produce_origin(1);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(client_origin.clone()),
			server_subscribe: Some(relay.clone()),
			..Default::default()
		})
		.await;

		let _group = mic_track.append_group(Frame::new(ts(0), b"m".as_ref())).unwrap();
		let _group = cam_track.append_group(Frame::new(ts(0), b"c".as_ref())).unwrap();

		let remote = relay
			.consume()
			.follow("room/bob/mic", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut mic_sub = remote.track("opus").unwrap().subscribe(prefs()).await.unwrap();
		mic_sub.recv_group().await.unwrap().unwrap();
		let remote = relay
			.consume()
			.follow("room/bob/cam", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut cam_sub = remote.track("h264").unwrap().subscribe(prefs()).await.unwrap();
		cam_sub.recv_group().await.unwrap().unwrap();

		pair.server.auth().authorize(&grant(&["room/bob/cam"], &[]));

		let err = ended(&mut mic_sub).await;
		assert!(unauthorized(&err), "{err:?}");
		wait_announced(&relay.consume(), "room/bob/mic", false).await;

		let _group = cam_track.append_group(Frame::new(ts(1), b"c".as_ref())).unwrap();
		let group = cam_sub.recv_group().await.unwrap().expect("cam still flows");
		assert_eq!(group.start, 1);

		// A narrowing is not a publication outside the grant: the client stays up.
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A fetch still streaming its group when the grant narrows away from it is reset with
/// UNAUTHORIZED by the publisher, not left to finish.
async fn a_narrowing_resets_a_fetch_in_flight(version: &'static str) {
	within(async {
		let ts = |ms| moq_net::Timestamp::from_millis(ms).unwrap();

		let relay = produce_origin(1);
		let broadcast = relay.route("room/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		// The group stays open, so the fetch is still in flight when the grant narrows.
		let group = track.append_group(Frame::new(ts(0), b"first".as_ref())).unwrap();

		let received = produce_origin(3);
		let pair = connect(Options {
			version: Some(version),
			client_subscribe: Some(received.clone()),
			server_publish: Some(relay.clone()),
			..Default::default()
		})
		.await;

		let remote = received
			.consume()
			.follow("room/x", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut fetched = remote.track("video").unwrap().fetch_group(0, None).await.unwrap();
		let frame = fetched.read_frame().await.unwrap().expect("first frame");
		assert_eq!(frame.payload.as_ref(), b"first");

		pair.server.auth().authorize(&grant(&[], &["room/y"]));

		let err = loop {
			match fetched.read_frame().await {
				Ok(Some(_)) => continue,
				Ok(None) => panic!("fetch finished instead of ending"),
				Err(err) => break err,
			}
		};
		// The narrowing also retracts the route, and a fetch-only track whose route
		// leaves ends `Unroutable` locally, so the reader may see either. The wire carries
		// the revocation regardless.
		assert!(
			unauthorized(&err) || matches!(err, moq_net::Error::Stream(moq_net::StreamError::Unroutable)),
			"{err:?}"
		);
		let resets = pair.server_transport.resets();
		assert!(resets.contains(&StreamError::Unauthorized.to_code()), "{resets:x?}");
		drop(group);
	})
	.await
	.expect("timed out");
}

/// Read groups until one at `key` or later arrives.
async fn recv_through(sub: &mut moq_net::track::Subscriber, key: u64) {
	loop {
		let group = sub.recv_group().await.unwrap().expect("track ended");
		if group.start >= key {
			return;
		}
	}
}

/// Widening the limit after a narrowing brings the deafened path back: it is announced
/// again and a new subscription to it flows.
async fn a_widening_brings_back_a_deafened_path(version: &'static str) {
	within(async {
		let ts = |ms| moq_net::Timestamp::from_millis(ms).unwrap();
		let prefs = || moq_net::track::Subscription::default().with_max(Duration::from_secs(10));

		let relay = produce_origin(1);
		let audio = relay
			.route("room/alice/audio", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let audio_track = audio.broadcast().create_track("opus", timed()).unwrap();
		audio.announce().unwrap();

		let received = produce_origin(3);
		let pair = connect(Options {
			version: Some(version),
			client_subscribe: Some(received.clone()),
			server_publish: Some(relay.scope("", &prefixes(&["room"])).unwrap()),
			..Default::default()
		})
		.await;

		let _group = audio_track.append_group(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let remote = received
			.consume()
			.follow("room/alice/audio", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut sub = remote.track("opus").unwrap().subscribe(prefs()).await.unwrap();
		sub.recv_group().await.unwrap().unwrap();

		pair.server.auth().authorize(&grant(&[], &["room/alice/video"]));
		let err = ended(&mut sub).await;
		assert!(unauthorized(&err), "{err:?}");
		wait_announced(&received.consume(), "room/alice/audio", false).await;
		drop((sub, remote));

		pair.server.auth().authorize(&grant(&[], &["room"]));
		wait_announced(&received.consume(), "room/alice/audio", true).await;
		let remote = received
			.consume()
			.follow("room/alice/audio", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut sub = remote.track("opus").unwrap().subscribe(prefs()).await.unwrap();
		let _group = audio_track.append_group(Frame::new(ts(1), b"a".as_ref())).unwrap();
		recv_through(&mut sub, 1).await;

		// A peer that speaks AUTH is told it may subscribe again.
		if speaks_auth(version) {
			let widened = wait_for(pair.client.auth().grant(), |grant| {
				grant
					.as_ref()
					.is_some_and(|grant| grant.subscribe == prefixes(&["room"]))
			})
			.await;
			assert_eq!(widened, Some(grant(&[], &["room"])));
		}
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// Widening the limit after a narrowing brings back what the peer published: its route
/// is in the origin again and the relay's own readers can subscribe to it.
async fn a_widening_brings_back_what_the_peer_published(version: &'static str) {
	within(async {
		let ts = |ms| moq_net::Timestamp::from_millis(ms).unwrap();
		let prefs = || moq_net::track::Subscription::default().with_max(Duration::from_secs(10));

		let client_origin = produce_origin(2);
		let mic = client_origin
			.route("room/bob/mic", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let mic_track = mic.broadcast().create_track("opus", timed()).unwrap();
		mic.announce().unwrap();

		let relay = produce_origin(1);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(client_origin.clone()),
			server_subscribe: Some(relay.clone()),
			..Default::default()
		})
		.await;
		wait_announced(&relay.consume(), "room/bob/mic", true).await;

		pair.server.auth().authorize(&grant(&["room/bob/cam"], &[]));
		wait_announced(&relay.consume(), "room/bob/mic", false).await;

		pair.server.auth().authorize(&grant(&["room"], &[]));
		wait_announced(&relay.consume(), "room/bob/mic", true).await;
		let remote = relay
			.consume()
			.follow("room/bob/mic", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut sub = remote.track("opus").unwrap().subscribe(prefs()).await.unwrap();
		let _group = mic_track.append_group(Frame::new(ts(0), b"m".as_ref())).unwrap();
		recv_through(&mut sub, 0).await;

		// Neither the narrowing nor the widening is a publication outside the grant.
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// A handle passed to the client presents its token on every session it backs: added before
/// any session, granted on the first, cleared while disconnected, and granted again on the
/// next, without the token ending in between.
async fn a_shared_handle_presents_its_token_on_every_session(version: &'static str) {
	within(async {
		let handle = auth::Handle::new();
		let adding = kio::clock::sim::spawn({
			let handle = handle.clone();
			async move { added(&handle, "token").await }
		});
		let options = || Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			client_auth: Some(handle.clone()),
			..Default::default()
		};

		let mut first = connect(options()).await;
		let mut tokens = serve(first.requests.take().unwrap(), |token| match token {
			b"" => Some(Grant::default()),
			_ => Some(grant(&["first"], &[])),
		});
		let token = adding.await.expect("joined").expect("granted on the first session");
		let _first = presented(&mut tokens).await;
		wait_for(token.grant(), |g| g == &Some(grant(&["first"], &[]))).await;

		first.server.abort(Error::Stream(StreamError::Cancel));
		first.client.closed().await;
		assert_eq!(token.grant().peek(), None, "no session is live");
		assert!(
			futures_util::FutureExt::now_or_never(token.closed()).is_none(),
			"a session ending is no verdict"
		);

		let mut second = connect(options()).await;
		let mut tokens = serve(second.requests.take().unwrap(), |token| match token {
			b"" => Some(Grant::default()),
			_ => Some(grant(&["second"], &[])),
		});
		let _second = presented(&mut tokens).await;
		wait_for(token.grant(), |g| g == &Some(grant(&["second"], &[]))).await;
		wait_for(handle.grant(), |g| g == &Some(grant(&["second"], &[]))).await;
	})
	.await
	.expect("timed out");
}

/// The setup token and the handle's token, in either order, once both are presented.
async fn presented(
	tokens: &mut futures_channel::mpsc::UnboundedReceiver<(Vec<u8>, auth::Issued)>,
) -> Vec<(Vec<u8>, auth::Issued)> {
	let mut both = vec![
		tokens.next().await.expect("a token"),
		tokens.next().await.expect("another token"),
	];
	both.sort_by(|a, b| a.0.cmp(&b.0));
	assert_eq!(both[0].0, b"");
	assert_eq!(both[1].0, b"token");
	both
}

/// A handle backs one active session: another fails loudly until the first drains. The
/// draining session keeps presenting the handle's tokens beside its successor, even one
/// its peer has not answered yet, since its requests may still rely on them. A token added
/// after the drain rides only the successor: a draining session opens no new streams.
async fn a_handle_backs_one_active_session(version: &'static str) {
	within(async {
		use futures_util::FutureExt;

		let handle = auth::Handle::new();
		let options = || Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			client_auth: Some(handle.clone()),
			..Default::default()
		};
		let mut first = connect(options()).await;
		let mut first_requests = first.requests.take().unwrap();
		let adding = kio::clock::sim::spawn({
			let handle = handle.clone();
			async move { added(&handle, "token").await }
		});
		let mut first_issued = Vec::new();
		let unanswered = loop {
			let request = first_requests.next().await.expect("a token");
			if request.token().is_empty() {
				first_issued.push(request.accept(Grant::default()));
				continue;
			}
			assert_eq!(request.token().as_ref(), b"token");
			break request;
		};

		let parsed: Version = version.parse().unwrap();
		let mut mock = moq_net::transport::memory::Config::default();
		mock.protocol = Some(parsed.alpn().to_string());
		let (transport, _peer) = create_mock_session_pair(mock);
		let concurrent = Client::new()
			.with_versions(parsed.into())
			.with_auth(handle.clone())
			.connect(now(), transport)
			.await;
		assert!(matches!(concurrent, Err(Error::Duplicate)), "{:?}", concurrent.err());

		first.server.goaway(moq_net::goaway::Goaway::new()).unwrap();
		support::Draining::recv(&first.client.draining())
			.await
			.expect("the GOAWAY");
		let mut second = connect(options()).await;
		let mut second_tokens = serve(second.requests.take().unwrap(), |_| Some(Grant::all()));
		let _second_issued = presented(&mut second_tokens).await;
		let _token = adding.await.expect("joined").expect("granted on the second session");

		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(
			unanswered.closed().now_or_never().is_none(),
			"the draining session withdrew its unanswered token"
		);
		let first_grant = unanswered.accept(Grant::all());
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(
			first_grant.closed().now_or_never().is_none(),
			"the draining session dropped its late grant"
		);

		let later = added(&handle, "later").await.expect("granted on the second session");
		let (token, _later) = second_tokens.next().await.expect("the active session presents it");
		assert_eq!(token, b"later");
		assert!(
			first_requests.next().now_or_never().is_none(),
			"the draining session opened a new stream"
		);
		drop(later);
	})
	.await
	.expect("timed out");
}

/// A token queued while the session is active, but dequeued only after this side sent a
/// GOAWAY, opens no request on the draining session: its successor presents it.
async fn a_token_queued_before_our_goaway_rides_only_the_successor(version: &'static str) {
	within(async {
		use futures_util::FutureExt;

		let handle = auth::Handle::new();
		let options = || Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			client_auth: Some(handle.clone()),
			..Default::default()
		};
		let mut first = connect(options()).await;
		let mut first_tokens = serve(first.requests.take().unwrap(), |_| Some(Grant::all()));
		let (setup, _setup) = first_tokens.next().await.expect("the setup token");
		assert!(setup.is_empty());

		// Its first poll queues the token; the driver runs only once this side drains.
		let mut adding = Box::pin(added(&handle, "late"));
		assert!(adding.as_mut().now_or_never().is_none());
		first.client.goaway(moq_net::goaway::Goaway::new()).unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(
			first_tokens.next().now_or_never().is_none(),
			"the draining session presented a new token"
		);

		let mut second = connect(options()).await;
		let mut second_tokens = serve(second.requests.take().unwrap(), |_| Some(Grant::all()));
		let mut tokens = vec![
			second_tokens.next().await.expect("a token").0,
			second_tokens.next().await.expect("another token").0,
		];
		tokens.sort();
		assert_eq!(tokens, [b"".to_vec(), b"late".to_vec()]);
		let _late = adding.await.expect("granted on the successor");
	})
	.await
	.expect("timed out");
}

/// Each refusal that leaves the token undecided, such as an overloaded verifier, presents
/// the token again after a backoff rather than ending it.
async fn a_transient_refusal_is_presented_again(version: &'static str) {
	within(async {
		let mut pair = connect(Options {
			version: Some(version),
			client_publish: Some(produce_origin(2)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		let (tx, mut issued) = futures_channel::mpsc::unbounded();
		kio::clock::sim::spawn(async move {
			let mut undecided = vec![
				SessionError::Internal,
				SessionError::TooManyRequests,
				SessionError::Timeout,
			];
			while let Some(request) = requests.next().await {
				let code = (!request.token().is_empty()).then(|| undecided.pop()).flatten();
				match code {
					Some(code) => request.reject(code, "undecided"),
					None => {
						let _ = tx.unbounded_send(request.accept(Grant::default()));
					}
				}
			}
		});
		let token = added(&pair.client.auth(), "token").await.expect("granted on the retry");
		assert_eq!(token.grant().peek(), Some(Grant::default()));
		let _setup = issued.next().await;
		let _token = issued.next().await;
	})
	.await
	.expect("timed out");
}

/// A broadcast another client publishes through the relay, consumed into one origin that
/// both publishes and consumes, is not ours to check either: the relay is not its origin.
async fn a_broadcast_relayed_from_another_client_is_not_ours_to_check(version: &'static str) {
	within(async {
		let relay = produce_origin(1);
		let publisher = produce_origin(3);
		let broadcast = publisher
			.route("remote/x", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		let _upstream = connect(Options {
			version: Some(version),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(relay.clone()),
			..Default::default()
		})
		.await;
		wait_announced(&relay.consume(), "remote/x", true).await;

		let local = produce_origin(2);
		let pair = connect(Options {
			version: Some(version),
			client_publish: Some(local.clone()),
			client_subscribe: Some(local.clone()),
			server_publish: Some(relay.clone()),
			server_subscribe: Some(relay.scope("", &prefixes(&["local"])).unwrap()),
			..Default::default()
		})
		.await;
		assert_eq!(granted(&pair.client).await, grant(&["local"], &[""]));

		let _group = track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(0).unwrap(),
				b"frame".as_ref(),
			))
			.unwrap();
		let remote = local
			.consume()
			.follow("remote/x", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = moq_net::track::Subscription::default().with_max(Duration::from_secs(10));
		let mut sub = remote.track("video").unwrap().subscribe(prefs).await.unwrap();
		sub.recv_group().await.unwrap().expect("a group");

		// The broadcast withheld is the one we published, not the one relayed to us.
		let bad = local.route("bad/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		bad.announce().unwrap();
		assert_withheld(&relay.consume(), "bad/x").await;
		assert_eq!(pair.client_transport.close_reason(), None);
	})
	.await
	.expect("timed out");
}

/// Present `token` on `handle` and wait for its first verdict.
async fn added(handle: &auth::Handle, token: impl Into<bytes::Bytes>) -> moq_net::Result<auth::Credential> {
	let credential = handle.add(token)?;
	credential.answered().await?;
	Ok(credential)
}

/// A relay grants its client 18 disjoint regions over two tokens, half each, and publishes
/// a broadcast in each, plus a claim above the last; none widens within the grant. Each
/// token's grant fits its own message, but their union's prefixes cannot all fit the one
/// ANNOUNCE_REQUEST a subscriber's whole set must, so the client asks for the root, and
/// the relay answers each granted region inside it. A reader of the whole tree finds every
/// region's broadcast, and the claim above the last region at that region, and nothing
/// the grant leaves out. A third token then grants a 19th region under the same ask: a
/// reader of it syncs with its broadcast, not before.
#[kio::test]
async fn lite_07_a_grant_too_wide_to_ask_is_answered_region_by_region() {
	within(async {
		let relay = produce_origin(1);
		let regions: Vec<String> = (0..19).map(|i| format!("r{i:02}/{}", "x".repeat(3800))).collect();
		let mut published: Vec<origin::Route> = (regions.iter())
			.map(|region| {
				let route = relay
					.route(format!("{region}/live"), origin::RouteOptions::hidden())
					.unwrap();
				route.announce().unwrap();
				route
			})
			.collect();
		// Above the last granted region, and outside every region.
		for path in ["r17", "outside/live"] {
			let route = relay.route(path, origin::RouteOptions::hidden()).unwrap();
			route.announce().unwrap();
			published.push(route);
		}
		let subscribe = |regions: &[String]| {
			let subtrees = regions.iter().map(|region| Prefix::try_from(region.as_str()).unwrap());
			grant_of(Prefixes::default(), subtrees.collect())
		};
		let client = produce_origin(9);
		let mut pair = connect(Options {
			server_publish: Some(relay.clone()),
			client_subscribe: Some(client.clone()),
			server_requests: true,
			..Default::default()
		})
		.await;
		// The relay confines its client to the grants it issues.
		pair.server.auth().authorize(&grant(&[], &[]));
		let (first, second, third) = (
			subscribe(&regions[..9]),
			subscribe(&regions[9..18]),
			subscribe(&regions[18..]),
		);
		let _issued = serve(pair.requests.take().unwrap(), move |token| match token {
			b"" => Some(first.clone()),
			b"t1" => Some(second.clone()),
			b"t2" => Some(third.clone()),
			_ => None,
		});
		let _t1 = added(&pair.client.auth(), "t1").await.expect("t1 granted");
		let whole = subscribe(&regions[..18]).subscribe;
		wait_for(pair.client.auth().grant(), |grant| {
			grant.as_ref().is_some_and(|grant| grant.subscribe == whole)
		})
		.await;

		let mut everything = client.consume().routes();
		let mut first = (client.consume().scope(&regions[0], &Prefixes::all()))
			.unwrap()
			.routes();
		kio::clock::sleep(Duration::from_secs(1)).await;
		let found = |routes: &mut origin::Routes| {
			let mut found = std::collections::BTreeSet::new();
			while let Some(event) = routes.try_next() {
				found.insert(event.announce.prefix.to_string());
			}
			found
		};
		let mut expected: std::collections::BTreeSet<String> =
			regions[..18].iter().map(|region| format!("{region}/live")).collect();
		expected.insert(regions[17].clone());
		assert_eq!(found(&mut everything), expected, "every region, and nothing outside");
		assert!(everything.poll_synced(&kio::Waiter::noop()).is_ready());
		assert_eq!(found(&mut first).len(), 1);
		let synced = |routes: &origin::Routes| routes.poll_synced(&kio::Waiter::noop()).is_ready();
		assert!(synced(&first));

		// The 19th region joins the grant under the root the client already asks for. The
		// reader of the whole tree is synced again only with its broadcast; the reader of
		// the first region, which the change cannot show anything new, stays synced.
		let _t2 = added(&pair.client.auth(), "t2").await.expect("t2 granted");
		kio::wait(|waiter| match everything.poll_synced(waiter) {
			std::task::Poll::Ready(()) => std::task::Poll::Pending,
			std::task::Poll::Pending => std::task::Poll::Ready(()),
		})
		.await;
		assert!(synced(&first), "a region the change misses stays synced");
		let mut seen = std::collections::BTreeSet::new();
		kio::wait(|waiter| {
			seen.extend(found(&mut everything));
			everything.poll_synced(waiter)
		})
		.await;
		let last = regions.last().unwrap();
		assert_eq!(
			seen,
			std::collections::BTreeSet::from([format!("{last}/live")]),
			"synced again with the new region's broadcast"
		);
	})
	.await
	.expect("timed out");
}

/// A peer closing the session after AUTH_OK ends the AUTH stream with the transport, which
/// is no revocation: a broadcast announced on that same wakeup is not judged against an
/// emptied grant, and the session ends with the peer's close, never `Unauthorized`.
#[kio::test]
async fn lite_07_a_peer_close_is_not_unauthorized() {
	within(async {
		let publisher = produce_origin(2);
		let pair = connect(Options {
			version: Some(LITE_07),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(produce_origin(1)),
			..Default::default()
		})
		.await;
		assert_ne!(granted(&pair.client).await, Grant::default());

		// No yield between the two: the client's driver sees both on one wakeup.
		let racing = publisher
			.route("room/late", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		racing.announce().unwrap();
		// The peer timing out, as a relay closing an idle control stream does.
		let code = SessionError::Timeout.to_code();
		moq_net::transport::poll::Session::close(&pair.server_transport, code, "timeout");

		// The driver's own result is what it logs and reports, past the peer's close.
		let err = pair.client_driver.await.expect("client driver");
		assert!(
			matches!(err, Error::Session(SessionError::Timeout)),
			"client driver ended with {err:?}"
		);
		let closed = pair.client.closed().await;
		assert!(
			matches!(closed, Error::Session(SessionError::Timeout)),
			"client saw {closed:?}"
		);
		assert_eq!(
			pair.client_transport.close_reason(),
			Some((code, "timeout".to_string()))
		);
	})
	.await
	.expect("timed out");
}

/// A publication waiting on an unanswered token is released by the session's close, which
/// is no verdict: the session still ends with the peer's close, never `Unauthorized`.
#[kio::test]
async fn lite_07_a_peer_close_releases_a_waiting_publication_unjudged() {
	within(async {
		let publisher = produce_origin(2);
		let mut pair = connect(Options {
			version: Some(LITE_07),
			client_publish: Some(publisher.clone()),
			server_subscribe: Some(produce_origin(1)),
			server_requests: true,
			..Default::default()
		})
		.await;
		let mut requests = pair.requests.take().unwrap();
		let _setup = requests.next().await.unwrap().accept(grant(&["baz"], &[]));
		assert_eq!(granted(&pair.client).await, grant(&["baz"], &[]));
		let auth = pair.client.auth();
		let _pending = kio::clock::sim::spawn(async move { added(&auth, "new").await });
		let _unanswered = requests.next().await.unwrap();
		let broadcast = publisher
			.route("foo/bar", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		broadcast.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;

		let code = SessionError::Timeout.to_code();
		moq_net::transport::poll::Session::close(&pair.server_transport, code, "timeout");

		let err = pair.client_driver.await.expect("client driver");
		assert!(
			matches!(err, Error::Session(SessionError::Timeout)),
			"client driver ended with {err:?}"
		);
	})
	.await
	.expect("timed out");
}

/// A peer that finished its Announce Stream is still answered, whether or not the server publishes
/// from the origin it receives into: a grant that narrows or widens leaves the session be and
/// applies, and a later broadcast is announced.
#[kio::test]
async fn lite_07_a_peer_that_finished_announcing_is_still_answered() {
	let origin = produce_origin(1);
	regrant_after_the_peer_finished_announcing(origin.clone(), origin).await;
	regrant_after_the_peer_finished_announcing(produce_origin(1), produce_origin(3)).await;
}

/// Narrow then widen what the server, publishing `publish` and receiving into `subscribe`, may
/// tell a client that finished its Announce Stream and keeps the session open.
async fn regrant_after_the_peer_finished_announcing(publish: origin::Producer, subscribe: origin::Producer) {
	within(async {
		let held = ["a/x", "b/x"].map(|path| {
			let route = publish.route(path, origin::RouteOptions::hidden()).unwrap();
			route.announce().unwrap();
			route
		});
		let client_origin = produce_origin(2);
		let peer = client_origin.route("c/x", origin::RouteOptions::hidden()).unwrap();
		peer.announce().unwrap();
		let pair = connect(Options {
			version: Some(LITE_07),
			client_publish: Some(client_origin.clone()),
			client_subscribe: Some(client_origin.clone()),
			server_publish: Some(publish.clone()),
			server_subscribe: Some(subscribe.clone()),
			..Default::default()
		})
		.await;
		let _reader = client_origin.consume().routes();
		wait_announced(&client_origin.consume(), "a/x", true).await;
		wait_announced(&client_origin.consume(), "b/x", true).await;
		wait_announced(&subscribe.consume(), "c/x", true).await;

		// The client finishes its stream, and keeps the session until that is acknowledged.
		pair.client_transport.hold_fin_acknowledgements();
		let closing = kio::clock::sim::spawn(pair.client.clone().close());
		wait_announced(&subscribe.consume(), "c/x", false).await;

		for subscribe in [&["a"][..], &["a", "b"]] {
			pair.server.auth().authorize(&grant(&["c"], subscribe));
			// Well within what is left of the client's one-second drain.
			kio::clock::sleep(Duration::from_millis(10)).await;
			assert_eq!(pair.server_transport.close_reason(), None, "granted {subscribe:?}");
			assert_eq!(pair.client_transport.close_reason(), None, "granted {subscribe:?}");
			// The two first sent, then `b/x` again once it is back.
			assert_eq!(sent(&pair.server_transport, ANNOUNCE_END), 1, "granted {subscribe:?}");
			let starts = 1 + subscribe.len();
			assert_eq!(
				sent(&pair.server_transport, ANNOUNCE_START),
				starts,
				"granted {subscribe:?}"
			);
		}

		let late = publish.route("a/y", origin::RouteOptions::hidden()).unwrap();
		late.announce().unwrap();
		wait_announced(&client_origin.consume(), "a/y", true).await;
		assert_eq!(sent(&pair.server_transport, ANNOUNCE_START), 4, "a/y");
		drop((held, late, closing));
	})
	.await
	.expect("timed out")
}
