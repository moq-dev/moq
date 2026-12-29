//! Compares the translation of every script with what Rattle's interpreter answered.

mod cases;

#[test]
fn net_cases() {
	cases::agree("net_cases", ietf_cases::net_cases);
}

#[test]
fn peer_cases() {
	cases::agree("peer_cases", ietf_cases::peer_cases);
}

#[test]
fn codec_cases() {
	cases::agree("codec_cases", ietf_cases::codec_cases);
}
