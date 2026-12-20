use super::*;

#[test]
fn ietf_priority_is_lower_first() {
	assert_eq!(from_wire(0), i8::MAX);
	assert_eq!(from_wire(u8::MAX), i8::MIN);
	assert_eq!(to_wire(i8::MAX), 0);
	assert_eq!(to_wire(i8::MIN), u8::MAX);
	assert!((0u8..u8::MAX).all(|priority| from_wire(priority) > from_wire(priority + 1)));
}

/// The unset default goes out as 127, and an omitted priority ranks one step below it.
#[test]
fn unset_is_127() {
	assert_eq!(to_wire(0), 127);
	assert_eq!(from_wire(127), 0);
	assert_eq!(from_wire(DEFAULT_WIRE), -1);
}

/// One urgency on both wires: the IETF byte mirrors the moq-lite byte.
#[test]
fn mirrors_lite() {
	for priority in i8::MIN..=i8::MAX {
		assert_eq!(to_wire(priority), u8::MAX - crate::lite::priority::to_wire(priority));
	}
}

#[test]
fn priority_round_trips() {
	assert!((i8::MIN..=i8::MAX).all(|priority| from_wire(to_wire(priority)) == priority));
	assert!((0u8..=u8::MAX).all(|priority| to_wire(from_wire(priority)) == priority));
}
