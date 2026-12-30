mod format;

pub use format::*;

use std::collections::{BTreeMap, btree_map};

use serde::{Deserialize, Serialize};
use serde_with::DisplayFromStr;

use crate::catalog::millis::MillisCeil;

use crate::catalog::Container;

/// Information about the text (caption/subtitle) tracks in the catalog.
///
/// This struct contains a map of renditions, typically one per language.
///
/// Marked `#[non_exhaustive]` so additional optional fields can be added without
/// bumping the major version. External callers start from [`Text::default`] and
/// fill in what they need ([`insert`](Self::insert) for renditions); struct-literal
/// construction (with or without `..base`) is not available outside this crate.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Text {
	/// A map of track name to rendition configuration.
	/// This is not an array so it will work with JSON Merge Patch.
	/// We use a BTreeMap so keys are sorted alphabetically for *some* deterministic behavior.
	#[serde(
		deserialize_with = "crate::catalog::deserialize_entries",
		serialize_with = "crate::catalog::serialize_entries"
	)]
	pub renditions: BTreeMap<String, TextConfig>,
}

impl crate::catalog::Entry for TextConfig {
	fn max_version() -> u64 {
		crate::catalog::ENTRY_VERSION
	}

	fn version(&self, id: &str) -> Option<u64> {
		let windowed = self.start.is_some() || self.end.is_some();
		crate::catalog::renamed_version(self, id)
			.map(|version| if windowed { version.max(5) } else { version })
			.or(windowed.then_some(5))
	}

	fn check(&self) -> crate::Result<()> {
		crate::catalog::check_rendition_window(self.start, self.end, self.timescale)
	}
}

impl Text {
	/// Insert a track config, returning an error if the name already exists.
	pub fn insert(&mut self, name: &str, config: TextConfig) -> crate::Result<()> {
		let btree_map::Entry::Vacant(entry) = self.renditions.entry(name.to_string()) else {
			return Err(crate::Error::Duplicate(name.to_string()));
		};
		entry.insert(config);
		Ok(())
	}

	/// Remove the track from the catalog and return the configuration if found.
	pub fn remove(&mut self, name: &str) -> Option<TextConfig> {
		self.renditions.remove(name)
	}

	/// Drop each rendition that declares an `end` when an enabled one without an end is listed.
	///
	/// For a reader of live media, which takes a finished rendition only when nothing live is left to
	/// read. A player that seeks picks by [window](TextConfig::contains) instead.
	pub fn retain_current(&mut self) {
		crate::catalog::retain_current(&mut self.renditions, |config| config.end.is_some(), |_| true);
	}

	/// True when there are no renditions, so the section can be omitted from the catalog.
	pub fn is_empty(&self) -> bool {
		self.renditions.is_empty()
	}
}

/// Timed-text (caption/subtitle) track configuration.
///
/// Unlike audio and video there is no WebCodecs decoder for text: a consumer parses the cue
/// payload directly (see [`TextFormat`]) and renders it as an overlay. Each frame is one cue (or a
/// self-contained segment of cues), and the frame timestamp is the cue's start time on the shared
/// media clock.
///
/// Marked `#[non_exhaustive]` so additional optional fields can be added without bumping the major
/// version. External callers build a config with [`TextConfig::new`] and then assign whichever
/// optional fields they need; struct-literal construction (with or without `..base`) is not
/// available outside this crate.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct TextConfig {
	/// Optional reference to another broadcast that publishes this track, expressed relative to the
	/// broadcast that served this catalog (e.g. `../source`). If unset, the track lives in the same
	/// broadcast as the catalog.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub broadcast: Option<moq_net::path::Relative>,

	/// The track's name in its broadcast, when it differs from this entry's ID: its key in the
	/// catalog. Absent means the ID is the track name, as in every catalog before this field.
	///
	/// Set it only when the ID can't be the name, such as two renditions of same-named tracks
	/// from different broadcasts. Readers resolve the name with
	/// [`Reference::track`](crate::catalog::Reference::track); one that predates the
	/// field subscribes to the ID instead.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub track: Option<String>,

	/// Inclusive cue start in [`timescale`](Self::timescale) units.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<crate::snapshot::Number>")]
	pub start: Option<u64>,

	/// Exclusive cue end in [`timescale`](Self::timescale) units.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<crate::snapshot::Number>")]
	pub end: Option<u64>,

	/// Units per second for the rendition's presentation window. Defaults to milliseconds.
	#[serde(
		default = "crate::catalog::rendition_timescale",
		skip_serializing_if = "crate::catalog::rendition_timescale_skip",
		deserialize_with = "crate::catalog::deserialize_timescale_or_default"
	)]
	pub timescale: u32,

	/// The serialization format of each cue payload.
	#[serde_as(as = "DisplayFromStr")]
	pub format: TextFormat,

	/// The accessibility role of the track. Defaults to [`TextRole::Subtitle`].
	#[serde_as(as = "DisplayFromStr")]
	#[serde(default)]
	pub role: TextRole,

	/// The BCP-47 language tag of the track (e.g. `en`, `es-419`), if known.
	#[serde_as(as = "crate::catalog::NotNull")]
	#[serde(default)]
	pub lang: Option<String>,

	/// A human-readable label for a track picker, when `lang` alone is ambiguous (e.g. distinguishing
	/// "English" from "English (SDH)").
	#[serde_as(as = "crate::catalog::NotNull")]
	#[serde(default)]
	pub label: Option<String>,

	/// The caption channel within the source's in-band caption data that this rendition carries:
	/// `CC1` to `CC4` for [`TextFormat::Cea608`] (later `SERVICE1` to `SERVICE63` for 708). Unlike
	/// `label`, which is for display only, this identifies the channel. Unknown values are kept
	/// verbatim so a republish preserves them.
	#[serde_as(as = "crate::catalog::NotNull")]
	#[serde(default)]
	pub channel: Option<String>,

	/// Container format for frame encoding. Defaults to "legacy" (a microsecond timestamp prefix
	/// followed by the cue payload).
	#[serde(default)]
	pub container: Container,

	/// The largest media span the publisher hands to the transport behind a cue's timestamp, with
	/// the same meaning and whole-millisecond encoding as
	/// [`VideoConfig::jitter`](crate::catalog::VideoConfig::jitter). A cue written in timestamp
	/// order adds nothing.
	#[serde_as(as = "MillisCeil")]
	#[serde(default, skip_serializing_if = "crate::catalog::millis::absent")]
	pub jitter: Option<std::time::Duration>,

	/// How far this rendition's frames reach the transport behind the broadcast's other
	/// renditions: a constant offset, either supplied by the publisher or measured as the least
	/// its frames trailed the others' over a window of a second of media, keeping the largest
	/// window. Lateness only some frames have, such as B-frame reorder, is left out, since a
	/// consumer measures it. Absent on a rendition that trails nothing, and on any rendition the
	/// publisher neither supplied nor measured.
	///
	/// A consumer adds a frame duration on top, so a publisher that knows its frames trail by no
	/// more than their own duration, such as an encoder configured not to reorder or queue, states
	/// `Some(Duration::ZERO)`. It is never measured, and is omitted on the
	/// wire like an absent value, which means the same to a consumer. `None` leaves it to
	/// measurement.
	///
	/// A consumer holds `delay + jitter` for this rendition and MUST NOT subtract one rendition's
	/// `delay` from another's: each is taken against whichever rendition was ahead, so two need not
	/// share an origin. It only ever grows over the life of a stream, and is serialized like
	/// [`jitter`](Self::jitter).
	#[serde_as(as = "MillisCeil")]
	#[serde(default, skip_serializing_if = "crate::catalog::millis::absent")]
	pub delay: Option<std::time::Duration>,
}

impl TextConfig {
	/// Whether `timestamp` lies in this rendition's half-open presentation window.
	pub fn contains(&self, timestamp: moq_net::Timestamp) -> bool {
		crate::catalog::rendition_window_contains(self.start, self.end, self.timescale, timestamp)
	}
	/// Construct a config with the required format set and every optional field cleared. `role`
	/// defaults to [`TextRole::Subtitle`] and `container` to [`Container::default`]. Fields are
	/// `pub`, so callers set whatever they need by assignment afterwards.
	///
	/// This is the only path external crates have to build a `TextConfig` since the type is
	/// `#[non_exhaustive]`.
	pub fn new(format: TextFormat) -> Self {
		Self {
			broadcast: None,
			track: None,
			start: None,
			end: None,
			timescale: crate::catalog::RENDITION_TIMESCALE,
			format,
			role: TextRole::default(),
			lang: None,
			label: None,
			channel: None,
			container: Container::default(),
			jitter: None,
			delay: None,
		}
	}

	/// Whether both configs use the same cue format, container, caption channel, and window identity.
	///
	/// A publisher that changes any of them needs a new track name so subscribers can still parse
	/// retained cues using the original configuration: raw `cea608` pairs carry no channel of their
	/// own. See the draft's
	/// [Track Identity](https://github.com/moq-dev/moq/blob/main/drafts/draft-lcurley-moq-hang.md#identity).
	pub fn same_identity(&self, other: &Self) -> bool {
		crate::catalog::same_rendition_window((self.start, self.end, self.timescale), (other.start, other.timescale))
			&& self.format == other.format
			&& self.container == other.container
			&& self.channel == other.channel
	}
}

#[cfg(test)]
mod test {
	use super::*;

	/// A caption channel is part of the identity: retained `cea608` pairs read under another
	/// channel would be misrouted.
	#[test]
	fn channel_is_part_of_the_identity() {
		let mut cc1 = TextConfig::new(TextFormat::Cea608);
		cc1.channel = Some("CC1".into());
		let mut cc3 = cc1.clone();
		cc3.channel = Some("CC3".into());
		assert!(cc1.same_identity(&cc1.clone()));
		assert!(!cc1.same_identity(&cc3));
	}

	/// A finishing track may declare the start it left open, but never move a declared one.
	#[test]
	fn a_declared_window_start_is_identity() {
		let open = TextConfig::new(TextFormat::Vtt);
		let mut finished = open.clone();
		(finished.start, finished.end, finished.timescale) = (Some(90), Some(180), 90);
		assert!(open.same_identity(&finished));
		assert!(!finished.same_identity(&open));

		let mut moved = finished.clone();
		moved.end = Some(120);
		assert!(finished.same_identity(&moved));
		moved.start = Some(91);
		assert!(!finished.same_identity(&moved));
		let mut rescaled = finished.clone();
		rescaled.timescale = 1_000;
		assert!(!finished.same_identity(&rescaled));

		// An `end` alone already fixes the units it is read in.
		let mut ended = open.clone();
		ended.end = Some(2_000);
		assert!(!ended.same_identity(&finished));
	}

	#[test]
	fn roundtrip() {
		let mut encoded = r#"{
			"renditions": {
				"captions.en": {
					"format": "vtt",
					"role": "caption",
					"lang": "en",
					"label": "SDH",
					"container": {"kind": "legacy"}
				}
			}
		}"#
		.to_string();
		encoded.retain(|c| !c.is_whitespace());

		let mut config = TextConfig::new(TextFormat::Vtt);
		config.role = TextRole::Caption;
		config.lang = Some("en".to_string());
		config.label = Some("SDH".to_string());
		config.container = Container::Legacy;

		let mut text = Text::default();
		text.insert("captions.en", config).unwrap();

		let decoded: Text = serde_json::from_str(&encoded).expect("failed to decode");
		assert_eq!(decoded, text, "wrong decoded output");

		let output = serde_json::to_string(&text).expect("failed to encode");
		assert_eq!(encoded, output, "wrong encoded output");
	}

	#[test]
	fn optionals_omitted() {
		// A minimal config omits the optional lang/label/broadcast so the wire stays small, while
		// role (like container) always serializes and round-trips.
		let mut text = Text::default();
		text.insert("subs", TextConfig::new(TextFormat::Vtt)).unwrap();

		let output = serde_json::to_string(&text).unwrap();
		assert!(!output.contains("lang"), "empty lang leaked: {output}");
		assert!(!output.contains("label"), "empty label leaked: {output}");
		assert!(!output.contains("broadcast"), "empty broadcast leaked: {output}");
		assert!(!output.contains("channel"), "empty channel leaked: {output}");

		let decoded: Text = serde_json::from_str(&output).unwrap();
		assert_eq!(decoded.renditions["subs"].role, TextRole::Subtitle);
	}

	#[test]
	fn unknown_role_preserved() {
		// A role from a newer publisher must not fail the decode: the MSF registry can grow, and
		// rejecting the value would take the whole catalog (audio and video included) down with it.
		let encoded = r#"{"renditions":{"subs":{"format":"vtt","role":"commentary","container":{"kind":"legacy"}}}}"#;

		let decoded: Text = serde_json::from_str(encoded).expect("failed to decode");
		assert_eq!(
			decoded.renditions["subs"].role,
			TextRole::Unknown("commentary".to_string())
		);

		// And it survives a republish verbatim, so a relaying consumer doesn't erase it.
		let output = serde_json::to_string(&decoded).expect("failed to encode");
		assert_eq!(encoded, output, "unknown role not preserved");
	}

	#[test]
	fn channel_roundtrip() {
		let encoded = r#"{"renditions":{"cc1":{"format":"cea608","role":"caption","label":"English","channel":"CC1","container":{"kind":"legacy"}},"svc":{"format":"cea708","role":"caption","channel":"SERVICE9","container":{"kind":"legacy"}}}}"#;

		let decoded: Text = serde_json::from_str(encoded).expect("failed to decode");
		assert_eq!(decoded.renditions["cc1"].format, TextFormat::Cea608);
		assert_eq!(decoded.renditions["cc1"].channel.as_deref(), Some("CC1"));
		assert_eq!(decoded.renditions["cc1"].label.as_deref(), Some("English"));
		assert_eq!(decoded.renditions["svc"].channel.as_deref(), Some("SERVICE9"));

		let output = serde_json::to_string(&decoded).expect("failed to encode");
		assert_eq!(encoded, output, "channel not preserved");
	}
}
