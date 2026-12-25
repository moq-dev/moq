use super::*;

fn prefix(text: &str) -> Prefix {
	text.parse().unwrap()
}

fn prefixes(texts: &[&str]) -> Prefixes {
	texts.iter().map(|text| prefix(text)).collect()
}

#[test]
fn refuses_every_wildcard_loudly() {
	for text in ["**", "*", "a/**", "a/*", "cam-*.hang", "a*", "*/chat", "**/a", r"a\*"] {
		let err = text.parse::<Prefix>().unwrap_err();
		assert_eq!(err, InvalidPrefix::Wildcard(text.to_string()), "{text}");
	}
	assert!(
		InvalidPrefix::Wildcard("**".into())
			.to_string()
			.contains("empty prefix")
	);
	assert!(
		InvalidPrefix::Wildcard("anon/**".into())
			.to_string()
			.contains("`anon` covers")
	);
	assert!(
		InvalidPrefix::Wildcard("a/*/b".into())
			.to_string()
			.contains("holds a wildcard")
	);
}

#[test]
fn refuses_what_is_not_a_path() {
	for text in ["/a", "a/", "a//b", r"a\", r"a\b"] {
		assert!(
			matches!(
				text.parse::<Prefix>(),
				Err(InvalidPrefix::EmptySegment | InvalidPrefix::InvalidSegment(_))
			),
			"{text}"
		);
	}
	let deep = ["a"; Path::MAX_PARTS + 1].join("/");
	assert!(deep.parse::<Prefix>().is_err());
	assert!(["a"; Path::MAX_PARTS].join("/").parse::<Prefix>().is_ok());
	assert!(prefix("").is_empty());
	assert_eq!(prefix(r"a\/b/c\\").as_str(), r"a\/b/c\\");
}

#[test]
fn bounds_the_bytes_parsed_or_rooted() {
	for text in ["a".repeat(Path::MAX_BYTES), "é".repeat(Path::MAX_BYTES / 2)] {
		assert_eq!(prefix(&text).as_str(), text);
		assert_eq!(format!("{text}a").parse::<Prefix>(), Err(InvalidPrefix::TooLong));
		assert_eq!(prefix("a").rooted(&text), Err(InvalidPrefix::TooLong));
		assert_eq!(Prefix::all().rooted(&text).unwrap().as_str(), text);
	}
	// The separator counts too.
	let half = prefix(&"é".repeat(1024));
	assert_eq!(half.rooted(&"a".repeat(2047)).unwrap().as_str().len(), Path::MAX_BYTES);
	assert_eq!(half.rooted(&"a".repeat(2048)), Err(InvalidPrefix::TooLong));
}

#[test]
fn covers_its_subtree_by_segment() {
	let room = prefix("room");
	assert!(room.matches("room"));
	assert!(room.matches("room/alice"));
	assert!(!room.matches("roomy"));
	assert!(!room.matches("room-b/x"));
	assert!(!room.matches(""));
	assert!(Prefix::all().matches(""));
	assert!(Prefix::all().matches("anything/at/all"));
	// An escaped `/` never splits a segment.
	assert!(!prefix("a").matches(r"a\/b"));
	assert!(prefix(r"a\/b").matches(r"a\/b/c"));
	assert!(prefix(r"a\\").matches(r"a\\/b"));
	assert!(!prefix(r"a\/").matches(r"a\/b"));
	assert!(prefix("room/a").overlaps("room"));
	assert!(room.overlaps("room/a"));
	assert!(!prefix("a").overlaps("b"));
	// A path no prefix can spell still has an answer.
	assert!(room.overlaps("room/cam-*"));
}

#[test]
fn sorts_a_subtree_right_after_its_prefix() {
	let mut sorted = [prefix("a/b"), prefix("a-b"), prefix("a"), prefix("a/b/c"), prefix("")];
	sorted.sort();
	let texts: Vec<_> = sorted.iter().map(Prefix::as_str).collect();
	assert_eq!(texts, ["", "a", "a/b", "a/b/c", "a-b"]);
}

#[test]
fn collecting_reduces_and_sorts() {
	assert_eq!(prefixes(&["a/b", "a-b", "a", "c/d"]), prefixes(&["c/d", "a-b", "a"]));
	assert_eq!(prefixes(&["a/b", "", "c"]), Prefixes::all());
	assert_eq!(prefixes(&["b", "a", "a"]).len(), 2);
	let set = prefixes(&["b", "a/x", "a-b"]);
	let texts: Vec<_> = set.iter().map(Prefix::as_str).collect();
	assert_eq!(texts, ["a/x", "a-b", "b"]);
}

#[test]
fn insert_drops_what_it_covers() {
	let mut set = prefixes(&["a/b", "a/c", "a-b", "b"]);
	assert!(!set.insert(prefix("a/b/x")));
	assert!(set.insert(prefix("a")));
	assert_eq!(set, prefixes(&["a", "a-b", "b"]));
	assert!(set.insert(prefix("")));
	assert_eq!(set, Prefixes::all());
}

#[test]
fn queries_any_member() {
	let set = prefixes(&["a/b", "c"]);
	assert!(set.matches("a/b/x"));
	assert!(set.matches("c"));
	assert!(!set.matches("a"));
	assert!(!set.matches("a/bc"));
	assert!(set.matches("c/d"));
	assert!(set.overlaps("a"));
	assert!(set.overlaps("a/b/c"));
	assert!(set.overlaps(""));
	assert!(!set.overlaps("a/c"));
	assert!(!set.overlaps("b"));
	assert!(Prefixes::all().overlaps("z"));
	assert!(!Prefixes::new().matches(""));
	assert!(!Prefixes::new().overlaps(""));
}

#[test]
fn covers_and_intersects() {
	let wide = prefixes(&["a", "b/c"]);
	assert!(wide.covers(&prefixes(&["a/x", "b/c/d"])));
	assert!(!wide.covers(&prefixes(&["a/x", "b"])));
	assert!(wide.covers(&Prefixes::new()));
	assert!(!Prefixes::new().covers(&wide));
	assert_eq!(wide.intersect(&prefixes(&["a/x", "b", "z"])), prefixes(&["a/x", "b/c"]));
	assert_eq!(wide.intersect(&Prefixes::all()), wide);
	assert!(wide.intersect(&prefixes(&["z"])).is_empty());
}

#[test]
fn rebases_and_roots() {
	let set = prefixes(&["a/b", "c"]);
	assert_eq!(set.rebase("a"), prefixes(&["b"]));
	assert_eq!(set.rebase("c/d"), Prefixes::all());
	assert_eq!(set.rebase(""), set);
	assert!(set.rebase("x").is_empty());
	assert_eq!(set.rooted("r").unwrap(), prefixes(&["r/a/b", "r/c"]));
	assert_eq!(Prefixes::all().rooted("r").unwrap(), prefixes(&["r"]));
	assert!(set.rooted("*").is_err());
	let deep = ["a"; Path::MAX_PARTS].join("/");
	assert!(set.rooted(&deep).is_err());
	assert_eq!(set.rooted("r").unwrap().rebase("r"), set);
	// A root is normalized like a broadcast path.
	assert_eq!(set.rebase("/a//"), prefixes(&["b"]));
	assert_eq!(set.rooted("/r//s/").unwrap(), prefixes(&["r/s/a/b", "r/s/c"]));
	// A root ending inside an escape is no segment of a prefix.
	let escaped = prefixes(&[r"a\/b"]);
	assert!(escaped.rebase(r"a\").is_empty());
	assert_eq!(escaped.rebase(r"a\/b"), Prefixes::all());
}

#[test]
fn serde_round_trips_reduced_and_refuses_wildcards() {
	let set: Prefixes = serde_json::from_str(r#"["a/b", "a", "c"]"#).unwrap();
	assert_eq!(serde_json::to_string(&set).unwrap(), r#"["a","c"]"#);
	let err = serde_json::from_str::<Prefixes>(r#"["a/**"]"#).unwrap_err().to_string();
	assert!(err.contains("`a` covers"), "{err}");
}

/// Counted as listed, before reducing, so both languages refuse the same lists.
#[test]
fn serde_bounds_the_prefixes_listed() {
	let read = |count: usize| {
		let texts: Vec<_> = (0..count).map(|i| format!("a{}", i / 2)).collect();
		serde_json::from_value::<Prefixes>(serde_json::json!(texts))
	};
	assert_eq!(read(1024).unwrap().len(), 512);
	let err = read(1025).unwrap_err().to_string();
	assert!(err.contains("more than 1024 prefixes"), "{err}");
}

#[test]
fn normalizes_a_path_it_is_asked_about() {
	let accent = prefix("é");
	let set = prefixes(&["é", "a/ü"]);
	for path in ["é", "/é", "é/", "//é//x", "é//x/"] {
		assert!(accent.matches(path), "{path}");
		assert!(set.matches(path), "{path}");
		assert!(set.overlaps(path), "{path}");
	}
	for path in ["/a", "a/", "//a//"] {
		assert!(!set.matches(path), "{path}");
		assert!(set.overlaps(path), "{path}");
		assert!(prefix("a/ü").overlaps(path), "{path}");
	}
	assert!(set.matches("/a//ü/"));
	assert!(!set.matches("/éa"));
	assert!(!set.overlaps("/ü"));
	// Slashes collapse, but an escaped `/` still never splits a segment.
	assert!(!prefix("a").matches(r"/a\/b"));
	assert!(!prefix(r"a\/b").overlaps(r"a\"));
	assert!(prefix(r"a\/b").overlaps(r"/a\/b//"));
}

/// Over every short path built from separators, escapes, and multi-byte characters, a
/// query never panics, answers as it does for the path normalized, and agrees with each
/// member alone.
#[test]
fn agrees_with_members_on_any_path() {
	let pieces = ["", "/", "a", "é", r"\/", r"\\", r"\"];
	let mut paths = vec![String::new()];
	for _ in 0..4 {
		let longer: Vec<String> = paths
			.iter()
			.flat_map(|path| pieces.iter().map(move |piece| format!("{path}{piece}")))
			.collect();
		paths.extend(longer);
	}
	paths.sort();
	paths.dedup();
	let members = ["", "a", "é", "a/é", "é/a", r"a\/é", r"\\", "é/é"];
	let sets: Vec<Prefixes> = (0..1u32 << members.len())
		.step_by(7)
		.map(|mask| {
			(0..members.len())
				.filter(|bit| mask & (1 << bit) != 0)
				.map(|bit| prefix(members[bit]))
				.collect()
		})
		.collect();
	for path in &paths {
		let normal = normalize(path);
		for member in members.map(prefix) {
			assert_eq!(member.matches(path), member.matches(&normal), "{member:?} {path}");
			assert_eq!(member.overlaps(path), member.overlaps(&normal), "{member:?} {path}");
		}
		for set in &sets {
			assert_eq!(
				set.matches(path),
				set.iter().any(|member| member.matches(path)),
				"{set:?} {path}"
			);
			assert_eq!(
				set.overlaps(path),
				set.iter().any(|member| member.overlaps(path)),
				"{set:?} {path}"
			);
		}
	}
}

/// Every operation agrees with a brute-force reading over a small universe of paths.
#[test]
fn agrees_with_brute_force() {
	let universe = ["", "a", "a/b", "a/b/c", "a/c", "a-b", "b", "b/a"];
	let paths: Vec<&str> = universe.to_vec();
	// Every subset of a few members.
	let members = ["", "a", "a/b", "a-b", "b/a"];
	let sets: Vec<Prefixes> = (0..1u32 << members.len())
		.map(|mask| {
			(0..members.len())
				.filter(|bit| mask & (1 << bit) != 0)
				.map(|bit| prefix(members[bit]))
				.collect()
		})
		.collect();
	let covered = |set: &Prefixes| -> Vec<&str> { paths.iter().copied().filter(|path| set.matches(path)).collect() };
	let brute = |set: &Prefixes, path: &str| set.iter().any(|member| member.matches(path));
	for a in &sets {
		for path in &paths {
			assert_eq!(a.matches(path), brute(a, path), "{a:?} {path}");
			let p = prefix(path);
			let beneath: Vec<_> = paths.iter().filter(|other| p.matches(other)).collect();
			// Covering a path covers its whole subtree.
			assert_eq!(
				a.matches(path),
				beneath.iter().all(|other| brute(a, other)),
				"{a:?} covers {path}"
			);
			assert_eq!(
				a.overlaps(path),
				beneath.iter().any(|other| brute(a, other)),
				"{a:?} overlaps {path}"
			);
		}
		for b in &sets {
			let both = a.intersect(b);
			let want: Vec<&str> = paths
				.iter()
				.copied()
				.filter(|path| brute(a, path) && brute(b, path))
				.collect();
			assert_eq!(covered(&both), want, "{a:?} & {b:?}");
			let a_paths = covered(a);
			assert_eq!(
				a.covers(b),
				covered(b).iter().all(|path| a_paths.contains(path)),
				"{a:?} covers {b:?}"
			);
		}
	}
}
