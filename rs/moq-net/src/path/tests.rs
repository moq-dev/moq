use super::*;

fn p(s: &str) -> Path {
	Path::new(s).unwrap()
}

#[test]
fn test_refuses_empty_segments() {
	for s in ["/", "//", "/foo", "foo/", "/foo/", "foo//bar", "foo/bar/", "a///b"] {
		assert_eq!(Path::new(s), Err(Error::EmptySegment), "accepted {s:?}");
		assert_eq!(
			Path::try_from(s.to_string()),
			Err(Error::EmptySegment),
			"accepted owned {s:?}"
		);
	}

	// The root has no segments, so none of them is empty.
	assert!(Path::new("").unwrap().is_empty());
	assert_eq!(Path::try_from(String::new()).unwrap(), Path::empty());

	// Every constructor agrees on everything else.
	for s in ["foo", "foo/bar", ".hidden/x", "a/../b"] {
		assert_eq!(p(s).as_str(), s);
		assert_eq!(p(s), Path::try_from(s.to_string()).unwrap());
	}
}

#[test]
fn test_refuses_invalid_escapes() {
	for s in [r"\", r"a\", r"\a", r"a\b", r"a\\\b", r"a\\\", r"a\.b/c"] {
		assert_eq!(Path::new(s), Err(Error::InvalidEscape), "accepted {s:?}");
		assert_eq!(Relative::new(s), Err(Error::InvalidEscape), "accepted relative {s:?}");
	}

	// An escape takes exactly the byte after it, so runs of backslashes pair up.
	for s in [r"\\", r"a\/b", r"\/a", r"a\\/b", r"a\\\/b", r"\\\\"] {
		assert_eq!(p(s).as_str(), s);
	}
}

#[test]
fn test_an_escaped_separator_is_content() {
	// An escaped `/` neither ends nor empties a segment, wherever it sits.
	for s in [r"\/a", r"\/\/a", r"a/\/b"] {
		assert_eq!(p(s).as_str(), s, "refused {s:?}");
		assert!(p(s).parts().all(|part| !part.is_empty()), "{s:?}");
	}
	// TEMPORARY MIGRATION, delete at the next version cut and move these up: the previous
	// release would trim or collapse the bare `/` an escaped one leaves at an end or
	// doubled, re-spelling the path, so they are refused until it is gone.
	for s in [r"\/", r"a\/", r"a\//b", r"\/\/", r"a/\/", r"\//a"] {
		assert_eq!(Path::new(s), Err(Error::EmptySegment), "accepted {s:?}");
	}
	// A bare one beside it still does.
	for s in [r"a\///b", r"/\/", r"\//", r"a\\/", r"\\//a"] {
		assert_eq!(Path::new(s), Err(Error::EmptySegment), "accepted {s:?}");
	}

	let path = p(r"room/a\/b/.c\/d");
	assert_eq!(path.parts().collect::<Vec<_>>(), ["room", r"a\/b", r".c\/d"]);
	assert!(path.has_prefix(&p(r"room/a\/b")));
	assert!(!path.has_prefix(&p("room/a")));
	assert_eq!(path.strip_prefix(&p(r"room/a\/b")), Some(p(r".c\/d")));
	assert!(path.is_hidden());
	// No field starts with `.`, so nothing hides.
	assert!(!p(r"a\/.b").is_hidden());
	assert_eq!(
		path.parts().map(|part| unescape(part).into_owned()).collect::<Vec<_>>(),
		["room", "a/b", ".c/d"]
	);
}

#[test]
#[should_panic(expected = "empty segment")]
fn test_from_static_refuses_empty_segments() {
	Path::from_static("a//b");
}

#[test]
fn test_decode_refuses_empty_segments() {
	use crate::lite::Version;

	for s in ["/foo", "foo/", "foo//bar"] {
		let mut buf = Vec::new();
		Encoder::new(&mut buf, Version::Lite04.into()).string(s).unwrap();
		assert!(matches!(
			crate::coding::decode_buf(&mut bytes::Bytes::from(buf), Version::Lite04, |r, v| Path::decode(r, v)),
			Err(DecodeError::InvalidValue)
		));
	}
}

#[test]
fn test_has_prefix() {
	let path = p("foo/bar/baz");

	assert!(path.has_prefix(&Path::empty()));
	assert!(path.has_prefix(&p("foo")));
	assert!(path.has_prefix(&p("foo/bar")));
	assert!(path.has_prefix(&p("foo/bar/baz")));

	// Only whole segments match.
	assert!(!path.has_prefix(&p("f")));
	assert!(!path.has_prefix(&p("fo")));
	assert!(!path.has_prefix(&p("foo/b")));
	assert!(!path.has_prefix(&p("foo/ba")));
	assert!(!path.has_prefix(&p("foo/bar/ba")));
	assert!(!p("foobar").has_prefix(&p("foo")));
	assert!(p("foobar").has_prefix(&p("foobar")));

	// The root prefixes everything, and is prefixed only by itself.
	assert!(Path::empty().has_prefix(&Path::empty()));
	assert!(!Path::empty().has_prefix(&p("foo")));
}

#[test]
fn test_strip_prefix() {
	let path = p("foo/bar/baz");

	assert_eq!(path.strip_prefix(&Path::empty()).unwrap().as_str(), "foo/bar/baz");
	assert_eq!(path.strip_prefix(&p("foo")).unwrap().as_str(), "bar/baz");
	assert_eq!(path.strip_prefix(&p("foo/bar")).unwrap().as_str(), "baz");
	assert_eq!(path.strip_prefix(&p("foo/bar/baz")).unwrap().as_str(), "");

	assert!(path.strip_prefix(&p("fo")).is_none());
	assert!(path.strip_prefix(&p("bar")).is_none());
	assert!(path.strip_prefix(&p("foo/ba")).is_none());
	assert!(p("foobar").strip_prefix(&p("foo")).is_none());

	assert_eq!(Path::empty().strip_prefix(&Path::empty()).unwrap().as_str(), "");
	assert!(Path::empty().strip_prefix(&p("foo")).is_none());
}

#[test]
fn test_head() {
	let path = p("foo/bar/baz");
	assert_eq!(path.head(1), Some(p("foo")));
	assert_eq!(path.head(3), Some(path.clone()));
	assert_eq!(path.head(4), None);
	assert_eq!(Path::empty().head(0), Some(Path::empty()));
	assert_eq!(Path::empty().head(1), None);

	// A long path's head is a valid path of its own.
	let long = p(&format!("{}/tail", "a".repeat(INLINE + 1)));
	assert_eq!(long.head(1).unwrap().as_str(), "a".repeat(INLINE + 1));

	// An escaped `/` is inside its segment, and an escaped `\` before a separator is whole.
	let escaped = p(r"a\/b/c\\/d");
	assert_eq!(escaped.head(1), Some(p(r"a\/b")));
	assert_eq!(escaped.head(2), Some(p(r"a\/b/c\\")));
	assert_eq!(escaped.head(3), Some(escaped.clone()));
	assert_eq!(escaped.head(4), None);
}

#[test]
fn test_join() {
	assert_eq!(p("foo").join(&p("bar")).unwrap().as_str(), "foo/bar");
	assert_eq!(p("foo/bar").join(&p("baz/qux")).unwrap().as_str(), "foo/bar/baz/qux");

	// The root is the identity on either side.
	assert_eq!(p("foo").join(&Path::empty()).unwrap().as_str(), "foo");
	assert_eq!(Path::empty().join(&p("bar")).unwrap().as_str(), "bar");
	assert_eq!(Path::empty().join(&Path::empty()).unwrap().as_str(), "");
}

// A long path shares one allocation through the clone and strip_prefix flow used by
// announce fan-out. A short one is stored inline instead, so its copies share nothing.
#[test]
fn test_long_paths_share_allocation() {
	let path = Path::new("customer/room-0123456789/broadcast").unwrap();

	// Cloning shares the buffer.
	let cloned = path.clone();
	assert_eq!(path.as_str().as_ptr(), cloned.as_str().as_ptr());

	// Stripping a prefix leaving a long rest is offset arithmetic, not a copy.
	let stripped = path.strip_prefix(&Path::from_static("customer")).unwrap();
	assert_eq!(stripped.as_str(), "room-0123456789/broadcast");
	assert_eq!(stripped.as_str().as_ptr(), path.as_str()["customer/".len()..].as_ptr());

	// A short rest moves inline rather than keeping the long buffer alive.
	let short = path
		.strip_prefix(&Path::from_static("customer/room-0123456789"))
		.unwrap();
	assert_eq!(short.as_str(), "broadcast");
	assert!(matches!(short.0, Repr::Inline { .. }));

	// join produces a path whose clones share.
	let joined = path.join(&Path::from_static("alice")).unwrap();
	let joined2 = joined.clone();
	assert_eq!(joined.as_str(), "customer/room-0123456789/broadcast/alice");
	assert_eq!(joined.as_str().as_ptr(), joined2.as_str().as_ptr());
}

#[test]
fn test_inline_boundary() {
	let fits = "a".repeat(INLINE);
	let spills = "a".repeat(INLINE + 1);
	assert!(matches!(Path::new(&fits).unwrap().0, Repr::Inline { .. }));
	assert!(matches!(Path::new(&spills).unwrap().0, Repr::Shared { .. }));

	// A join exactly at the limit stays inline; one byte more spills.
	let half = Path::new(&"b".repeat(INLINE / 2 - 1)).unwrap();
	let joined = half.join(&Path::new(&"c".repeat(INLINE / 2)).unwrap()).unwrap();
	assert_eq!(joined.len(), INLINE);
	assert!(matches!(joined.0, Repr::Inline { .. }));
	assert_eq!(
		joined.as_str(),
		format!("{}/{}", "b".repeat(INLINE / 2 - 1), "c".repeat(INLINE / 2))
	);
	assert!(matches!(
		joined.join(&Path::from_static("d")).unwrap().0,
		Repr::Shared { .. }
	));

	// Multi-byte characters survive the inline copy.
	let wide = Path::new("caf\u{e9}/\u{1f3a5}").unwrap();
	assert!(matches!(wide.0, Repr::Inline { .. }));
	assert_eq!(wide.as_str(), "caf\u{e9}/\u{1f3a5}");
	assert_eq!(
		wide.strip_prefix(&Path::from_static("caf\u{e9}")).unwrap().as_str(),
		"\u{1f3a5}"
	);
}

#[test]
fn test_max_parts() {
	let segments = |n: usize| vec!["a"; n].join("/");
	let deepest = segments(Path::MAX_PARTS);
	let deeper = segments(Path::MAX_PARTS + 1);

	// Every absolute constructor accepts the limit and refuses one segment more.
	assert_eq!(Path::new(&deepest).unwrap().depth(), Path::MAX_PARTS);
	assert_eq!(Path::new(&deeper), Err(Error::TooDeep));
	assert_eq!(Path::try_from(deeper.clone()), Err(Error::TooDeep));

	// Joins and resolution can outgrow both sides.
	let half = Path::new(&segments(Path::MAX_PARTS / 2)).unwrap();
	assert_eq!(half.join(&half).unwrap().depth(), Path::MAX_PARTS);
	assert_eq!(half.join(&Path::new(&deepest).unwrap()), Err(Error::TooDeep));
	let base = Path::new(&deepest).unwrap();
	assert_eq!(base.resolve(&Relative::new("b/c").unwrap()), Err(Error::TooDeep));
	assert_eq!(base.try_resolve(&Relative::new("b/c").unwrap()), None);

	// A relative reference between two 18-part paths walks up and down past the limit,
	// so only the path it resolves to is bounded.
	let from = Path::new(&format!("{}/x", segments(17))).unwrap();
	let to = Path::new(&vec!["b"; 18].join("/")).unwrap();
	let rel = to.relative(&from).expect("a reference between valid paths");
	assert!(rel.as_str().split('/').count() > Path::MAX_PARTS);
	assert_eq!(from.resolve(&rel), Ok(to));
}

#[test]
fn test_max_bytes() {
	let longest = "a".repeat(Path::MAX_BYTES);
	let longer = format!("{longest}b");

	// Every constructor accepts the limit and refuses one byte more.
	assert_eq!(Path::new(&longest).unwrap().len(), Path::MAX_BYTES);
	assert_eq!(Path::new(&longer), Err(Error::TooLong));
	assert_eq!(Path::try_from(longer.clone()), Err(Error::TooLong));
	assert_eq!(Relative::new(&longer), Err(Error::TooLong));

	// So do joins and resolution, which can outgrow both sides.
	let half = Path::new(&"a".repeat(Path::MAX_BYTES / 2)).unwrap();
	let rest = Path::new(&"b".repeat(Path::MAX_BYTES / 2 - 1)).unwrap();
	assert_eq!(half.join(&rest).unwrap().len(), Path::MAX_BYTES);
	assert_eq!(half.join(&Path::new(&format!("{rest}b")).unwrap()), Err(Error::TooLong));
	let rel = Relative::new(&format!("x/{rest}b")).unwrap();
	assert_eq!(
		Path::new(&format!("{half}/y")).unwrap().resolve(&rel),
		Err(Error::TooLong)
	);
	assert_eq!(Path::new(&format!("{half}/y")).unwrap().try_resolve(&rel), None);

	// A suffix at the deepest offset still shares the buffer.
	let tail = "c".repeat(INLINE + 1);
	let head = "a".repeat(Path::MAX_BYTES - tail.len() - 1);
	let path = Path::new(&format!("{head}/{tail}")).unwrap();
	let at = path.strip_prefix(&Path::new(&head).unwrap()).unwrap();
	assert_eq!(at.as_str(), tail);
	assert_eq!(at.as_str().as_ptr(), path.as_str()[head.len() + 1..].as_ptr());
}

#[test]
#[should_panic(expected = "longer than")]
fn test_from_static_too_long() {
	// A static rather than a leaked string, which Miri would report.
	static LITERAL: [u8; Path::MAX_BYTES + 1] = [b'a'; Path::MAX_BYTES + 1];
	Path::from_static(std::str::from_utf8(&LITERAL).unwrap());
}

#[test]
fn test_from_static_borrows() {
	const LITERAL: &str = "static/path/that/is/longer/than/inline";
	let path = Path::from_static(LITERAL);
	assert_eq!(path.as_str(), LITERAL);
	assert_eq!(path.as_str().as_ptr(), LITERAL.as_ptr());

	// A suffix or head of a static path borrows the literal too.
	let rest = path.strip_prefix(&Path::from_static("static")).unwrap();
	assert_eq!(rest.as_str().as_ptr(), LITERAL["static/".len()..].as_ptr());
	assert_eq!(path.head(2).unwrap().as_str().as_ptr(), LITERAL.as_ptr());
}

#[test]
fn test_parts() {
	assert_eq!(Path::empty().parts().count(), 0);
	assert_eq!(Path::from_static("foo").parts().collect::<Vec<_>>(), ["foo"]);
	assert_eq!(Path::from_static("foo/bar").parts().collect::<Vec<_>>(), ["foo", "bar"]);
	assert_eq!(
		Path::from_static(r"foo\/bar/baz").parts().rev().collect::<Vec<_>>(),
		["baz", r"foo\/bar"]
	);
}

#[test]
fn test_wire_max_parts() {
	use crate::lite::Version;

	let ok = (0..Path::MAX_PARTS)
		.map(|i| i.to_string())
		.collect::<Vec<_>>()
		.join("/");
	let too_deep = format!("{ok}/extra");

	// No path past the limit exists to encode.
	let mut buf = Vec::new();
	Path::new(&ok)
		.unwrap()
		.encode(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
		.unwrap();
	assert_eq!(Path::new(&too_deep).err(), Some(Error::TooDeep));

	// Decode round-trips at the limit.
	let decoded =
		crate::coding::decode_buf(&mut bytes::Bytes::from(buf), Version::Lite04, |r, v| Path::decode(r, v)).unwrap();
	assert_eq!(decoded.as_str(), ok);

	// Decode refuses a raw string longer than the limit.
	let mut buf = Vec::new();
	Encoder::new(&mut buf, Version::Lite04.into())
		.string(too_deep.as_str())
		.unwrap();
	assert!(matches!(
		crate::coding::decode_buf(&mut bytes::Bytes::from(buf), Version::Lite04, |r, v| Path::decode(r, v)),
		Err(DecodeError::BoundsExceeded)
	));

	// TEMPORARY MIGRATION, delete at the next version cut and expect a round trip: the
	// previous release counts every `/` and ends the whole announce stream past 32, so an
	// escaped `/` still counts against the limit, though it separates nothing.
	let escaped = (0..Path::MAX_PARTS)
		.map(|i| format!(r"{i}\/{i}"))
		.collect::<Vec<_>>()
		.join("/");
	let escaped = Path::new(&escaped).unwrap();
	assert_eq!(escaped.parts().count(), Path::MAX_PARTS);
	assert!(matches!(
		escaped.encode_bytes(Version::Lite07),
		Err(EncodeError::BoundsExceeded)
	));
}

#[test]
fn test_wire_max_len() {
	use crate::lite::Version;

	let longest = "a".repeat(Path::MAX_BYTES);
	let longer = format!("{longest}b");

	// Decode round-trips at the limit.
	let mut buf = Path::new(&longest).unwrap().encode_bytes(Version::Lite04).unwrap();
	let decoded = crate::coding::decode_buf(&mut buf, Version::Lite04, |r, v| Path::decode(r, v)).unwrap();
	assert_eq!(decoded.as_str(), longest);

	// A message carrying the longest path still fits the lite message limit.
	let tracks = crate::lite::Tracks {
		broadcast: Path::new(&longest).unwrap(),
		identity: None,
		node: None,
	};
	let buf = tracks.encode_bytes(Version::Lite07).unwrap();
	let (decoded, _) = crate::lite::Tracks::decode_slice(&buf, Version::Lite07).unwrap();
	assert_eq!(decoded.broadcast.as_str(), longest);

	// Decode refuses a raw string longer than the limit.
	let mut buf = Vec::new();
	Encoder::new(&mut buf, Version::Lite04.into()).string(&longer).unwrap();
	assert!(matches!(
		crate::coding::decode_buf(&mut bytes::Bytes::from(buf), Version::Lite04, |r, v| Path::decode(r, v)),
		Err(DecodeError::BoundsExceeded)
	));
}

#[test]
fn test_owned_empty_paths() {
	// Empty paths never allocate and stay well-behaved.
	let empty = Path::from_static("");
	assert!(empty.is_empty());
	assert_eq!(empty, Path::empty());

	let path = Path::from_static("foo");
	let rest = path.strip_prefix(&Path::from_static("foo")).unwrap();
	assert!(rest.is_empty());
}

#[test]
fn test_path_relative_refuses_empty_segments() {
	assert_eq!(Relative::new("foo").unwrap().as_str(), "foo");
	assert_eq!(Relative::new("../foo").unwrap().as_str(), "../foo");
	assert_eq!(Relative::new("../../a/b").unwrap().as_str(), "../../a/b");
	assert!(Relative::new("").unwrap().is_empty());

	for s in ["/", "/foo", "foo/", "./", "foo//bar", "./foo/", "../"] {
		assert_eq!(Relative::new(s), Err(Error::EmptySegment), "accepted {s:?}");
	}
}

#[test]
fn test_path_relative_normalizes_dot_segments() {
	assert_eq!(Relative::new(".").unwrap().as_str(), ".");
	assert_eq!(Relative::new("./.").unwrap().as_str(), ".");
	assert_eq!(Relative::new("./foo").unwrap().as_str(), "foo");
	// A `.` after an escaped `/` is inside its segment, not one of its own.
	assert_eq!(Relative::new(r"a\/.").unwrap().as_str(), r"a\/.");
	assert_eq!(Relative::new(r"./a\/.").unwrap().as_str(), r"a\/.");
	assert_eq!(Relative::new(r"a\\/.").unwrap().as_str(), r"a\\");
	assert_eq!(Relative::new("foo/./bar").unwrap().as_str(), "foo/bar");
	assert_eq!(Relative::new("./../foo").unwrap().as_str(), "../foo");
	// TryFrom<String> takes the same normalization.
	assert_eq!(Relative::try_from("./foo".to_string()).unwrap().as_str(), "foo");
	assert_eq!(Relative::try_from(".".to_string()).unwrap().as_str(), ".");
}

#[test]
fn test_resolve() {
	for (base, rel, want) in [
		// A relative path replaces the base's last segment.
		("a/b", "c", "a/c"),
		("a/b", "c/d", "a/c/d"),
		("foo.hang/catalog.pro", "./transcode.pro", "foo.hang/transcode.pro"),
		("a/b", "", "a/b"),
		("a/b/c", "../d", "a/d"),
		("a/b/c", "..", "a"),
		("a/b/c", "../../x", "x"),
		// Excess `..` clamps at the root instead of escaping it.
		("a/b/c", "../../../x", "x"),
		("a", "../../../foo", "foo"),
		("a", "..", ""),
		("", "foo", "foo"),
		("", "..", ""),
		// `.` names the base's parent.
		("a/b", ".", "a"),
		("a/b", "./c", "a/c"),
		("a/b", "./../c", "c"),
		// Naming the base within its parent yields the base unchanged, which lets the
		// caller compare resolved == base to detect a self-reference.
		("a/b", "./b", "a/b"),
	] {
		let resolved = p(base).resolve(&Relative::new(rel).unwrap()).unwrap();
		assert_eq!(resolved.as_str(), want, "{base} + {rel}");
	}
}

#[test]
fn test_resolve_walks_whole_escaped_segments() {
	// `a\/b` is one segment, so `..` pops all of it.
	let base = p(r"a\/b/c/d");
	let up = Relative::new("..").unwrap();
	assert_eq!(base.resolve(&up), Ok(p(r"a\/b")));
	assert_eq!(base.try_resolve(&Relative::new("../..").unwrap()), Some(Path::empty()));
	assert_eq!(base.try_resolve(&Relative::new("../../..").unwrap()), None);
	assert_eq!(base.resolve(&Relative::new(r"x\/y").unwrap()), Ok(p(r"a\/b/c/x\/y")));

	let target = p(r"a\/b/e\/f");
	let rel = target.relative(&base).unwrap();
	assert_eq!(rel.as_str(), r"../e\/f");
	assert_eq!(base.resolve(&rel), Ok(target));
}

#[test]
fn test_try_resolve_distinguishes_root_from_escape() {
	let base = Path::from_static("top");
	assert_eq!(base.try_resolve(&Relative::new(".").unwrap()).unwrap().as_str(), "");
	assert!(base.try_resolve(&Relative::new("..").unwrap()).is_none());

	let nested = Path::from_static("a/b");
	assert_eq!(nested.try_resolve(&Relative::new("..").unwrap()).unwrap().as_str(), "");
	assert!(nested.try_resolve(&Relative::new("../..").unwrap()).is_none());
}

#[test]
fn test_relative() {
	let rel = |target: &str, base: &str| Path::new(target).unwrap().relative(&Path::new(base).unwrap()).unwrap();

	// Nested under the base: the base's own last segment is replaced, so it repeats.
	assert_eq!(rel("foo/bar/baz", "foo/bar").as_str(), "bar/baz");
	// Sibling.
	assert_eq!(rel("foo/baz", "foo/bar").as_str(), "baz");
	// Different subtree.
	assert_eq!(rel("foo/baz/bar", "foo/bar/baz").as_str(), "../baz/bar");
	// The base's parent, which only `.` can name.
	assert_eq!(rel("a/b", "a/b/transcode.hang").as_str(), ".");
	assert_eq!(rel("a/b", "a/b/one/two/transcode.hang").as_str(), "../..");
	// Roots.
	assert_eq!(rel("foo/bar", "").as_str(), "foo/bar");
	assert_eq!(rel("", "foo").as_str(), ".");
	// The base itself, which only the empty reference names.
	assert_eq!(rel("a/b", "a/b").as_str(), "");
	assert_eq!(rel("", "").as_str(), "");
}

#[test]
fn test_relative_rejects_unnameable_targets() {
	// A segment literally named `.` or `..` is a legal path component, but resolution
	// would walk on it instead of naming it.
	assert!(Path::from_static("a/../b").relative(&Path::from_static("")).is_none());
	assert!(Path::from_static("x/./y").relative(&Path::from_static("x/z")).is_none());
	assert!(Path::from_static("a/..").relative(&Path::from_static("a/b")).is_none());

	// A base is always nameable by itself, however its last segment is spelled.
	assert_eq!(
		Path::from_static("a/..")
			.relative(&Path::from_static("a/.."))
			.unwrap()
			.as_str(),
		""
	);

	// Dot segments inside the shared prefix are never emitted, so they are fine.
	let rel = Path::from_static("a/../b/x")
		.relative(&Path::from_static("a/../b/c"))
		.unwrap();
	assert_eq!(rel.as_str(), "x");
	assert_eq!(
		Path::from_static("a/../b/c").resolve(&rel).unwrap().as_str(),
		"a/../b/x"
	);
}

#[test]
fn test_relative_round_trips() {
	let paths = [
		"", "a", "b", "a/b", "a/c", "a/b/c", "a/b/c/d", "x/y/z", "a/../b", "a/./b", "a/..", "a/.",
	];

	for base in paths {
		for target in paths {
			let base = Path::new(base).unwrap();
			let target = Path::new(target).unwrap();
			let Some(rel) = target.relative(&base) else {
				// Only an unnameable target may be refused, and never the base itself.
				assert!(
					target != base && target.parts().any(|part| part == "." || part == ".."),
					"{base} -> {target} refused a nameable target"
				);
				continue;
			};

			assert_eq!(base.resolve(&rel), Ok(target.clone()), "{base} -> {target} via {rel}");
			// The reference is derived from a real target, so it never escapes the root.
			assert!(
				base.try_resolve(&rel).is_some(),
				"{base} -> {target} via {rel} escaped the root"
			);
		}
	}
}
