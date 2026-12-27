use super::*;

#[test]
fn default_versions_prefer_lite_07() {
	let newest = Version::lite(lite::Version::Lite07);
	assert_eq!(newest.alpn(), "moq-lite-07");
	assert_eq!(newest.to_string(), "moq-lite-07");
	assert_eq!("moq-lite-07".parse::<Version>(), Ok(newest));
	assert_eq!(Versions::default().iter().next(), Some(&newest));
	assert_eq!(Versions::default().alpns().first(), Some(&newest.alpn()));
	assert_eq!(ALPNS.first(), Some(&newest.alpn()));

	// Older versions remain the fallback.
	assert!(Versions::default().contains(&Version::lite(lite::Version::Lite06)));
}

#[test]
fn capabilities() {
	// Keep the same expectations as @moq/net's connection tests, including opt-in drafts.
	let all = Versions::from(Version::ALL.to_vec());
	let supporting = |requires: fn(&Version) -> bool| {
		all.supporting(requires)
			.unwrap()
			.iter()
			.map(Version::as_str)
			.collect::<Vec<_>>()
	};
	assert_eq!(supporting(Version::has_auth), ["moq-lite-07"]);
	assert_eq!(supporting(Version::has_identity), ["moq-lite-07"]);
	assert_eq!(supporting(Version::has_hidden), ["moq-lite-07"]);
	assert_eq!(
		supporting(Version::has_setup_token),
		[
			"moq-lite-07",
			"moq-transport-23",
			"moq-transport-22",
			"moq-transport-20",
			"moq-transport-18"
		]
	);
	assert_eq!(
		supporting(Version::has_request_path),
		[
			"moq-lite-07",
			"moq-lite-06",
			"moq-lite-05",
			"moq-transport-23",
			"moq-transport-22",
			"moq-transport-20",
			"moq-transport-18"
		]
	);
}

#[test]
fn supporting_preserves_preference_and_opt_in() {
	let opt_in = Version::ietf(ietf::Version::Draft23);
	let defaults = Versions::default().supporting(Version::has_setup_token).unwrap();
	assert!(!defaults.contains(&opt_in));

	let older = Version::ietf(ietf::Version::Draft18);
	let custom = Versions::from([older, Version::lite(lite::Version::Lite06), opt_in]);
	let filtered = custom
		.supporting(|v| v.has_request_path() && v.has_setup_token())
		.unwrap();
	assert!(filtered.iter().copied().eq([older, opt_in]));
	assert!(custom.supporting(Version::has_auth).is_none());
}

#[test]
fn wip_identifiers_are_unknown() {
	assert!("moq-lite-07-wip".parse::<Version>().is_err());
	assert!("moq-lite-06-wip".parse::<Version>().is_err());
	assert!(!ALPNS.contains(&"moq-lite-07-wip"));
}

#[test]
fn table_round_trips() {
	for &version in Version::ALL {
		assert_eq!(Version::from_code(version.code()), Some(version));
		assert_eq!(version.as_str().parse::<Version>(), Ok(version));
	}
}

#[test]
fn pinned_alpns() {
	for &version in Version::ALL {
		let pinned = Version::pinned(version.alpn());
		match version.alpn() {
			// The shared `moql` ALPN negotiates its version in SETUP.
			ALPN_LITE => assert_eq!(pinned, None),
			_ => assert_eq!(pinned, Some(version)),
		}
	}
	assert_eq!(Version::pinned("h3"), None);
}
