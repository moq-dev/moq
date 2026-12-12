use super::*;

#[test]
fn declared_option_negotiates() {
	let mut params = super::super::Parameters::default();
	assert!(!from_setup(&params));
	into_setup(&mut params);
	assert!(from_setup(&params));
}
