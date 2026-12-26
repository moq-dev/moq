use super::*;

fn ip(ip: &str) -> Option<IpAddr> {
	Some(ip.parse().unwrap())
}

#[test]
fn a_source_is_bounded_apart_from_the_others() {
	let limit = Limit::new(None, Some(1));
	let first = limit.enter(ip("192.0.2.1")).unwrap();
	assert_eq!(limit.enter(ip("192.0.2.1")).unwrap_err(), Full::Source);
	assert_eq!(
		limit.enter(ip("::ffff:192.0.2.1")).unwrap_err(),
		Full::Source,
		"a dual-stack listener maps the same address"
	);
	let _second = limit.enter(ip("192.0.2.2")).unwrap();
	drop(first);
	let _again = limit.enter(ip("192.0.2.1")).expect("the place is released");
}

#[test]
fn ipv6_sources_share_a_slash_sixty_four() {
	let limit = Limit::new(None, Some(1));
	let _first = limit.enter(ip("2001:db8:1:2:3::1")).unwrap();
	assert_eq!(limit.enter(ip("2001:db8:1:2:4::1")).unwrap_err(), Full::Source);
	let _other = limit.enter(ip("2001:db8:1:3::1")).expect("another /64");
}

#[test]
fn the_total_bounds_every_source_and_unaddressed_peers() {
	let limit = Limit::new(Some(2), None);
	let unix = limit.enter(None).unwrap();
	let _tcp = limit.enter(ip("192.0.2.1")).unwrap();
	assert_eq!(limit.enter(None).unwrap_err(), Full::Total);
	assert_eq!(limit.enter(ip("192.0.2.2")).unwrap_err(), Full::Total);
	drop(unix);
	drop(limit.enter(ip("192.0.2.2")).expect("the place is released"));

	// A refusal or a release leaves no source behind.
	assert_eq!(limit.0.lock().sources.len(), 1);
}
