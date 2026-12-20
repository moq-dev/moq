use super::*;

#[test]
fn every_version_round_trips() {
	let version = Version::Draft22;
	let mut params = super::super::Parameters::default();
	assert!(!from_setup(&params, version));
	into_setup(&mut params, version);
	assert!(from_setup(&params, version));
}
