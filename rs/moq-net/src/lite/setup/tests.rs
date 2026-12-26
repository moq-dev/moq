use super::*;

fn round_trip(msg: &Setup) -> Setup {
	let mut buf = Vec::new();
	msg.encode(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
		.unwrap();
	let mut slice = &buf[..];
	let got = crate::coding::decode_buf(&mut slice, Version::Lite05, |r, v| Setup::decode(r, v)).unwrap();
	assert!(bytes::Buf::remaining(&slice) == 0, "trailing bytes after decode");
	got
}

/// Each field survives a round trip. A zero cost is a meaningful price before lite-07 (a
/// free same-datacenter link), so it must survive as `Some(0)` rather than collapse into
/// "unpriced"; an empty path is distinct from absent only on the wire, both meaning the root.
#[test]
fn fields_round_trip() {
	let path = || Some("/room/123".to_string());
	let mut cases = vec![
		Setup::default(),
		Setup {
			probe: ProbeLevel::Report,
			path: path(),
			..Default::default()
		},
		Setup {
			path: Some(String::new()),
			..Default::default()
		},
		Setup {
			hop: Some(crate::Hop::new(42).unwrap()),
			..Default::default()
		},
	];
	cases.extend(
		[ProbeLevel::None, ProbeLevel::Report, ProbeLevel::Increase].map(|probe| Setup {
			probe,
			..Default::default()
		}),
	);
	cases.extend([Some(0), Some(1), Some(7)].map(|cost| Setup {
		cost,
		..Default::default()
	}));
	cases.extend([Some(Role::Publisher), Some(Role::Subscriber)].map(|role| Setup {
		path: path(),
		role,
		..Default::default()
	}));
	for msg in &cases {
		assert_eq!(&round_trip(msg), msg);
	}

	// Lite-07 also carries the implementation, but refuses a zero cost.
	let implementation = Some("moq-ffi/0.4.12 moq-net-rs/0.3.10".to_string());
	let cases = [
		Setup::default(),
		Setup {
			cost: Some(7),
			..Default::default()
		},
		Setup {
			implementation,
			..Default::default()
		},
	];
	for msg in cases {
		let buf = msg.encode_bytes(Version::Lite07).unwrap();
		assert_eq!(Setup::decode_slice(&buf, Version::Lite07).unwrap().0, msg);
	}
}

/// A transport exposing neither metric can't honour a `Report` claim, and the
/// draft makes such a publisher reset any Probe Stream a subscriber opens. It
/// must advertise `None` so the subscriber never opens one.
#[test]
#[cfg(feature = "async")]
fn detect_reports_nothing_without_stats() {
	use crate::lite::test_transport::{SinkSession, SinkStats};
	let session = SinkSession::new(Default::default()).with_stats(SinkStats::default());
	assert_eq!(
		ProbeLevel::detect(&crate::driver::Transport::new(session.clone())),
		ProbeLevel::None
	);
}

/// Either metric alone is enough to report, since the two PROBE fields are
/// independent on the wire.
#[test]
#[cfg(feature = "async")]
fn detect_reports_with_either_metric() {
	use crate::lite::test_transport::{SinkSession, SinkStats};

	let rtt_only = SinkStats::default().with_rtt(std::time::Duration::from_millis(40));
	let session = SinkSession::new(Default::default()).with_stats(rtt_only);
	assert_eq!(
		ProbeLevel::detect(&crate::driver::Transport::new(session.clone())),
		ProbeLevel::Report
	);

	let rate_only = SinkStats::default().with_send_rate(1_000_000);
	let session = SinkSession::new(Default::default()).with_stats(rate_only);
	assert_eq!(
		ProbeLevel::detect(&crate::driver::Transport::new(session.clone())),
		ProbeLevel::Report
	);
}

/// A sender probes to the peer's target as well as its own, so it promises the peer
/// `Increase`. Without one, `detect_reports_with_either_metric` stays at `Report`.
#[test]
#[cfg(feature = "async")]
fn a_sender_advertises_increase() {
	use crate::lite::test_transport::{SinkSession, SinkStats};

	let stats = SinkStats::default().with_send_rate(1_000_000);
	let session = SinkSession::new(Default::default()).with_stats(stats).with_probe();
	assert_eq!(
		ProbeLevel::detect(&crate::driver::Transport::new(session.clone())),
		ProbeLevel::Increase
	);
}

/// Lite-07 refuses a free link both ways: selection converges only because every
/// link adds at least 1.
#[test]
fn lite07_refuses_a_zero_cost() {
	let msg = Setup {
		cost: Some(0),
		..Default::default()
	};
	assert!(matches!(
		msg.encode_bytes(Version::Lite07),
		Err(EncodeError::InvalidState)
	));
	// Length, one parameter, Cost, a one-byte value of 0.
	let wire = [0x04, 0x01, 0x04, 0x01, 0x00];
	assert!(matches!(
		Setup::decode_slice(&wire, Version::Lite07),
		Err(DecodeError::InvalidValue)
	));
	assert_eq!(Setup::decode_slice(&wire, Version::Lite06).unwrap().0, msg);
}

/// Parameter values follow the session's varint codec, not a fixed one: a value that
/// takes the two-byte QUIC form on lite-06 fits one leading-ones byte on lite-07.
#[test]
fn parameter_values_use_the_version_codec() {
	let msg = Setup {
		cost: Some(100),
		..Default::default()
	};
	for (version, wire) in [
		(Version::Lite06, &[0x05, 0x01, 0x04, 0x02, 0x40, 0x64][..]),
		(Version::Lite07, &[0x04, 0x01, 0x04, 0x01, 0x64][..]),
	] {
		let buf = msg.encode_bytes(version).unwrap();
		assert_eq!(buf, wire, "{version}");
		assert_eq!(
			Setup::decode_slice(&buf, version).unwrap(),
			(msg.clone(), buf.len()),
			"{version}"
		);
	}
}

/// The `ietf` offer is an empty parameter that only a version with the extension sends,
/// and an older one ignores like any unknown parameter.
#[test]
fn ietf_offer_is_lite07_only() {
	let msg = Setup {
		ietf: true,
		..Default::default()
	};
	let buf = msg.encode_bytes(Version::Lite07).unwrap();
	assert_eq!(Setup::decode_slice(&buf, Version::Lite07).unwrap().0, msg);
	assert!(msg.encode_bytes(Version::Lite06).is_err());

	// Length, one parameter, its 8-byte QUIC varint ID, and an empty value.
	let older = [0x0a, 0x01, 0xc0, 0, 0, 0, 0x49, 0x45, 0x54, 0x46, 0x00];
	assert_eq!(
		Setup::decode_slice(&older, Version::Lite06).unwrap().0,
		Setup::default()
	);

	// A value it does not define is refused.
	let mut valued = buf.to_vec();
	assert_eq!(valued.pop(), Some(0), "the offer ends in its empty value");
	valued.extend([1, 7]);
	valued[0] += 1;
	assert!(Setup::decode_slice(&valued, Version::Lite07).is_err());
}

/// The connection credential rides lite-07+, which an older version ignores like any
/// unknown parameter, and only an untyped, non-empty token can be sent.
#[test]
fn token_is_lite07_only() {
	let token = crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: b"jwt".to_vec(),
	};
	let msg = Setup {
		token: Some(token.clone()),
		..Default::default()
	};
	let buf = msg.encode_bytes(Version::Lite07).unwrap();
	// Length, one parameter, its id, then the token's length and bytes.
	assert_eq!(&buf[..], [0x06, 0x01, 0x07, 0x03, b'j', b'w', b't']);
	assert_eq!(Setup::decode_slice(&buf, Version::Lite07).unwrap().0, msg);
	assert!(matches!(msg.encode_bytes(Version::Lite06), Err(EncodeError::Version)));
	assert_eq!(Setup::decode_slice(&buf, Version::Lite06).unwrap().0, Setup::default());

	for unsendable in [
		crate::setup::Token {
			// Any registered type but out-of-band, which moq-lite cannot carry.
			kind: 0x1,
			..token.clone()
		},
		crate::setup::Token {
			value: Vec::new(),
			..token
		},
	] {
		let msg = Setup {
			token: Some(unsendable),
			..Default::default()
		};
		assert!(matches!(
			msg.encode_bytes(Version::Lite07),
			Err(EncodeError::Unsupported)
		));
	}

	// An empty value carries no credential, so it is refused rather than read as none.
	assert!(Setup::decode_slice(&[0x03, 0x01, 0x07, 0x00], Version::Lite07).is_err());
}

/// Only the client presents a connection credential.
#[test]
fn a_server_token_is_a_protocol_violation() {
	let setup = Setup {
		token: Some(crate::setup::Token {
			kind: crate::setup::Token::OUT_OF_BAND,
			value: b"jwt".to_vec(),
		}),
		..Default::default()
	};
	let buf = setup.encode_bytes(Version::Lite07).unwrap();
	let received = |buf: &[u8]| ReceivedSetup::decode_slice(buf, Version::Lite07).unwrap().0;

	let client = PeerSetup::new(true, crate::transport::Address::Setup);
	assert!(matches!(
		client.receive(received(&buf)),
		Err(crate::Error::ProtocolViolation)
	));
	let server = PeerSetup::new(false, crate::transport::Address::Setup);
	server.receive(received(&buf)).unwrap();
}

/// Never emit a SETUP our own receiver would refuse.
#[test]
fn encode_enforces_the_setup_limit() {
	// Count, id, and a 4-byte length varint precede the path.
	let at_limit = crate::setup::MAX_SETUP_SIZE - 6;
	let msg = Setup {
		path: Some("a".repeat(at_limit)),
		..Default::default()
	};
	assert_eq!(round_trip(&msg), msg);

	let msg = Setup {
		path: Some("a".repeat(at_limit + 1)),
		..Default::default()
	};
	let mut buf = Vec::new();
	assert!(matches!(
		msg.encode(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05),
		Err(EncodeError::TooLarge)
	));
	assert!(buf.is_empty());
}

/// The value is UTF-8, so bytes that are not refuse the whole SETUP.
#[test]
fn implementation_must_be_utf8() {
	let msg = Setup {
		implementation: Some("ab".to_string()),
		..Default::default()
	};
	let mut buf = msg.encode_bytes(Version::Lite07).unwrap().to_vec();
	let last = buf.len() - 1;
	buf[last] = 0xff;
	assert!(matches!(
		Setup::decode_slice(&buf, Version::Lite07),
		Err(DecodeError::InvalidValue)
	));
}

#[test]
fn older_versions_ignore_implementation_before_parsing_it() {
	for version in [Version::Lite05, Version::Lite06] {
		for value in [b"x/1".as_slice(), &[0xff]] {
			let mut params = Parameters::default();
			params.set_bytes(PARAM_IMPLEMENTATION, value.to_vec());
			let mut data = Vec::new();
			let mut writer = Encoder::new(&mut data, version.into());
			let prefix = writer.prefix_varint();
			params.encode(&mut writer, version).unwrap();
			writer.fill(prefix).unwrap();
			assert!(Setup::decode_slice(&data, version).unwrap().0.implementation.is_none());
		}
	}
}

// A hop past 2^62 - 1 travels as 0 on a QUIC-varint version, which reads as undeclared.
#[test]
fn wide_hop_reads_as_undeclared_on_lite06() {
	let msg = Setup {
		hop: Some(crate::Hop::new(u64::MAX).unwrap()),
		..Default::default()
	};
	let buf = msg.encode_bytes(Version::Lite06).unwrap();
	assert_eq!(Setup::decode_slice(&buf, Version::Lite06).unwrap().0.hop, None);
}

/// Lite-07 carries the endpoint's Node ID in the parameter that names its Hop ID before.
#[test]
fn lite07_declares_the_node_instead_of_the_hop() {
	let version = Version::Lite07;
	let msg = Setup {
		hop: Some(crate::Hop::new(42).unwrap()),
		node: Some(crate::route::NodeName::new(crate::NodeId::new(7).unwrap())),
		..Default::default()
	};
	let got = Setup::decode_slice(&msg.encode_bytes(version).unwrap(), version)
		.unwrap()
		.0;
	assert_eq!(got.hop, None);
	assert_eq!(got.node, msg.node);
	assert!(
		msg.encode_bytes(Version::Lite06).is_err(),
		"only lite-07 carries a Node ID"
	);

	// A Node ID of 0 names nobody, Marked must follow it, a session's node is never
	// marked, and nothing may follow that.
	for value in [&[0, 0][..], &[7], &[7, 1], &[7, 2], &[7, 0, 1]] {
		let mut params = Parameters::default();
		params.set_bytes(super::PARAM_HOP, value.to_vec());
		let mut data = Vec::new();
		let mut writer = Encoder::new(&mut data, version.into());
		let prefix = writer.prefix_varint();
		params.encode(&mut writer, version).unwrap();
		writer.fill(prefix).unwrap();
		assert!(Setup::decode_slice(&data, version).is_err(), "Node ID {value:?}");
	}
}

// A declared id of 0 carries no identity (it cannot be excluded), so it
// decodes as absent rather than erroring.
#[test]
fn hop_zero_decodes_as_none() {
	use crate::coding::Encode;

	let version = Version::Lite05;
	let mut params = Parameters::default();
	params.set_varint(super::PARAM_HOP, 0, version).unwrap();
	let mut body = Vec::new();
	params
		.encode(&mut Encoder::new(&mut body, version.into()), version)
		.unwrap();
	// Frame the body with the Message Length prefix `Setup::decode` expects.
	let mut buf = Vec::new();
	Encoder::new(&mut buf, version.into())
		.varint(body.len() as u64)
		.unwrap();
	buf.extend_from_slice(&body);
	let mut slice = &buf[..];
	let got = crate::coding::decode_buf(&mut slice, version, |r, v| Setup::decode(r, v)).unwrap();
	assert_eq!(got.hop, None);
}

#[test]
fn unknown_probe_level_saturates_to_increase() {
	// Frame a SETUP message carrying an unknown probe level (99) by hand: the
	// parameters body, prefixed with its length (the lite Message size prefix).
	let mut params = Parameters::default();
	params.set_varint(PARAM_PROBE, 99, Version::Lite05).unwrap();
	let mut body = Vec::new();
	params
		.encode(&mut Encoder::new(&mut body, Version::Lite05.into()), Version::Lite05)
		.unwrap();

	let mut buf = Vec::new();
	Encoder::new(&mut buf, Version::Lite05.into())
		.varint(body.len() as u64)
		.unwrap();
	buf.extend_from_slice(&body);

	let mut slice = &buf[..];
	let got = crate::coding::decode_buf(&mut slice, Version::Lite05, |r, v| Setup::decode(r, v)).unwrap();
	assert_eq!(got.probe, ProbeLevel::Increase);
}

/// Roles, pinned to the draft. A swap still round trips against our own decoder but
/// breaks every other implementation.
#[test]
fn role_code_points() {
	for (role, spec) in [(Role::Publisher, 1u64), (Role::Subscriber, 2)] {
		assert_eq!(role.to_code(), spec, "{role:?}");
		assert_eq!(Role::from_code(spec), Some(role));
	}
}

#[test]
fn unknown_role_decodes_as_bidirectional() {
	// A role value the receiver doesn't recognize (a future extension, or an explicit
	// 0) decodes to `None` rather than failing, so a newer client can't break an older
	// server. The draft mandates this fallback.
	for code in [0u64, 9, 250] {
		let mut params = Parameters::default();
		params.set_varint(PARAM_ROLE, code, Version::Lite05).unwrap();
		let mut body = Vec::new();
		params
			.encode(&mut Encoder::new(&mut body, Version::Lite05.into()), Version::Lite05)
			.unwrap();

		let mut buf = Vec::new();
		Encoder::new(&mut buf, Version::Lite05.into())
			.varint(body.len() as u64)
			.unwrap();
		buf.extend_from_slice(&body);

		let mut slice = &buf[..];
		let got = crate::coding::decode_buf(&mut slice, Version::Lite05, |r, v| Setup::decode(r, v)).unwrap();
		assert_eq!(got.role, None, "role code {code} should decode as bidirectional");
	}
}

#[test]
fn rejects_before_lite05() {
	let msg = Setup::default();
	let mut buf = Vec::new();
	assert!(matches!(
		msg.encode(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04),
		Err(EncodeError::Version)
	));
}

#[test]
fn ignores_unknown_parameters() {
	// Frame a SETUP carrying an unknown parameter ID alongside the path.
	let mut params = Parameters::default();
	params.set_bytes(PARAM_PATH, b"/foo".to_vec());
	params.set_bytes(0xbeef, b"whatever".to_vec());

	let mut body = Vec::new();
	params
		.encode(&mut Encoder::new(&mut body, Version::Lite05.into()), Version::Lite05)
		.unwrap();

	// Wrap with the message size prefix the Message impl expects.
	let mut buf = Vec::new();
	Encoder::new(&mut buf, Version::Lite05.into())
		.varint(body.len() as u64)
		.unwrap();
	buf.extend_from_slice(&body);

	let mut slice = &buf[..];
	let got = crate::coding::decode_buf(&mut slice, Version::Lite05, |r, v| Setup::decode(r, v)).unwrap();
	assert_eq!(got.path.as_deref(), Some("/foo"));
}

#[test]
fn setup_request_target_syntax() {
	let decode = |path: &str| {
		let setup = Setup {
			path: Some(path.to_owned()),
			..Default::default()
		};
		let buf = setup.encode_bytes(Version::Lite07).unwrap();
		Setup::decode_slice(&buf, Version::Lite07).map(|(msg, _)| msg.path)
	};
	for valid in ["", "?a", "/a:b@c/!$&'()*+,;=~%20?x=/??%af", "room", "room/live?auth=a"] {
		assert_eq!(decode(valid).unwrap().as_deref(), Some(valid));
	}
	for invalid in [
		"/#frag",
		"/a b",
		"/%fa%",
		"/%aZ",
		"/a?x=[",
		"/é",
		"https://host",
		r"/a\b",
		"a\nb",
	] {
		assert!(matches!(decode(invalid), Err(DecodeError::InvalidValue)), "{invalid:?}");
	}
}

#[test]
fn track_resync_needs_two_empty_offers() {
	let version = Version::Lite07;
	let offer = Setup {
		track_resync: true,
		..Default::default()
	};
	let wire = offer.encode_bytes(version).unwrap();
	assert_eq!(&wire[..], [3, 1, 8, 0]);
	assert_eq!(Setup::decode_slice(&wire, version).unwrap().0, offer);
	assert!(Setup::decode_slice(&[4, 1, 8, 1, 1], version).is_err());
	assert!(offer.encode_bytes(Version::Lite06).is_err());
	for local in [false, true] {
		for remote in [false, true] {
			let peer = PeerSetup::new(false, crate::transport::Address::Setup).offer_track_resync(local);
			let waiter = kio::Waiter::noop();
			assert_eq!(peer.poll_track_resync(&waiter).is_pending(), local);
			peer.set(Setup {
				track_resync: remote,
				..Default::default()
			})
			.unwrap();
			assert_eq!(peer.poll_track_resync(&waiter), std::task::Poll::Ready(local && remote));
		}
	}
}

/// A handover is offered by one endpoint alone, for what it serves, and is off until its SETUP
/// says so.
#[test]
fn handover_is_the_peers_empty_offer() {
	let version = Version::Lite07;
	let offer = Setup {
		handover: true,
		..Default::default()
	};
	let wire = offer.encode_bytes(version).unwrap();
	assert_eq!(&wire[..], [3, 1, 9, 0]);
	assert_eq!(Setup::decode_slice(&wire, version).unwrap().0, offer);
	assert!(Setup::decode_slice(&[4, 1, 9, 1, 1], version).is_err());
	assert!(offer.encode_bytes(Version::Lite06).is_err());
	for handover in [false, true] {
		let peer = PeerSetup::new(false, crate::transport::Address::Setup);
		assert!(!peer.handover());
		peer.set(Setup {
			handover,
			..Default::default()
		})
		.unwrap();
		assert_eq!(peer.handover(), handover);
	}
}

/// Leaving a session sends no GOAWAY while the peer may be a relay, an older one taking it for
/// the whole node draining, and sends one to a peer known to be a leaf.
#[test]
fn leaving_spares_only_a_possible_relay_a_goaway() {
	let node = Some(crate::route::NodeName::new(crate::NodeId::new(7).unwrap()));
	for (declared, sends) in [(None, false), (Some(node), false), (Some(None), true)] {
		let peer = PeerSetup::new(false, crate::transport::Address::Setup);
		let (handle, protocol) = crate::goaway::Handle::new(true);
		let handle = handle.with_relay(peer.relay());
		if let Some(node) = declared {
			peer.set(Setup {
				node,
				..Default::default()
			})
			.unwrap();
		}
		handle.leave().unwrap();
		assert_eq!(protocol.poll_triggered(&kio::Waiter::noop()).is_ready(), sends);
	}
}
