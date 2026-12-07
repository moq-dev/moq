use super::*;

#[test]
fn lite_priority_is_offset() {
	assert_eq!(to_wire(0), 128);
	assert_eq!(to_wire(i8::MIN), 0);
	assert_eq!(to_wire(i8::MAX), u8::MAX);
	assert_eq!(from_wire(128), 0);
	assert!((i8::MIN..i8::MAX).all(|priority| to_wire(priority) < to_wire(priority + 1)));
}

#[test]
fn priority_round_trips() {
	assert!((i8::MIN..=i8::MAX).all(|priority| from_wire(to_wire(priority)) == priority));
	assert!((0u8..=u8::MAX).all(|priority| to_wire(from_wire(priority)) == priority));
}
