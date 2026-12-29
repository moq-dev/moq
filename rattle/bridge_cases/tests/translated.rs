//! Compares the translation of every script with what Rattle's interpreter answered.

mod cases;

#[test]
fn relay_cases() {
	cases::agree("relay_cases", bridge_cases::relay_cases);
}
