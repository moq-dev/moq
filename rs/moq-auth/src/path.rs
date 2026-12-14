//! Normalize grant roots using the same segment boundaries as [`moq_net::Path`].

/// The most bytes a path may hold, matching `moq_net::Path::MAX_BYTES`.
const MAX_BYTES: usize = 4096;

/// Refuse a root longer than 4096 bytes, with a `\` before anything but `\` or `/`, or with
/// a leading, trailing, or doubled `/` no `\` escapes. Verifying a key's scope checks this,
/// so keys minted before [`signable`] tightened it still load.
pub(crate) fn validate(root: &str) -> crate::Result<()> {
	let invalid = |reason: &str| Err(crate::Error::InvalidRoot(format!("{root:?} {reason}")));
	if root.len() > MAX_BYTES {
		return invalid("is longer than 4096 bytes");
	}
	let mut rest = root.as_bytes();
	while let Some(i) = rest.iter().position(|&b| b == b'\\') {
		match rest.get(i + 1) {
			Some(b'\\' | b'/') => rest = &rest[i + 2..],
			_ => return invalid(r"contains a `\` that escapes neither `\` nor `/`"),
		}
	}
	if moq_net::path::parts(root).any(str::is_empty) {
		return invalid("contains an empty segment");
	}
	Ok(())
}

/// Refuse a root `moq_net::Path::new` would, so a token or key scope is never minted for a
/// root no session can dial.
pub(crate) fn signable(root: &str) -> crate::Result<()> {
	validate(root)?;
	// TEMPORARY MIGRATION, delete with `moq_net::Path`'s at the next version cut: the previous
	// release splits at every `/`, escaped or not, so `moq_net::Path` refuses a `//` or a
	// trailing `/` even when a `\` escapes it.
	if root.ends_with('/') || root.contains("//") {
		return Err(crate::Error::InvalidRoot(format!(
			"{root:?} contains a `//` or a trailing `/`, which the previous release re-spells"
		)));
	}
	Ok(())
}

/// Trim leading and trailing unescaped slashes and collapse runs of them to one.
///
/// For example, `/foo//bar/` becomes `foo/bar`. An escaped `\/` stays inside its segment.
/// This does not validate the result. Use [`crate::Grant::validate`] for a grant or
/// [`moq_net::Path::new`] for a connection path.
pub fn normalize(path: &str) -> String {
	moq_net::path::parts(path)
		.filter(|part| !part.is_empty())
		.collect::<Vec<_>>()
		.join("/")
}

/// Both paths must already be normalized.
/// `path` with `prefix` and its trailing delimiter removed, or `None` when
/// `prefix` isn't a segment-aligned prefix of `path`.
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

#[cfg(test)]
mod test;
