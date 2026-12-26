use super::*;
use crate::model::ProduceTest;
async fn settle() {
	kio::clock::sleep(Duration::from_millis(1)).await;
}

/// The current best route covering `path`, if any (synchronous peek).
fn routed_now(consumer: &crate::origin::Consumer, path: &str) -> Option<crate::origin::RouteInfo> {
	use futures_util::FutureExt;
	match consumer.path_routes(path).ok()?.next().now_or_never()?? {
		crate::origin::RouteEvent {
			kind: crate::origin::RouteKind::End | crate::origin::RouteKind::Offline,
			..
		} => None,
		crate::origin::RouteEvent {
			kind: crate::origin::RouteKind::Start | crate::origin::RouteKind::Update | crate::origin::RouteKind::Restart,
			announce,
		} => Some(announce.route),
	}
}
fn auth_announce_harness_on<S: crate::transport::poll::Boxable + Clone>(
	version: Version,
	session: S,
) -> (
	Subscriber,
	crate::auth::Requests,
	crate::auth::Credential,
	origin::Consumer,
	crate::util::TaskSet,
	S,
) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let (tasks, task_set) = crate::util::TaskSet::new();

	let auth = crate::auth::Link::new(true);
	let requests = auth.handle().requests();
	let cred = auth.present(bytes::Bytes::from_static(b"cred"), true).unwrap();
	auth.grant(0, {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefix::try_from("other").unwrap().into();
		grant.expires = None;
		grant
	});
	// We let the peer announce only "other".
	auth.handle().authorize(&{
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefix::try_from("other").unwrap().into();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	});
	assert!(
		!auth.within_limit(crate::auth::Direction::Subscribe, "room/alice"),
		"the limit must not cover the announced path"
	);

	let subscriber = Subscriber::new(SubscriberConfig {
		// The announcing peer is the server here, so its update IDs are odd.
		control: Control::new(true),
		auth,
		..SubscriberConfig::test(crate::driver::Transport::new(session.clone()), origin, version, tasks)
	});

	(subscriber, requests, cred, consumer, task_set, session)
}

fn announce_token() -> crate::ietf::token::RequestToken {
	crate::ietf::token::RequestToken(crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: vec![0x00, 0xff],
	})
}

fn token_publish_namespace() -> ietf::PublishNamespace {
	ietf::PublishNamespace {
		request_id: RequestId(1),
		track_namespace: crate::Path::from_static("room/alice"),
		params: Default::default(),
		authorization_token: Some(announce_token()),
	}
}

/// An announce's grant ending while its first answer waits on a peer that stopped
/// reading retracts the route at once, not once the answer drains: the peer is told
/// only afterwards.
#[kio::test]
async fn a_revoked_token_retracts_an_announce_whose_ok_is_blocked() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let gate = kio::Producer::new(false);
		let session = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
		let (mut subscriber, mut requests, _cred, consumer, _tasks, session) =
			auth_announce_harness_on(version, session.clone());
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			token_publish_namespace(),
			cluster::Peer::default(),
		));

		let accepted = async { requests.next().await.expect("a request") };
		let request = match futures_util::future::select(std::pin::pin!(accepted), run.as_mut()).await {
			futures_util::future::Either::Left((request, _)) => request,
			futures_util::future::Either::Right((res, _)) => panic!("{version}: ended unverified: {res:?}"),
		};
		let enforced = request.accept(crate::auth::Grant::all());
		for _ in 0..50 {
			assert!(futures_util::poll!(run.as_mut()).is_pending(), "{version}: ended early");
			settle().await;
		}
		assert!(routed_now(&consumer, "room/alice").is_some(), "{version}: never routed");
		assert!(
			session.log.writes.lock().unwrap().is_empty(),
			"{version}: the OK was not held"
		);

		enforced.revoke(crate::SessionError::Unauthorized, "revoked");
		for _ in 0..10 {
			assert!(
				futures_util::poll!(run.as_mut()).is_pending(),
				"{version}: told a peer that cannot read"
			);
			settle().await;
		}
		assert!(
			routed_now(&consumer, "room/alice").is_none(),
			"{version}: routed until the peer could be told"
		);

		{
			let Ok(mut open) = gate.write() else {
				panic!("request stream gate closed");
			};
			*open = true;
		}
		let _ = kio::clock::timeout(std::time::Duration::from_secs(1), run.as_mut())
			.await
			.unwrap_or_else(|_| panic!("{version}: outlived its grant"));

		let bytes: Vec<u8> = session
			.log
			.trail()
			.into_iter()
			.filter_map(|(_, sent)| match sent {
				crate::lite::test_transport::Sent::Write(buf) => Some(buf),
				_ => None,
			})
			.flatten()
			.collect();
		let mut sent = Vec::new();
		let mut rest = bytes.as_slice();
		while !rest.is_empty() {
			sent.push(crate::coding::decode_varint(&mut rest, version).unwrap());
			let (len, width) = ietf::message::peek_length(rest, version);
			rest = &rest[width + len..];
		}
		let expected = vec![ietf::RequestOk::ID];
		assert_eq!(sent, expected, "{version}");
		assert!(session.log.closes().is_empty(), "{version}: the session stays up");
	}
}

/// An announcing peer's token grant is checked on its `publish` patterns: a read-only grant
/// does not admit a PUBLISH_NAMESPACE, a write-only one does.
#[kio::test]
async fn an_announce_token_needs_a_publish_grant() {
	const VERSION: Version = Version::Draft18;
	let read_only = {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefixes::all();
		grant.expires = None;
		grant
	};
	let write_only = {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::all();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	};
	for (grant, admitted) in [(read_only, false), (write_only, true)] {
		let (mut subscriber, mut requests, _cred, consumer, _tasks, session) =
			auth_announce_harness_on(VERSION, crate::lite::test_transport::ScriptedSession::new(Vec::new()));
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
			.await
			.unwrap();
		let acceptor = async move {
			let request = requests.next().await.expect("a request reaches the acceptor");
			let _issued = request.accept(grant);
			std::future::pending::<()>().await
		};
		let mut acceptor = std::pin::pin!(acceptor);
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			token_publish_namespace(),
			cluster::Peer::default(),
		));
		let mut ended = false;
		for _ in 0..300 {
			let _ = futures_util::poll!(acceptor.as_mut());
			if futures_util::poll!(run.as_mut()).is_ready() {
				ended = true;
				break;
			}
			if admitted && routed_now(&consumer, "room/alice").is_some() {
				break;
			}
			settle().await;
		}
		assert_eq!(
			routed_now(&consumer, "room/alice").is_some(),
			admitted,
			"admitted={admitted}"
		);
		assert_eq!(ended, !admitted, "a grant that does not cover the announce refuses it");
	}
}
