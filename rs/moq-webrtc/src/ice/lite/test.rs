use std::net::Ipv4Addr;

use super::*;

const LOCAL: SocketAddr = addr(9);

const fn addr(port: u16) -> SocketAddr {
	SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)), port)
}

/// A request waits for an answer from its own source, which lets the latest one through.
#[test]
fn a_request_waits_for_its_source_to_answer() {
	let mut paths = Paths::default();
	assert!(!paths.request(addr(1), LOCAL, b"old"));
	assert!(!paths.request(addr(1), LOCAL, b"new"));
	assert_eq!(paths.answered(addr(2)), None);
	assert!(
		!paths.request(addr(1), LOCAL, b"newest"),
		"another source's answer counted"
	);
	assert_eq!(paths.answered(addr(1)), Some((LOCAL, b"newest".to_vec())));
	assert_eq!(paths.answered(addr(1)), None, "a request passed twice");
	assert!(paths.request(addr(1), LOCAL, b"next"));
}

/// However many sources send requests, only the latest wait, and the proved ones stay so.
#[test]
fn unanswered_sources_are_bounded_and_displace_no_proved_one() {
	let mut paths = Paths::default();
	paths.answered(addr(1));
	for port in 2..1_000 {
		assert!(!paths.request(addr(port), LOCAL, b"request"));
	}
	assert_eq!(paths.held.len(), MAX_PATHS);
	assert_eq!(paths.held.back().unwrap().src, addr(999));
	assert!(paths.request(addr(1), LOCAL, b"request"));

	// The address in use outlasts others that answer later.
	for port in 2..1_000 {
		paths.answered(addr(port));
		assert!(paths.request(addr(1), LOCAL, b"request"));
	}
	assert_eq!(paths.proved.len(), MAX_PATHS);
}

/// A padded request is not kept, but its source can still prove itself for the next one.
#[test]
fn an_oversized_request_does_not_wait() {
	let mut paths = Paths::default();
	assert!(!paths.request(addr(1), LOCAL, &[0; MAX_REQUEST]));
	assert_eq!(paths.held.len(), 1);
	assert!(!paths.request(addr(1), LOCAL, &[0; MAX_REQUEST + 1]));
	assert!(paths.held.is_empty());
	assert_eq!(paths.answered(addr(1)), None);
	assert!(paths.request(addr(1), LOCAL, b"next"));
}

/// A check names the peer first, controls nothing, nominates nothing, and is signed with the peer's
/// password. It is no larger than the request it answers, so a forged source gains nothing.
#[test]
fn a_check_is_addressed_to_the_peer() {
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	let mut buf = [0; 1024];
	let len = StunMessage::binding_request("ours:theirs", TransId::new(), true, 1, 1, false)
		.to_bytes(Some(b"our password"), &mut buf, |key, parts| hmac.sha1_hmac(key, parts))
		.unwrap();
	let check = check(&StunMessage::parse(&buf[..len]).unwrap(), "password").unwrap();
	assert!(check.len() <= len);
	let check = StunMessage::parse(&check).unwrap();
	assert!(check.is_binding_request() && !check.use_candidate());
	assert_eq!(check.split_username(), Some(("theirs", "ours")));
	assert!(check.verify(b"password", |key, parts| hmac.sha1_hmac(key, parts)));
}

/// A peer signs whatever name it likes. str0m reads one longer than it writes, which gets no check.
#[test]
fn an_oversized_name_gets_no_check() {
	let request = |name: usize| {
		let username = format!("ours:{}", "x".repeat(name));
		let mut attributes = Vec::new();
		let mut attribute = |kind: u16, value: &[u8]| {
			attributes.extend_from_slice(&kind.to_be_bytes());
			attributes.extend_from_slice(&(value.len() as u16).to_be_bytes());
			attributes.extend_from_slice(value);
			attributes.resize(attributes.len().next_multiple_of(4), 0);
		};
		attribute(0x0006, username.as_bytes()); // USERNAME
		attribute(0x0024, &[0; 4]); // PRIORITY
		attribute(0x802a, &[0; 8]); // ICE-CONTROLLING
		attribute(0x0008, &[0; 20]); // MESSAGE-INTEGRITY
		let mut data = vec![0, 1];
		data.extend_from_slice(&(attributes.len() as u16).to_be_bytes());
		data.extend_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
		data.extend_from_slice(&[7; 12]);
		data.extend_from_slice(&attributes);
		data
	};
	for (name, fits) in [(32, true), (500, false)] {
		let data = request(name);
		let request = StunMessage::parse(&data).expect("str0m reads the request");
		assert_eq!(check(&request, "password").is_some(), fits);
	}
}
