use super::*;
use crate::coding::Encoder;
use crate::coding::{Decode, Decoder};
use crate::frame::Frame;
use crate::ietf::GroupOrder;
use crate::lite::test_transport::{Log, ScriptedSession, Sent};
use crate::model::ProduceTest;

#[kio::test]
async fn datagram_payload_stays_shared_until_received() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let (a, b) = crate::transport::memory::pair(Default::default());
		let session = Transport::new(a);
		let datagram = crate::datagram::Datagram::new(crate::Timestamp::ZERO, vec![7; 1024]);
		assert!(emit_datagram(
			&session,
			version,
			u64::MAX,
			Default::default(),
			0,
			u64::MAX,
			&datagram
		));
		assert!(!datagram.payload.is_unique(), "{version} copied the payload");
		let Poll::Ready(Ok(body)) = b.poll_recv_datagram(&kio::Waiter::noop()) else {
			panic!("missing datagram")
		};
		assert!(datagram.payload.is_unique());
		let (object, _) = ietf::ObjectDatagram::decode_slice(&body, version).unwrap();
		assert_eq!(object.track_alias, u64::MAX);
		assert_eq!(object.group_id, u64::MAX);
		assert_eq!(object.body, ietf::DatagramBody::Payload(datagram.payload));
	}
}

/// Datagrams riding beside a stream track stop once the route moves to a source keeping the kinds
/// apart, where they are another track under the same keys.
#[kio::test]
async fn datagrams_beside_a_stream_track_stop_where_the_kinds_are_apart() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let (a, b) = crate::transport::memory::pair(Default::default());
		let broadcast = crate::broadcast::Info::new().produce();
		let track = broadcast.create_track("video", crate::track::Info::default()).unwrap();
		let mut datagrams = broadcast
			.create_datagrams("video", crate::datagram::Info::default())
			.unwrap();
		let mut serve = TrackServe::new(
			Transport::new(a),
			track.subscribe(serving_subscription(0)),
			RequestId(0),
			version,
			ServeRange::default(),
		)
		.with_datagrams(datagrams.consume(), false);
		let waiter = kio::Waiter::noop();
		for (key, apart) in [false, true, false].into_iter().enumerate() {
			let dg = crate::datagram::Datagram::new(crate::Timestamp::unscaled(key as u64), "x");
			if apart {
				datagrams.write(dg).unwrap();
			} else {
				datagrams.write_received(dg, Some(key as u64)).unwrap();
			}
			// Retraction leaves this subscription in flight on its last source.
			if key == 2 {
				broadcast.close();
			}
			serve.poll_datagrams(&waiter);
			assert_eq!(b.poll_recv_datagram(&waiter).is_ready(), !apart, "{version} key {key}");
		}
	}
}

fn occurrences(log: &Log, needle: &[u8]) -> usize {
	let writes = log.writes.lock().unwrap();
	writes.windows(needle.len()).filter(|window| *window == needle).count()
}

/// A publisher whose origin serves one broadcast ("room") with one track ("video").
struct Serve {
	publisher: Publisher,
	session: ScriptedSession,
	log: Log,
	track: track::Producer,
	_origin: origin::Producer,
	_broadcast: crate::origin::Route,
}

fn serve(version: Version) -> Serve {
	serve_track(version, crate::track::Info::timed())
}

/// The same, with the track described by `info`.
fn serve_track(version: Version, info: crate::track::Info) -> Serve {
	serve_session(version, info, ScriptedSession::per_stream(vec![Vec::new()]))
}

/// The same, over `session`.
fn serve_session(version: Version, info: crate::track::Info, session: ScriptedSession) -> Serve {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
	let track = broadcast.broadcast().received_track("video", info).unwrap();

	let log = session.log.clone();

	let publisher = Publisher::new(PublisherConfig::test(
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		version,
	));

	Serve {
		publisher,
		session,
		log,
		track,
		_origin: origin,
		_broadcast: broadcast,
	}
}

/// SUBSCRIBE_OK is written before any data stream opens, so the request stream is
/// the first to send anything.
fn request_stream(trail: &[(usize, Sent)]) -> usize {
	trail.first().expect("nothing was sent").0
}

/// What each data stream has sent so far.
fn data_streams(log: &Log) -> std::collections::BTreeMap<usize, Vec<Sent>> {
	let trail = log.trail();
	let mut data = std::collections::BTreeMap::<usize, Vec<Sent>>::new();
	if let Some((_, rest)) = trail.split_first() {
		let request = request_stream(&trail);
		for (stream, sent) in rest.iter().filter(|(stream, _)| *stream != request) {
			data.entry(*stream).or_default().push(sent.clone());
		}
	}
	data
}

/// Poll the subscription until `ready` holds, sleeping in between so the runtime can
/// resolve the subscription's demand. The subscription must still be running when
/// `ready` is reached.
///
/// Simulated time only advances once every task stalls. Sleeping stalls this one, so
/// the timeout can expire; a loop that only yields would keep the executor busy.
async fn serve_until<F: std::future::Future<Output = Result<(), Error>>>(
	mut serve: std::pin::Pin<&mut F>,
	what: &str,
	ready: impl Fn() -> bool,
) {
	kio::clock::timeout(std::time::Duration::from_secs(10), async {
		while !ready() {
			assert!(
				futures_util::poll!(serve.as_mut()).is_pending(),
				"the subscription ended before {what}"
			);
			kio::clock::sleep(std::time::Duration::from_millis(1)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{what} never happened"));
}

async fn settle() {
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
}

/// A distinctive request id, so `[FetchHeader::TYPE, REQUEST_ID]` is a usable needle.
const REQUEST_ID: u64 = 0x2B;

fn subscribe(filter: Filter, fill: Option<ietf::Fill>) -> ietf::Subscribe<'static> {
	ietf::Subscribe {
		new_group: None,
		request_id: RequestId(REQUEST_ID),
		track_namespace: crate::Path::from_static("room"),
		track_name: "video".into(),
		subscriber_priority: 128,
		group_order: GroupOrder::Descending,
		filter,
		fill,
		properties_wanted: true,
		forward: true,
		rendezvous: false,
		range_filters: false,
		authorization_token: None,
	}
}

const FETCH_ID: RequestId = RequestId(0x2C);

const INVALID_JOINING_REQUEST_ID: u64 = 0x32;

/// The registry's "does not exist" value.
const DOES_NOT_EXIST: u64 = 0x10;

/// Fill the track with finished groups 0..=`latest`, so the live edge is a group past 0
/// and a `{0, 0}` End Location would be below the subscriber's own Start.
fn publish_groups(h: &mut Serve, latest: u64) {
	for key in 0..=latest {
		let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}
}

/// Run a relative joining FETCH with an offset of 0, returning what the peer reads off
/// the fetch's own request stream.
///
/// Every stream shares one write log, so the caller passes the length it had before the
/// fetch ran; the subscription is parked at the live edge and writes nothing meanwhile.
async fn joining_fetch(h: &Serve, mark: usize) -> Result<Vec<u8>, Error> {
	let version = h.publisher.version;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	h.publisher
		.clone()
		.run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: FETCH_ID,
				subscriber_priority: 128,
				group_order: GroupOrder::Ascending,
				fetch_type: FetchType::RelativeJoining {
					subscriber_request_id: RequestId(REQUEST_ID),
					group_offset: 0,
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		)
		.await?;

	Ok(h.log.writes.lock().unwrap()[mark..].to_vec())
}

/// Drive a subscription until its snapshot is available, failing if it ends first.
async fn registered(h: &Serve, serving: impl std::future::Future<Output = Result<(), Error>>) {
	registered_as(h, RequestId(REQUEST_ID), serving).await
}

/// [`registered`], for the subscription with request id `id`.
async fn registered_as(h: &Serve, id: RequestId, serving: impl std::future::Future<Output = Result<(), Error>>) {
	let joined = h.publisher.joins.wait(|joins| {
		if matches!(joins.get(&id), Some(Some(_))) {
			Poll::Ready(())
		} else {
			Poll::Pending
		}
	});
	match futures_util::future::select(std::pin::pin!(joined), std::pin::pin!(serving)).await {
		futures_util::future::Either::Left(_) => {}
		futures_util::future::Either::Right((result, _)) => panic!("subscription ended before registering: {result:?}"),
	}
}

/// A REQUEST_UPDATE with Request ID `id` carrying only `filter`, framed for the stream of
/// the [`subscribe`] it updates.
fn filter_update(version: Version, id: u64, filter: Filter) -> Vec<u8> {
	let mut body = Vec::new();
	ietf::SubscribeUpdate {
		new_group: None,
		request_id: RequestId(id),
		subscriber_priority: None,
		forward: None,
		filter: Some(filter),
		authorization_token: None,
		fill: None,
	}
	.encode_msg(&mut Encoder::new(&mut body, version.into()), version)
	.unwrap();
	ietf::message::framed(ietf::SubscribeUpdate::ID, &body, version)
}

/// A newest group stalled between its header and its first object holds back only a join that
/// starts from it: a fixed range below it is served from what is held.
#[kio::test]
async fn a_stalled_newest_group_holds_no_fixed_range_back() {
	for fixed in [true, false] {
		let mut h = serve(Version::Draft22);
		publish_groups(&mut h, 2);
		h.track.report_largest(track::Position { group: 3, frame: 0 }, false);
		let mut group = h.track.create_empty(group::Info { start: 3 }).unwrap();

		let filter = match fixed {
			true => Filter::Absolute {
				start: Location { group: 1, object: 0 },
				end: Some(EndLocation { group: 3, object: None }),
			},
			false => Filter::NextObject,
		};
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), h.publisher.version)
			.await
			.unwrap();
		let publisher = h.publisher.clone();
		let mut serve = std::pin::pin!(publisher.run_subscribe_stream(stream, subscribe(filter, None)));
		if fixed {
			serve_until(serve.as_mut(), "the held groups", || occurrences(&h.log, b"frame") == 2).await;
			continue;
		}
		for _ in 0..100 {
			assert!(futures_util::poll!(serve.as_mut()).is_pending());
			settle().await;
		}
		assert!(h.log.writes.lock().unwrap().is_empty(), "answered without its edge");
		group
			.write_frame(Frame::new(group.key_time(), b"first".as_slice()))
			.unwrap();
		serve_until(serve.as_mut(), "SUBSCRIBE_OK", || {
			!h.log.writes.lock().unwrap().is_empty()
		})
		.await;
	}
}

/// A draft-18 subscription that joined partway through a group leaves that group's head to
/// its joining FETCH even once an update widens its range below the join: the subscriber
/// already reads the head there, and a second copy of it would cost it the whole group.
#[kio::test]
async fn a_widening_update_leaves_the_joined_head_to_the_joining_fetch() {
	let version = Version::Draft18;
	let h = serve(version);
	let mut group = h.track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
		.unwrap();
	let mut request = ScriptedSession::new(Vec::new());
	request.log = h.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(request.clone()), version)
		.await
		.unwrap();
	// Waiting before the subscription starts, so it lands before the joined group goes out.
	request.push(&filter_update(version, 4, Filter::Unfiltered));
	let mut serve = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	let sent = |payload: &[u8]| {
		data_streams(&h.log)
			.values()
			.flatten()
			.filter(|sent| **sent == Sent::Write(payload.to_vec()))
			.count()
	};
	serve_until(serve.as_mut(), "the update's answer", || {
		let writes = h.log.writes.lock().unwrap();
		let mut buf = Decoder::new(&writes, version.into());
		while !buf.is_empty() {
			let id = buf.varint().unwrap();
			if id == ietf::RequestOk::ID {
				return true;
			}
			assert_eq!(id, ietf::SubscribeOk::ID);
			ietf::SubscribeOk::decode(&mut buf, version).unwrap();
		}
		false
	})
	.await;
	group
		.write_frame(Frame::new(group.key_time(), b"tail".as_slice()))
		.unwrap();
	group.finish().unwrap();
	serve_until(serve.as_mut(), "the tail", || sent(b"tail") == 1).await;
	assert_eq!(sent(b"head"), 0, "the joining FETCH carries the head");
}

#[kio::test]
async fn a_joining_fetch_waits_for_a_reordered_subscription() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_groups(&mut h, 5);
	settle().await;
	let mut fetching = Box::pin(joining_fetch(&h, 0));
	assert!(
		futures_util::poll!(fetching.as_mut()).is_pending(),
		"allow SUBSCRIBE to arrive on its stream"
	);
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut data = Vec::new();
	subscribe(Filter::NextObject, None)
		.encode_msg(&mut Encoder::new(&mut data, version.into()), version)
		.unwrap();
	let mut serving = kio::wait(
		h.publisher
			.handle_stream(ietf::Subscribe::ID, ietf::Body(bytes::Bytes::from(data)), stream)
			.unwrap(),
	);
	match futures_util::future::select(&mut fetching, &mut serving).await {
		futures_util::future::Either::Left((response, _)) => {
			response.unwrap();
		}
		futures_util::future::Either::Right(_) => panic!("subscription ended before FETCH"),
	}
	assert_eq!(occurrences(&h.log, b"frame"), 1);
	assert!(h.log.resets().is_empty());
}

/// The group never held the promised prefix, so the fetch itself fails and the
/// refusal carries that error: refused before FETCH_OK, and never reset.
#[kio::test]
async fn a_joining_fetch_refuses_a_missing_prefix_before_fetch_ok() {
	let version = Version::Draft18;
	let h = serve(version);
	let mut group = h.track.create_empty(group::Info { start: 5 }).unwrap();
	group.start_at(1).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
		.unwrap();
	group.finish().unwrap();
	settle().await;
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = Box::pin(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None)),
	);
	registered(&h, serving.as_mut()).await;
	let mark = h.log.writes.lock().unwrap().len();
	let mut response = bytes::Bytes::from(joining_fetch(&h, mark).await.expect("refuse before opening data"));
	assert_eq!(
		crate::coding::decode_varint(&mut response, version).unwrap(),
		ietf::RequestError::ID
	);
	assert_eq!(
		crate::coding::decode_buf(&mut response, version, |r, v| Ok(
			ietf::RequestError::decode(r, v)?.error_code
		))
		.unwrap(),
		DOES_NOT_EXIST
	);
	assert!(response.is_empty());
	assert!(h.log.resets().is_empty());
}

/// A joining FETCH reaching back before the subscription's group is refused.
#[kio::test]
async fn a_joining_fetch_spanning_several_groups_is_refused() {
	let version = Version::Draft18;
	let mut h = serve(version);
	publish_pairs(&mut h, 4, None);
	let mut group = h.track.create_empty(group::Info { start: 4 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"4-0".as_slice()))
		.unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	let mut serving = std::pin::pin!(
		h.publisher
			.clone()
			.run_subscribe_stream(stream, subscribe(Filter::NextObject, None))
	);
	registered(&h, serving.as_mut()).await;

	for (fetch_type, _first) in [
		(
			FetchType::RelativeJoining {
				subscriber_request_id: RequestId(REQUEST_ID),
				group_offset: 2,
			},
			2,
		),
		(
			FetchType::AbsoluteJoining {
				subscriber_request_id: RequestId(REQUEST_ID),
				group_id: 1,
			},
			1,
		),
	] {
		let mark = h.log.writes.lock().unwrap().len();
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		h.publisher
			.clone()
			.run_fetch_stream(
				stream,
				ietf::Fetch {
					authorization_token: None,
					request_id: FETCH_ID,
					subscriber_priority: 128,
					group_order: GroupOrder::Ascending,
					fetch_type,
					range_filters: false,
					fill_timeout: false,
					properties_wanted: true,
				},
			)
			.await
			.unwrap();
		let buf = bytes::Bytes::from(h.log.writes.lock().unwrap()[mark..].to_vec());

		assert_eq!(fetch_refusal(buf, version), 0x3, "{version}");
	}
}

/// Groups `0..count`, each holding `g-0` and `g-1`, skipping `hole`.
fn publish_pairs(h: &mut Serve, count: u64, hole: Option<u64>) {
	for key in (0..count).filter(|key| Some(*key) != hole) {
		let mut group = h.track.create_empty(group::Info { start: key }).unwrap();
		for object in 0..2 {
			group
				.write_frame(Frame::new(group.key_time(), format!("{key}-{object}").into_bytes()))
				.unwrap();
		}
		group.finish().unwrap();
	}
}

/// Read a REQUEST_ERROR off a refused FETCH, as its code.
fn fetch_refusal(wire: bytes::Bytes, version: Version) -> u64 {
	let mut buf = Decoder::new(&wire, version.into());
	assert_eq!(buf.varint().unwrap(), ietf::RequestError::ID);
	let code = ietf::RequestError::decode(&mut buf, version).unwrap().error_code;
	assert!(buf.is_empty(), "{version}: a refusal opens no fetch stream");
	code
}

/// Like [`serve`], but with an app auth acceptor wired in and the subscribe stream's
/// reader scripted with `first_script` (a REQUEST_UPDATE, for the renewal tests).
fn serve_with_auth(version: Version, auth: crate::auth::Link, first_script: Vec<u8>) -> Serve {
	serve_on(version, auth, ScriptedSession::per_stream(vec![first_script]))
}

/// [`serve_with_auth`] over a given session, such as one that finishes the stream after
/// its script.
fn serve_on(version: Version, auth: crate::auth::Link, session: ScriptedSession) -> Serve {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();

	let log = session.log.clone();

	let publisher = Publisher::new(PublisherConfig {
		auth,
		..PublisherConfig::test(
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			version,
		)
	});

	Serve {
		publisher,
		session,
		log,
		track,
		_origin: origin,
		_broadcast: broadcast,
	}
}

/// An out-of-band request token, the only kind a session verifies.
/// A request token whose Token Type takes two varint bytes.
fn request_token() -> crate::ietf::token::RequestToken {
	crate::ietf::token::RequestToken(crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: vec![0x00, 0xff],
	})
}

/// A live SUBSCRIBE for `room/video` presenting a request token, with one published
/// group so the subscription parks at the live edge rather than ending.
fn token_subscribe() -> ietf::Subscribe<'static> {
	let mut msg = subscribe(Filter::NextObject, None);
	msg.request_id = RequestId(REQUEST_ID);
	msg.authorization_token = Some(request_token());
	msg
}

/// What the peer granted us bounds what we send, so a request token never admits a
/// SUBSCRIBE outside it, and the application is not even asked.
#[kio::test]
async fn a_request_token_cannot_exceed_the_peers_grant() {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(true);
	let mut requests = auth.handle().requests();
	let _cred = auth.present(bytes::Bytes::from_static(b"cred"), true).unwrap();
	auth.grant(0, {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefix::try_from("other").unwrap().into();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	});
	auth.handle().authorize(&crate::auth::Grant::default());
	let h = serve_with_auth(VERSION, auth, Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), VERSION)
		.await
		.unwrap();
	let res = h
		.publisher
		.clone()
		.run_subscribe_stream(stream, token_subscribe())
		.await;
	assert!(res.is_ok(), "refused, not failed: {res:?}");
	assert!(
		requests.poll_next(&kio::Waiter::noop()).is_pending(),
		"the token must not reach the application"
	);
}

#[kio::test]
async fn a_joining_fetch_without_its_subscription_is_refused() {
	let h = serve(Version::Draft18);
	let bytes = joining_fetch(&h, 0).await.unwrap();
	assert_eq!(
		fetch_refusal(bytes.into(), Version::Draft18),
		INVALID_JOINING_REQUEST_ID
	);
}

#[kio::test]
async fn a_subscribe_token_needs_a_subscribe_grant() {
	let version = Version::Draft18;
	let mut read = crate::auth::Grant::default();
	read.subscribe = crate::Prefixes::all();
	let mut write = crate::auth::Grant::default();
	write.publish = crate::Prefixes::all();
	for (grant, admitted) in [(write, false), (read, true)] {
		let auth = crate::auth::Link::new(false);
		let mut requests = auth.handle().requests();
		auth.handle().authorize(&crate::auth::Grant::default());
		let h = serve_with_auth(version, auth, Vec::new());
		let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
			.await
			.unwrap();
		let mut serving = std::pin::pin!(h.publisher.clone().run_subscribe_stream(stream, token_subscribe()));
		let request = match futures_util::future::select(std::pin::pin!(requests.next()), serving.as_mut()).await {
			futures_util::future::Either::Left((request, _)) => request.unwrap(),
			futures_util::future::Either::Right((res, _)) => panic!("ended unverified: {res:?}"),
		};
		let issued = request.accept(grant);
		if admitted {
			registered(&h, serving.as_mut()).await;
			assert!(futures_util::poll!(serving.as_mut()).is_pending());
			issued.revoke(crate::SessionError::Unauthorized, "revoked");
		}
		// A refusal is a completed request. Revocation ends a running stream.
		let result = serving.await;
		assert_eq!(result.is_err(), admitted, "admitted={admitted}: {result:?}");
		let written = h.log.writes.lock().unwrap();
		let mut buf = Decoder::new(&written, version.into());
		let id = buf.varint().unwrap();
		assert_eq!(
			id,
			if admitted {
				ietf::SubscribeOk::ID
			} else {
				ietf::RequestError::ID
			}
		);
	}
}

/// Refuse both metadata and standalone reads before reaching a claimed origin.
/// Check the wire reply so a missing route or a local refusal cannot pass the test.
#[kio::test]
async fn fetch_and_track_status_outside_the_grant_are_refused() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let origin = origin::Config::default().produce();
		let claim = origin.forward("live", origin::RouteInfo::new()).unwrap();
		let namespace = crate::Path::from_static("live/cam");
		let track = "video".into();
		let start = Location::default();
		let fetch_type = match version {
			Version::Draft18 => FetchType::Standalone {
				namespace: namespace.clone(),
				track,
				start,
				end: start,
			},
			_ => FetchType::Filtered {
				namespace: namespace.clone(),
				track,
				filter: Filter::Absolute {
					start,
					end: Some(EndLocation { group: 0, object: None }),
				},
			},
		};
		let fetch = ietf::Fetch {
			request_id: RequestId(0),
			authorization_token: None,
			subscriber_priority: 128,
			group_order: ietf::GroupOrder::Ascending,
			fetch_type,
			range_filters: false,
			fill_timeout: false,
			properties_wanted: true,
		};
		let status = ietf::TrackStatus {
			request_id: RequestId(2),
			authorization_token: None,
			track_namespace: namespace,
			track_name: "video".into(),
			properties_wanted: true,
		};
		let session = ScriptedSession::per_stream(vec![Vec::new(), Vec::new()]);
		let transport = Transport::new(session.clone());
		let mut config = PublisherConfig::test(transport.clone(), origin.consume(), version);
		config.auth = crate::auth::Link::new(false);
		config.auth.handle().authorize(&crate::auth::Grant::default());
		let publisher = Publisher::new(config);
		for (id, kind) in [
			(ietf::Fetch::ID, request::Kind::Fetch),
			(ietf::TrackStatus::ID, request::Kind::TrackStatus),
		] {
			let mut body = Vec::new();
			let mut w = Encoder::new(&mut body, version.into());
			if id == ietf::Fetch::ID {
				fetch.encode_msg(&mut w, version).unwrap();
			} else {
				status.encode_msg(&mut w, version).unwrap();
			}
			let stream = Stream::open(&transport, version).await.unwrap();
			let mark = session.log.writes.lock().unwrap().len();
			let task = publisher.handle_stream(id, ietf::Body(body.into()), stream).unwrap();
			kio::clock::timeout(Duration::from_secs(1), kio::wait(task))
				.await
				.expect("waited on a denied request");
			assert!(futures_util::FutureExt::now_or_never(claim.requested()).is_none());
			let wire = session.log.writes.lock().unwrap();
			let mut r = Decoder::new(&wire[mark..], version.into());
			assert_eq!(r.varint().unwrap(), ietf::RequestError::ID);
			let reply = ietf::RequestError::decode(&mut r, version).unwrap();
			assert_eq!(
				reply.error_code,
				request::to_code(&Error::Stream(StreamError::Unauthorized), kind, version),
				"{version}"
			);
			assert!(r.is_empty());
		}
		assert!(session.log.closes().is_empty());
	}
}
