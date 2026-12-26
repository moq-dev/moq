use super::*;

fn ip(ip: &str) -> Option<IpAddr> {
	Some(ip.parse().unwrap())
}

#[test]
fn a_source_is_bounded_apart_from_the_others() {
	let limit = Limit::new(None, Some(1), None);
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
	let limit = Limit::new(None, Some(1), None);
	let _first = limit.enter(ip("2001:db8:1:2:3::1")).unwrap();
	assert_eq!(limit.enter(ip("2001:db8:1:2:4::1")).unwrap_err(), Full::Source);
	let _other = limit.enter(ip("2001:db8:1:3::1")).expect("another /64");
}

#[test]
fn the_total_bounds_every_source_and_unaddressed_peers() {
	let limit = Limit::new(Some(2), None, None);
	let unix = limit.enter(None).unwrap();
	let _tcp = limit.enter(ip("192.0.2.1")).unwrap();
	assert_eq!(limit.enter(None).unwrap_err(), Full::Total);
	assert_eq!(limit.enter(ip("192.0.2.2")).unwrap_err(), Full::Total);
	drop(unix);
	drop(limit.enter(ip("192.0.2.2")).expect("the place is released"));

	// A refusal or a release leaves no source behind.
	assert_eq!(limit.0.lock().sources.len(), 1);
}

#[test]
fn a_site_is_bounded_across_its_sources() {
	let limit = Limit::pre_handshake();
	// One place in each of many `/64`s, so no source nears its own share.
	let mut held: Vec<_> = (0..MAX_PRE_HANDSHAKE_PER_SITE)
		.map(|i| limit.enter(ip(&format!("2001:db8:1:{i:x}::1"))).unwrap())
		.collect();
	assert_eq!(limit.enter(ip("2001:db8:1:ffff::1")).unwrap_err(), Full::Source);
	let other = limit.enter(ip("2001:db8:2::1")).expect("another /48");
	let ipv4 = limit.enter(ip("192.0.2.1")).expect("IPv4 has no site");
	let mapped = limit.enter(ip("::ffff:192.0.2.2")).expect("nor has mapped IPv4");
	assert_eq!(limit.0.lock().sites.len(), 2, "a refusal or IPv4 adds no site");

	held.pop();
	held.push(limit.enter(ip("2001:db8:1:ffff::1")).expect("the place is released"));
	assert_eq!(limit.enter(ip("2001:db8:1::1")).unwrap_err(), Full::Source);

	drop((held, other, ipv4, mapped));
	let active = limit.0.lock();
	assert_eq!(active.total, 0);
	assert!(active.sources.is_empty() && active.sites.is_empty(), "{active:?}");
}

/// Random entries and drops, checked against counting the live permits' addresses directly.
#[test]
fn admission_matches_a_recount_of_the_places_held() {
	const TOTAL: usize = 12;
	const PER_SOURCE: usize = 3;
	const PER_SITE: usize = 5;
	let limit = Limit::new(Some(TOTAL), Some(PER_SOURCE), Some(PER_SITE));
	let mut held: Vec<(String, String, Permit)> = Vec::new();
	let mut seed = 1u64;
	let mut random = |below: usize| {
		// xorshift64
		seed ^= seed << 13;
		seed ^= seed >> 7;
		seed ^= seed << 17;
		(seed % below as u64) as usize
	};
	for _ in 0..20_000 {
		if random(5) < 2 && !held.is_empty() {
			drop(held.swap_remove(random(held.len())));
		} else {
			let (site, subnet, host) = (random(4), random(3), random(9));
			// Site 0 stands for IPv4, whose addresses are each a source and share nothing.
			let (addr, source, site) = if site == 0 {
				let addr = format!("192.0.2.{subnet}");
				(addr.clone(), addr, String::new())
			} else {
				(
					format!("2001:db8:{site}:{subnet}::{host}"),
					format!("{site}:{subnet}"),
					site.to_string(),
				)
			};
			let from_source = held.iter().filter(|(held, ..)| *held == source).count();
			let from_site = held.iter().filter(|(_, held, _)| *held == site).count();
			let expected = if from_source >= PER_SOURCE || (!site.is_empty() && from_site >= PER_SITE) {
				Some(Full::Source)
			} else {
				(held.len() >= TOTAL).then_some(Full::Total)
			};
			match limit.enter(ip(&addr)) {
				Ok(permit) => {
					assert_eq!(expected, None, "{addr} was admitted");
					held.push((source, site, permit));
				}
				Err(full) => assert_eq!(expected, Some(full), "{addr}"),
			}
		}
		let active = limit.0.lock();
		assert_eq!(active.total, held.len());
		assert_eq!(active.sources.values().sum::<usize>(), held.len());
		assert!(
			active
				.sources
				.values()
				.chain(active.sites.values())
				.all(|&count| count > 0)
		);
	}
}
