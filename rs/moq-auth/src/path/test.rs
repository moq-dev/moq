use super::*;

#[test]
fn test_validate() {
	for root in [
		"",
		"foo",
		"foo/bar",
		r"a\\b",
		r"a\/b",
		".hidden/x",
		r"a\/",
		r"\/",
		r"a\//b",
	] {
		assert!(validate(root).is_ok(), "{root:?}");
	}
	let long = "a".repeat(MAX_BYTES + 1);
	for root in [
		"/",
		"/foo",
		"foo/",
		"foo//bar",
		r"a\b",
		r"a\",
		r"a\///b",
		r"\//",
		long.as_str(),
	] {
		assert!(matches!(validate(root), Err(crate::Error::InvalidRoot(_))), "{root:?}");
	}
	assert!(validate(&long[1..]).is_ok());
}

#[test]
fn test_strip_prefix() {
	assert_eq!(strip_prefix("foo/bar", ""), Some("foo/bar"));
	assert_eq!(strip_prefix("foo/bar", "foo"), Some("bar"));
	assert_eq!(strip_prefix("foo/bar", "foo/bar"), Some(""));
	assert_eq!(strip_prefix("foobar", "foo"), None);
	assert_eq!(strip_prefix("foo", "bar"), None);
	assert_eq!(strip_prefix(r"a\/b/c", r"a\/b"), Some("c"));
	// `a\` ends inside the segment `a\/b`.
	assert_eq!(strip_prefix(r"a\/b", r"a\"), None);
}

// Every ordered pair of `tests/path-parts.json`, which `@moq/auth`, `kixel-net`, and `@moq/net`
// replay too. Joining the parts left over loses a lone empty one, as `strip_prefix` does.
#[test]
fn test_strip_prefix_parity_fixture() {
	let cases: Vec<(String, Vec<String>)> =
		serde_json::from_str(include_str!("../../tests/path-parts.json")).expect("a malformed fixture");
	for (path, path_parts) in &cases {
		for (prefix, prefix_parts) in &cases {
			let want = path_parts
				.strip_prefix(prefix_parts.as_slice())
				.map(|rest| rest.join("/"));
			assert_eq!(strip_prefix(path, prefix), want.as_deref(), "{prefix:?} from {path:?}");
		}
	}
}
