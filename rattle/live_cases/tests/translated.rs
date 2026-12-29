//! Compares the translation of each script with what Rattle's interpreter answered.

mod cases;

#[test]
fn track_cases() {
	cases::agree("track_cases", live_cases::track_cases);
}

#[test]
fn datagram_cases() {
	cases::agree("datagram_cases", live_cases::datagram_cases);
}
