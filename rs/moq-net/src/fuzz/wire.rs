//! Fuzz bodies for the `lite` and `ietf` message codecs, varints, and paths.

use super::*;

/// The segments of `s` by a byte-at-a-time reading of the escape, independent of
/// [`Path::parts`]: a `\` takes the byte after it, and only a bare `/` separates.
fn escaped_segments(s: &str) -> Vec<String> {
	if s.is_empty() {
		return Vec::new();
	}
	let mut out = vec![String::new()];
	let mut chars = s.chars();
	while let Some(c) = chars.next() {
		let segment = out.last_mut().expect("never empty");
		match c {
			'\\' => {
				segment.push(c);
				segment.extend(chars.next());
			}
			'/' => out.push(String::new()),
			c => segment.push(c),
		}
	}
	out
}

/// Read the input as a moq-lite path, whatever its kind, and hold it to [`assert_strict`].
fn lite_path(data: &[u8], version: lite::Version) {
	if let Ok((path, _)) = Path::decode_slice(data, version) {
		assert_strict(&path);
	}
}

/// Read the input as a namespace tuple and as a Full Track Name, whatever its kind, and
/// hold each path to [`assert_strict`] and the namespace to the wire round trip.
fn ietf_paths(data: &[u8], version: ietf::Version) {
	let form: Form = version.into();
	if let Ok(path) = ietf::namespace::decode_namespace(&mut Decoder::new(data, form)) {
		assert_strict(&path);
		let mut encoded = Vec::new();
		ietf::namespace::encode_namespace(&mut Encoder::new(&mut encoded, form), &path)
			.expect("could not encode a decoded namespace");
		let echo = ietf::namespace::decode_namespace(&mut Decoder::new(&encoded, form))
			.expect("could not decode our own namespace");
		assert_eq!(echo, path, "namespace did not survive a round trip");
	}
	if let Ok((path, _)) = ietf::namespace::decode_track(&mut Decoder::new(data, form)) {
		assert_strict(&path);
	}
}

/// Decode one moq-lite wire object from arbitrary bytes.
///
/// Byte 0 picks the negotiated version, byte 1 the object type, and the rest is the
/// encoding, size prefix included for the types that carry one.
pub fn lite_wire(data: &[u8]) -> bool {
	let [version, kind, rest @ ..] = data else {
		return false;
	};
	let version = LITE_VERSIONS[*version as usize % LITE_VERSIONS.len()];
	let kind = kind % LITE_KINDS;
	lite_path(rest, version);

	macro_rules! check {
		(datagram) => {
			datagram(rest, version)
		};
		($ty:ty, $name:literal, $v:expr) => {
			roundtrip::<$ty, _>(rest, &mut Vec::new(), $v)
		};
	}
	lite_message!(kind, version, check)
}

/// Decode one IETF moq-transport wire object from arbitrary bytes.
///
/// Byte 0 picks the negotiated draft, byte 1 the object type, and the rest is the
/// encoding, size prefix included for the types that carry one.
pub fn ietf_wire(data: &[u8]) -> bool {
	let [version, kind, rest @ ..] = data else {
		return false;
	};
	let version = ietf_version(*version);
	let kind = kind % IETF_KINDS;
	ietf_paths(rest, version);

	macro_rules! check {
		(setup) => {
			setup::<crate::setup::Setup>(rest, &mut Vec::new(), version, |setup| &setup.parameters)
		};
		($ty:ty, $name:literal, $v:expr) => {
			roundtrip::<$ty, _>(rest, &mut Vec::new(), $v)
		};
	}
	ietf_message!(kind, version, check)
}

/// Decode a varint with whichever codec the selected version uses.
///
/// Byte 0 picks the version, which is the whole point: lite-01 to lite-06 use the QUIC
/// two-bit length tag, while lite-07 and the moq-transport drafts count leading ones, and
/// the two disagree about which byte keys are even legal.
///
/// The leading-ones form spans the full `u64`, while the QUIC form stops at
/// `2^62 - 1`; a value always re-encodes in the form it was read in.
pub fn varint(data: &[u8]) -> bool {
	let Some((&selector, rest)) = data.split_first() else {
		return false;
	};

	// Half the space to each family, so both codecs get exercised.
	let version = varint_version(selector);

	let Ok(value) = Decoder::new(rest, version.into()).varint() else {
		return false;
	};

	// Zigzag is a bijection on top of the wire value, so it must round-trip.
	let signed = varint::unzigzag(value);
	assert_eq!(varint::zigzag(signed), value, "zigzag is not its own inverse");

	let mut encoded = Vec::new();
	Encoder::new(&mut encoded, version.into())
		.varint(value)
		.expect("a varint re-encodes in the form it was read in");
	let mut echo = Decoder::new(&encoded, version.into());
	let again = echo.varint().expect("could not decode our own encoding");
	assert!(echo.is_empty(), "our own encoding left {} bytes", echo.remaining());
	assert_eq!(value, again, "varint did not survive a round trip");

	true
}

/// Exercise the [`Path`] invariants against arbitrary text.
///
/// The input is UTF-8, split at the first newline into a target path and a base. The
/// base doubles as a prefix and as a relative reference, so one input drives prefix
/// matching, joining, and the [`Path::relative`] / [`Path::resolve`] inverse pair.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
pub fn path(data: &[u8]) -> bool {
	let Ok(text) = std::str::from_utf8(data) else {
		return false;
	};

	let (target, base) = text.split_once('\n').unwrap_or((text, ""));

	// A spelling is refused exactly when it is over the limit, has a `\` escaping anything but
	// `\` or `/`, or has an empty segment, so each path has one spelling.
	let paired = |segment: &str| {
		let mut bytes = segment.bytes();
		while let Some(b) = bytes.next() {
			if b == b'\\' && !matches!(bytes.next(), Some(b'\\' | b'/')) {
				return false;
			}
		}
		true
	};
	for s in [target, base] {
		let expected = if s.len() > Path::MAX_BYTES {
			Err(crate::path::Error::TooLong)
		} else if escaped_segments(s).iter().any(|segment| !paired(segment)) {
			Err(crate::path::Error::InvalidEscape)
		} else if escaped_segments(s).iter().any(String::is_empty)
			// TEMPORARY MIGRATION, delete at the next version cut: the previous release splits at
			// every `/`, escaped or not, so a `/` doubled or at the end is refused even after a `\`.
			|| s.ends_with('/')
			|| s.contains("//")
		{
			Err(crate::path::Error::EmptySegment)
		} else if escaped_segments(s).len() > Path::MAX_PARTS && !s.is_empty() {
			Err(crate::path::Error::TooDeep)
		} else {
			Ok(())
		};
		assert_eq!(Path::new(s).map(|_| ()), expected, "{s:?} was judged wrongly");
	}
	let (Ok(target), Ok(base)) = (Path::new(target), Path::new(base)) else {
		return true;
	};

	// A path's own spelling parses back to it, or every path that made a round trip
	// through the wire would drift.
	assert_strict(&target);
	assert_eq!(target.parts().collect::<Vec<_>>().join("/"), target.as_str());

	// The walk splits where the escape says, from either end, and each segment's content
	// escapes back to the segment.
	let segments = escaped_segments(target.as_str());
	assert_eq!(target.parts().collect::<Vec<_>>(), segments, "{target:?} split wrongly");
	assert!(
		target.parts().rev().eq(segments.iter().rev()),
		"{target:?} split wrongly from the back"
	);
	for segment in &segments {
		let content = crate::path::unescape(segment);
		assert_eq!(&content.replace('\\', r"\\").replace('/', r"\/"), segment);
	}
	assert_eq!(
		target.is_hidden(),
		segments
			.iter()
			.any(|segment| crate::path::unescape(segment).starts_with('.')),
		"{target:?} hid wrongly"
	);

	// A prefix is a prefix whichever way you ask.
	assert_eq!(
		target.has_prefix(&base),
		target.strip_prefix(&base).is_some(),
		"has_prefix and strip_prefix disagree"
	);
	if let Some(rest) = target.strip_prefix(&base) {
		assert_eq!(base.join(&rest), Ok(target.clone()), "strip_prefix did not invert join");
	}

	// Joining descends, so the result is always under what it started from, and fails
	// only past the limit.
	match target.join(&base) {
		Ok(joined) => assert!(joined.has_prefix(&target), "join escaped its base"),
		Err(_) => assert!(
			target.len() + 1 + base.len() > Path::MAX_BYTES
				|| target.parts().count() + base.parts().count() > Path::MAX_PARTS,
			"a join within the limit failed"
		),
	}

	// `relative` is documented as the inverse of `resolve`, and as never walking above
	// the root, so `try_resolve` has to accept whatever it produces.
	if let Some(rel) = target.relative(&base) {
		assert_eq!(
			base.resolve(&rel),
			Ok(target.clone()),
			"relative did not invert resolve"
		);
		assert_eq!(
			base.try_resolve(&rel),
			Some(target.clone()),
			"relative escaped the root"
		);
	}

	// Resolving arbitrary references must stay inside the clamped/unclamped contract:
	// `try_resolve` only refuses by walking above the root, so whenever it answers, it
	// answers the same as `resolve`.
	// Dropping `.` segments leaves whole ones, so every valid path is a valid reference.
	let rel = Relative::new(base.as_str()).unwrap_or_else(|err| panic!("{base:?} is no reference: {err}"));
	if let Some(resolved) = target.try_resolve(&rel) {
		assert_eq!(Ok(resolved), target.resolve(&rel), "try_resolve disagreed with resolve");
	}

	// The moq-transport namespace tuple is the same path back, so the mapping is symmetric.
	let mut tuple = Vec::new();
	let form = Form::LeadingOnes;
	if ietf::namespace::encode_namespace(&mut Encoder::new(&mut tuple, form), &target).is_ok() {
		let decoded = ietf::namespace::decode_namespace(&mut Decoder::new(&tuple, form))
			.expect("could not decode our own namespace");
		assert_eq!(decoded, target, "path did not survive the namespace tuple");
	}

	// The wire form is the same path back, whenever the path is expressible at all.
	let version = lite::Version::Lite05;
	if let Ok(encoded) = target.encode_bytes(version) {
		let (decoded, used) = Path::decode_slice(&encoded, version).expect("could not decode our own encoding");
		assert_eq!(
			used,
			encoded.len(),
			"our own encoding left {} bytes",
			encoded.len() - used
		);
		assert_eq!(decoded, target, "path did not survive a round trip");
	}

	true
}
