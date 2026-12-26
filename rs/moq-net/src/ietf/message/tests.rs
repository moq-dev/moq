use super::*;
use crate::stats::Message as Class;

fn frame(version: Version, body: &[u8]) -> Vec<u8> {
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	let prefix = prefix_length(&mut w, version);
	w.slice(body);
	fill_length(&mut w, prefix).unwrap();
	buf
}

/// Draft-23 (section 9) carries the Message Length as a varint; earlier drafts keep 16 bits.
#[test]
fn length_is_a_varint_from_draft23() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22] {
		assert_eq!(frame(version, &[0xAA; 3]), [0x00, 0x03, 0xAA, 0xAA, 0xAA], "{version}");
	}
	assert_eq!(frame(Version::Draft23, &[0xAA; 3]), [0x03, 0xAA, 0xAA, 0xAA]);

	// A length past one varint byte moves the body up and still reads back whole.
	let body = vec![0x55; 300];
	for version in [Version::Draft22, Version::Draft23] {
		let wire = frame(version, &body);
		let mut r = Decoder::new(&wire, version.into());
		assert_eq!(Body::decode(&mut r, version).unwrap().0, body, "{version}");
		assert!(r.is_empty(), "{version}");
	}
}

/// We advertise no MAX_CONTROL_MESSAGE_SIZE, so the default 65535 bounds both directions
/// (draft-23 section 9.1.8): a longer body is not sent, and a longer length is refused
/// before its body is buffered.
#[test]
fn draft23_length_is_bounded() {
	let version = Version::Draft23;
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	let prefix = prefix_length(&mut w, version);
	w.slice(&vec![0; MAX_CONTROL_MESSAGE_SIZE + 1]);
	assert!(matches!(fill_length(&mut w, prefix), Err(EncodeError::TooLarge)));

	let mut wire = Vec::new();
	Encoder::new(&mut wire, version.into())
		.varint(MAX_CONTROL_MESSAGE_SIZE as u64 + 1)
		.unwrap();
	let mut r = Decoder::new(&wire, version.into());
	assert!(matches!(
		decode_length(&mut r, version),
		Err(DecodeError::MessageTooLarge { .. })
	));
}

#[test]
fn shared_replies_identify_no_request_class() {
	assert_eq!(control(super::super::NamespaceDone::ID), Class::Announce);
	for id in [super::super::RequestOk::ID, super::super::SubscribeUpdate::ID] {
		assert_eq!(control(id), Class::Other);
	}
}

// Every published draft must preserve an actual SUBSCRIBE message through its wire codec.
// The same property is checked for each draft so a version-specific field change cannot
// silently make one peer consume bytes belonging to the next message.
proptest::proptest! {
	#[test]
	fn control_messages_round_trip_across_published_drafts(
		request_id in 1u64..1_000_000,
		priority in proptest::prelude::any::<u8>(),
		filter_case in 0u8..4,
		forward in proptest::prelude::any::<bool>(),
		with_fill in proptest::prelude::any::<bool>(),
		new_group in proptest::option::of(0u64..100_000),
		with_token in proptest::prelude::any::<bool>(),
		token_byte in proptest::prelude::any::<u8>()
	) {
		use crate::ietf::{EndLocation, Fill, Filter, GroupOrder, Location, RequestId, Subscribe};
		let filter = match filter_case {
			0 => Filter::Unfiltered,
			1 => Filter::NextObject,
			2 => Filter::Relative(0),
			3 => Filter::Absolute {
				start: Location { group: 1, object: 2 },
				end: Some(EndLocation { group: 3, object: None }),
			},
			_ => unreachable!(),
		};
		let authorization_token = with_token.then(|| crate::ietf::token::RequestToken(crate::setup::Token {
			kind: 7,
			value: vec![token_byte; 2],
		}));
		let fill = with_fill.then_some(Fill {
			group_order: Some(GroupOrder::Ascending),
			filter: Some(filter),
			range_filters: false,
		});
		let message = Subscribe {
			request_id: RequestId(request_id),
			track_namespace: crate::Path::from_static("room"),
			track_name: std::borrow::Cow::Borrowed("video"),
			subscriber_priority: priority,
			group_order: GroupOrder::Ascending,
			filter,
			fill,
			properties_wanted: false,
			forward,
			rendezvous: false,
			range_filters: false,
			authorization_token,
			new_group,
		};
		for version in [
			Version::Draft18,
			Version::Draft20,
			Version::Draft22,
			Version::Draft23,
		] {
			// Every decoder must stop exactly at the next frame.
			macro_rules! round_trip {
				($value:expr, $ty:ident $(, $own:ident)?) => {{
					let mut wire = Vec::new();
					($value).encode(&mut Encoder::new(&mut wire, version.into()), version)?;
					wire.push(0xA5);
					let mut decoder = Decoder::new(&wire, version.into());
					let result = $ty::decode(&mut decoder, version)?$(.$own())?;
					proptest::prop_assert_eq!(decoder.rest(), &[0xA5]);
					result
				}};
			}
			let decoded = round_trip!(&message, Subscribe, into_owned);
			proptest::prop_assert_eq!(decoded.request_id, message.request_id);
			proptest::prop_assert_eq!(decoded.track_namespace, message.track_namespace.clone());
			proptest::prop_assert_eq!(decoded.track_name.as_ref(), message.track_name.as_ref());
			proptest::prop_assert_eq!(decoded.subscriber_priority, message.subscriber_priority);
			proptest::prop_assert_eq!(decoded.group_order, message.group_order);
			proptest::prop_assert_eq!(decoded.filter, message.filter);
			proptest::prop_assert_eq!(decoded.forward, message.forward);
			proptest::prop_assert_eq!(decoded.authorization_token, message.authorization_token.clone());
			proptest::prop_assert_eq!(decoded.new_group, message.new_group);
			let expected_fill = if matches!(version, Version::Draft18) { None } else { message.fill };
			proptest::prop_assert_eq!(decoded.fill, expected_fill);
			proptest::prop_assert_eq!(decoded.properties_wanted, version == Version::Draft18);

			use crate::ietf::{SubscribeUpdate, FetchType, Fetch, SubscribeOk, Properties};
			let update = SubscribeUpdate {
				request_id: message.request_id, subscriber_priority: Some(priority), forward: Some(forward),
				filter: (filter != Filter::Unfiltered).then_some(filter), fill, new_group,
				authorization_token: message.authorization_token.clone(),
			};
			let changed = round_trip!(update, SubscribeUpdate);
			proptest::prop_assert_eq!(changed.request_id, update.request_id);
			proptest::prop_assert_eq!(changed.subscriber_priority, update.subscriber_priority);
			proptest::prop_assert_eq!(changed.forward, update.forward);
			proptest::prop_assert_eq!(changed.filter, update.filter);
			proptest::prop_assert_eq!(changed.fill, expected_fill);
			proptest::prop_assert_eq!(changed.new_group, new_group);
			proptest::prop_assert_eq!(changed.authorization_token, update.authorization_token);

			let namespace = message.track_namespace.clone();
			let track = message.track_name.clone();
			let largest = Location { group: request_id, object: u64::from(priority) };
			let fetch_type = match version {
				Version::Draft18 => FetchType::Standalone {namespace, track, start: Location::default(), end: largest},
				_ => FetchType::Filtered {namespace, track, filter},
			};
			let fetch = Fetch {
				request_id: message.request_id, subscriber_priority: priority, group_order: message.group_order,
				authorization_token: message.authorization_token.clone(), fetch_type, range_filters: false,
				fill_timeout: false, properties_wanted: version == Version::Draft18,
			};
			proptest::prop_assert_eq!(round_trip!(fetch, Fetch, into_owned), fetch);

			let ok = SubscribeOk {
				track_alias: request_id, largest: Some(largest), properties: Properties::default(),
			};
			let reply = round_trip!(ok, SubscribeOk);
			proptest::prop_assert_eq!(reply.track_alias, ok.track_alias);
			proptest::prop_assert_eq!(reply.largest, ok.largest);
			proptest::prop_assert_eq!(reply.properties, ok.properties);
		}
	}
}

// These helpers are test-only compatibility seams shared by the retained integration fixtures.
// Keep one focused smoke test here so the async test build remains warning-free after the
// larger duplicate suites are consolidated.
#[cfg(feature = "async")]
#[test]
fn retained_ietf_helpers_cover_compatibility_fixtures() {
	let mut bytes = &[42u8][..];
	assert_eq!(crate::coding::decode_varint(&mut bytes, Version::Draft22).unwrap(), 42);

	let gate = kio::Producer::new(false);
	let session = crate::lite::test_transport::ScriptedSession::per_stream(Vec::new())
		.with_uni_send_window(1)
		.with_open_uni_gate(gate.consume())
		.with_unacked_uni_fins(1)
		.with_read_wakes();
	let _ = crate::lite::test_transport::ScriptedSession::gated_open(Vec::new(), kio::Producer::new(false).consume());
	let _ = crate::lite::test_transport::DeadStreamSession::unis(1);
	let _ = session;
	let log = crate::lite::test_transport::Log::default();
	if let Some(before) = log.before_close() {
		let _ = (before.trail, before.stops);
	}
}

#[cfg(feature = "async")]
#[kio::test]
async fn retained_ietf_helpers_keep_grant_and_fill_accessors_live() {
	let runtime = crate::clock::sim();
	let handle = crate::auth::Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(
		crate::setup::Token {
			kind: 0,
			value: b"compat".to_vec(),
		},
		None,
	);
	let issued = requests
		.next()
		.await
		.expect("request")
		.accept(crate::auth::Grant::all());
	let answer = verdict.grant().await.expect("grant");
	let grant = crate::auth::RequestGrant::new(
		&runtime,
		verdict,
		Ok(answer),
		crate::Path::from_static("room"),
		crate::auth::RequestKind::Publish,
		None,
	)
	.unwrap();
	assert!(grant.hold().is_none());
	drop(issued);

	let track = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"compat",
		crate::track::Info::default().with_timescale(None),
	);
	assert_eq!(track.publisher_priority(), track.info().priority);
	let dynamic = track.requests();
	let consumer = track.consume();
	let mut fetch = Box::pin(consumer.fetch_group(4, None));
	assert!(futures_util::poll!(fetch.as_mut()).is_pending());
	let request = kio::wait(|waiter| dynamic.poll_requested_fill(waiter))
		.await
		.expect("fill request")
		.expect("live track");
	let _joined = request.joined();
}
