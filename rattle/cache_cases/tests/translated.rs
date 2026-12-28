//! Compares the translation of every script with what Rattle's interpreter answered.

mod cases;

#[test]
fn group_cases() {
	cases::agree("group_cases", cache_cases::group_cases);
}

#[test]
fn fetch_cases() {
	cases::agree("fetch_cases", cache_cases::fetch_cases);
}
