use super::*;

/// The announce loops read the peer's declaration once and hold it, while
/// subscription serving re-reads it. A second SETUP overwriting the identity would
/// split those two apart, so the first write is the one that counts.
#[kio::test]
async fn first_write_wins() {
	let first = Peer {
		cluster: cluster::Peer {
			hop: Some(crate::Hop::new(42).unwrap()),
			cost: Some(3),
		},
		solicit: None,
		hidden: false,
		active_count: false,
		flate: false,
	};

	let slot = PeerSetup::default();
	slot.set(first);
	slot.set(Peer {
		cluster: cluster::Peer {
			hop: Some(crate::Hop::new(99).unwrap()),
			cost: Some(0),
		},
		solicit: Some(true),
		hidden: true,
		active_count: true,
		flate: true,
	});

	assert_eq!(slot.get().await, first);
}
