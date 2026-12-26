#[test]
fn reason_limit() {
	assert_eq!(crate::registry::LITE["limits"]["MAX_REASON"], super::MAX_REASON);
}
