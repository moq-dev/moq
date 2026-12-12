use super::*;

/// The first delta is the absolute Object ID and each later one counts past the prior.
#[test]
fn resolves_ids_and_gaps() {
	assert_eq!(next_object_id(None, 6).unwrap(), 6);
	assert_eq!(next_object_id(Some(6), 0).unwrap(), 7);
	assert_eq!(next_object_id(Some(6), 2).unwrap(), 9);
}

/// The running ID is bounded, and the draft makes an overflow a protocol violation
/// rather than something to wrap.
#[test]
fn rejects_an_overflow() {
	assert!(matches!(
		next_object_id(Some(u64::MAX), 0),
		Err(Error::Session(SessionError::ProtocolViolation))
	));
}
