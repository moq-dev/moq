#[test]
fn version_limit() {
	assert_eq!(crate::registry::LITE["limits"]["MAX_VERSIONS"], super::MAX_VERSIONS);
}
