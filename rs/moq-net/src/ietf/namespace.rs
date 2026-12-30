use crate::{Path, coding::*};

/// A field's bytes with its escapes undone, in pieces. Every `\` in a valid path escapes
/// the `\` or `/` after it.
fn unescape(field: &str) -> impl Iterator<Item = &[u8]> {
	let mut rest = field.as_bytes();
	// Where to look for the next escape: never at the byte an escape just produced.
	let mut from = 0;
	std::iter::from_fn(move || {
		if rest.is_empty() {
			return None;
		}
		let Some(i) = rest[from..].iter().position(|&b| b == b'\\') else {
			return Some(std::mem::take(&mut rest));
		};
		let piece = &rest[..from + i];
		rest = &rest[from + i + 1..];
		from = 1;
		Some(piece)
	})
}

fn unescaped_len(field: &str) -> usize {
	unescape(field).map(<[u8]>::len).sum()
}

// Every `\` and `/` in a field is escaped, the only spelling a path accepts, so each field is
// one path segment and every path returns from its own tuple unchanged. A namespace whose
// separators and escapes push its path past `Path::MAX_BYTES` is refused, as, until the previous
// release is gone, is a field ending in `/` or holding `//`, which `Path::new` refuses.
fn from_tuple(parts: &[&str]) -> Result<Path, crate::path::Error> {
	// Joined on the stack, which `arrayvec` leaves uninitialized, so the path's own copy
	// is the only allocation, and a short path makes none.
	let mut path = arrayvec::ArrayVec::<u8, { Path::MAX_BYTES }>::new();
	let mut push = |b| path.try_push(b).map_err(|_| crate::path::Error::TooLong);
	for (i, part) in parts.iter().enumerate() {
		if i > 0 {
			push(b'/')?;
		}
		for &b in part.as_bytes() {
			if matches!(b, b'/' | b'\\') {
				push(b'\\')?;
			}
			push(b)?;
		}
	}
	Path::new(std::str::from_utf8(&path).expect("escaping keeps UTF-8"))
}

/// Encode a Track Namespace.
pub fn encode_namespace(w: &mut Encoder<'_>, namespace: &Path) -> Result<(), EncodeError> {
	check_fields(namespace)?;
	write_fields(w, namespace)
}

/// Encode a Full Track Name: a Track Namespace, then a Track Name, at most 4096 bytes together.
pub fn encode_track(w: &mut Encoder<'_>, namespace: &Path, name: &str) -> Result<(), EncodeError> {
	check_fields(namespace)?;
	if namespace.parts().map(unescaped_len).sum::<usize>() + name.len() > MAX_BYTES {
		return Err(BoundsExceeded.into());
	}
	write_fields(w, namespace)?;
	w.string(name)
}

fn check_fields(namespace: &Path) -> Result<(), EncodeError> {
	// Each segment is one field, and the fields drop the path's separators and escapes, so
	// `Path::MAX_BYTES` already bounds their bytes. Construction bounds a path's segments too,
	// so this re-checks them where they reach the wire.
	// TEMPORARY MIGRATION: the second check, see `path::sendable`.
	if namespace.parts().count() > Path::MAX_PARTS || !crate::path::sendable(namespace) {
		return Err(BoundsExceeded.into());
	}
	Ok(())
}

/// Write each field straight from the path's text, so encoding copies nothing first.
fn write_fields(w: &mut Encoder<'_>, namespace: &Path) -> Result<(), EncodeError> {
	w.varint(namespace.parts().count() as u64)?;
	for field in namespace.parts() {
		w.varint(unescaped_len(field) as u64)?;
		for piece in unescape(field) {
			w.slice(piece);
		}
	}
	Ok(())
}

/// The most bytes a Track Namespace, or a whole Full Track Name, may hold on the wire.
const MAX_BYTES: usize = 4096;

// Every path encodes as a namespace.
const _: () = assert!(Path::MAX_BYTES <= MAX_BYTES);

/// Decode a namespace tuple, along with the sum of its field lengths.
///
/// Every limit here closes the session as a PROTOCOL_VIOLATION (draft-22 section 8.7):
/// more than 32 fields, an empty field, or more than 4096 bytes.
/// So does a namespace too long as a [`Path`], which the draft allows but no path can hold.
fn decode_fields(r: &mut Decoder<'_>) -> Result<(Path, usize), DecodeError> {
	let count = r.varint()?;

	if count == 0 {
		return Ok((Path::empty(), 0));
	}

	if count > Path::MAX_PARTS as u64 {
		return Err(DecodeError::BoundsExceeded);
	}

	// Borrow each field from the wire, so only the joined path allocates.
	let mut parts = [""; Path::MAX_PARTS];
	let parts = &mut parts[..count as usize];
	let mut size = 0;
	for part in parts.iter_mut() {
		*part = r.str()?;
		if part.is_empty() {
			return Err(DecodeError::InvalidValue);
		}
		size += part.len();
		if size > MAX_BYTES {
			return Err(DecodeError::BoundsExceeded);
		}
	}

	Ok((from_tuple(parts)?, size))
}

/// Decode a Track Namespace.
pub fn decode_namespace(r: &mut Decoder<'_>) -> Result<Path, DecodeError> {
	Ok(decode_fields(r)?.0)
}

/// Decode a Full Track Name: a Track Namespace, then a Track Name, at most 4096 bytes together.
pub fn decode_track<'a>(r: &mut Decoder<'a>) -> Result<(Path, &'a str), DecodeError> {
	let (namespace, size) = decode_fields(r)?;
	let name = r.str()?;
	if size + name.len() > MAX_BYTES {
		return Err(DecodeError::BoundsExceeded);
	}
	Ok((namespace, name))
}

/// Session namespaces belong to the transport, and none of our extensions defines one.
pub(super) fn refusal(namespace: &Path, version: super::Version) -> Option<super::RequestError<'static>> {
	if matches!(version, super::Version::Draft18) {
		return None;
	}
	// Reserved literals contain no escapes, so the first field compares as written.
	if !matches!(namespace.parts().next(), Some("." | ".session")) {
		return None;
	}
	Some(super::RequestError::refuse(
		&crate::Error::Stream(crate::StreamError::NotFound),
		super::error::request::Kind::Subscribe,
		"reserved namespace does not exist",
		version,
	))
}

#[cfg(test)]
mod tests;
