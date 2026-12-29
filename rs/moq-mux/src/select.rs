//! Track selection.
//!
//! [`Broadcast`] picks which renditions of a broadcast to keep. It is purely
//! additive: a default [`Broadcast`] selects *nothing*, and you opt a role in with
//! [`video`](Broadcast::video) / [`audio`](Broadcast::audio). Text renditions are all kept
//! unless narrowed with [`text`](Broadcast::text). Within an opted-in
//! role, an empty field matches everything eligible for automatic selection; listing values keeps renditions matching
//! any one of them (a union within a field, intersected across fields). Per the hang spec, a
//! disabled rendition (catalog `enabled: false`) and one whose container `kind` this build does
//! not recognize are never selected. Selection runs on every snapshot, so a rendition that
//! re-enables is selected again.
//!
//! The same [`Broadcast`] drives selection at either end of the pipeline: narrowing
//! a published catalog on the consume side (see [`catalog::Select`](crate::catalog::Select)),
//! or choosing which tracks to publish on the import side.

use hang::catalog::{AudioCodecKind, AudioConfig, TextConfig, VideoCodecKind, VideoConfig};

use crate::catalog::hang::{Catalog, CatalogExt, supported, supported_text};

/// Which renditions of a broadcast to keep.
///
/// Defaults to selecting no media. Opt a role in with [`video`](Self::video) /
/// [`audio`](Self::audio); an unselected role is dropped entirely. Text is kept unless narrowed.
#[derive(Clone, Debug, Default)]
pub struct Broadcast {
	video: Option<Video>,
	audio: Option<Audio>,
	text: Option<Text>,
}

impl Broadcast {
	/// Select video, narrowed by `video`. A default [`Video`] keeps every video rendition.
	pub fn video(mut self, video: Video) -> Self {
		self.video = Some(video);
		self
	}

	/// Select audio, narrowed by `audio`. A default [`Audio`] keeps automatically selectable audio.
	pub fn audio(mut self, audio: Audio) -> Self {
		self.audio = Some(audio);
		self
	}

	/// Narrow text renditions by `text`; without it every text rendition in a readable container is kept.
	pub fn text(mut self, text: Text) -> Self {
		self.text = Some(text);
		self
	}

	/// Whether any video is selected.
	pub fn has_video(&self) -> bool {
		self.video.is_some()
	}

	/// Whether any audio is selected.
	pub fn has_audio(&self) -> bool {
		self.audio.is_some()
	}

	/// Drop every rendition from `catalog` that isn't selected.
	pub fn retain<E: CatalogExt>(&self, catalog: &mut Catalog<E>) {
		match &self.video {
			Some(video) => catalog
				.video
				.renditions
				.retain(|name, config| video.matches(name, config)),
			None => catalog.video.renditions.clear(),
		}
		match &self.audio {
			Some(audio) => catalog
				.audio
				.renditions
				.retain(|name, config| audio.matches(name, config)),
			None => catalog.audio.renditions.clear(),
		}
		// Without criteria every text rendition is kept, save one in a container no exporter reads (CMAF or unknown).
		let text = self.text.clone().unwrap_or_default();
		catalog
			.text
			.renditions
			.retain(|name, config| text.matches(name, config));
	}
}

/// Video rendition criteria. An empty field matches every rendition.
#[derive(Clone, Debug, Default)]
pub struct Video {
	name: Vec<String>,
	codec: Vec<VideoCodecKind>,
}

impl Video {
	/// Also accept the rendition with this exact name. Repeatable; empty = any name.
	pub fn name(mut self, name: impl Into<String>) -> Self {
		self.name.push(name.into());
		self
	}

	/// Also accept renditions of this codec. Repeatable; empty = any codec.
	pub fn codec(mut self, codec: VideoCodecKind) -> Self {
		self.codec.push(codec);
		self
	}

	fn matches(&self, name: &str, config: &VideoConfig) -> bool {
		config.enabled
			&& supported(name, &config.container)
			&& (self.name.is_empty() || self.name.iter().any(|n| n == name))
			&& (self.codec.is_empty() || self.codec.contains(&config.codec.kind()))
	}
}

/// Audio rendition criteria. Without names, only automatic renditions match by default.
#[derive(Clone, Debug, Default)]
pub struct Audio {
	name: Vec<String>,
	codec: Vec<AudioCodecKind>,
	include_opt_in: bool,
}

impl Audio {
	/// Also accept the rendition with this exact name. Repeatable; empty = any name.
	pub fn name(mut self, name: impl Into<String>) -> Self {
		self.name.push(name.into());
		self
	}

	/// Also accept renditions of this codec. Repeatable; empty = any codec.
	pub fn codec(mut self, codec: AudioCodecKind) -> Self {
		self.codec.push(codec);
		self
	}

	/// Include renditions whose catalog sets `autoselect: false`.
	///
	/// Automatic selection omits opt-in renditions by default. Explicit names always
	/// include their named rendition, even when this toggle is not set.
	pub fn include_opt_in(mut self, include: bool) -> Self {
		self.include_opt_in = include;
		self
	}

	fn matches(&self, name: &str, config: &AudioConfig) -> bool {
		config.enabled
			&& (config.autoselect || self.include_opt_in || !self.name.is_empty())
			&& supported(name, &config.container)
			&& (self.name.is_empty() || self.name.iter().any(|n| n == name))
			&& (self.codec.is_empty() || self.codec.contains(&config.codec.kind()))
	}
}

/// Text rendition criteria. An empty field matches every rendition.
#[derive(Clone, Debug, Default)]
pub struct Text {
	name: Vec<String>,
}

impl Text {
	/// Also accept the rendition with this exact name. Repeatable; empty = any name.
	pub fn name(mut self, name: impl Into<String>) -> Self {
		self.name.push(name.into());
		self
	}

	fn matches(&self, name: &str, config: &TextConfig) -> bool {
		supported_text(name, &config.container) && (self.name.is_empty() || self.name.iter().any(|n| n == name))
	}
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;

	use hang::catalog::{AudioCodec, AudioConfig, Container, H264, VP9, VideoConfig};

	use super::*;

	fn h264(name: &str) -> (String, VideoConfig) {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0,
			level: 0x1e,
			in_band: false,
		});
		config.container = Container::Legacy;
		(name.to_string(), config)
	}

	fn vp9(name: &str) -> (String, VideoConfig) {
		let mut config = VideoConfig::new(VP9 {
			profile: 0,
			level: 10,
			bit_depth: 8,
			chroma_subsampling: 1,
			color_primaries: 1,
			transfer_characteristics: 1,
			matrix_coefficients: 1,
			full_range: false,
		});
		config.container = Container::Legacy;
		(name.to_string(), config)
	}

	fn opus(name: &str) -> (String, AudioConfig) {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = Container::Legacy;
		(name.to_string(), config)
	}

	fn catalog(video: Vec<(String, VideoConfig)>, audio: Vec<(String, AudioConfig)>) -> Catalog {
		let mut catalog = Catalog::default();
		catalog.video.renditions = BTreeMap::from_iter(video);
		catalog.audio.renditions = BTreeMap::from_iter(audio);
		catalog
	}

	fn video_names(catalog: &Catalog) -> Vec<&str> {
		catalog.video.renditions.keys().map(String::as_str).collect()
	}

	fn audio_names(catalog: &Catalog) -> Vec<&str> {
		catalog.audio.renditions.keys().map(String::as_str).collect()
	}

	#[test]
	fn default_selects_nothing() {
		let mut catalog = catalog(vec![h264("v")], vec![opus("a")]);
		Broadcast::default().retain(&mut catalog);
		assert!(catalog.video.renditions.is_empty());
		assert!(catalog.audio.renditions.is_empty());
	}

	#[test]
	fn text_keeps_every_rendition_in_a_readable_container() {
		let mut catalog = catalog(vec![], vec![]);
		let known = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt);
		let mut future = known.clone();
		future.container = serde_json::from_value(serde_json::json!({ "kind": "future" })).unwrap();
		let mut cmaf = known.clone();
		cmaf.container = hang::catalog::Container::Cmaf {
			init: bytes::Bytes::from_static(b"init"),
		};
		catalog.text.renditions.insert("en".into(), known);
		catalog.text.renditions.insert("fr".into(), future);
		catalog.text.renditions.insert("de".into(), cmaf);
		Broadcast::default().retain(&mut catalog);
		assert_eq!(catalog.text.renditions.keys().collect::<Vec<_>>(), ["en"]);
	}

	#[test]
	fn empty_axis_keeps_everything() {
		let mut catalog = catalog(vec![h264("lo"), h264("hi")], vec![opus("a")]);
		Broadcast::default().video(Video::default()).retain(&mut catalog);
		assert_eq!(video_names(&catalog), vec!["hi", "lo"]);
		// Audio was never selected, so it's dropped.
		assert!(catalog.audio.renditions.is_empty());
	}

	#[test]
	fn name_matches_exact() {
		let mut catalog = catalog(vec![h264("lo"), h264("hi")], vec![]);
		Broadcast::default()
			.video(Video::default().name("hi"))
			.retain(&mut catalog);
		assert_eq!(video_names(&catalog), vec!["hi"]);
	}

	#[test]
	fn names_union_within_field() {
		let mut catalog = catalog(vec![], vec![opus("en"), opus("es"), opus("fr")]);
		Broadcast::default()
			.audio(Audio::default().name("en").name("es"))
			.retain(&mut catalog);
		assert_eq!(audio_names(&catalog), vec!["en", "es"]);
	}

	#[test]
	fn codec_filters_within_selected_axis() {
		let mut catalog = catalog(vec![h264("a"), vp9("b"), h264("c")], vec![]);
		Broadcast::default()
			.video(Video::default().codec(VideoCodecKind::H264))
			.retain(&mut catalog);
		assert_eq!(video_names(&catalog), vec!["a", "c"]);
	}

	#[test]
	fn codecs_union_within_field() {
		let mut catalog = catalog(vec![h264("a"), vp9("b")], vec![]);
		Broadcast::default()
			.video(Video::default().codec(VideoCodecKind::H264).codec(VideoCodecKind::VP9))
			.retain(&mut catalog);
		assert_eq!(video_names(&catalog), vec!["a", "b"]);
	}

	#[test]
	fn unknown_container_never_selected() {
		let (name, mut future) = h264("future");
		future.container = serde_json::from_str(r#"{"kind":"future"}"#).unwrap();

		let mut catalog = catalog(vec![h264("known"), (name, future)], vec![]);
		Broadcast::default().video(Video::default()).retain(&mut catalog);
		assert_eq!(video_names(&catalog), vec!["known"]);
	}

	#[test]
	fn disabled_never_selected() {
		let (name, mut disabled) = h264("hi");
		disabled.enabled = false;
		let (audio, mut muted) = opus("a");
		muted.enabled = false;

		let mut catalog = catalog(vec![h264("lo"), (name, disabled)], vec![(audio, muted)]);
		let selection = Broadcast::default().video(Video::default()).audio(Audio::default());
		selection.retain(&mut catalog);
		assert_eq!(video_names(&catalog), vec!["lo"]);
		assert!(catalog.audio.renditions.is_empty());
	}

	#[test]
	fn automatic_audio_selection_skips_opt_in_but_names_can_select_it() {
		let (name, mut opt_in) = opus("commentary");
		opt_in.autoselect = false;
		let original = catalog(vec![], vec![opus("primary"), (name, opt_in)]);
		for (audio, names) in [
			(Audio::default(), vec!["primary"]),
			(Audio::default().codec(AudioCodecKind::Opus), vec!["primary"]),
			(Audio::default().name("commentary"), vec!["commentary"]),
			(Audio::default().include_opt_in(true), vec!["commentary", "primary"]),
		] {
			let mut snapshot = original.clone();
			Broadcast::default().audio(audio).retain(&mut snapshot);
			assert_eq!(audio_names(&snapshot), names);
		}
	}

	#[test]
	fn name_and_codec_intersect() {
		let mut catalog = catalog(vec![h264("hi"), vp9("hi2"), h264("lo")], vec![]);
		// name in {hi, hi2} AND codec H264 -> only "hi".
		Broadcast::default()
			.video(Video::default().name("hi").name("hi2").codec(VideoCodecKind::H264))
			.retain(&mut catalog);
		assert_eq!(video_names(&catalog), vec!["hi"]);
	}
}
