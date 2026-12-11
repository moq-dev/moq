use super::*;

#[test]
fn an_unknown_code_does_not_gain_a_lite_meaning() {
	assert_eq!(to_session_code(&SessionError::Unsupported), 0x30);
	assert_eq!(SessionError::from_code(0x30), SessionError::Unsupported);
	assert_eq!(to_session_code(&SessionError::Expired), 0x18);
	for code in 0x30..=0x3f {
		assert_eq!(to_session_code(&SessionError::Unknown(code)), 0x1);
	}
	assert_eq!(to_session_code(&SessionError::Unknown(0x20)), 0x20);
	assert_eq!(to_session_code(&SessionError::App(7)), 64 + 7);
}
