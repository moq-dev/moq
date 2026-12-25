use std::net::{Ipv4Addr, SocketAddr};

use super::{MAX_CANDIDATES, Sources};

/// A distinct address per index.
fn addr(i: u32) -> SocketAddr {
	SocketAddr::from((Ipv4Addr::from(0x0a00_0000 + i), 5000))
}

/// Every new address ICE can learn from passes until the cap is reached, and none after. One it
/// holds keeps passing, whatever it sends, so an established peer is never cut off. An address str0m
/// would not learn a candidate from passes without being counted.
#[test]
fn learnable_sources_pass_until_the_cap() {
	const CAP: u32 = MAX_CANDIDATES as u32;
	let mut sources = Sources::default();
	for i in 0..CAP * 2 {
		assert!(sources.admit(addr(CAP + i), false), "an uncounted source was refused");
	}
	for i in 0..CAP {
		assert!(sources.admit(addr(i), true), "source {i} under the cap was refused");
	}
	assert!(!sources.admit(addr(CAP), true), "a source past the cap was admitted");
	assert!(sources.admit(addr(0), true), "a held source's request was refused");
	assert!(sources.admit(addr(0), false), "a held source's media was refused");
}
