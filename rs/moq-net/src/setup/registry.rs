#[test]
fn compatibility_streams() {
	let legacy = &crate::registry::LITE["legacyBidi"];
	assert_eq!(legacy["ClientCompat"], super::CLIENT_SETUP);
	assert_eq!(legacy["ServerCompat"], super::SERVER_SETUP);
}
