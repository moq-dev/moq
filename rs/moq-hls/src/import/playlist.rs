//! Reads the playlists the importer follows straight from their held text.
//!
//! A reader keeps the text and hands out one entry at a time borrowed from it, so what a playlist
//! costs to hold is its text, whatever its lines carry. Only what the importer uses is read: every
//! other tag, low-latency parts and `EXT-X-KEY` included, is passed over.
//!
//! A tag ends with its line, so nothing after its value is taken for a URI, and an attribute list
//! never runs into the next line. A header tag or a master playlist entry whose value cannot be
//! read is passed over; an unreadable `EXT-X-MAP` or `EXT-X-BYTERANGE` fails the playlist instead,
//! since the segments after it would import the wrong bytes.

use crate::{Error, Result};

/// What separates a line's content from its edges.
const BLANK: [char; 2] = [' ', '\t'];

/// One line of a playlist that is neither blank nor a comment.
#[derive(Clone, Copy)]
enum Line<'a> {
	/// `#EXT…`, split at its first `:`. The name excludes the `#`.
	Tag {
		name: &'a str,
		value: &'a str,
	},
	Uri(&'a str),
}

/// The text after a playlist's `#EXTM3U` line.
fn body(playlist: &[u8]) -> Result<&str> {
	let text = std::str::from_utf8(playlist).map_err(|err| Error::ParsePlaylist(err.to_string()))?;
	let text = text
		.strip_prefix("#EXTM3U")
		.ok_or_else(|| Error::ParsePlaylist("missing #EXTM3U".to_string()))?;
	Ok(text.split_once(['\r', '\n']).map_or("", |(_, body)| body))
}

fn lines(body: &str) -> impl Iterator<Item = Line<'_>> {
	body.split(['\r', '\n']).filter_map(|line| {
		let line = line.trim_start_matches(BLANK);
		let Some(tag) = line.strip_prefix('#') else {
			return (!line.is_empty()).then_some(Line::Uri(line));
		};
		let tag = tag.trim_end_matches(BLANK);
		let (name, value) = tag.split_once(':').unwrap_or((tag, ""));
		name.starts_with("EXT").then_some(Line::Tag { name, value })
	})
}

/// The number `value` starts with, and what follows it. A fractional `EXT-X-TARGETDURATION` reads
/// as its whole seconds.
fn number(value: &str) -> Option<(u64, &str)> {
	let end = value.find(|digit: char| !digit.is_ascii_digit()).unwrap_or(value.len());
	let (digits, rest) = value.split_at(end);
	Some((digits.parse().ok()?, rest))
}

/// A sub-range of a resource, `<length>[@<offset>]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ByteRange {
	pub length: u64,
	/// `None` continues from the end of the previous range.
	pub offset: Option<u64>,
}

impl ByteRange {
	fn parse(value: &str) -> Result<Self> {
		let read = || {
			let (length, rest) = number(value)?;
			let Some(offset) = rest.strip_prefix('@') else {
				return Some((Self { length, offset: None }, rest));
			};
			let (offset, rest) = number(offset)?;
			let offset = Some(offset);
			Some((Self { length, offset }, rest))
		};
		read()
			.filter(|(_, rest)| rest.trim_matches(BLANK).is_empty())
			.map(|(range, _)| range)
			.ok_or_else(|| Error::ParsePlaylist("invalid byte range".to_string()))
	}
}

/// A tag's `NAME=value,…` list.
#[derive(Clone, Copy)]
struct Attributes<'a>(&'a str);

#[derive(Clone, Copy)]
enum Value<'a> {
	Quoted(&'a str),
	Unquoted(&'a str),
}

/// An attribute is missing or has the wrong form, so its tag cannot be read.
struct Malformed;

impl<'a> Attributes<'a> {
	/// The last attribute named `name`, or [`Malformed`] if the list does not split into attributes.
	///
	/// Commas and blanks separate attributes, and a name without a value is passed over.
	fn get(self, name: &str) -> std::result::Result<Option<Value<'a>>, Malformed> {
		let mut found = None;
		let mut rest = self.0;
		loop {
			rest = rest.trim_start_matches([' ', '\t', ',']);
			let end = rest.find(['=', ',']).unwrap_or(rest.len());
			let (other, after) = rest.split_at(end);
			// A quote here is left over from one that closed early.
			if other.contains('"') {
				return Err(Malformed);
			}
			if other.is_empty() && after.is_empty() {
				return Ok(found);
			}
			let Some(value) = after.strip_prefix('=') else {
				rest = after;
				continue;
			};
			if other.contains(BLANK) {
				return Err(Malformed);
			}
			let (value, after) = match value.strip_prefix('"') {
				Some(quoted) => {
					let (quoted, after) = quoted.split_once('"').ok_or(Malformed)?;
					(Value::Quoted(quoted), after)
				}
				None => {
					let (unquoted, after) = value.split_once(',').unwrap_or((value, ""));
					(Value::Unquoted(unquoted), after)
				}
			};
			if other == name {
				found = Some(value);
			}
			rest = after;
		}
	}

	/// A quoted string, which may be empty.
	fn text(self, name: &str) -> std::result::Result<Option<&'a str>, Malformed> {
		match self.get(name)? {
			Some(Value::Quoted(value)) => Ok(Some(value)),
			Some(Value::Unquoted(_)) => Err(Malformed),
			None => Ok(None),
		}
	}

	/// A quoted string that names something, so an empty one is malformed.
	fn quoted(self, name: &str) -> std::result::Result<Option<&'a str>, Malformed> {
		match self.text(name)? {
			Some("") => Err(Malformed),
			value => Ok(value),
		}
	}

	fn unquoted(self, name: &str) -> std::result::Result<Option<&'a str>, Malformed> {
		match self.get(name)? {
			Some(Value::Unquoted(value)) => Ok(Some(value)),
			Some(Value::Quoted(_)) => Err(Malformed),
			None => Ok(None),
		}
	}

	fn number(self, name: &str) -> std::result::Result<Option<u64>, Malformed> {
		let value = self.unquoted(name)?;
		value.map(|value| value.parse().map_err(|_| Malformed)).transpose()
	}
}

/// A master playlist.
#[derive(Clone, Copy)]
pub(super) struct Master<'a> {
	body: &'a str,
}

impl<'a> Master<'a> {
	/// Read `playlist` if it is a master playlist, which the first tag only one kind may carry
	/// decides, or `None` if it is a media playlist.
	pub fn parse(playlist: &'a [u8]) -> Result<Option<Self>> {
		let body = body(playlist)?;
		let master = lines(body).find_map(|line| {
			let Line::Tag { name, .. } = line else { return None };
			match name {
				"EXT-X-STREAM-INF"
				| "EXT-X-I-FRAME-STREAM-INF"
				| "EXT-X-MEDIA"
				| "EXT-X-SESSION-KEY"
				| "EXT-X-SESSION-DATA" => Some(true),
				"EXTINF"
				| "EXT-X-TARGETDURATION"
				| "EXT-X-MEDIA-SEQUENCE"
				| "EXT-X-DISCONTINUITY-SEQUENCE"
				| "EXT-X-ENDLIST"
				| "EXT-X-PLAYLIST-TYPE"
				| "EXT-X-I-FRAMES-ONLY"
				| "EXT-X-BYTERANGE"
				| "EXT-X-DISCONTINUITY"
				| "EXT-X-KEY"
				| "EXT-X-MAP"
				| "EXT-X-PROGRAM-DATE-TIME"
				| "EXT-X-DATERANGE" => Some(false),
				_ => None,
			}
		});
		Ok((master == Some(true)).then_some(Self { body }))
	}

	/// The variants in playlist order: each readable `EXT-X-STREAM-INF` with the URI after it.
	pub fn variants(self) -> impl Iterator<Item = Variant<'a>> {
		let mut pending = None;
		lines(self.body).filter_map(move |line| match line {
			Line::Tag {
				name: "EXT-X-STREAM-INF",
				value,
			} => {
				pending = Some(Attributes(value));
				None
			}
			Line::Tag { .. } => None,
			Line::Uri(uri) => Variant::read(pending.take()?, uri).ok(),
		})
	}

	/// The readable audio renditions of `group`, in playlist order.
	pub fn audio(self, group: &str) -> impl Iterator<Item = Audio<'a>> {
		lines(self.body).filter_map(move |line| match line {
			Line::Tag {
				name: "EXT-X-MEDIA",
				value,
			} => Audio::read(Attributes(value), group).ok().flatten(),
			_ => None,
		})
	}
}

/// An `EXT-X-STREAM-INF` and its URI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Variant<'a> {
	pub uri: &'a str,
	/// The average bandwidth if declared, else the peak.
	pub bandwidth: u64,
	pub codecs: Option<&'a str>,
	pub resolution: Option<Resolution>,
	/// The `GROUP-ID` of its audio renditions.
	pub audio: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Resolution {
	pub width: u64,
	pub height: u64,
}

impl<'a> Variant<'a> {
	fn read(attributes: Attributes<'a>, uri: &'a str) -> std::result::Result<Self, Malformed> {
		let peak = attributes.number("BANDWIDTH")?.ok_or(Malformed)?;
		let resolution = attributes.unquoted("RESOLUTION")?.map(|value| {
			let (width, height) = value.split_once('x').ok_or(Malformed)?;
			Ok(Resolution {
				width: width.parse().map_err(|_| Malformed)?,
				height: height.parse().map_err(|_| Malformed)?,
			})
		});
		Ok(Self {
			uri,
			bandwidth: attributes.number("AVERAGE-BANDWIDTH")?.unwrap_or(peak),
			codecs: attributes.quoted("CODECS")?,
			resolution: resolution.transpose()?,
			audio: attributes.quoted("AUDIO")?,
		})
	}
}

/// An `EXT-X-MEDIA` of type `AUDIO`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Audio<'a> {
	/// `None` when the variants carry it in band.
	pub uri: Option<&'a str>,
	/// Encoders write an empty name or language for one they do not know.
	pub name: &'a str,
	pub language: Option<&'a str>,
	pub default: bool,
}

impl<'a> Audio<'a> {
	/// Read `attributes` if they describe an audio rendition of `group`.
	fn read(attributes: Attributes<'a>, group: &str) -> std::result::Result<Option<Self>, Malformed> {
		if attributes.unquoted("TYPE")? != Some("AUDIO") || attributes.quoted("GROUP-ID")? != Some(group) {
			return Ok(None);
		}
		Ok(Some(Self {
			uri: attributes.quoted("URI")?,
			name: attributes.text("NAME")?.ok_or(Malformed)?,
			language: attributes.text("LANGUAGE")?,
			default: match attributes.unquoted("DEFAULT")? {
				Some("YES") => true,
				Some("NO") | None => false,
				Some(_) => return Err(Malformed),
			},
		}))
	}
}

/// A media playlist.
#[derive(Clone, Copy, Debug)]
pub(super) struct Media<'a> {
	body: &'a str,
	/// Whole seconds, zero if undeclared.
	pub target_duration: u64,
	/// The sequence of the first segment.
	pub media_sequence: u64,
	/// The discontinuity sequence before the first segment.
	pub discontinuity_sequence: u64,
	/// It carries `EXT-X-ENDLIST`.
	pub end_list: bool,
	/// How many [`Self::segments`] it lists.
	pub count: usize,
}

impl<'a> Media<'a> {
	pub fn parse(playlist: &'a [u8]) -> Result<Self> {
		let body = body(playlist)?;
		let mut media = Self {
			body,
			target_duration: 0,
			media_sequence: 0,
			discontinuity_sequence: 0,
			end_list: false,
			count: 0,
		};
		for line in lines(body) {
			let (name, value) = match line {
				Line::Tag { name, value } => (name, value),
				Line::Uri(_) => {
					media.count += 1;
					continue;
				}
			};
			let header = match name {
				"EXT-X-TARGETDURATION" => &mut media.target_duration,
				"EXT-X-MEDIA-SEQUENCE" => &mut media.media_sequence,
				"EXT-X-DISCONTINUITY-SEQUENCE" => &mut media.discontinuity_sequence,
				"EXT-X-ENDLIST" => {
					media.end_list = true;
					continue;
				}
				_ => {
					// Refuse an unreadable tag here, before any segment imports.
					Segment::default().tag(name, value)?;
					continue;
				}
			};
			if let Some((value, _)) = number(value) {
				*header = value;
			}
		}
		Ok(media)
	}

	/// The segments in playlist order.
	pub fn segments(&self) -> impl Iterator<Item = Result<Segment<'a>>> {
		let mut lines = lines(self.body);
		std::iter::from_fn(move || {
			let mut segment = Segment::default();
			loop {
				match lines.next()? {
					Line::Uri(uri) => {
						segment.uri = uri;
						return Some(Ok(segment));
					}
					Line::Tag { name, value } => match segment.tag(name, value) {
						Ok(()) => {}
						Err(err) => return Some(Err(err)),
					},
				}
			}
		})
	}
}

/// A segment's URI and the tags between it and the one before.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Segment<'a> {
	pub uri: &'a str,
	pub byte_range: Option<ByteRange>,
	/// `EXT-X-DISCONTINUITY` precedes it.
	pub discontinuity: bool,
	/// `EXT-X-GAP`: its media is missing and its URI must not be loaded.
	pub gap: bool,
	/// The `EXT-X-MAP` that takes effect here. It applies until the next one.
	pub map: Option<Map<'a>>,
}

impl<'a> Segment<'a> {
	fn tag(&mut self, name: &str, value: &'a str) -> Result<()> {
		match name {
			"EXT-X-BYTERANGE" => self.byte_range = Some(ByteRange::parse(value)?),
			"EXT-X-DISCONTINUITY" => self.discontinuity = true,
			"EXT-X-GAP" => self.gap = true,
			"EXT-X-MAP" => self.map = Some(Map::parse(value)?),
			_ => {}
		}
		Ok(())
	}
}

/// An `EXT-X-MAP`: where the init segment is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Map<'a> {
	pub uri: &'a str,
	pub byte_range: Option<ByteRange>,
}

impl<'a> Map<'a> {
	fn parse(value: &'a str) -> Result<Self> {
		let attributes = Attributes(value);
		let malformed = |Malformed| Error::ParsePlaylist("invalid EXT-X-MAP".to_string());
		Ok(Self {
			uri: attributes
				.quoted("URI")
				.and_then(|uri| uri.ok_or(Malformed))
				.map_err(malformed)?,
			byte_range: attributes
				.quoted("BYTERANGE")
				.map_err(malformed)?
				.map(ByteRange::parse)
				.transpose()?,
		})
	}
}

#[cfg(test)]
mod test;
