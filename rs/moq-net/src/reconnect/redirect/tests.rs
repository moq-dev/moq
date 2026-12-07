use super::*;

fn url(value: &str) -> Url {
	value.parse().expect("valid url")
}

fn refused(res: Result<Option<Url>, Failure>) -> bool {
	matches!(res, Err(Failure::Refused(_)))
}

/// A peer must not be able to redirect us somewhere we could not already
/// reach. IPv4-mapped and link-local forms are the easy ones to miss.
#[test]
fn local_targets_are_recognized() {
	// Shared with js/net's endpoint test, so the two classifiers cannot drift.
	#[derive(serde::Deserialize)]
	struct Case {
		url: String,
		local: bool,
	}
	let cases: Vec<Case> =
		serde_json::from_str(include_str!("../../../fixtures/endpoints.json")).expect("a malformed fixture");
	for case in cases {
		assert_eq!(is_local(&url(&case.url)), case.local, "{}", case.url);
	}

	// A public endpoint may not redirect us inward, but a local one may stay local.
	let public = url("https://relay.example/");
	let localhost = url("https://127.0.0.1:4443/");
	assert!(refused(Redirect::Follow.target(
		"https://[::ffff:127.0.0.1]/",
		&public,
		false
	)));
	assert!(refused(Redirect::Follow.target(
		"moqt://127.1/",
		&url("moqt://relay.example/"),
		false
	)));
	assert_eq!(
		Redirect::Follow
			.target("https://127.0.0.1:9999/", &localhost, false)
			.unwrap()
			.unwrap()
			.port(),
		Some(9999)
	);
}

/// The scheme ranking is what stops a peer from quietly moving us off an
/// encrypted transport. An unknown scheme ranks lowest so a classification we
/// forgot to add is refused rather than trusted.
#[test]
fn scheme_tiers_rank_encrypted_above_plaintext() {
	for scheme in ["https", "moqt", "moql", "wss", "tls"] {
		assert_eq!(scheme_tier(scheme), 2, "{scheme} is encrypted");
	}
	for scheme in ["tcp", "ws", "http"] {
		assert_eq!(scheme_tier(scheme), 1, "{scheme} is plaintext");
	}
	// `unix` is not an upgrade over a network transport, it is a different
	// reachability class, so it must not outrank one.
	for scheme in ["unix", "gopher", ""] {
		assert_eq!(scheme_tier(scheme), 0, "{scheme} is unclassified");
	}
}

/// A redirect may hold the scheme or improve it, never weaken it. A downgrade
/// is a refusal, not a reason to redial the address the peer is leaving.
#[test]
fn target_refuses_a_scheme_downgrade() {
	let secure = url("https://relay.example/");
	let plain = url("http://relay.example/");

	assert!(refused(Redirect::Follow.target(
		"http://other.example/",
		&secure,
		false
	)));
	assert!(refused(Redirect::Follow.target("unix:///tmp/moq.sock", &secure, false)));

	// Same tier and upgrades are followed.
	let same = url("https://other.example/");
	assert_eq!(
		Redirect::Follow
			.target("https://other.example/", &secure, false)
			.unwrap(),
		Some(same.clone())
	);
	assert_eq!(
		Redirect::Follow
			.target("https://other.example/", &plain, false)
			.unwrap(),
		Some(same)
	);
}

/// Native schemes must classify address literals even when the URL parser returns a domain.
#[test]
fn a_non_special_scheme_classifies_its_literal_host() {
	for url in [
		"moqt://127.0.0.1/",
		"moql://10.0.0.1/",
		"tcp://169.254.169.254/",
		"moqt://[::1]/",
		"moqt://[::ffff:127.0.0.1]/",
	] {
		assert!(is_local(&url.parse().unwrap()), "{url} should be local");
	}
	for url in ["moqt://8.8.8.8/", "moql://[2606:4700::1]/", "tcp://relay.example/"] {
		assert!(!is_local(&url.parse().unwrap()), "{url} should not be local");
	}

	let public = url("moqt://relay.example/");
	assert!(
		refused(Redirect::Follow.target("moqt://169.254.169.254/", &public, false)),
		"a literal local target is refused whatever the scheme"
	);
}

/// The reachability guard reads the URL, so it cannot see a local address
/// hiding behind a hostname: any name the peer controls can carry an A record
/// for loopback or a private range, and a second lookup at dial time may answer
/// differently anyway. The default policy is what closes that, by refusing to
/// let a peer name a host at all.
#[test]
fn a_peer_named_host_is_refused_by_default() {
	let public = url("https://relay.example/");

	// The bypass: a name is not local on its face, so the reachability guard
	// passes it through whatever it resolves to.
	let rebindable = url("https://rebind.attacker.example/");
	assert!(!is_local(&rebindable), "a hostname is never classified as local");
	assert_eq!(
		Redirect::Follow.target(rebindable.as_str(), &public, false).unwrap(),
		Some(rebindable.clone()),
		"Follow is explicit trust: it dials the name the peer chose"
	);

	// So the default refuses the host change instead of trying to judge it.
	assert_eq!(Redirect::default(), Redirect::SameHost);
	assert!(
		refused(Redirect::default().target(rebindable.as_str(), &public, false)),
		"a peer-named host is refused without resolving it"
	);
	assert_eq!(
		super::super::Handover::default().redirect,
		Redirect::SameHost,
		"and the default config carries that default"
	);
}

/// Only an explicit URI can assign, and one the policy will not follow is an
/// error rather than a quiet fallback: the loop ends on it instead of redialing.
#[test]
fn only_an_accepted_redirect_replaces_the_targets() {
	let current = url("https://relay.example/");

	// No URI, or a policy that ignores it: keep the current targets.
	assert_eq!(Redirect::Follow.target("", &current, false).unwrap(), None);
	assert_eq!(
		Redirect::Ignore
			.target("https://relay.example:5443/", &current, false)
			.unwrap(),
		None
	);

	// An explicit URI the policy will not follow is refused.
	for (policy, uri) in [
		(Redirect::SameHost, "https://other.example/"),
		(Redirect::Follow, "not a url"),
		(Redirect::Ignore, "not a url"),
		(Redirect::Follow, "http://relay.example/"),
		(Redirect::Follow, "https://127.0.0.1/"),
	] {
		assert!(refused(policy.target(uri, &current, false)), "{policy:?}: {uri}");
	}

	// An explicit assignment remains an assignment even if its URL is unchanged.
	assert_eq!(
		Redirect::SameHost.target(current.as_str(), &current, false).unwrap(),
		Some(current.clone())
	);
	let moved = "https://relay.example:5443/";
	assert_eq!(
		Redirect::SameHost.target(moved, &current, false).unwrap(),
		Some(url(moved))
	);
}

/// A fingerprint is a Rustls check, installed only on encrypted dials. Schemes that
/// never install that verifier must not inherit the pin.
#[test]
fn a_certificate_pin_only_covers_encrypted_schemes() {
	for scheme in ["https", "wss", "moqt", "moql", "tls"] {
		assert!(encrypted(scheme), "{scheme}");
	}
	for scheme in ["http", "ws", "tcp", "unix"] {
		assert!(!encrypted(scheme), "{scheme}");
	}
	assert_eq!(
		Redirect::Follow
			.target("tcp://other.example:1/", &url("tcp://relay.example:1/"), true)
			.unwrap(),
		Some(url("tcp://other.example:1/")),
		"a plaintext dial never consulted the pin"
	);
}

/// A certificate pin verifies only the host it was configured for, so it
/// refuses a host change even when the policy would follow one.
#[test]
fn a_certificate_pin_holds_the_host() {
	let current = url("https://relay.example/");
	assert!(refused(Redirect::Follow.target(
		"https://other.example/",
		&current,
		true
	)));
	let moved = "https://relay.example:5443/";
	assert_eq!(
		Redirect::Follow.target(moved, &current, true).unwrap(),
		Some(url(moved))
	);
}

/// `SameHost` lets a peer move us between ports or schemes on the endpoint we
/// already chose, but not onto a different host.
#[test]
fn same_host_follows_a_port_not_a_host() {
	let current = url("https://relay.example:4443/");

	assert!(
		refused(Redirect::SameHost.target("https://elsewhere.example/", &current, false)),
		"another host is refused"
	);

	let moved = Redirect::SameHost
		.target("https://relay.example:5443/", &current, false)
		.unwrap()
		.unwrap();
	assert_eq!(
		moved.port(),
		Some(5443),
		"a different port on the same host is followed"
	);
}

#[test]
fn redirect_loop_detection_catches_any_cycle_in_constant_memory() {
	for tail in 0..4 {
		for cycle in 2..=8 {
			// `tail` one-way moves, then `cycle` endpoints redirecting around a ring.
			let at = |hop: usize| {
				if hop < tail {
					url(&format!("tcp://tail{hop}/"))
				} else {
					url(&format!("tcp://ring{}/", (hop - tail) % cycle))
				}
			};
			let mut redirects = Redirects::default();
			let mut caught = None;
			for hop in 0..4 * (tail + cycle) {
				let looped = redirects.depart(at(hop), &at(hop + 1));
				match caught {
					Some(_) => assert!(looped, "a caught loop stays caught"),
					None if looped => caught = Some(hop),
					None => {}
				}
			}
			let caught = caught.unwrap_or_else(|| panic!("tail {tail}, cycle {cycle}: never caught"));
			// Never before the run first returns to an endpoint it left.
			assert!(
				caught + 1 >= tail + cycle,
				"tail {tail}, cycle {cycle}: caught at {caught}"
			);
		}
	}

	let mut redirects = Redirects::default();
	for hop in 0..1000 {
		let from = url(&format!("tcp://a{hop}/"));
		let to = url(&format!("tcp://a{}/", hop + 1));
		assert!(!redirects.depart(from, &to), "a one-way run never loops");
	}
}

#[test]
fn an_endpoint_ignores_the_credentials() {
	assert_eq!(
		endpoint(&url("tcp://token-a:secret@relay:1/path?jwt=a#x")),
		endpoint(&url("tcp://token-b@relay:1/path?jwt=b"))
	);
	// The path is part of the request target, so it names a different endpoint.
	assert_ne!(endpoint(&url("tcp://relay:1/a")), endpoint(&url("tcp://relay:1/b")));
}

#[test]
fn a_shown_url_drops_every_credential() {
	let shown = Shown(&url("moqt://user:pass@relay:4443/.cluster/secret?jwt=token")).to_string();
	assert_eq!(shown, "moqt://relay:4443");
	assert_eq!(Shown(&url("unix:///run/moq.sock")).to_string(), "unix:///run/moq.sock");
}
