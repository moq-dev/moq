//! Compares the translation of every script with what Rattle's interpreter answered.

mod cases;

#[test]
fn codec_cases() {
	cases::agree("codec_cases", lite07_cases::codec_cases);
}

#[test]
fn talk_cases() {
	cases::agree("talk_cases", lite07_cases::talk_cases);
}
