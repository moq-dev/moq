//! Strict JSON shared by every codec: decoders read one value with no object repeating a key, and
//! encoders write nothing a decoder refuses for repeating a key or nesting too deeply.
//!
//! `serde_json` keeps the last of a repeated key while other parsers keep the first or refuse, so
//! a frame with one could mean two things to two readers. Each decoder runs this pass first, and each
//! encoder runs it on what it wrote.

use crate::Error;

/// Validate one JSON value's syntax, refusing any object that repeats a key.
pub(crate) fn check(bytes: &[u8], scratch: &mut Scratch) -> crate::Result<()> {
	use serde::de::DeserializeSeed;
	let mut decoder = serde_json::Deserializer::from_slice(bytes);
	let result = Check { scratch, depth: 0 }
		.deserialize(&mut decoder)
		.and_then(|()| decoder.end());
	scratch.trim(bytes.len());
	// The visitor can only report a `serde_json::Error`, so it flags a duplicate for the typed error.
	match result {
		Ok(()) => Ok(()),
		Err(_) if std::mem::take(&mut scratch.duplicate) => Err(Error::DuplicateKey),
		Err(err) => Err(err.into()),
	}
}

/// Containers deep at which serde_json refuses a document.
const MAX_DEPTH: usize = 128;

/// Serialize `value` as compact JSON, refusing nesting a decoder would refuse once a frame wraps it
/// in `envelope` more containers.
///
/// `serde_json` writes any nesting but refuses to read past its recursion limit, so an encoder
/// counts depth as it writes rather than publish a frame no reader accepts.
pub(crate) fn to_writer<W: std::io::Write, T: serde::Serialize + ?Sized>(
	writer: W,
	value: &T,
	envelope: usize,
) -> crate::Result<()> {
	let formatter = Nesting {
		depth: 0,
		limit: MAX_DEPTH - 1 - envelope,
	};
	value.serialize(&mut serde_json::Serializer::with_formatter(writer, formatter))?;
	Ok(())
}

/// [`to_writer`] into a new buffer.
pub(crate) fn to_vec<T: serde::Serialize + ?Sized>(value: &T, envelope: usize) -> crate::Result<Vec<u8>> {
	let mut bytes = Vec::with_capacity(128);
	to_writer(&mut bytes, value, envelope)?;
	Ok(bytes)
}

/// The compact formatter, failing once containers nest past `limit`.
struct Nesting {
	depth: usize,
	limit: usize,
}

impl Nesting {
	fn enter(&mut self) -> std::io::Result<()> {
		self.depth += 1;
		match self.depth > self.limit {
			true => Err(std::io::Error::other("JSON nested too deeply")),
			false => Ok(()),
		}
	}
}

/// The deepest nesting in a fragment of JSON text.
fn depth(fragment: &[u8]) -> usize {
	let (mut depth, mut deepest) = (0usize, 0);
	let mut bytes = fragment.iter();
	while let Some(byte) = bytes.next() {
		match byte {
			b'"' => {
				// Skip to the closing quote, stepping over each escaped byte.
				while let Some(byte) = bytes.next() {
					match byte {
						b'"' => break,
						b'\\' => _ = bytes.next(),
						_ => {}
					}
				}
			}
			b'[' | b'{' => {
				depth += 1;
				deepest = deepest.max(depth);
			}
			b']' | b'}' => depth = depth.saturating_sub(1),
			_ => {}
		}
	}
	deepest
}

impl serde_json::ser::Formatter for Nesting {
	fn begin_array<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
		self.enter()?;
		writer.write_all(b"[")
	}

	fn end_array<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
		self.depth -= 1;
		writer.write_all(b"]")
	}

	fn begin_object<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
		self.enter()?;
		writer.write_all(b"{")
	}

	fn end_object<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
		self.depth -= 1;
		writer.write_all(b"}")
	}

	/// A `RawValue` skips the container hooks, so its own nesting is counted here.
	fn write_raw_fragment<W: ?Sized + std::io::Write>(
		&mut self,
		writer: &mut W,
		fragment: &str,
	) -> std::io::Result<()> {
		if self.depth + depth(fragment.as_bytes()) > self.limit {
			return Err(std::io::Error::other("JSON nested too deeply"));
		}
		writer.write_all(fragment.as_bytes())
	}
}

/// Reused key buffers, one per nesting depth.
#[derive(Default)]
pub(crate) struct Scratch {
	keys: Vec<Vec<String>>,
	duplicate: bool,
}

/// The most bytes of [`Scratch`] kept per byte of the document just read. A member takes at least five
/// bytes of JSON and fills a `String` and its smallest allocation, so no document outgrows its own.
const SCRATCH_RATIO: usize = 8;

impl Scratch {
	/// Drop the buffers once they hold more than a document of `len` bytes needs, so what one large
	/// document filled isn't kept for the small ones after it.
	fn trim(&mut self, len: usize) {
		let held: usize = (self.keys.iter().flatten())
			.map(|key| key.capacity() + std::mem::size_of::<String>())
			.sum();
		if held > len.saturating_mul(SCRATCH_RATIO) {
			self.keys = Vec::new();
		}
	}
}

struct Check<'a> {
	scratch: &'a mut Scratch,
	depth: usize,
}

impl<'de> serde::de::DeserializeSeed<'de> for Check<'_> {
	type Value = ();

	fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
		decoder.deserialize_any(self)
	}
}

impl<'de> serde::de::Visitor<'de> for Check<'_> {
	type Value = ();

	fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
		formatter.write_str("a JSON value")
	}

	fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
		Ok(())
	}
	fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
		Ok(())
	}
	fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
		Ok(())
	}
	fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
		Ok(())
	}
	fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
		Ok(())
	}
	fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<(), E> {
		Ok(())
	}
	fn visit_string<E: serde::de::Error>(self, _: String) -> Result<(), E> {
		Ok(())
	}

	fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
		let Check { scratch, depth } = self;
		while seq
			.next_element_seed(Check {
				scratch: &mut *scratch,
				depth: depth + 1,
			})?
			.is_some()
		{}
		Ok(())
	}

	fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
		let Check { scratch, depth } = self;
		let mut len = 0;
		let mut ordered = true;
		while let Some(key) = map.next_key_seed(Key)? {
			{
				if scratch.keys.len() <= depth {
					scratch.keys.resize_with(depth + 1, Vec::new);
				}
				let keys = &mut scratch.keys[depth];
				if len > 0 {
					match keys[len - 1].as_str().cmp(&key) {
						std::cmp::Ordering::Equal => {
							scratch.duplicate = true;
							return Err(serde::de::Error::custom("duplicate key"));
						}
						std::cmp::Ordering::Greater => ordered = false,
						std::cmp::Ordering::Less => {}
					}
				}
				if len == keys.len() {
					keys.push(key.into_owned());
				} else {
					keys[len].clear();
					keys[len].push_str(&key);
				}
				len += 1;
			}
			map.next_value_seed(Check {
				scratch: &mut *scratch,
				depth: depth + 1,
			})?;
		}
		if len == 0 || ordered {
			return Ok(());
		}
		let keys = &mut scratch.keys[depth][..len];
		keys.sort_unstable();
		if keys.windows(2).any(|pair| pair[0] == pair[1]) {
			scratch.duplicate = true;
			return Err(serde::de::Error::custom("duplicate key"));
		}
		Ok(())
	}
}

pub(crate) struct Key;

impl<'de> serde::de::DeserializeSeed<'de> for Key {
	type Value = std::borrow::Cow<'de, str>;

	fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<Self::Value, D::Error> {
		struct KeyVisitor;
		impl<'de> serde::de::Visitor<'de> for KeyVisitor {
			type Value = std::borrow::Cow<'de, str>;

			fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
				formatter.write_str("a JSON object key")
			}

			fn visit_borrowed_str<E: serde::de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
				Ok(std::borrow::Cow::Borrowed(value))
			}

			fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
				Ok(std::borrow::Cow::Owned(value.to_owned()))
			}

			fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
				Ok(std::borrow::Cow::Owned(value))
			}
		}
		decoder.deserialize_str(KeyVisitor)
	}
}

#[cfg(test)]
pub(crate) mod test;
