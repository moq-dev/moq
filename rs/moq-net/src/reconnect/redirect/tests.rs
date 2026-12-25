use super::*;

fn url(value: &str) -> Url {
	value.parse().expect("valid url")
}

/// The classifier behind the guard against a peer redirecting us somewhere it could not reach.
/// IPv4-mapped and link-local forms are the easy ones to miss.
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
	// Native schemes classify address literals even when the URL parser returns a domain.
	for (value, local) in [
		("tcp://169.254.169.254/", true),
		("moql://10.0.0.1/", true),
		("moqt://[::1]/", true),
		("moql://[2606:4700::1]/", false),
		("tcp://relay.example/", false),
	] {
		assert_eq!(is_local(&url(value)), local, "{value}");
	}
}

/// The scheme ranking is what stops a peer from quietly moving us off an encrypted transport,
/// and a certificate pin covers the encrypted ones alone. An unknown scheme ranks lowest so a
/// classification we forgot to add is refused rather than trusted, and `unix` is a different
/// reachability class, not an upgrade over a network transport.
#[test]
fn scheme_tiers_rank_encrypted_above_plaintext() {
	for (tier, schemes) in [
		(2, &["https", "moqt", "moql", "wss", "tls"][..]),
		(1, &["tcp", "ws", "http"]),
		(0, &["unix", "gopher", ""]),
	] {
		for scheme in schemes {
			assert_eq!(scheme_tier(scheme), tier, "{scheme}");
			assert_eq!(encrypted(scheme), tier == 2, "{scheme}");
		}
	}
}

/// What each policy does with the URI a peer names. One it will not follow is a refusal that
/// ends the loop, rather than a quiet fallback to redialing the address the peer is leaving.
#[test]
fn a_redirect_is_followed_ignored_or_refused() {
	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Want {
		/// Dial the URI the peer named, even one it already serves from.
		Moves,
		/// Keep the current targets.
		Stays,
		Refused,
	}
	use Redirect::{Follow, Ignore, SameHost};
	use Want::{Moves, Refused, Stays};

	let relay = "https://relay.example/";
	let native = "moqt://relay.example/";
	let pinned = |policy, current, uri, want| (policy, current, uri, true, want);
	let any = |policy, current, uri, want| (policy, current, uri, false, want);
	for (policy, current, uri, pin, want) in [
		// Without a URI, or with a policy that ignores it, nothing changes.
		any(Follow, relay, "", Stays),
		any(Ignore, relay, "https://relay.example:5443/", Stays),
		any(Follow, relay, "not a url", Refused),
		any(Ignore, relay, "not a url", Refused),
		// The scheme holds or improves, never weakens.
		any(Follow, relay, "https://other.example/", Moves),
		any(Follow, "http://relay.example/", "https://other.example/", Moves),
		any(Follow, relay, "http://relay.example/", Refused),
		any(Follow, relay, "http://other.example/", Refused),
		any(Follow, relay, "unix:///tmp/moq.sock", Refused),
		// A public endpoint may not send us inward, whatever the scheme, but a local one may stay
		// local.
		any(Follow, relay, "https://127.0.0.1/", Refused),
		any(Follow, relay, "https://[::ffff:127.0.0.1]/", Refused),
		any(Follow, native, "moqt://127.1/", Refused),
		any(Follow, native, "moqt://169.254.169.254/", Refused),
		any(Follow, "https://127.0.0.1:4443/", "https://127.0.0.1:9999/", Moves),
		// `SameHost` moves between ports on the endpoint we chose, but not onto another host.
		any(SameHost, relay, relay, Moves),
		any(SameHost, relay, "https://relay.example:5443/", Moves),
		any(
			SameHost,
			"https://relay.example:4443/",
			"https://relay.example:5443/",
			Moves,
		),
		any(SameHost, relay, "https://other.example/", Refused),
		// A certificate pin verifies only its own host, and a plaintext dial never consulted it.
		pinned(Follow, relay, "https://relay.example:5443/", Moves),
		pinned(Follow, relay, "https://other.example/", Refused),
		pinned(Follow, "tcp://relay.example:1/", "tcp://other.example:1/", Moves),
	] {
		let got = match policy.target(uri, &url(current), pin) {
			Ok(Some(target)) => {
				assert_eq!(target, url(uri));
				Moves
			}
			Ok(None) => Stays,
			Err(Failure::Refused(_)) => Refused,
			Err(err) => panic!("{policy:?} {current} -> {uri}: {err}"),
		};
		assert_eq!(got, want, "{policy:?} {current} -> {uri}, pinned: {pin}");
	}
}

/// The reachability guard reads the URL, so it cannot see a local address
/// hiding behind a hostname: any name the peer controls can carry an A record
/// for loopback or a private range, and a second lookup at dial time may answer
/// differently anyway. The default policy is what closes that, by refusing to
/// let a peer name a host at all.
#[test]
fn a_peer_named_host_is_refused_by_default() {
	let public = url("https://relay.example/");
	let rebindable = url("https://rebind.attacker.example/");
	assert!(!is_local(&rebindable), "a hostname is never classified as local");
	assert_eq!(
		Redirect::Follow.target(rebindable.as_str(), &public, false).unwrap(),
		Some(rebindable.clone()),
		"Follow is explicit trust: it dials the name the peer chose"
	);

	assert_eq!(Redirect::default(), Redirect::SameHost);
	assert_eq!(super::super::Handover::default().redirect, Redirect::SameHost);
	assert!(
		matches!(
			Redirect::default().target(rebindable.as_str(), &public, false),
			Err(Failure::Refused(_))
		),
		"a peer-named host is refused without resolving it"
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
