use super::*;

#[test]
fn a_claim_chain_refuses_a_zero_relay() {
	// Cost, above, flags, priority, then two relays.
	let mut r = Decoder::new(&[0, 0, 0, 0, 2, 1, 0], Version::Lite07.into());
	assert!(matches!(decode_claim(&mut r, 0), Err(DecodeError::InvalidValue)));
}

/// A claim's chain names at most 31 relays: one more would be the Relay of a node that
/// does not take the claim, so the codec refuses it in both directions.
#[test]
fn a_claim_chain_at_the_hop_limit_is_refused() {
	let form = Version::Lite07.into();
	let claim = |relays: u64| Claim {
		min_rtt: None,
		hops: None,
		item: route::node::Attr::new(0),
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: (1..=relays).map(|id| crate::NodeId::new(id).unwrap()).collect(),
		marked: false,
	};
	let encode = |relays: u64| {
		let mut buf = Vec::new();
		encode_claim(&mut Encoder::new(&mut buf, form), &claim(relays)).map(|()| buf)
	};
	let longest = route::MAX_HOPS as u64 - 1;

	let buf = encode(longest).expect("the longest chain");
	let decoded = decode_claim(&mut Decoder::new(&buf, form), 0).expect("the longest chain");
	assert_eq!(decoded.chain.len() as u64, longest);
	assert!(encode(longest + 1).is_err());

	// One relay more, as only a peer outside the rule sends: every field is one byte.
	let mut buf = vec![0, 0, 0, 0, route::MAX_HOPS as u8];
	buf.extend(1..=route::MAX_HOPS as u8);
	let refused = decode_claim(&mut Decoder::new(&buf, form), 0);
	assert!(matches!(refused, Err(DecodeError::TooMany)), "{refused:?}");
}

/// A cost above the draft's ceiling, which lite-07's varint can still carry, reads as
/// the ceiling, so this node never forwards it raw.
#[test]
fn a_claim_cost_saturates_at_the_ceiling() {
	let form = Version::Lite07.into();
	for (sent, read) in [
		(route::MAX_COST, route::MAX_COST),
		(route::MAX_COST + 1, route::MAX_COST),
		(u64::MAX, route::MAX_COST),
	] {
		let claim = Claim {
			min_rtt: None,
			hops: None,
			item: route::node::Attr::new(0),
			cost: sent,
			priority: i8::MAX,
			draining: false,
			unavailable: false,
			chain: Vec::new(),
			marked: false,
		};
		let mut buf = Vec::new();
		encode_claim(&mut Encoder::new(&mut buf, form), &claim).unwrap();
		let decoded = decode_claim(&mut Decoder::new(&buf, form), 0).unwrap();
		assert_eq!(decoded.cost, read, "{sent}");
	}
}
