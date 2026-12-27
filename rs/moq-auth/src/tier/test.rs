use super::*;

#[test]
fn accepts_slash_joined_names() {
	for tier in ["", "edge", "region/sjc", "a.b_c-D/9"] {
		validate(tier).unwrap();
	}
}

#[test]
fn bounds_the_whole_label_including_slashes() {
	let mut tier = format!("a/{}", "b".repeat(62));
	validate(&tier).unwrap();
	tier.push('c');
	assert!(matches!(validate(&tier), Err(crate::Error::InvalidTier(bad)) if bad == tier));
}

#[test]
fn refuses_anything_a_label_would_have_to_escape() {
	for tier in [
		"a\"b", "a\\b", "a\nb", "a b", "/edge", "edge/", "a//b", "é", "a}b", "a,b", "a=b",
	] {
		assert!(
			matches!(validate(tier), Err(crate::Error::InvalidTier(ref bad)) if bad == tier),
			"{tier:?}"
		);
	}
}
