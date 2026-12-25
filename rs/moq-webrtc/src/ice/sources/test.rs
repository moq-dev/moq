use std::net::{Ipv4Addr, SocketAddr};

use super::{MAX_CANDIDATES, Sources};

/// A distinct address per index.
fn addr(i: u32) -> SocketAddr {
	SocketAddr::from((Ipv4Addr::from(0x0a00_0000 + i), 5000))
}

/// Every new address ICE can learn from passes until the cap is reached.
#[test]
fn every_learnable_source_passes_until_the_cap() {
	let mut sources = Sources::default();
	for i in 0..MAX_CANDIDATES as u32 {
		assert!(
			sources.admit(addr(i), true),
			"a learnable source under the cap was refused"
		);
	}
}

/// A new address ICE could learn from is refused once the cap is full.
#[test]
fn a_new_learnable_source_past_the_cap_is_refused() {
	let mut sources = Sources::default();
	for i in 0..MAX_CANDIDATES as u32 {
		assert!(sources.admit(addr(i), true));
	}
	assert!(
		!sources.admit(addr(MAX_CANDIDATES as u32), true),
		"a learnable source past the cap was admitted"
	);
}

/// An address ICE already holds keeps passing even once the cap is full, so an established peer is
/// never cut off, whether or not its datagram is one str0m learns from.
#[test]
fn a_held_source_passes_even_past_the_cap() {
	let mut sources = Sources::default();
	for i in 0..MAX_CANDIDATES as u32 {
		assert!(sources.admit(addr(i), true));
	}
	assert!(
		sources.admit(addr(0), true),
		"a held source was refused a request past the cap"
	);
	assert!(
		sources.admit(addr(0), false),
		"a held source was refused its media past the cap"
	);
}

/// A new address str0m would not learn a candidate from passes without being counted.
#[test]
fn a_source_str0m_would_not_learn_from_never_fills_the_cap() {
	let mut sources = Sources::default();
	for i in 0..MAX_CANDIDATES as u32 * 2 {
		assert!(
			sources.admit(addr(i), false),
			"a source str0m would not learn from was refused"
		);
	}
	assert!(
		sources.admit(addr(0xffff), true),
		"datagrams str0m ignores used up the cap"
	);
}
