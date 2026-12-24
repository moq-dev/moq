use super::*;

fn peer(id: &str) -> Peer {
	advert(id, "marker")
}

fn advert(id: &str, credential: &str) -> Peer {
	Peer {
		id: id.to_string(),
		addrs: Vec::new(),
		fingerprint: None,
		node: None,
		credential: credential.to_string(),
	}
}

/// Every pending event, as `+id` or `-id`.
fn events(peers: &mut Peers) -> Vec<String> {
	std::iter::from_fn(|| peers.next())
		.map(|event| match event {
			Event::Found(peer) => format!("+{}", peer.id),
			Event::Lost(id) => format!("-{id}"),
		})
		.collect()
}

/// An instance that changes identity retires the old one.
///
/// Without this the caller strands a dial: it keys by peer id, and the removal
/// that eventually arrives names only the new id, so the dial opened against
/// the old node URL runs forever against an address nobody advertises.
#[test]
fn a_changed_identity_retires_the_old_one() {
	let mut peers = Peers::new(None);
	// A periodic re-resolve of the same thing is not a change.
	for _ in 0..2 {
		peers.resolved("aaa", peer("https://relay.example/"));
		assert_eq!(events(&mut peers), ["+https://relay.example/"]);
	}

	// The node URL changed across a restart.
	peers.resolved("aaa", peer("https://relay.example/?cost=5"));
	assert_eq!(
		events(&mut peers),
		["-https://relay.example/", "+https://relay.example/?cost=5"]
	);

	// A peer restarting under a fresh instance keeps its node URL, which the old instance
	// still advertises, so it is reported again as that one's and lost only once both are gone.
	peers.resolved("bbb", peer("https://relay.example/?cost=5"));
	peers.resolved("bbb", peer("https://other.example/"));
	assert_eq!(
		events(&mut peers),
		[
			"+https://relay.example/?cost=5",
			"+https://relay.example/?cost=5",
			"+https://other.example/"
		]
	);
	peers.removed("aaa");
	peers.removed("aaa");
	assert_eq!(events(&mut peers), ["-https://relay.example/?cost=5"]);
}

/// Without a secret only so many peers are reported. One already reported still updates, and
/// one that waited takes the place of the first one lost.
#[test]
fn unproven_peers_past_the_limit_wait() {
	let limit = super::super::MAX_UNPROVEN;
	let mut peers = Peers::new(Some(limit));
	for n in 0..2 * limit {
		peers.resolved(&format!("peer{n}"), peer(&format!("peer{n}")));
	}
	assert_eq!(events(&mut peers).len(), limit);

	peers.resolved("peer0", peer("peer0"));
	assert_eq!(events(&mut peers), ["+peer0"]);
	peers.resolved("peer0", peer("renamed"));
	assert_eq!(events(&mut peers), ["-peer0", "+renamed"]);

	// One that waited all along is found once the others leave.
	peers.resolved("waiting", peer("waiting"));
	assert!(events(&mut peers).is_empty());
	for n in 0..2 * limit {
		peers.removed(&format!("peer{n}"));
	}
	let (found, lost): (Vec<_>, Vec<_>) = events(&mut peers).into_iter().partition(|event| event.starts_with('+'));
	assert!(found.contains(&"+waiting".to_string()));
	assert_eq!(peers.reported, HashSet::from(["waiting".to_string()]));
	assert_eq!(lost.len() + 1, found.len() + limit);
}

/// Without a secret only so many instances are held, even of one peer. One already held still
/// updates, and one that leaves makes room.
#[test]
fn unproven_instances_past_the_limit_are_not_held() {
	let held = super::super::MAX_UNPROVEN * INSTANCES_PER_PEER;
	let mut peers = Peers::new(Some(super::super::MAX_UNPROVEN));
	for n in 0..held + 10 {
		peers.resolved(&format!("instance{n}"), peer("relay"));
	}
	assert_eq!(peers.instances.len(), held);
	events(&mut peers);

	peers.resolved("instance0", peer("renamed"));
	assert_eq!(events(&mut peers), ["+renamed"]);
	peers.resolved("new", peer("new"));
	assert!(events(&mut peers).is_empty());
	peers.removed("instance1");
	peers.resolved("new", peer("new"));
	assert_eq!(events(&mut peers), ["+new"]);
	assert_eq!(peers.instances.len(), held);

	// Peers that proved a secret are members, however many.
	let mut peers = Peers::new(None);
	for n in 0..held + 10 {
		peers.resolved(&format!("member{n}"), peer(&format!("member{n}")));
	}
	assert_eq!(events(&mut peers).len(), held + 10);
}

/// A peer advertised twice is lost with its last instance, and until then has the details of
/// the latest one left.
#[test]
fn a_withdrawn_instance_restores_the_one_before() {
	// With the credential each peer is dialed by.
	let events = |peers: &mut Peers| -> Vec<String> {
		std::iter::from_fn(|| peers.next())
			.map(|event| match event {
				Event::Found(peer) => format!("+{} {}", peer.id, peer.credential),
				Event::Lost(id) => format!("-{id}"),
			})
			.collect()
	};
	for limit in [None, Some(2)] {
		let mut peers = Peers::new(limit);
		peers.resolved("aaa", advert("relay", "a"));
		peers.resolved("bbb", advert("relay", "b"));
		assert_eq!(events(&mut peers), ["+relay a", "+relay b"]);
		peers.removed("bbb");
		assert_eq!(events(&mut peers), ["+relay a"]);

		// The same when it leaves for another identity.
		peers.resolved("bbb", advert("relay", "b"));
		peers.resolved("bbb", advert("other", "b"));
		assert_eq!(events(&mut peers), ["+relay b", "+relay a", "+other b"]);

		// A restarted peer's old instance expiring leaves the new one's details alone.
		peers.resolved("ccc", advert("relay", "c"));
		peers.removed("aaa");
		assert_eq!(events(&mut peers), ["+relay c"]);
		peers.removed("ccc");
		assert_eq!(events(&mut peers), ["-relay"]);
	}

	// A peer that waited is reported as it was last advertised.
	let mut peers = Peers::new(Some(1));
	peers.resolved("aaa", advert("first", "a"));
	peers.resolved("bbb", advert("relay", "b"));
	peers.resolved("ccc", advert("relay", "c"));
	assert_eq!(events(&mut peers), ["+first a"]);
	peers.removed("aaa");
	assert_eq!(events(&mut peers), ["-first", "+relay c"]);
}
