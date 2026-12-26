use super::*;

/// Minted alike on two links, two publishers are told apart past them, and one stays itself.
#[test]
fn a_minted_identity_is_its_links_own() {
	let minted = crate::identity::decoded("1", true).unwrap();
	let [one, two] = [Salt::default(), Salt::default()];
	let seen = one.scope(minted.clone());
	assert!(seen.is_minted());
	assert_eq!(seen, one.scope(minted.clone()));
	assert_ne!(seen, two.scope(minted.clone()));
	assert_ne!(seen, one.scope(crate::identity::decoded("2", true).unwrap()));
	assert_ne!(seen, minted);
}

/// One a publisher chose is the same on every link, whatever it reads.
#[test]
fn a_chosen_identity_is_kept() {
	let chosen: Identity = "1".parse().unwrap();
	assert_eq!(Salt::default().scope(chosen.clone()), chosen);
}
