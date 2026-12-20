use super::*;

const VERSION: Version = Version::Draft18;

fn hop(id: u64) -> Hop {
	Hop::new(id).unwrap()
}

fn hop_path(ids: &[u64]) -> HopPath {
	let hops = ids
		.iter()
		.map(|&id| match id {
			0 => Hop::UNKNOWN,
			id => hop(id),
		})
		.collect::<Vec<_>>();
	HopPath::new(Hops::try_from(hops).unwrap())
}

fn round_trip(path: &HopPath) -> Result<HopPath, DecodeError> {
	let mut buf = Vec::new();
	path.param_encode(&mut Encoder::new(&mut buf, VERSION.into()), VERSION)
		.unwrap();
	let mut bytes = bytes::Bytes::from(buf);
	let decoded = crate::coding::decode_buf(&mut bytes, VERSION, HopPath::param_decode)?;
	assert!(bytes.is_empty(), "trailing bytes after decode");
	Ok(decoded)
}

#[test]
fn code_point_parity() {
	// The parity is load-bearing: odd values are length-prefixed, even ones bare varints.
	assert_eq!(HOP_ID % 2, 0);
	assert_eq!(RELAY_COST % 2, 0);
	assert_eq!(HOP_PATH % 2, 1);
	assert_eq!(ROUTE_COST % 2, 0);
}

#[test]
fn hop_path_round_trips() {
	let path = hop_path(&[7, 9, 11]);
	assert_eq!(round_trip(&path).unwrap(), path);
}

#[test]
fn hop_path_has_no_inner_count() {
	// The entries fill the parameter length; a count would make us unreadable to
	// every other implementation. One byte of length plus one byte per small varint.
	let mut buf = Vec::new();
	hop_path(&[1, 2, 3])
		.param_encode(&mut Encoder::new(&mut buf, VERSION.into()), VERSION)
		.unwrap();
	assert_eq!(buf.to_vec(), vec![0x03, 0x01, 0x02, 0x03]);
}

#[test]
fn hop_path_allows_repeated_zero() {
	// 0 identifies nothing, so two unknown hops are not a loop.
	let path = hop_path(&[0, 5, 0]);
	assert_eq!(round_trip(&path).unwrap(), path);
}

#[test]
fn hop_path_rejects_repeated_hop() {
	// A non-zero id appearing twice is a loop, which the receiver must reject. The
	// bytes are forged rather than encoded from a `HopPath`, because `Hops`
	// no longer lets one be built: only a non-conforming sender produces this.
	let mut value = Vec::new();
	for id in [4u64, 8, 4] {
		hop(id)
			.encode(&mut Encoder::new(&mut value, VERSION.into()), VERSION)
			.unwrap();
	}

	let mut buf = Vec::new();
	Encoder::new(&mut buf, VERSION.into()).bytes(&value).unwrap();

	let mut bytes = bytes::Bytes::from(buf);
	assert!(matches!(
		crate::coding::decode_buf(&mut bytes, VERSION, HopPath::param_decode),
		Err(DecodeError::InvalidValue)
	));
}

/// The rule the receiver enforces has to hold on the way out too. A chain that
/// already names us, or one with no room left, cannot be appended to, and the
/// caller's job is to advertise a different route rather than send this one: a
/// receiver must close the session over a repeated Hop ID, so a malformed chain we
/// build costs someone else their session rather than degrading our own routing.
#[test]
fn forward_refuses_a_chain_it_cannot_extend() {
	let mut hops = Hops::new();
	hops.push(hop(1)).unwrap();
	hops.push(hop(3)).unwrap();

	assert_eq!(
		Advert::forward(&hops, 5, hop(3)),
		Err(crate::InvalidHop::Duplicate),
		"appending an id the chain already names must not produce an advertisement"
	);

	// Fill the chain with distinct ids, so the next append fails on length rather
	// than on the id already being there.
	let mut full = Hops::new();
	let mut next = 1;
	while full.push(hop(next)).is_ok() {
		next += 1;
	}
	assert_eq!(Advert::forward(&full, 0, hop(next)), Err(crate::InvalidHop::TooMany));
}

#[test]
fn hop_path_rejects_empty() {
	// The list always has at least one entry: the original publisher.
	let mut buf = Vec::new();
	HopPath::default()
		.param_encode(&mut Encoder::new(&mut buf, VERSION.into()), VERSION)
		.unwrap();
	let mut bytes = bytes::Bytes::from(buf);
	assert!(matches!(
		crate::coding::decode_buf(&mut bytes, VERSION, HopPath::param_decode),
		Err(DecodeError::InvalidValue)
	));
}

#[test]
fn hop_path_rejects_partial_entry() {
	// Entries must exactly fill Length. Chop the last byte off a multi-byte hop id
	// and shrink the length to match, so the value ends mid-varint.
	let mut value = Vec::new();
	hop(300)
		.encode(&mut Encoder::new(&mut value, VERSION.into()), VERSION)
		.unwrap();
	assert!(value.len() > 1, "300 should not fit in one byte");
	value.pop();

	let mut buf = Vec::new();
	Encoder::new(&mut buf, VERSION.into()).bytes(&value).unwrap();

	let mut bytes = bytes::Bytes::from(buf);
	assert!(crate::coding::decode_buf(&mut bytes, VERSION, HopPath::param_decode).is_err());
}

#[test]
fn forward_appends_self() {
	let mut hops = Hops::new();
	hops.push(hop(1)).unwrap();
	hops.push(hop(2)).unwrap();

	let advert = Advert::forward(&hops, 5, hop(3)).unwrap();
	assert_eq!(advert.hops, hop_path(&[1, 2, 3]));
	assert_eq!(advert.hops.hops().iter().next().copied(), Some(hop(1)));
	assert_eq!(advert.cost, 5);
}

#[test]
fn loops_ignores_unknown() {
	let advert = Advert {
		hops: hop_path(&[0, 5]),
		cost: 0,
	};
	// A receiver whose own id is 0 cannot detect loops through itself.
	assert!(!advert.loops(Hop::UNKNOWN));
	assert!(advert.loops(hop(5)));
	assert!(!advert.loops(hop(6)));
}

#[test]
fn route_charges_the_link_and_saturates() {
	let advert = Advert {
		hops: hop_path(&[1, 2]),
		cost: 4,
	};
	let route = advert.route(3);
	assert_eq!(route.cost.value(), 7);
	assert_eq!(&route.hops, hop_path(&[1, 2]).hops());

	let absurd = Advert {
		hops: hop_path(&[1]),
		cost: u64::MAX,
	};
	assert_eq!(absurd.route(10).cost.value(), crate::origin::Cost::MAX.value());
}

/// Negotiating the extension and declaring an identity are separate questions, and a
/// peer that declared the reserved 0 answers them differently: the extension is on,
/// so the NAMESPACE encoding changes, but it named nobody, so it reads exactly like a
/// peer that declared nothing and the receiver assigns an identity instead.
#[test]
fn declared_zero_negotiates_without_an_identity() {
	let peer = Peer::default();
	assert!(!peer.negotiated());
	assert_eq!(peer.identity(), None);

	let anonymous = Peer {
		hop: Some(Hop::UNKNOWN),
		cost: Some(0),
	};
	assert!(anonymous.negotiated());
	assert_eq!(anonymous.identity(), None);

	let named = Peer {
		hop: Some(hop(9)),
		cost: None,
	};
	assert!(named.negotiated());
	assert_eq!(named.identity(), Some(hop(9)));
}

#[test]
fn link_cost_prefers_local_policy_over_the_peer() {
	let unpriced = Peer::default();
	let priced = Peer {
		hop: Some(hop(9)),
		cost: Some(7),
	};
	let free = Peer {
		hop: Some(hop(9)),
		cost: Some(0),
	};

	// The peer prices its own egress, so absent local policy that is what
	// pulling from it costs, whichever side dialed.
	assert_eq!(link_cost(None, &priced), 7);
	// Zero is a price, not "unset": the peer declared this direction free.
	assert_eq!(link_cost(None, &free), 0);
	// Local policy wins: a peer cannot reprice our routing by declaring a
	// cheaper egress than we are willing to believe.
	assert_eq!(link_cost(Some(3), &priced), 3);
	assert_eq!(link_cost(Some(0), &priced), 0);
	// Nobody priced it, so this direction ranks by hop count.
	assert_eq!(link_cost(None, &unpriced), DEFAULT_COST);
}

#[test]
fn setup_options_round_trip() {
	for (self_hop, cost) in [
		(hop(42), Some(0)),
		(hop(42), Some(9)),
		(hop(u64::MAX), None),
		(Hop::UNKNOWN, None),
	] {
		let mut params = super::super::Parameters::default();
		peer_into_setup(&mut params, self_hop, cost);

		let mut buf = Vec::new();
		params
			.encode(&mut Encoder::new(&mut buf, VERSION.into()), VERSION)
			.unwrap();
		let mut bytes = bytes::Bytes::from(buf);
		let decoded =
			crate::coding::decode_buf(&mut bytes, VERSION, |r, v| super::super::Parameters::decode(r, v)).unwrap();

		let peer = peer_from_setup(&decoded).unwrap();
		assert_eq!(peer.hop, Some(self_hop));
		assert_eq!(peer.cost, cost);
	}
}

#[test]
fn hop_id_is_a_bare_varint() {
	// The key sits at delta 0x40B54 from the start of the block and the value follows
	// it directly: a length byte here would make us unreadable to every -01 peer.
	let mut params = super::super::Parameters::default();
	peer_into_setup(&mut params, hop(42), None);

	let mut buf = Vec::new();
	params
		.encode(&mut Encoder::new(&mut buf, VERSION.into()), VERSION)
		.unwrap();
	assert_eq!(buf.to_vec(), vec![0xC4, 0x0B, 0x54, 0x2A]);
}

#[test]
fn setup_without_hop_id_is_not_negotiated() {
	let params = super::super::Parameters::default();
	let peer = peer_from_setup(&params).unwrap();
	assert!(!peer.negotiated());
}

#[test]
fn setup_with_only_relay_hops_is_not_negotiated() {
	// A -00 peer declares its Hop ID under the odd key 0x40B55 as a length-prefixed
	// varint. That key is unknown now, so the session runs as plain moq-transport
	// rather than misreading the value.
	let mut params = super::super::Parameters::default();
	params.set_bytes(super::super::ParameterBytes::Unknown(0x40B55), vec![0x2A]);

	let mut buf = Vec::new();
	params
		.encode(&mut Encoder::new(&mut buf, VERSION.into()), VERSION)
		.unwrap();
	let mut bytes = bytes::Bytes::from(buf);
	let decoded =
		crate::coding::decode_buf(&mut bytes, VERSION, |r, v| super::super::Parameters::decode(r, v)).unwrap();

	let peer = peer_from_setup(&decoded).unwrap();
	assert!(!peer.negotiated());
}
