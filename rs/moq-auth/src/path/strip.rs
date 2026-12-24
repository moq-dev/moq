/// `path` with `prefix` and its trailing delimiter removed, or `None` when
/// `prefix` isn't a segment-aligned prefix of `path`.
///
/// Both paths must already be normalized. In raw text, a lone empty segment left
/// after the prefix is lost: stripping `a` from `a/` returns `""`, the same as from `a`.
pub(crate) fn strip_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
	if prefix.is_empty() {
		return Some(path);
	}

	let rest = path.strip_prefix(prefix)?;
	// A prefix ending in a lone `\` escapes the `/` after it, so it ends inside a segment.
	let escaped = prefix.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1;
	match rest.as_bytes().first() {
		None => Some(""),
		Some(b'/') if !escaped => Some(&rest[1..]),
		Some(_) => None,
	}
}
