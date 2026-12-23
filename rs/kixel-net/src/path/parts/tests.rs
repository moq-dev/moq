use super::*;

#[test]
fn splits_only_at_unescaped_separators() {
	for (path, want) in [
		("", &[][..]),
		("a", &["a"]),
		("a/b/c", &["a", "b", "c"]),
		(r"a\/b", &[r"a\/b"]),
		(r"a\\/b", &[r"a\\", "b"]),
		(r"a\\\/b", &[r"a\\\/b"]),
		(r"\/", &[r"\/"]),
		(r"\//\/", &[r"\/", r"\/"]),
		(r"x\/\/y/z\\", &[r"x\/\/y", r"z\\"]),
		// Empty segments are yielded, not dropped: validation is the caller's.
		("/a//b/", &["", "a", "", "b", ""]),
	] {
		let forward: Vec<_> = parts(path).collect();
		assert_eq!(forward, want, "{path:?}");
		let mut backward: Vec<_> = parts(path).rev().collect();
		backward.reverse();
		assert_eq!(backward, want, "{path:?} from the back");
	}
}

// `moq-auth`, `@moq/auth`, and `@moq/net` replay this fixture too.
#[test]
fn splits_the_parity_fixture() {
	let cases: Vec<(String, Vec<String>)> =
		serde_json::from_str(include_str!("../../../../moq-auth/tests/path-parts.json")).expect("a malformed fixture");
	for (path, want) in &cases {
		assert_eq!(&parts(path).collect::<Vec<_>>(), want, "{path:?}");
	}
}

#[test]
fn walks_from_both_ends_at_once() {
	let mut walk = parts(r"a/b\/c/d/e");
	assert_eq!(walk.next(), Some("a"));
	assert_eq!(walk.next_back(), Some("e"));
	assert_eq!(walk.next(), Some(r"b\/c"));
	assert_eq!(walk.next_back(), Some("d"));
	assert_eq!(walk.next(), None);
	assert_eq!(walk.next_back(), None);
}

#[test]
fn rejoining_the_parts_gives_back_the_path() {
	let mut texts = vec![String::new()];
	for _ in 0..8 {
		texts = texts
			.iter()
			.flat_map(|text| ['a', '/', '\\'].map(|c| format!("{text}{c}")))
			.collect();
		for text in &texts {
			let joined = parts(text).collect::<Vec<_>>().join("/");
			assert_eq!(&joined, text);
		}
	}
}

#[test]
fn unescapes_content() {
	assert_eq!(unescape(r"\\"), r"\");
	assert_eq!(unescape(r"\/"), "/");
	assert_eq!(unescape("caf\u{e9}\\/\\\\x"), "caf\u{e9}/\\x");
	assert!(matches!(unescape("plain"), Cow::Borrowed("plain")));
	assert!(matches!(escape("plain"), Cow::Borrowed("plain")));
	for content in ["", "/", r"\", r"a/\b", r"\\//", "caf\u{e9}/"] {
		let segment = escape(content);
		assert!(is_segment(&segment), "{segment:?}");
		assert_eq!(parts(&segment).count(), usize::from(!content.is_empty()));
		assert_eq!(unescape(&segment), content);
	}
}

#[test]
fn recognizes_escaped_segments() {
	for good in ["a", r"a\/b", r"\\", r"\/", r"a\\\/b", "*"] {
		assert!(is_segment(good), "{good:?}");
	}
	for bad in ["a/b", r"a\", r"a\b", r"\*", "/", r"a\\\"] {
		assert!(!is_segment(bad), "{bad:?}");
	}
}
