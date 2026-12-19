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
