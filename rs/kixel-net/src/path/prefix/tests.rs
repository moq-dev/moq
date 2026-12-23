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

#[test]
fn keeps_one_root_beside_relative_members() {
	let set = prefixes(&["a/b", "c", ".d"]);
	let rooted = set.rooted("/r//s/").unwrap();
	assert_eq!(rooted.root(), "r/s");
	assert_eq!(rooted.0.members, set.0.members);
	// Rooting again, comparing and rebasing never spell the root into a member.
	let deeper = rooted.rooted("q").unwrap();
	assert_eq!(deeper.root(), "q/r/s");
	assert!(prefixes(&["q"]).covers(&deeper));
	assert_eq!(prefixes(&["q/r"]).intersect(&deeper), deeper);
	assert_eq!(deeper.rebase("q/r").root(), "s");
	assert!(deeper.matches("q/r/s/c/x") && deeper.overlaps("q"));
	assert!(deeper.0.root.as_ref().unwrap().absolute.get().is_none());
}

#[test]
fn insert_shows_after_a_read() {
	let mut set = prefixes(&["a", "b/c"]).rooted("r").unwrap();
	assert_eq!(set.iter().count(), 2);
	assert!(set.insert(prefix("r/b")));
	assert_eq!(set.iter().map(Prefix::as_str).collect::<Vec<_>>(), ["r/a", "r/b"]);
	assert!(set.insert(prefix("q")));
	assert_eq!(set.iter().map(Prefix::as_str).collect::<Vec<_>>(), ["q", "r/a", "r/b"]);
}

#[test]
fn a_root_split_anywhere_is_the_same_set() {
	let flat = prefixes(&["a/b/c", "a/b/d"]);
	let splits = [
		prefixes(&["b/c", "b/d"]).rooted("a").unwrap(),
		prefixes(&["c", "d"]).rooted("a/b").unwrap(),
	];
	let hash = |set: &Prefixes| {
		let mut state = std::hash::DefaultHasher::new();
		set.hash(&mut state);
		state.finish()
	};
	for split in &splits {
		assert_eq!(split, &flat);
		assert_eq!(split, &splits[0]);
		assert_eq!(hash(split), hash(&flat));
		assert_eq!(format!("{split:?}"), format!("{flat:?}"));
		assert_eq!(split.clone().into_iter().collect::<Vec<_>>(), flat.0.members);
	}
	assert_ne!(splits[1], prefixes(&["a/b", "a/b/c"]));
	assert_eq!(
		prefixes(&["a"]).rooted("r").unwrap(),
		Prefixes::all().rooted("r/a").unwrap()
	);
}

/// The reference a rooted set has to agree with: every member spelled in full, and each
/// operation read member by member off [`Prefix`].
#[derive(Clone, Debug, PartialEq)]
struct Flat(Vec<Prefix>);

impl Flat {
	fn new(members: impl IntoIterator<Item = Prefix>) -> Self {
		let mut all: Vec<Prefix> = members.into_iter().collect();
		all.sort();
		all.dedup();
		let kept = all
			.iter()
			.filter(|member| !(all.iter()).any(|other| other != *member && other.matches(member.as_str())));
		Self(kept.cloned().collect())
	}

	fn matches(&self, path: &str) -> bool {
		self.0.iter().any(|member| member.matches(path))
	}

	fn overlaps(&self, path: &str) -> bool {
		self.0.iter().any(|member| member.overlaps(path))
	}

	fn covers(&self, other: &Self) -> bool {
		other.0.iter().all(|member| self.matches(member.as_str()))
	}

	fn rooted(&self, root: &str) -> Result<Self, InvalidPrefix> {
		let members: Result<Vec<_>, _> = self.0.iter().map(|member| member.rooted(root)).collect();
		Ok(Self::new(members?))
	}

	fn rebase(&self, root: &str) -> Self {
		Self::new(self.0.iter().filter_map(|member| member.rebase(root)))
	}

	fn intersect(&self, other: &Self) -> Self {
		let ours = self.0.iter().filter(|member| other.matches(member.as_str()));
		let theirs = other.0.iter().filter(|member| self.matches(member.as_str()));
		Self::new(ours.chain(theirs).cloned())
	}

	fn union(&self, other: &Self) -> Self {
		Self::new(self.0.iter().chain(&other.0).cloned())
	}
}

mod rooted_like_flat {
	use proptest::prelude::*;
	use proptest::sample::select;

	use super::*;

	/// Few enough segments that sets and roots nest, repeat, and just miss each other: a
	/// hidden one, one that starts another, and ones holding an escape.
	fn segment() -> impl Strategy<Value = &'static str> {
		select(vec!["a", "b", "ab", ".a", ".", r"a\/b", r"\\", "é"])
	}

	fn path(depth: std::ops::Range<usize>) -> impl Strategy<Value = String> {
		prop::collection::vec(segment(), depth).prop_map(|segments| segments.join("/"))
	}

	/// A root or a query: usually a path, sometimes with stray slashes, sometimes one no prefix
	/// can spell or too deep to root most members beneath.
	fn any_path() -> impl Strategy<Value = String> {
		prop_oneof![
			12 => path(0..4),
			3 => path(0..4).prop_map(|path| format!("//{}/", path.replace("a/", "a//"))),
			1 => path(0..3).prop_map(|path| format!("{path}/*")),
			1 => path(0..3).prop_map(|path| format!(r"{path}/a\")),
			1 => path(29..34),
		]
	}

	fn set() -> impl Strategy<Value = (Prefixes, Flat)> {
		prop::collection::vec(path(0..4), 0..5).prop_map(|texts| {
			let members: Vec<Prefix> = texts.iter().map(|text| prefix(text)).collect();
			(members.iter().cloned().collect(), Flat::new(members))
		})
	}

	#[derive(Clone, Debug)]
	enum Step {
		Rooted(String),
		Rebase(String),
		Intersect(Option<String>, (Prefixes, Flat)),
		Union(Option<String>, (Prefixes, Flat)),
		Insert(String),
	}

	fn step() -> impl Strategy<Value = Step> {
		let root = || prop::option::of(path(0..4));
		prop_oneof![
			4 => any_path().prop_map(Step::Rooted),
			2 => any_path().prop_map(Step::Rebase),
			2 => (root(), set()).prop_map(|(root, set)| Step::Intersect(root, set)),
			2 => (root(), set()).prop_map(|(root, set)| Step::Union(root, set)),
			1 => path(0..5).prop_map(Step::Insert),
		]
	}

	/// The other operand, placed beneath a root of its own.
	fn place(root: Option<String>, (set, flat): (Prefixes, Flat)) -> (Prefixes, Flat) {
		match root {
			Some(root) => (set.rooted(&root).unwrap(), flat.rooted(&root).unwrap()),
			None => (set, flat),
		}
	}

	fn check(set: &Prefixes, flat: &Flat, paths: &[String]) -> Result<(), TestCaseError> {
		for path in paths {
			prop_assert_eq!(set.matches(path), flat.matches(path), "{:?} matches {}", set, path);
			prop_assert_eq!(set.overlaps(path), flat.overlaps(path), "{:?} overlaps {}", set, path);
		}
		prop_assert_eq!(set.len(), flat.0.len());
		// Read out of a clone, so the set itself goes on without its members spelled.
		prop_assert_eq!(set.clone().into_iter().collect::<Vec<_>>(), flat.0.clone());
		prop_assert_eq!(set, &flat.0.iter().cloned().collect::<Prefixes>());
		Ok(())
	}

	proptest! {
		#![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 2048 }))]

		/// Whatever a set is rooted beneath and combined with, it grants what the members
		/// spelled in full grant, and fails to root where they do.
		#[test]
		fn over_any_steps(
			start in set(),
			steps in prop::collection::vec((step(), any::<bool>()), 1..7),
			paths in prop::collection::vec(any_path(), 8),
		) {
			let (mut set, mut flat) = start;
			for (step, read) in steps {
				// Members spelled out before a step must not outlive it.
				if read {
					let _ = set.iter();
				}
				match step {
					Step::Rooted(root) => match (set.rooted(&root), flat.rooted(&root)) {
						(Ok(a), Ok(b)) => (set, flat) = (a, b),
						(a, b) => prop_assert_eq!(a.err(), b.err(), "rooted at {}", root),
					},
					Step::Rebase(root) => (set, flat) = (set.rebase(&root), flat.rebase(&root)),
					Step::Intersect(root, other) => {
						let (other, theirs) = place(root, other);
						prop_assert_eq!(set.covers(&other), flat.covers(&theirs), "{:?} covers {:?}", set, other);
						prop_assert_eq!(other.covers(&set), theirs.covers(&flat), "{:?} covers {:?}", other, set);
						prop_assert_eq!(set == other, flat == theirs, "{:?} == {:?}", set, other);
						prop_assert_eq!(set.intersect(&other), other.intersect(&set));
						(set, flat) = (set.intersect(&other), flat.intersect(&theirs));
					}
					Step::Union(root, other) => {
						let (other, theirs) = place(root, other);
						set.extend(other);
						flat = flat.union(&theirs);
					}
					Step::Insert(text) => {
						let added = prefix(&text);
						prop_assert_eq!(set.insert(added.clone()), !flat.matches(&text));
						flat = flat.union(&Flat(vec![added]));
					}
				}
				check(&set, &flat, &paths)?;
			}
		}
	}
}
