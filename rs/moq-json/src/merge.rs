//! Apply a JSON merge patch directly into the retained value.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::strict::{Key, Scratch};

/// Validate the complete frame before changing the retained value, then apply its patch in place.
/// Existing object keys and numeric values are reused instead of building a patch tree.
///
/// `size`, when given, is the target's [`compact_len`] and is kept exact by measuring only the
/// members the patch touches.
pub(crate) fn apply_bytes(
	target: &mut Value,
	size: Option<&mut usize>,
	bytes: &[u8],
	scratch: &mut Scratch,
) -> crate::Result<()> {
	crate::strict::check(bytes, scratch)?;
	Ok(apply(target, Size(size), bytes)?)
}

/// Apply a patch emitted by our serializer, whose keys and syntax were already checked.
pub(crate) fn apply_generated_bytes(target: &mut Value, bytes: &[u8]) -> serde_json::Result<()> {
	apply(target, Size(None), bytes)
}

fn apply(target: &mut Value, size: Size, bytes: &[u8]) -> serde_json::Result<()> {
	use serde::de::DeserializeSeed;
	let mut decoder = serde_json::Deserializer::from_slice(bytes);
	Patch {
		target,
		size,
		deletion: false,
	}
	.deserialize(&mut decoder)?;
	Ok(())
}

/// The bytes `value` takes as compact JSON, counted without allocating them.
pub(crate) fn compact_len<T: serde::Serialize + ?Sized>(value: &T) -> usize {
	struct Count(usize);

	impl std::io::Write for Count {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0 += bytes.len();
			Ok(bytes.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	let mut count = Count(0);
	serde_json::to_writer(&mut count, value).expect("a JSON value always serializes");
	count.0
}

/// The compact JSON length of the whole document being patched, or `None` when nobody needs it.
struct Size<'a>(Option<&'a mut usize>);

impl Size<'_> {
	fn reborrow(&mut self) -> Size<'_> {
		Size(self.0.as_deref_mut())
	}

	fn grow<T: serde::Serialize + ?Sized>(&mut self, value: &T) {
		if let Some(size) = &mut self.0 {
			**size += compact_len(value);
		}
	}

	fn shrink<T: serde::Serialize + ?Sized>(&mut self, value: &T) {
		if let Some(size) = &mut self.0 {
			**size -= compact_len(value);
		}
	}

	/// Count a new member's key and delimiters, in an object that held `others` members.
	fn insert(&mut self, key: &str, others: usize) {
		if let Some(size) = &mut self.0 {
			**size += member_overhead(key, others);
		}
	}

	/// Uncount a member's key and delimiters, leaving its object `others` members.
	fn remove(&mut self, key: &str, others: usize) {
		if let Some(size) = &mut self.0 {
			**size -= member_overhead(key, others);
		}
	}
}

/// What a member takes besides its value: the key, a colon, and a comma beside any `others`.
fn member_overhead(key: &str, others: usize) -> usize {
	compact_len(key) + 1 + usize::from(others > 0)
}

struct Patch<'a> {
	target: &'a mut Value,
	size: Size<'a>,
	/// Whether a null deletes the target, which the caller then drops.
	deletion: bool,
}

impl Patch<'_> {
	/// Replace the target wholesale.
	fn replace(mut self, value: Value) {
		self.size.shrink(self.target);
		self.size.grow(&value);
		*self.target = value;
	}
}

impl<'de> serde::de::DeserializeSeed<'de> for Patch<'_> {
	type Value = bool;

	fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<bool, D::Error> {
		decoder.deserialize_any(self)
	}
}

impl<'de> serde::de::Visitor<'de> for Patch<'_> {
	type Value = bool;

	fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
		formatter.write_str("a JSON merge patch")
	}

	/// Whether the target is deleted, in which case its value is no longer counted.
	fn visit_unit<E: serde::de::Error>(mut self) -> Result<bool, E> {
		if self.deletion {
			self.size.shrink(self.target);
			Ok(true)
		} else {
			self.replace(Value::Null);
			Ok(false)
		}
	}

	fn visit_none<E: serde::de::Error>(self) -> Result<bool, E> {
		self.visit_unit()
	}

	fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<bool, E> {
		self.replace(Value::Bool(value));
		Ok(false)
	}

	fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<bool, E> {
		self.replace(Value::from(value));
		Ok(false)
	}

	fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<bool, E> {
		self.replace(Value::from(value));
		Ok(false)
	}

	fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<bool, E> {
		self.replace(Value::from(value));
		Ok(false)
	}

	fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<bool, E> {
		self.replace(Value::from(value));
		Ok(false)
	}

	fn visit_string<E: serde::de::Error>(self, value: String) -> Result<bool, E> {
		self.replace(Value::String(value));
		Ok(false)
	}

	fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
		let mut values = Vec::with_capacity(seq.size_hint().unwrap_or(0));
		while let Some(value) = seq.next_element()? {
			values.push(value);
		}
		self.replace(Value::Array(values));
		Ok(false)
	}

	fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
		let Self { target, mut size, .. } = self;
		if !target.is_object() {
			let empty = Value::Object(Map::new());
			size.shrink(target);
			size.grow(&empty);
			*target = empty;
		}
		let object = target.as_object_mut().expect("target is an object");
		let mut deleted = HashSet::new();
		while let Some(key) = map.next_key_seed(Key)? {
			// Members leave `object` only after the patch, but stop counting as they are deleted.
			let members = object.len() - deleted.len();
			if let Some(value) = object.get_mut(key.as_ref()) {
				let remove = map.next_value_seed(Patch {
					target: value,
					size: size.reborrow(),
					deletion: true,
				})?;
				if remove {
					size.remove(&key, members - 1);
					deleted.insert(key);
				}
			} else {
				let mut value = Value::Null;
				size.grow(&value);
				if !map.next_value_seed(Patch {
					target: &mut value,
					size: size.reborrow(),
					deletion: true,
				})? {
					size.insert(&key, members);
					object.insert(key.into_owned(), value);
				}
			}
		}
		// `Map::remove` swap-removes under `serde_json`'s `preserve_order`, scrambling remaining
		// member order; `retain` keeps order both with and without it. It walks the whole object,
		// so it runs once for the patch, not once per deletion.
		if !deleted.is_empty() {
			object.retain(|key, _| !deleted.contains(key.as_str()));
		}
		Ok(false)
	}
}

#[cfg(test)]
mod test;
