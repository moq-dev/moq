//! Lite-07 announce compression: an ANNOUNCE_START may copy the
//! head of a live announcement's path, naming that base by its distance back from the
//! stream's next unassigned Announce ID.
//!
//! The codec in `announce.rs` stays stateless and carries bases as they travel. The
//! decoder here resolves them against the stream's live announcements, which the
//! subscriber has to track anyway, and the encoder picks them.

use std::collections::{HashMap, HashSet};

use kixel_net::Few;

use crate::{
	Error, Path,
	coding::{Form, varint},
	util::shrink,
};

use super::{PathRef, Version};

/// The live announcements on one stream by Announce ID, each with its wire suffix,
/// which is all a base can name.
#[derive(Debug, Default)]
struct Live {
	next: u64,
	suffixes: HashMap<u64, Path>,
}

impl Live {
	/// The suffix of the live announcement with this id.
	fn suffix(&self, id: u64) -> Result<&Path, Error> {
		self.suffixes.get(&id).ok_or(Error::ProtocolViolation)
	}

	/// The id `distance` back from the next, or `None` for 0.
	fn base(&self, distance: u64) -> Result<Option<u64>, Error> {
		if distance == 0 {
			return Ok(None);
		}
		self.next
			.checked_sub(distance)
			.map(Some)
			.ok_or(Error::ProtocolViolation)
	}
}

/// Resolve `path` against the live suffix `base` names, or `None` when the result is
/// no path this node can hold. Naming a head `base` lacks is the sender's own fault.
fn resolve(base: Option<&Path>, path: PathRef) -> Result<Option<Path>, Error> {
	let Some(base) = base else {
		return Ok(Some(path.rest));
	};
	let keep = usize::try_from(path.keep).map_err(|_| Error::ProtocolViolation)?;
	let suffix = base.head_join(keep, &path.rest).ok_or(Error::ProtocolViolation)?;
	Ok(suffix
		.ok()
		.filter(|suffix| crate::path::wire_depth(suffix) <= Path::MAX_PARTS))
}

/// Resolves the bases on a received announce stream. Only used on versions with
/// announce ids; before lite-06 nothing is ever referenced, so nothing is recorded.
#[derive(Debug, Default)]
pub(crate) struct AnnounceDecoder {
	live: Live,
	/// The live ids whose path was refused, which a base names only to be refused too.
	refused: HashSet<u64>,
}

impl AnnounceDecoder {
	/// An ANNOUNCE_START: assign it the next id, and resolve its suffix, or `None` when
	/// that suffix, or the base it names, is no path this node can hold.
	pub fn start(&mut self, suffix: Option<PathRef>) -> Result<Option<Path>, Error> {
		let suffix = match suffix {
			Some(suffix) => match self.live.base(suffix.base)? {
				Some(id) if self.refused.contains(&id) => None,
				Some(id) => resolve(Some(self.live.suffix(id)?), suffix)?,
				None => resolve(None, suffix)?,
			},
			None => None,
		};
		let id = self.live.next;
		self.live.next += 1;
		match &suffix {
			Some(suffix) => {
				self.live.suffixes.insert(id, suffix.clone());
			}
			None => {
				self.refused.insert(id);
			}
		}
		Ok(suffix)
	}

	/// The id the last start assigned.
	pub fn last(&self) -> u64 {
		self.live.next.saturating_sub(1)
	}

	/// The suffix of the live id an ANNOUNCE_UPDATE names, which stays live. An id whose path was refused has none.
	pub fn get(&self, id: u64) -> Result<Path, Error> {
		self.live.suffix(id).cloned()
	}

	/// An ANNOUNCE_END: retire the id, returning its suffix, or `None` if it was refused.
	pub fn end(&mut self, id: u64) -> Result<Option<Path>, Error> {
		if let Some(suffix) = self.live.suffixes.remove(&id) {
			shrink(&mut self.live.suffixes);
			return Ok(Some(suffix));
		}
		match self.refused.remove(&id) {
			true => {
				shrink(&mut self.refused);
				Ok(None)
			}
			false => Err(Error::ProtocolViolation),
		}
	}
}

/// The live ids under a run of leading path segments. Every node holds the ids of the
/// entries beneath it, so the entry sharing the longest head with a query is found by
/// walking the query down once, at a cost that grows with its length rather than with
/// the number of entries.
#[derive(Debug, Default)]
struct Trie {
	children: HashMap<String, Node>,
}

#[derive(Debug)]
struct Node {
	/// Nearly always one, below the segments entries share.
	ids: Few<u64, ()>,
	children: HashMap<String, Node>,
}

impl Trie {
	fn insert<'a>(&mut self, keys: impl Iterator<Item = &'a str>, id: u64) {
		let mut children = &mut self.children;
		for key in keys {
			let node = children.entry(key.to_owned()).or_insert_with(|| Node {
				ids: Few::default(),
				children: HashMap::new(),
			});
			node.ids.insert(id, ());
			children = &mut node.children;
		}
	}

	fn remove<'a>(&mut self, keys: impl Iterator<Item = &'a str>, id: u64) {
		Self::remove_from(&mut self.children, keys, id);
	}

	fn remove_from<'a>(children: &mut HashMap<String, Node>, mut keys: impl Iterator<Item = &'a str>, id: u64) {
		let Some(key) = keys.next() else {
			return;
		};
		let Some(node) = children.get_mut(key) else {
			return;
		};
		node.ids.remove(&id);
		// Nothing else passes through here, so nothing else is beneath it either.
		if node.ids.is_empty() {
			children.remove(key);
			shrink(children);
			return;
		}
		Self::remove_from(&mut node.children, keys, id);
	}

	/// How many leading keys the query shares with its closest entry, and that entry's
	/// id, preferring the newest (the smallest distance to encode).
	fn longest<'a>(&self, keys: impl Iterator<Item = &'a str>) -> Option<(usize, u64)> {
		let mut children = &self.children;
		let mut best = None;
		for (depth, key) in keys.enumerate() {
			let Some(node) = children.get(key) else {
				break;
			};
			let newest = *node.ids.last_key().expect("a node without ids is pruned");
			best = Some((depth + 1, newest));
			children = &node.children;
		}
		best
	}
}

/// Picks the bases for an outgoing announce stream, and assigns Announce IDs on
/// versions that have them. Only lite-07 keeps the live set, since nothing earlier
/// can name a base.
///
/// A trie over the live paths by segment finds the longest shared head. A base is
/// used only when it encodes smaller than the literal.
#[derive(Debug)]
pub(crate) struct AnnounceEncoder {
	version: Version,
	live: Live,
	heads: Trie,
}

impl AnnounceEncoder {
	pub fn new(version: Version) -> Self {
		Self {
			version,
			live: Live::default(),
			heads: Trie::default(),
		}
	}

	/// An ANNOUNCE_START: its id (on versions that assign one) and its wire suffix.
	pub fn start(&mut self, suffix: Path) -> (Option<u64>, PathRef) {
		if !self.version.has_announce_id() {
			return (None, PathRef::literal(suffix));
		}

		let id = self.live.next;
		self.live.next += 1;

		if !self.version.has_announce_compression() {
			return (Some(id), PathRef::literal(suffix));
		}

		// Distances count back from the id this START takes.
		let path = self.path_ref(&suffix, id);
		self.heads.insert(suffix.parts(), id);
		self.live.suffixes.insert(id, suffix);
		(Some(id), path)
	}

	/// An ANNOUNCE_END for a live `id`.
	pub fn end(&mut self, id: u64) {
		if !self.version.has_announce_compression() {
			return;
		}
		let suffix = self.live.suffixes.remove(&id).expect("end for a live id");
		shrink(&mut self.live.suffixes);
		self.heads.remove(suffix.parts(), id);
	}

	/// How many claims the peer holds.
	#[cfg(feature = "_fuzz")]
	pub fn held(&self) -> usize {
		self.live.suffixes.len()
	}

	/// The wire form of `suffix`, sized from its parts so only the winner is built.
	fn path_ref(&self, suffix: &Path, next: u64) -> PathRef {
		let form: Form = self.version.into();
		let literal = || PathRef::literal(suffix.clone());
		let Some((keep, id)) = self.heads.longest(suffix.parts()) else {
			return literal();
		};
		// Where the segments after `keep` start, sharing the suffix's buffer.
		let rest = suffix.skip(keep).expect("the longest shared head is within the suffix");

		let base = next - id;
		let keep = keep as u64;
		let size = varint_size(base, form) + varint_size(keep, form) + string_size(&rest, form);
		match size < varint_size(0, form) * 2 + string_size(suffix, form) {
			true => PathRef { base, keep, rest },
			false => literal(),
		}
	}
}

/// The bytes `value` takes as a varint in `form`.
fn varint_size(value: u64, form: Form) -> usize {
	varint::size(value, form).expect("sizing a value in varint range")
}

/// The bytes `path` takes on the wire: a varint length, then the string.
fn string_size(path: &Path, form: Form) -> usize {
	let len = path.as_str().len();
	varint_size(len as u64, form) + len
}

#[cfg(test)]
mod tests;
