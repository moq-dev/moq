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
	/// The include ID and publisher identity, when the resource belongs to one.
	pub include: Option<Include>,
	/// The resource requested under the broadcast.
	pub resource: Resource,
}

/// The include catalog and stream named inside a broadcast's identity URL.
///
/// An include's resource nests under the served broadcast as
/// `{broadcast}/@{token}/include/{id}/{kind}/{rendition}/@{include-token}/`
/// followed by the [`Resource`] file (`media.m3u8`, `init.{hash}.mp4`, or `seg/{segment}.m4s`).
/// The broadcast's own `@{token}` comes first, so [`Route::broadcast`] stays the parent's
/// path and a path-based policy check covers its includes. A denied include answers
/// `403`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Include {
	/// The include ID in the parent catalog, percent-decoded.
	pub id: String,
	/// The include's identity token, percent-decoded and without its `@`.
	pub token: String,
}

/// A resource under a broadcast.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Resource {
	/// `master.m3u8`: the HLS multivariant playlist of the identity serving the broadcast now.
	Master,
	/// `manifest.mpd`: the DASH manifest of the identity serving the broadcast now.
	Manifest,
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
	/// `@{token}/{kind}/{rendition}/init.{hash}.mp4`: a video or audio rendition's CMAF init
	/// segment, answered by [`Rendition::init`](super::Rendition::init). A text rendition has none.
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
	/// `@{token}/{kind}/{rendition}/seg/{segment}.m4s`: a media segment, or `.vtt` for a text
	/// rendition's WebVTT segment, answered by [`Rendition::segment`](super::Rendition::segment).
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
}

impl Route {
	/// Parse a request path such as `/project/live/@{token}/video/hd/media.m3u8`, or `None`
	/// when it addresses nothing, including a broadcast that is no valid [`moq_net::Path`].
	///
	/// The broadcast occupies every segment before the resource suffix, which for every
	/// resource but the master and manifest starts with the `@{token}` segment. Each segment is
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
		let tail = match parts.as_slice() {
			[.., directory, _] if directory == "seg" => 2,
			[.., file] if file == "media.m3u8" || init_hash(file).is_some() => 1,
			_ => 0,
		};
		let end = parts.len() - tail;
		let include = if tail != 0 {
			match &parts[..end] {
				[.., parent, directory, id, kind, _, child]
					if directory == "include"
						&& parse_token(parent).is_some()
						&& Kind::parse(kind).is_some()
						&& parse_token(child).is_some() =>
				{
					// Every slot has the include shape; otherwise the ordinary arms below
					// parse the untouched parts as a longer broadcast path.
					let include = Include {
						id: id.clone(),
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
			[broadcast @ .., file] if file == "manifest.mpd" => (broadcast, Resource::Manifest),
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
					kind: Kind::parse(kind).filter(|kind| *kind != Kind::Text)?,
					rendition: rendition.clone(),
					hash: init_hash(file)?.to_string(),
				},
			),
			[broadcast @ .., identity, kind, rendition, directory, file] if directory == "seg" => {
				let kind = Kind::parse(kind)?;
				let extension = match kind {
					Kind::Text => ".vtt",
					Kind::Video | Kind::Audio => ".m4s",
				};
				(
					broadcast,
					Resource::Segment {
						token: parse_token(identity)?,
						kind,
						rendition: rendition.clone(),
						segment: segments::Id::parse(file.strip_suffix(extension)?)?,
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
mod tests {
	use super::*;
	use segments::{At, Id};

	#[test]
	fn parses_multisegment_broadcast_and_encoded_rendition() {
		assert_eq!(
			Route::parse("/project/live/@run/video/cam%231%2Fmain%3Falt/media.m3u8"),
			Some(Route {
				broadcast: moq_net::Path::from_static("project/live"),
				include: None,
				resource: Resource::Media {
					token: "run".to_string(),
					kind: Kind::Video,
					rendition: "cam#1/main?alt".to_string(),
				},
			})
		);
	}

	#[test]
	fn parses_encoded_dash_rendition_as_one_segment() {
		let parsed = |path| {
			let route = Route::parse(path)?;
			let rendition = match &route.resource {
				Resource::Media { rendition, .. }
				| Resource::Init { rendition, .. }
				| Resource::Segment { rendition, .. } => rendition.clone(),
				Resource::Master | Resource::Manifest => return None,
			};
			Some((route.broadcast.to_string(), rendition))
		};

		// The manifest for broadcast `live` and rendition `video/1080p` emits these paths.
		// Unencoded, the same name names no identity.
		let cases = [
			("/live/@run/video/video%2F1080p/init.0123abcd.mp4", "video/1080p"),
			("/live/@run/video/video%2F1080p/seg/ab12cd34.t2000.m4s", "video/1080p"),
			("/live/@run/video/cam%3F1/init.0123abcd.mp4", "cam?1"),
			("/live/@run/video/cam%231/media.m3u8", "cam#1"),
			("/live/@run/audio/100%25/init.0123abcd.mp4", "100%"),
			("/live/@run/video/price%249/seg/ab12cd34.t0.m4s", "price$9"),
		];
		for (path, rendition) in cases {
			assert_eq!(parsed(path), Some(("live".into(), rendition.into())), "{path}");
		}
		assert_eq!(parsed("/live/@run/video/video/1080p/init.0123abcd.mp4"), None);
	}

	#[test]
	fn parses_all_resource_routes() {
		let resource = |path| Route::parse(path).map(|route| route.resource);
		let segment = |generation: Option<&str>, at| Resource::Segment {
			token: "run".to_string(),
			kind: Kind::Video,
			rendition: "main".to_string(),
			segment: Id {
				generation: generation.map(str::to_string),
				tag: "ab12cd34".to_string(),
				at,
			},
		};
		assert_eq!(resource("/project/live/master.m3u8"), Some(Resource::Master));
		assert_eq!(resource("/project/live/manifest.mpd"), Some(Resource::Manifest));
		assert_eq!(
			resource("/project/live/@run/audio/main/init.0123abcd.mp4"),
			Some(Resource::Init {
				token: "run".to_string(),
				kind: Kind::Audio,
				rendition: "main".to_string(),
				hash: "0123abcd".to_string(),
			})
		);
		assert_eq!(
			resource("/project/live/@run/video/main/seg/ab12cd34.42.m4s"),
			Some(segment(None, At::Sequence(42)))
		);
		assert_eq!(
			resource("/project/live/@run/video/main/seg/run-1.ab12cd34.42.m4s"),
			Some(segment(Some("run-1"), At::Sequence(42)))
		);
		assert_eq!(
			resource("/project/live/@run/video/main/seg/ab12cd34.t2000.m4s"),
			Some(segment(None, At::Pts(2000)))
		);
		assert_eq!(
			resource("/project/live/@run/video/main/seg/init.ab12cd34.t2000.m4s"),
			Some(segment(Some("init"), At::Pts(2000)))
		);
		assert!(Route::parse("/master.m3u8").is_none());
		assert!(
			Route::parse("/project/live/video/main/media.m3u8").is_none(),
			"a rendition URL names its identity"
		);
		assert!(Route::parse("/project/live/@/video/main/media.m3u8").is_none());
		assert!(Route::parse("/project/live/@run/video/main/unknown").is_none());
		assert!(Route::parse("/project/live/@run/data/main/media.m3u8").is_none());
		assert!(Route::parse("/project/live/@run/video/main/init.mp4").is_none());
		assert!(Route::parse("/project/live/@run/video/main/init..mp4").is_none());
		assert!(Route::parse("/project/live/@run/video/main/seg/ab12cd34.tx.m4s").is_none());
		assert!(
			Route::parse("/project/live/@run/video/main/seg/42.m4s").is_none(),
			"a segment URL names its record track"
		);
		assert!(Route::parse("/project/live/@run/video/main/seg/1.ts").is_none());
	}

	#[test]
	fn text_renditions_serve_vtt_segments_and_no_init() {
		let resource = |path| Route::parse(path).map(|route| route.resource);
		assert_eq!(
			resource("/project/live/@run/text/subs/seg/ab12cd34.t2000.vtt"),
			Some(Resource::Segment {
				token: "run".to_string(),
				kind: Kind::Text,
				rendition: "subs".to_string(),
				segment: Id {
					generation: None,
					tag: "ab12cd34".to_string(),
					at: At::Pts(2000),
				},
			})
		);
		assert_eq!(
			resource("/project/live/@run/text/subs/media.m3u8"),
			Some(Resource::Media {
				token: "run".to_string(),
				kind: Kind::Text,
				rendition: "subs".to_string(),
			})
		);
		assert!(Route::parse("/project/live/@run/text/subs/seg/ab12cd34.42.m4s").is_none());
		assert!(Route::parse("/project/live/@run/video/main/seg/ab12cd34.42.vtt").is_none());
		assert!(Route::parse("/project/live/@run/text/subs/init.0123abcd.mp4").is_none());
	}

	#[test]
	fn rejects_empty_path_segments() {
		assert!(Route::parse("/project//live/master.m3u8").is_none());
	}

	#[test]
	fn an_encoded_separator_stays_in_its_broadcast_segment() {
		for (url, broadcast) in [
			("/project/private%2F/master.m3u8", r"project/private\/"),
			("/project%2Fprivate/master.m3u8", r"project\/private"),
			("/a%5Cb/master.m3u8", r"a\\b"),
		] {
			// Until the previous release is gone, a trailing escaped `/` is refused as a path,
			// which reaches `project/private` no more than a whole segment does.
			let Some(route) = Route::parse(url) else {
				assert!(moq_net::Path::new(broadcast).is_err(), "{url}");
				continue;
			};
			assert_eq!(route.broadcast.as_str(), broadcast, "{url}");
			assert!(
				!route
					.broadcast
					.has_prefix(&moq_net::Path::from_static("project/private")),
				"{url}"
			);
		}
	}

	#[test]
	fn include_resources_keep_the_parent_policy_path() {
		for suffix in ["media.m3u8", "init.abcd.mp4", "seg/abcd.7.m4s"] {
			let route = Route::parse(&format!(
				"/room/live/@parent/include/a%2Fb/video/same%2Fname/@child/{suffix}"
			))
			.unwrap();
			assert_eq!(route.broadcast.as_str(), "room/live");
			assert_eq!(
				route.include,
				Some(Include {
					id: "a/b".into(),
					token: "child".into()
				})
			);
			let token = match route.resource {
				Resource::Media { token, .. } | Resource::Init { token, .. } | Resource::Segment { token, .. } => token,
				_ => panic!("wrong resource"),
			};
			assert_eq!(token, "parent");
		}
		let own = Route::parse("/room/@parent/include/id/@child/video/main/media.m3u8").unwrap();
		assert_eq!(own.broadcast.as_str(), "room/@parent/include/id");
		assert!(own.include.is_none());
		let escaped = Route::parse("/room%2Flive/@parent/include/id/video/main/@child/media.m3u8").unwrap();
		assert_eq!(escaped.broadcast.as_str(), r"room\/live");
		// Include-shaped but for the child slot: an ordinary URL on a longer broadcast path.
		let own = Route::parse("/room/@parent/include/id/video/@run/audio/seg/media.m3u8").unwrap();
		assert_eq!(own.broadcast.as_str(), "room/@parent/include/id/video");
		assert!(own.include.is_none());
		match own.resource {
			Resource::Media { token, kind, rendition } => {
				assert_eq!(token, "run");
				assert_eq!(kind, Kind::Audio);
				assert_eq!(rendition, "seg");
			}
			_ => panic!("wrong resource"),
		}
	}
}
