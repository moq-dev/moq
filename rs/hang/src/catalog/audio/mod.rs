mod aac;
mod codec;
mod layout;

pub use aac::*;
pub use codec::*;
pub use layout::*;

use std::collections::{BTreeMap, btree_map};

use bytes::Bytes;

use serde::{Deserialize, Serialize};
use serde_with::DisplayFromStr;

use crate::catalog::Container;
use crate::catalog::hex::Hex;
use crate::catalog::millis::MillisCeil;

/// Information about an audio track in the catalog.
///
/// This struct contains a map of renditions (different quality/codec options)
///
/// Marked `#[non_exhaustive]` so additional optional fields can be added without
/// bumping the major version. External callers start from [`Audio::default`] and
/// fill in what they need ([`insert`](Self::insert) for renditions); struct-literal
/// construction (with or without `..base`) is not available outside this crate.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Audio {
	/// A map of track name to rendition configuration.
	/// This is not an array so it will work with JSON Merge Patch.
	/// We use a BTreeMap so keys are sorted alphabetically for *some* deterministic behavior.
	///
	/// A malformed rendition refuses the whole catalog when decoding.
	#[serde(
		deserialize_with = "crate::catalog::deserialize_entries",
		serialize_with = "crate::catalog::serialize_entries"
	)]
	pub renditions: BTreeMap<String, AudioConfig>,
}

impl Audio {
	/// Insert a track config, returning an error if the name already exists.
	pub fn insert(&mut self, name: &str, config: AudioConfig) -> crate::Result<()> {
		let btree_map::Entry::Vacant(entry) = self.renditions.entry(name.to_string()) else {
			return Err(crate::Error::Duplicate(name.to_string()));
		};
		entry.insert(config);
		Ok(())
	}

	/// Remove the track from the catalog and return the configuration if found.
	pub fn remove(&mut self, name: &str) -> Option<AudioConfig> {
		self.renditions.remove(name)
	}

	/// True when there are no renditions, so the section can be omitted from the catalog.
	pub fn is_empty(&self) -> bool {
		self.renditions.is_empty()
	}

	/// Iterate enabled renditions in quality order.
	pub fn enabled(&self) -> impl Iterator<Item = (&String, &AudioConfig)> {
		self.ranked().filter(|(_, config)| config.enabled)
	}

	/// Drop each rendition that declares an `end` when an enabled one without an end is listed.
	///
	/// For a reader of live media, which takes a finished rendition only when nothing live is left to
	/// read. A player that seeks picks by [window](AudioConfig::contains) instead.
	pub fn retain_current(&mut self) {
		crate::catalog::retain_current(
			&mut self.renditions,
			|config| config.end.is_some(),
			|config| config.enabled,
		);
	}

	/// Iterate enabled renditions whose presentation window covers `timestamp`, best first.
	pub fn enabled_at(&self, timestamp: moq_net::Timestamp) -> impl Iterator<Item = (&String, &AudioConfig)> {
		self.ranked_at(timestamp).filter(|(_, config)| config.enabled)
	}

	/// Iterate renditions whose presentation window covers `timestamp`, best first.
	pub fn ranked_at(&self, timestamp: moq_net::Timestamp) -> impl Iterator<Item = (&String, &AudioConfig)> {
		self.ranked().filter(move |(_, config)| config.contains(timestamp))
	}

	/// Iterate renditions eligible for automatic selection in quality order.
	///
	/// Renditions with `autoselect: false` remain available for explicit selection,
	/// but are excluded from automatic choices.
	pub fn autoselected(&self) -> impl Iterator<Item = (&String, &AudioConfig)> {
		self.enabled().filter(|(_, config)| config.autoselect)
	}

	/// Iterate the renditions best first: enabled, then highest preference, bitrate,
	/// sample rate, and channel count.
	///
	/// A consumer that carries one rendition takes the first it supports, so the
	/// choice doesn't depend on how the tracks are named. An unknown bitrate ranks
	/// below a known one, and exact ties keep name order.
	pub fn ranked(&self) -> impl Iterator<Item = (&String, &AudioConfig)> {
		let mut ranked: Vec<_> = self.renditions.iter().collect();
		ranked.sort_by_key(|(_, config)| {
			std::cmp::Reverse((
				config.enabled,
				config.preference,
				config.bitrate,
				config.sample_rate,
				config.channel_count,
			))
		});
		ranked.into_iter()
	}
}

/// Audio decoder configuration based on WebCodecs AudioDecoderConfig.
///
/// This struct contains all the information needed to initialize an audio decoder,
/// including codec-specific parameters, sample rate, and channel configuration.
///
/// Reference: <https://www.w3.org/TR/webcodecs/#audio-decoder-config>
///
/// Marked `#[non_exhaustive]` so additional optional fields can be added
/// without bumping the major version. External callers build a config with
/// [`AudioConfig::new`] and then assign whichever optional fields they need;
/// struct-literal construction (with or without `..base`) is not available
/// outside this crate.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct AudioConfig {
	/// Optional reference to another broadcast that publishes this track, expressed
	/// relative to the broadcast that served this catalog (e.g. `./source`). If unset,
	/// the track lives in the same broadcast as the catalog.
	///
	/// Resolve it with [`Path::resolve`](moq_net::Path::resolve): a reference that walks
	/// above the root names no broadcast, so the catalog is rejected.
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

	/// Inclusive presentation start in [`timescale`](Self::timescale) units.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<crate::snapshot::Number>")]
	pub start: Option<u64>,

	/// Exclusive presentation end in [`timescale`](Self::timescale) units.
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

	/// Human-readable rendition name for track pickers.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub label: Option<String>,

	/// The BCP-47 language tag (e.g. "en", "es-419"), if known.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub lang: Option<String>,

	/// The codec, see the registry for details:
	/// <https://w3c.github.io/webcodecs/codec_registry.html>
	#[serde_as(as = "DisplayFromStr")]
	pub codec: AudioCodec,

	/// The sample rate of the audio in Hz, never zero.
	pub sample_rate: u32,

	/// The number of channels in the audio, never zero.
	#[serde(rename = "numberOfChannels")]
	pub channel_count: u32,

	/// What the decoded channels carry, or the codec's own channel order when absent.
	///
	/// Live state, like video `color`.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<DisplayFromStr>")]
	pub layout: Option<AudioLayout>,

	/// The maximum bitrate of the audio track in bits per second, at most 2^53 - 1.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<crate::snapshot::Number>")]
	pub bitrate: Option<u64>,

	/// Whether this rendition may be selected. When false, no frames are coming and a consumer
	/// must not select it. Only written when false.
	#[serde(
		default = "crate::catalog::enabled_default",
		skip_serializing_if = "crate::catalog::enabled_skip"
	)]
	pub enabled: bool,

	/// Whether this rendition may be selected automatically. Explicit viewers may still select
	/// a rendition with this set to false. Only written when false.
	#[serde(
		default = "crate::catalog::enabled_default",
		skip_serializing_if = "crate::catalog::enabled_skip"
	)]
	pub autoselect: bool,

	/// Higher values are preferred after an explicit viewer track or language choice.
	/// The default is zero and is omitted from the wire.
	#[serde(default, skip_serializing_if = "crate::catalog::preference_skip")]
	pub preference: i32,

	/// Some codecs include a description so the decoder can be initialized without extra data.
	/// If not provided, there may be in-band metadata (marginally higher overhead).
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<Hex>")]
	pub description: Option<Bytes>,

	/// Container format for frame encoding.
	/// Defaults to "legacy" for backward compatibility.
	#[serde(default)]
	pub container: Container,

	/// The largest media span the publisher hands to the transport behind a frame's presentation
	/// timestamp: the reorder delay of a frame presented after frames decoded behind it, or the span
	/// of a batch written together, such as a run of audio packets between video packets in TS. A
	/// consumer's jitter buffer should be at least this large. Absent when the publisher measured
	/// none.
	///
	/// Measured from media timestamps alone, so a frame written in presentation order adds nothing,
	/// whatever the frame rate; encoder latency and the network don't count. It only ever grows
	/// over the life of a stream.
	///
	/// Serialized as a whole number of milliseconds, rounded up, so an upper bound never
	/// rounds down into a promise the publisher can't keep.
	#[serde_as(as = "MillisCeil")]
	#[serde(default, skip_serializing_if = "crate::catalog::millis::absent")]
	pub jitter: Option<std::time::Duration>,

	/// After a non-continuous join, decode from the group start, present at start plus warmup, and join that much earlier.
	/// Serialized as whole milliseconds, rounded up so presentation never starts early.
	#[serde_as(as = "crate::catalog::NotNull<MillisCeil>")]
	#[serde(default)]
	pub warmup: Option<std::time::Duration>,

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

impl AudioConfig {
	/// Whether `timestamp` lies in this rendition's half-open presentation window.
	pub fn contains(&self, timestamp: moq_net::Timestamp) -> bool {
		crate::catalog::rendition_window_contains(self.start, self.end, self.timescale, timestamp)
	}
	/// Construct a config with the required fields set and every optional
	/// field cleared. `container` defaults to [`Container::default`]. Fields
	/// are `pub`, so callers set whatever they need by assignment afterwards.
	///
	/// This is the only path external crates have to build an `AudioConfig`
	/// since the type is `#[non_exhaustive]`.
	pub fn new(codec: impl Into<AudioCodec>, sample_rate: u32, channel_count: u32) -> Self {
		Self {
			broadcast: None,
			track: None,
			start: None,
			end: None,
			timescale: crate::catalog::RENDITION_TIMESCALE,
			label: None,
			lang: None,
			codec: codec.into(),
			sample_rate,
			channel_count,
			layout: None,
			bitrate: None,
			enabled: true,
			autoselect: true,
			preference: 0,
			description: None,
			container: Container::default(),
			jitter: None,
			warmup: None,
			delay: None,
		}
	}

	/// Whether `other` keeps this config's track identity: the fields a consumer cannot change
	/// without reinitializing its decoder or demuxer (`codec`, `description`, `container`,
	/// `sample_rate`, `channel_count`, and the window once declared: `start` and
	/// `timescale`).
	///
	/// A track name always means the same content, so a publisher that changes any of them
	/// publishes under a new name; every other field may update in place. See the draft's
	/// [Track Identity](https://github.com/moq-dev/moq/blob/main/drafts/draft-lcurley-moq-hang.md#identity).
	pub fn same_identity(&self, other: &Self) -> bool {
		crate::catalog::same_rendition_window((self.start, self.end, self.timescale), (other.start, other.timescale))
			&& self.codec == other.codec
			&& self.description == other.description
			&& self.container == other.container
			&& self.sample_rate == other.sample_rate
			&& self.channel_count == other.channel_count
	}
}

impl crate::catalog::Entry for AudioConfig {
	fn max_version() -> u64 {
		crate::catalog::ENTRY_VERSION
	}

	fn check(&self) -> crate::Result<()> {
		crate::catalog::check_rendition_window(self.start, self.end, self.timescale)?;
		if self.sample_rate == 0 {
			return Err(crate::Error::Zero("sampleRate"));
		}
		if self.channel_count == 0 {
			return Err(crate::Error::Zero("numberOfChannels"));
		}
		if self.codec == AudioCodec::Pcm {
			if self.description.is_some() {
				return Err(crate::Error::InvalidCodec);
			}
			if let Some(bitrate) = self.bitrate
				&& u128::from(bitrate) != u128::from(self.sample_rate) * u128::from(self.channel_count) * 32
			{
				return Err(crate::Error::InvalidCodec);
			}
		}
		if let Some(layout) = &self.layout {
			layout.check(self.channel_count)?;
		}
		Ok(())
	}

	fn version(&self, id: &str) -> Option<u64> {
		let windowed = self.start.is_some() || self.end.is_some();
		crate::catalog::renamed_version(self, id)
			.map(|version| if windowed { version.max(5) } else { version })
			.or(windowed.then_some(5))
	}
}

#[cfg(test)]
mod test {
	use super::*;

	#[test]
	fn warmup_round_trips() {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		assert!(serde_json::to_value(&config).unwrap().get("warmup").is_none());
		for millis in [0, 80, 1_000] {
			config.warmup = Some(std::time::Duration::from_millis(millis));
			let encoded = serde_json::to_value(&config).unwrap();
			assert_eq!(encoded["warmup"], millis);
			let decoded: AudioConfig = serde_json::from_value(encoded).unwrap();
			assert_eq!(decoded.warmup, config.warmup);
		}
	}

	#[test]
	fn warmup_rounds_up() {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		for (nanos, millis) in [(1, 1), (499_999, 1), (333_200_000, 334)] {
			config.warmup = Some(std::time::Duration::from_nanos(nanos));
			let encoded = serde_json::to_value(&config).unwrap();
			assert_eq!(encoded["warmup"], millis);
			let decoded: AudioConfig = serde_json::from_value(encoded).unwrap();
			assert_eq!(decoded.warmup, Some(std::time::Duration::from_millis(millis)));
		}
	}

	#[test]
	fn ranked_orders_by_enabled_then_preference_then_bitrate_then_rate_then_channels() {
		fn rendition(sample_rate: u32, channels: u32, bitrate: Option<u64>) -> AudioConfig {
			let mut config = AudioConfig::new(AudioCodec::Opus, sample_rate, channels);
			config.bitrate = bitrate;
			config
		}

		let mut audio = Audio::default();
		// Names sort the weaker renditions first, so name order alone would pick the wrong one.
		audio.insert("a", rendition(48_000, 2, None)).unwrap();
		audio.insert("b", rendition(48_000, 1, Some(64_000))).unwrap();
		audio.insert("c", rendition(16_000, 1, Some(128_000))).unwrap();
		audio.insert("d", rendition(48_000, 2, Some(64_000))).unwrap();
		audio.insert("e", rendition(48_000, 2, Some(64_000))).unwrap();
		audio.insert("f", rendition(44_100, 2, Some(64_000))).unwrap();
		audio.insert("g", rendition(16_000, 1, None)).unwrap();

		let names: Vec<_> = audio.ranked().map(|(name, _)| name.as_str()).collect();
		assert_eq!(names, ["c", "d", "e", "b", "f", "a", "g"]);

		// Disabled renditions rank last, so catalog transforms can retain their metadata.
		audio.renditions.get_mut("c").unwrap().enabled = false;
		let names: Vec<_> = audio.ranked().map(|(name, _)| name.as_str()).collect();
		assert_eq!(names, ["d", "e", "b", "f", "a", "g", "c"]);
		let names: Vec<_> = audio.enabled().map(|(name, _)| name.as_str()).collect();
		assert_eq!(names, ["d", "e", "b", "f", "a", "g"]);
	}

	#[test]
	fn disabled_renditions_are_ineligible_until_reenabled() {
		let mut catalog = Audio::default();
		let config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		catalog.renditions.insert("track".into(), config);
		assert_eq!(catalog.enabled().count(), 1);
		catalog.renditions.get_mut("track").unwrap().enabled = false;
		assert_eq!(catalog.enabled().count(), 0);
		assert_eq!(catalog.ranked().count(), 1);
		catalog.renditions.get_mut("track").unwrap().enabled = true;
		assert_eq!(catalog.enabled().count(), 1);
	}

	#[test]
	fn enabled_is_written_only_when_false() {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		assert!(serde_json::to_value(&config).unwrap().get("enabled").is_none());

		config.enabled = false;
		let encoded = serde_json::to_value(&config).expect("failed to encode");
		assert_eq!(encoded["enabled"], false);
		let decoded: AudioConfig = serde_json::from_value(encoded).expect("failed to decode");
		assert!(!decoded.enabled);
	}

	#[test]
	fn autoselect_and_preference_round_trip_with_defaults() {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		let default = serde_json::to_value(&config).unwrap();
		assert!(default.get("autoselect").is_none());
		assert!(default.get("preference").is_none());

		config.autoselect = false;
		config.preference = -3;
		let encoded = serde_json::to_value(&config).unwrap();
		assert_eq!(encoded["autoselect"], false);
		assert_eq!(encoded["preference"], -3);
		let decoded: AudioConfig = serde_json::from_value(encoded).unwrap();
		assert!(!decoded.autoselect);
		assert_eq!(decoded.preference, -3);

		let older: AudioConfig = serde_json::from_value(default).unwrap();
		assert!(older.autoselect);
		assert_eq!(older.preference, 0);
	}

	#[test]
	fn autoselected_excludes_opt_in_and_disabled_renditions() {
		let mut audio = Audio::default();
		audio
			.insert("primary", AudioConfig::new(AudioCodec::Opus, 48_000, 2))
			.unwrap();
		let mut opt_in = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		opt_in.autoselect = false;
		audio.insert("commentary", opt_in).unwrap();
		let mut disabled = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		disabled.enabled = false;
		audio.insert("disabled", disabled).unwrap();

		let names: Vec<_> = audio.autoselected().map(|(name, _)| name.as_str()).collect();
		assert_eq!(names, ["primary"]);
	}

	#[test]
	fn preference_outranks_audio_quality() {
		let mut audio = Audio::default();
		let mut primary = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		primary.bitrate = Some(64_000);
		primary.preference = 1;
		audio.insert("primary", primary).unwrap();
		let mut larger = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		larger.bitrate = Some(128_000);
		audio.insert("larger", larger).unwrap();

		assert_eq!(audio.ranked().next().map(|(name, _)| name.as_str()), Some("primary"));
	}
}
