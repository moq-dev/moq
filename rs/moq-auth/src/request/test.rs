use super::*;

fn request() -> Request {
	let mut request = Request::new("relay-1", Transport::Quic, "/demo/room");
	request.id = "00ff".into();
	request.remote = Some("203.0.113.9:4433".parse().unwrap());
	request.local = Some("[::1]:443".parse().unwrap());
	request.server_name = Some("relay.example".into());
	request.host = Some("relay.example".into());
	request.alpn = Some("moq-lite-05".into());
	request.query = Some("jwt=abc".into());
	request.role = Some(Role::Publisher);
	request.tls = Some(Peer {
		name: "edge0".into(),
		fingerprint: "ab".repeat(32),
		chain: vec!["ab".repeat(32), "cd".repeat(32)],
		expires: Some(Wall::UNIX_EPOCH + Duration::from_secs(4_102_444_800)),
		issuer: "CN=cluster".into(),
		serial: Some("abc123".into()),
	});
	request
}

#[test]
fn webtransport_and_future_transports_deserialize() {
	for (incoming, expected) in [("webtransport", "webtransport"), ("carrier-pigeon", "unknown")] {
		let mut json = serde_json::to_value(request()).unwrap();
		json["transport"] = incoming.into();
		let decoded: Request = serde_json::from_value(json).expect("transport contract accepts future names");
		assert_eq!(decoded.transport.as_str(), expected);
		assert_eq!(serde_json::to_value(decoded).unwrap()["transport"], expected);
	}
}

#[test]
fn malformed_transports_are_refused() {
	for transport in [
		serde_json::Value::Null,
		serde_json::json!(1),
		serde_json::json!({}),
		serde_json::json!([]),
	] {
		let mut json = serde_json::to_value(request()).unwrap();
		json["transport"] = transport;
		assert!(serde_json::from_value::<Request>(json).is_err());
	}
	let mut json = serde_json::to_value(request()).unwrap();
	json.as_object_mut().unwrap().retain(|k, _| k != "transport");
	assert!(serde_json::from_value::<Request>(json).is_err());
}

#[test]
fn legacy_peer_omits_serial() {
	let json = serde_json::json!({"name": "edge0", "fingerprint": "ab".repeat(32), "issuer": "CN=cluster"});
	let peer: Peer = serde_json::from_value(json.clone()).unwrap();
	assert_eq!(peer.serial, None);
	assert_eq!(serde_json::to_value(peer).unwrap(), json);
}

#[test]
fn connect_round_trips_flat() {
	let request = request();
	let json = serde_json::to_value(&request).unwrap();
	assert_eq!(json["event"], "connect");
	assert_eq!(json["transport"], "quic");
	assert_eq!(json["role"], "publisher");
	assert_eq!(json["remote"], "203.0.113.9:4433");
	assert_eq!(json["tls"]["serial"], "abc123");
	assert_eq!(json["tls"]["expires"], 4_102_444_800_i64);
	assert_eq!(json["tls"]["chain"][1], "cd".repeat(32));
	assert!(json.get("reason").is_none());
	assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
}

#[test]
fn end_carries_its_facts_beside_the_rest() {
	let mut request = request();
	request.event = Event::End {
		auth: None,
		reason: Reason::Session("disconnected".into()),
		duration: Duration::from_millis(1500),
		bytes: Bytes { sent: 10, received: 20 },
		detail: None,
	};
	let json = serde_json::to_value(&request).unwrap();
	assert_eq!(json["event"], "end");
	assert_eq!(json["reason"], "disconnected");
	assert_eq!(json["duration"], 1.5);
	assert_eq!(json["bytes"]["sent"], 10);
	assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
}

/// An attachment's identity sits beside the rest on the wire, on its attach,
/// revalidations, and end, and never on the connection's own events.
#[test]
fn an_attachment_names_itself_on_every_event() {
	let attachment = || Some("attachment".to_string());
	let reason = Reason::Dropped;
	let (duration, bytes) = (Duration::ZERO, Bytes::default());
	for (event, auth) in [
		(Event::Connect, None),
		(
			Event::Attach {
				auth: "attachment".into(),
			},
			attachment(),
		),
		(Event::Revalidate { auth: attachment() }, attachment()),
		(Event::Revalidate { auth: None }, None),
		(
			Event::End {
				auth: attachment(),
				reason: reason.clone(),
				duration,
				bytes,
				detail: None,
			},
			attachment(),
		),
		(
			Event::End {
				auth: None,
				reason: reason.clone(),
				duration,
				bytes,
				detail: None,
			},
			None,
		),
	] {
		let mut request = request();
		request.event = event;
		assert_eq!(request.event.auth(), auth.as_deref());
		let json = serde_json::to_value(&request).unwrap();
		assert_eq!(json.get("auth").and_then(|auth| auth.as_str()), auth.as_deref());
		assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
		assert!(format!("{request:?}").contains("attachment") == auth.is_some());
	}
	// An attach without its identity is malformed.
	let mut json = serde_json::to_value(request()).unwrap();
	json["event"] = "attach".into();
	assert!(serde_json::from_value::<Request>(json).is_err());
}

/// The exact bytes `js/auth/src/interop.test.ts` parses, so both languages read
/// one wire shape.
#[test]
fn end_serializes_to_the_cross_language_vector() {
	let mut request = Request::new("relay-1", Transport::WebSocket, "/demo/room");
	request.id = "00ff".into();
	request.remote = Some("203.0.113.9:4433".parse().unwrap());
	request.query = Some("jwt=abc".into());
	request.implementation = Some("moq-net-js/0.4.2".into());
	request.relay = Some("moq-relay/0.22.0".into());
	request.event = Event::End {
		auth: None,
		reason: Reason::Expired,
		duration: Duration::from_millis(1500),
		bytes: Bytes { sent: 10, received: 20 },
		detail: None,
	};
	assert_eq!(
		serde_json::to_string(&request).unwrap(),
		r#"{"id":"00ff","event":"end","reason":"expired","duration":1.5,"bytes":{"sent":10,"received":20},"node":"relay-1","relay":"moq-relay/0.22.0","transport":"websocket","remote":"203.0.113.9:4433","path":"/demo/room","query":"jwt=abc","implementation":"moq-net-js/0.4.2"}"#
	);

	request.event = Event::End {
		auth: None,
		reason: Reason::Invalid,
		duration: Duration::from_millis(1500),
		bytes: Bytes { sent: 10, received: 20 },
		detail: None,
	};
	assert_eq!(
		serde_json::to_string(&request).unwrap(),
		r#"{"id":"00ff","event":"end","reason":"invalid","duration":1.5,"bytes":{"sent":10,"received":20},"node":"relay-1","relay":"moq-relay/0.22.0","transport":"websocket","remote":"203.0.113.9:4433","path":"/demo/room","query":"jwt=abc","implementation":"moq-net-js/0.4.2"}"#
	);
}

/// The exact bytes `js/auth/src/contract.test.ts` parses: the value is base64url, so
/// bytes that are not text survive the JSON unchanged.
#[test]
fn a_setup_token_serializes_as_base64url() {
	let mut request = Request::new("relay-1", Transport::Quic, "/demo/room");
	request.id = "00ff".into();
	request.token = Some(Token {
		kind: Token::CAT,
		value: vec![0x00, 0xfb, 0xff],
	});
	let json = serde_json::to_string(&request).unwrap();
	assert_eq!(
		json,
		r#"{"id":"00ff","event":"connect","node":"relay-1","transport":"quic","path":"/demo/room","token":{"kind":1,"value":"APv_"}}"#
	);
	assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);

	// `js/auth` refuses the same malformed values.
	for value in ["A", "AB", "APv_A", "AP+/"] {
		let json = format!(r#"{{"kind":0,"value":"{value}"}}"#);
		assert!(serde_json::from_str::<Token>(&json).is_err(), "{value}");
	}
	for value in ["", "AA", "AAA", "AAAA", "AQ", "AAE"] {
		let json = format!(r#"{{"kind":0,"value":"{value}"}}"#);
		assert!(serde_json::from_str::<Token>(&json).is_ok(), "{value}");
	}
}

#[test]
fn gateway_transports_round_trip_on_the_wire() {
	for (transport, text) in [
		(Transport::Rtmp, "rtmp"),
		(Transport::Srt, "srt"),
		(Transport::WebRtc, "webrtc"),
	] {
		let request = Request::new("relay-1", transport, "/room");
		let json = serde_json::to_value(&request).unwrap();
		assert_eq!(json["transport"], text);
		assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
	}
}

#[test]
fn stream_link_transports_keep_their_own_names() {
	for (transport, text) in [(Transport::Tcp, "tcp"), (Transport::Tls, "tls")] {
		let request = Request::new("relay-1", transport, "/room");
		let json = serde_json::to_value(&request).unwrap();
		assert_eq!(json["transport"], text);
		assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
	}
}

/// The exact bytes `js/auth/src/contract.test.ts` parses: an embedder's session names
/// its transport generically and carries the identity that transport verified.
#[test]
fn an_embedded_session_carries_its_verified_identity() {
	let mut request = Request::new("relay-1", Transport::Embedded, "/room");
	request.id = "00ff".into();
	request.identity = Some("ed25519:9c41".into());
	let json = serde_json::to_string(&request).unwrap();
	assert_eq!(
		json,
		r#"{"id":"00ff","event":"connect","node":"relay-1","transport":"embedded","path":"/room","identity":"ed25519:9c41"}"#
	);
	assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);
	assert!(format!("{request:?}").contains("ed25519:9c41"));

	// A relay that predates the field sends none.
	let mut json = serde_json::to_value(&request).unwrap();
	json.as_object_mut().unwrap().retain(|k, _| k != "identity");
	assert_eq!(serde_json::from_value::<Request>(json).unwrap().identity, None);
}

/// The exact bytes `js/auth/src/contract.test.ts` parses: a session a re-check forbade
/// ends with the refusal's detail beside its reason.
#[test]
fn a_forbidden_end_carries_the_refusal_detail() {
	let mut request = Request::new("relay-1", Transport::Quic, "/room");
	request.id = "00ff".into();
	request.event = Event::End {
		auth: None,
		reason: crate::lease::Reason::Forbidden,
		duration: std::time::Duration::from_millis(1500),
		bytes: Bytes { sent: 1, received: 2 },
		detail: Some(crate::refusal::Detail::new("plan-limit").unwrap()),
	};

	let json = serde_json::to_string(&request).unwrap();
	assert_eq!(
		json,
		r#"{"id":"00ff","event":"end","reason":"forbidden","duration":1.5,"bytes":{"sent":1,"received":2},"detail":"plan-limit","node":"relay-1","transport":"quic","path":"/room"}"#
	);
	assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);

	// A relay that predates the field sends none.
	let mut json = serde_json::to_value(&request).unwrap();
	json.as_object_mut().unwrap().retain(|k, _| k != "detail");
	assert!(matches!(
		serde_json::from_value::<Request>(json).unwrap().event,
		Event::End { detail: None, .. }
	));
}

#[test]
fn a_unix_session_has_no_addresses() {
	let request = Request::new("relay-1", Transport::Unix, "");
	let json = serde_json::to_value(&request).unwrap();
	assert!(json.get("remote").is_none());
	assert_eq!(json["transport"], "unix");
	assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
}

#[test]
fn new_mints_a_128_bit_hex_id() {
	let a = Request::new("relay-1", Transport::Quic, "/");
	let b = Request::new("relay-1", Transport::Quic, "/");
	assert_eq!(a.id.len(), 32);
	assert!(a.id.chars().all(|c| c.is_ascii_hexdigit()), "{}", a.id);
	assert_ne!(a.id, b.id);
}

/// The exact bytes `js/auth/src/contract.test.ts` parses, on each event that carries it.
#[test]
fn publishing_serializes_to_the_cross_language_vector() {
	let mut request = Request::new("relay-1", Transport::Quic, "/demo/room");
	request.id = "00ff".into();
	let absent = r#"{"id":"00ff","event":"connect","node":"relay-1","transport":"quic","path":"/demo/room"}"#;
	assert_eq!(serde_json::to_string(&request).unwrap(), absent);
	assert_eq!(serde_json::from_str::<Request>(absent).unwrap().publishing, None);

	request.event = Event::Revalidate { auth: None };
	request.publishing = Some(true);
	let started = r#"{"id":"00ff","event":"revalidate","node":"relay-1","transport":"quic","path":"/demo/room","publishing":true}"#;
	assert_eq!(serde_json::to_string(&request).unwrap(), started);
	assert_eq!(serde_json::from_str::<Request>(started).unwrap(), request);
	assert!(format!("{request:?}").contains("publishing: Some(true)"));

	request.event = Event::End {
		auth: None,
		reason: Reason::Dropped,
		duration: Duration::ZERO,
		bytes: Bytes::default(),
		detail: None,
	};
	request.publishing = Some(false);
	let ended = r#"{"id":"00ff","event":"end","reason":"dropped","duration":0.0,"bytes":{"sent":0,"received":0},"node":"relay-1","transport":"quic","path":"/demo/room","publishing":false}"#;
	assert_eq!(serde_json::to_string(&request).unwrap(), ended);
	assert_eq!(serde_json::from_str::<Request>(ended).unwrap(), request);
}

#[test]
fn old_end_detail_payload_round_trips_after_detail_moves_into_event() {
	let legacy = r#"{"id":"00ff","event":"end","reason":"forbidden","duration":1.5,"bytes":{"sent":1,"received":2},"node":"relay-1","transport":"quic","path":"/room","detail":"plan-limit"}"#;
	let request: Request = serde_json::from_str(legacy).unwrap();
	assert!(matches!(request.event, Event::End { detail: Some(ref detail), .. } if detail.as_str() == "plan-limit"));
	let expected: serde_json::Value = serde_json::from_str(legacy).unwrap();
	assert_eq!(serde_json::to_value(request).unwrap(), expected);
}
