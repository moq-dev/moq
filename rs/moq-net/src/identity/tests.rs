use super::*;

#[test]
fn random_is_fresh_and_round_trips() {
	let identity = Identity::random();
	assert_ne!(identity, Identity::random());
	assert_eq!(identity.as_str().parse::<Identity>().unwrap(), identity);
	assert!("".parse::<Identity>().is_err());
	assert!(!identity.is_minted());
}

#[test]
fn text_never_builds_a_minted_identity() {
	let minted = Identity::minted();
	assert!(minted.is_minted());
	let named: Identity = minted.as_str().parse().unwrap();
	assert!(!named.is_minted());
	assert_ne!(named, minted, "the same text, named, is another identity");
	assert!(!"~tilde".parse::<Identity>().unwrap().is_minted());
	assert_eq!(Identity::decoded(minted.as_str(), true).unwrap(), minted);
	assert!(Identity::decoded("", true).is_err());
}

#[test]
fn caps_at_256_utf8_bytes() {
	let full = "é".repeat(128);
	assert_eq!(full.parse::<Identity>().unwrap().as_str(), full);
	assert!(format!("{full}a").parse::<Identity>().is_err());
	assert!(Identity::try_from(format!("{full}a")).is_err());
	assert!(Identity::decoded(&format!("{full}a"), true).is_err());
}
