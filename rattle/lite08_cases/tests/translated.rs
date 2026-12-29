//! Compares the translation of every script with what Rattle's interpreter answered.

mod cases;

#[test]
fn session_cases() {
	cases::agree("session_cases", |bytes| {
		let answer = lite08_cases::session_cases(bytes);
		assert_ne!(answer, 0, "it leaked");
		answer
	});
}

#[test]
fn wire_cases() {
	cases::agree("wire_cases", lite08_cases::wire_cases);
}
