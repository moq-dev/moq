//! The request paths an export serves, parsed.

use percent_encoding::percent_decode_str;

use super::Kind;
use super::segments;

/// A parsed request path: the broadcast, and the resource under it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Route {
	/// The broadcast path, each URL segment percent-decoded and escaped into one path segment.
	/// An embedder that scopes its origin rewrites this relative to that scope before looking it up.
	pub broadcast: moq_net::Path,
	/// The include and its publisher identity, when the resource belongs to one.
	pub include: Option<Include>,
	/// The resource requested under the broadcast.
	pub resource: Resource,
}

/// The include catalog and stream named inside a broadcast's identity URL.
///
/// An include's resource nests under the served broadcast as
/// `{broadcast}/@{token}/include/{hash}/{kind}/{rendition}/@{include-token}/`
/// followed by the [`Resource`] file (`media.m3u8`, `init.{hash}.mp4`, or `seg/{segment}.m4s`).
/// The include's `{hash}` has a fixed length, so a long ID is not repeated in every URL.
/// The broadcast's own `@{token}` comes first, so [`Route::broadcast`] stays the parent's
/// path and a path-based policy check covers its includes. A denied include answers
/// `403`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Include {
	/// The hash naming the include, percent-decoded: the first 8 bytes of the SHA-256 of its ID
	/// in the parent catalog, as 16 lowercase hex digits. Any other text names no include.
	pub hash: String,
	/// The include's identity token, percent-decoded and without its `@`.
	pub token: String,
}

/// A resource under a broadcast.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Resource {
	/// `master.m3u8`: the HLS multivariant playlist of the identity serving the broadcast now.
	Master,
	/// `@{token}/{kind}/{rendition}/media.m3u8`: a rendition's HLS media playlist.
	#[non_exhaustive]
	Media {
		/// The publisher identity's URL token, percent-decoded and without its `@`.
		token: String,
		/// The rendition's kind.
		kind: Kind,
		/// The rendition's name, percent-decoded.
		rendition: String,
	},
	/// `@{token}/{kind}/{rendition}/init.{hash}.mp4`: a rendition's CMAF init segment,
	/// answered by [`Rendition::init`](super::Rendition::init).
	#[non_exhaustive]
	Init {
		/// The publisher identity's URL token, percent-decoded and without its `@`.
		token: String,
		/// The rendition's kind.
		kind: Kind,
		/// The rendition's name, percent-decoded.
		rendition: String,
		/// The hash of the init bytes the URL names.
		hash: String,
	},
	/// `@{token}/{kind}/{rendition}/seg/{segment}.m4s`: a media segment, answered by
	/// [`Rendition::segment`](super::Rendition::segment).
	#[non_exhaustive]
	Segment {
		/// The publisher identity's URL token, percent-decoded and without its `@`.
		token: String,
		/// The rendition's kind.
		kind: Kind,
		/// The rendition's name, percent-decoded.
		rendition: String,
		/// The segment the file name addresses.
		segment: segments::Id,
	},
	/// `@{token}/{kind}/{rendition}/part/{segment}.{part}.m4s`: one fixed-time LL-HLS part,
	/// cut from the cached groups when requested.
	#[non_exhaustive]
	Part {
		/// The publisher identity's URL token, percent-decoded and without its `@`.
		token: String,
		/// The rendition's kind.
		kind: Kind,
		/// The rendition's name, percent-decoded.
		rendition: String,
		/// The segment the file name addresses.
		segment: segments::Id,
		/// The part's position among the listed windows.
		part: usize,
	},
}

impl Include {
	/// The [`hash`](Self::hash) naming the include `id`.
	pub(crate) fn hash(id: &str) -> String {
		// The hash only has to tell apart the includes one catalog lists.
		super::short_hash(&rind::digest::digest(&rind::digest::SHA256, id.as_bytes()))
	}
}

impl Route {
	/// Parse a request path such as `/project/live/@{token}/video/hd/media.m3u8`, or `None`
	/// when it addresses nothing, including a broadcast that is no valid [`moq_net::Path`].
	///
	/// The broadcast occupies every segment before the resource suffix, which for every
	/// resource but the master starts with the `@{token}` segment. Each segment is
	/// percent-decoded. A broadcast segment's decoded bytes are one path segment's content, so an
	/// encoded `/` is escaped into its segment rather than splitting it, and cannot smuggle a
	/// different broadcast past a policy check on [`broadcast`](Self::broadcast).
	pub fn parse(path: &str) -> Option<Self> {
		let mut parts = path
			.strip_prefix('/')?
			.split('/')
			.map(|part| {
				percent_decode_str(part)
					.decode_utf8()
					.ok()
					.map(|part| part.into_owned())
			})
			.collect::<Option<Vec<_>>>()?;
		if parts.iter().any(String::is_empty) {
			return None;
		}

		// Put the child identity after the rendition: this suffix cannot also be an
		// ordinary rendition URL for a longer broadcast path. The kind would occupy
		// that URL's @identity slot, so the two grammars are disjoint.
		// The master playlist names no rendition, so the whole path before it is the broadcast.
		let tail = match parts.as_slice() {
			[.., file] if file == "master.m3u8" => 0,
			[.., directory, _] if directory == "seg" || directory == "part" => 2,
			[.., file] if file == "media.m3u8" || init_hash(file).is_some() => 1,
			_ => 0,
		};
		let end = parts.len() - tail;
		let include = if tail != 0 {
			match &parts[..end] {
				[.., parent, directory, hash, kind, _, child]
					if directory == "include"
						&& parse_token(parent).is_some()
						&& Kind::parse(kind).is_some()
						&& parse_token(child).is_some() =>
				{
					// Every slot has the include shape; otherwise the ordinary arms below
					// parse the untouched parts as a longer broadcast path.
					let include = Include {
						hash: hash.clone(),
						token: parse_token(child)?,
					};
					parts.remove(end - 1);
					parts.drain(end - 5..end - 3);
					Some(include)
				}
				_ => None,
			}
		} else {
			None
		};

		let (broadcast, resource) = match parts.as_slice() {
			[broadcast @ .., file] if file == "master.m3u8" => (broadcast, Resource::Master),
			[broadcast @ .., identity, kind, rendition, file] if file == "media.m3u8" => (
				broadcast,
				Resource::Media {
					token: parse_token(identity)?,
					kind: Kind::parse(kind)?,
					rendition: rendition.clone(),
				},
			),
			[broadcast @ .., identity, kind, rendition, file] if init_hash(file).is_some() => (
				broadcast,
				Resource::Init {
					token: parse_token(identity)?,
					kind: Kind::parse(kind)?,
					rendition: rendition.clone(),
					hash: init_hash(file)?.to_string(),
				},
			),
			[broadcast @ .., identity, kind, rendition, directory, file] if directory == "seg" => (
				broadcast,
				Resource::Segment {
					token: parse_token(identity)?,
					kind: Kind::parse(kind)?,
					rendition: rendition.clone(),
					segment: segments::Id::parse(file.strip_suffix(".m4s").or_else(|| file.strip_suffix(".vtt"))?)?,
				},
			),
			[broadcast @ .., identity, kind, rendition, directory, file] if directory == "part" => {
				let (segment, part) = segments::parse_part(file.strip_suffix(".m4s")?)?;
				(
					broadcast,
					Resource::Part {
						token: parse_token(identity)?,
						kind: Kind::parse(kind)?,
						rendition: rendition.clone(),
						segment,
						part,
					},
				)
			}
			_ => return None,
		};

		if broadcast.is_empty() {
			return None;
		}
		let broadcast: Vec<_> = broadcast.iter().map(|part| moq_net::path::escape(part)).collect();
		Some(Self {
			broadcast: moq_net::Path::new(&broadcast.join("/")).ok()?,
			include,
			resource,
		})
	}
}

/// The identity token an `@{token}` path segment names.
fn parse_token(part: &str) -> Option<String> {
	part.strip_prefix('@')
		.filter(|token| !token.is_empty())
		.map(str::to_string)
}

/// The content hash in an `init.{hash}.mp4` file name.
fn init_hash(file: &str) -> Option<&str> {
	file.strip_prefix("init.")?
		.strip_suffix(".mp4")
		.filter(|hash| !hash.is_empty())
}

#[cfg(test)]
mod test;
