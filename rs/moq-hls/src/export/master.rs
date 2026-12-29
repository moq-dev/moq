//! Hand-written HLS multivariant (master) playlist generation.
//!
//! Each variant carries its own URI, so a caller with a different layout (a VOD
//! recorder writing `<name>/media.m3u8`, say) reuses the grouping and attribute
//! rules. [`Broadcaster::master_playlist`](super::Broadcaster::master_playlist)
//! renders the live layout, relative to `/<broadcast>/master.m3u8`: each rendition under the
//! publisher identity it lists, by its token (`@<token>/<kind>/<rendition>/media.m3u8`), with the
//! rendition name percent-encoded as one segment.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use super::{Kind, limit};

/// The lowest version the playlist and its media comply with (RFC 8216 4.3.1.2): no master tag
/// needs more, and every rendition's fMP4 segments need 6.
const VERSION: u32 = 6;
const AUDIO_GROUP: &str = "aud";
const CAPTION_CHARACTERISTICS: &str =
	"public.accessibility.transcribes-spoken-dialog,public.accessibility.describes-music-and-sound";

/// RFC 3986 unreserved characters, which are safe in one URL path segment.
///
/// HLS playlists encode identities and rendition names with this set,
/// so each stays one segment in the path.
pub(crate) const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// Whether a rendition name can be addressed as one URL path segment.
///
/// A client resolves a `.` or `..` segment away, percent-encoded or not, and the router refuses
/// an empty one, so renditions with those names are never admitted.
pub(crate) fn is_path_segment(name: &str) -> bool {
	!matches!(name, "" | "." | "..")
}

/// The live layout's media-playlist URI for a rendition of the publisher `identity`, relative to
/// the master, with an optional query (without the leading `?`) appended.
pub(crate) fn rendition_uri(identity: &str, kind: Kind, name: &str, query: Option<&str>) -> String {
	let mut uri = format!(
		"@{}/{}/{}/media.m3u8",
		utf8_percent_encode(identity, PATH_SEGMENT),
		kind.as_str(),
		utf8_percent_encode(name, PATH_SEGMENT)
	);
	if let Some(query) = query {
		let _ = write!(uri, "?{query}");
	}
	uri
}

pub(crate) fn include_uri(
	parent: &str,
	at: &super::Include,
	rendition: &super::Rendition,
	query: Option<&str>,
) -> String {
	let mut uri = format!(
		"@{}/include/{}/{}/{}/@{}/media.m3u8",
		utf8_percent_encode(parent, PATH_SEGMENT),
		utf8_percent_encode(&at.hash, PATH_SEGMENT),
		rendition.kind.as_str(),
		utf8_percent_encode(&rendition.name, PATH_SEGMENT),
		utf8_percent_encode(&at.token, PATH_SEGMENT)
	);
	if let Some(query) = query {
		let _ = write!(uri, "?{query}");
	}
	uri
}

pub(super) fn quoted_string(value: &str) -> String {
	let mut quoted = String::with_capacity(value.len());
	for character in value.chars() {
		// `is_control` spans C0, DEL, and C1 (U+0080..=U+009F), all forbidden in a playlist.
		if character == '"' || character.is_control() {
			for byte in character.encode_utf8(&mut [0; 4]).bytes() {
				let _ = write!(quoted, "%{byte:02X}");
			}
		} else {
			quoted.push(character);
		}
	}
	quoted
}

/// A URI on its own playlist line, where a leading `#` would read as a tag or comment.
fn uri_line(uri: &str) -> String {
	let quoted = quoted_string(uri);
	match quoted.strip_prefix('#') {
		Some(rest) => format!("%23{rest}"),
		None => quoted,
	}
}

/// A video rendition entry for the master playlist.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct VideoVariant {
	/// Media-playlist URI, relative to the master or absolute, including any query.
	pub uri: String,
	/// `BANDWIDTH` attribute, in bits per second.
	pub bandwidth: u64,
	/// Coded width for the `RESOLUTION` attribute, if known.
	pub width: Option<u32>,
	/// Coded height for the `RESOLUTION` attribute, if known.
	pub height: Option<u32>,
	/// RFC 6381 codec string (e.g. `avc1.42c01f`).
	pub codec: String,
}

impl VideoVariant {
	/// Create a variant without a declared resolution. Set both dimensions to advertise one.
	pub fn new(uri: impl Into<String>, bandwidth: u64, codec: impl Into<String>) -> Self {
		Self {
			uri: uri.into(),
			bandwidth,
			width: None,
			height: None,
			codec: codec.into(),
		}
	}

	/// Set the coded dimensions advertised in the `RESOLUTION` attribute.
	pub fn with_resolution(mut self, width: Option<u32>, height: Option<u32>) -> Self {
		self.width = width;
		self.height = height;
		self
	}
}

/// An audio rendition entry for the master playlist.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AudioVariant {
	/// Rendition name, rendered as the `NAME` attribute.
	pub name: String,
	/// Media-playlist URI, relative to the master or absolute, including any query.
	pub uri: String,
	/// `BANDWIDTH` attribute, in bits per second.
	pub bandwidth: u64,
	/// RFC 6381 codec string (e.g. `mp4a.40.2`).
	pub codec: String,
	/// Whether this rendition may be selected automatically.
	pub autoselect: bool,
	/// BCP-47 language tag, when known.
	pub lang: Option<String>,
}

impl AudioVariant {
	/// Create an automatically selectable rendition without a declared language.
	pub fn new(name: impl Into<String>, uri: impl Into<String>, bandwidth: u64, codec: impl Into<String>) -> Self {
		Self {
			name: name.into(),
			uri: uri.into(),
			bandwidth,
			codec: codec.into(),
			autoselect: true,
			lang: None,
		}
	}

	/// Set whether this rendition may be selected automatically.
	pub fn with_autoselect(mut self, autoselect: bool) -> Self {
		self.autoselect = autoselect;
		self
	}

	/// Set the BCP-47 language tag advertised for this rendition.
	/// Set the language tag.
	/// Set the language tag.
	/// Set the language tag.
	pub fn with_lang(mut self, lang: Option<String>) -> Self {
		self.lang = lang;
		self
	}
}

/// A WebVTT subtitle rendition entry for the master playlist.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TextVariant {
	/// Rendition name shown to the viewer.
	pub name: String,
	/// Media-playlist URI.
	pub uri: String,
	/// BCP-47 language tag.
	pub lang: Option<String>,
	/// Whether this rendition may be selected automatically.
	pub autoselect: bool,
	/// Whether this rendition carries captions for spoken dialogue and other sounds.
	pub caption: bool,
}

impl TextVariant {
	/// Construct a subtitle variant with automatic selection enabled.
	pub fn new(name: impl Into<String>, uri: impl Into<String>) -> Self {
		Self {
			name: name.into(),
			uri: uri.into(),
			lang: None,
			autoselect: true,
			caption: false,
		}
	}

	/// Set the language tag.
	pub fn with_lang(mut self, lang: Option<String>) -> Self {
		self.lang = lang;
		self
	}

	/// Set automatic selection.
	pub fn with_autoselect(mut self, autoselect: bool) -> Self {
		self.autoselect = autoselect;
		self
	}

	/// Set whether this rendition carries captions for all sound.
	pub fn with_caption(mut self, caption: bool) -> Self {
		self.caption = caption;
		self
	}
}

/// The renditions for [`render`]. By default all groups are empty.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct Playlist<'a> {
	/// Video rendition entries.
	pub video: &'a [VideoVariant],
	/// Audio rendition entries.
	pub audio: &'a [AudioVariant],
	/// WebVTT subtitle rendition entries.
	pub subtitles: &'a [TextVariant],
}

impl<'a> Playlist<'a> {
	/// Create a playlist from its video and audio rendition entries.
	pub fn new(video: &'a [VideoVariant], audio: &'a [AudioVariant]) -> Self {
		Self {
			video,
			audio,
			subtitles: &[],
		}
	}

	/// Add subtitle rendition entries.
	pub fn with_subtitles(mut self, subtitles: &'a [TextVariant]) -> Self {
		self.subtitles = subtitles;
		self
	}
}

/// The renditions of one audio codec, which a variant can switch between.
#[derive(Default)]
struct AudioGroup {
	bandwidth: u64,
	has_autoselect: bool,
	has_opt_in: bool,
	labels: Labels,
	languages: BTreeSet<Option<String>>,
	/// The attributes of each rendition after its `GROUP-ID`.
	lines: Vec<String>,
}

impl AudioGroup {
	/// Add a rendition if `room` holds its line. The first automatic rendition is default.
	fn add(&mut self, variant: &AudioVariant, room: &mut limit::Room) -> bool {
		let opt_in = !variant.autoselect;
		// RFC 8216 §4.3.4.1.1: only one automatic choice per language,
		// including the group of renditions with no declared language.
		let language = variant
			.lang
			.as_deref()
			.filter(|lang| !lang.trim().is_empty())
			.map(quoted_string);
		let spoken = language.as_deref().map(str::to_ascii_lowercase);
		let autoselect = if opt_in || self.languages.contains(&spoken) {
			"NO"
		} else {
			"YES"
		};
		let default = if opt_in || self.has_autoselect { "NO" } else { "YES" };
		let label = if variant.name.trim().is_empty() {
			"Audio".to_owned()
		} else {
			quoted_string(&variant.name)
		};
		let (name, count) = self.labels.next(label);
		let mut line = format!("NAME=\"{name}\",DEFAULT={default},AUTOSELECT={autoselect}");
		if let Some(language) = language {
			let _ = write!(line, ",LANGUAGE=\"{language}\"");
		}
		let _ = write!(line, ",URI=\"{}\"", quoted_string(&variant.uri));
		if !room.take(TAG + line.len()) {
			return false;
		}
		self.labels.reserve(&name, count);
		if !opt_in {
			self.languages.insert(spoken);
			self.has_autoselect = true;
		} else {
			self.has_opt_in = true;
		}
		self.bandwidth = self.bandwidth.max(variant.bandwidth);
		self.lines.push(line);
		true
	}
}

/// More than an entry takes besides its name, language, codecs and URI.
const TAG: usize = 128;

/// The `NAME`s an audio group uses, which must differ. A label already taken gains the fewest `~`
/// that make it unique.
///
/// Labels with the same text before their trailing `~` take each other's names, so they are kept
/// as that text and a count of `~`.
#[derive(Default)]
struct Labels {
	/// For each text, a count at or past each one taken, followed until one is free.
	taken: BTreeMap<String, HashMap<usize, usize>>,
}

impl Labels {
	fn next(&self, mut label: String) -> (String, usize) {
		let text = label.trim_end_matches('~').len();
		let count = label.len() - text;
		label.truncate(text);
		let Some(taken) = self.taken.get(&label) else {
			return (label + &"~".repeat(count), count);
		};
		let mut free = count;
		while let Some(&next) = taken.get(&free) {
			free = next;
		}
		label.extend(std::iter::repeat_n('~', free));
		(label, count)
	}

	fn reserve(&mut self, label: &str, count: usize) {
		let text = label.trim_end_matches('~').len();
		let free = label.len() - text;
		let label = &label[..text];
		let taken = self.taken.entry(label.to_owned()).or_default();
		// Point every count passed at the next one to try, so no later label walks them again.
		let mut passed = count;
		while let Some(next) = taken.insert(passed, free + 1) {
			passed = next;
		}
	}

	#[cfg(test)]
	fn unique(&mut self, label: String) -> String {
		let (label, count) = self.next(label);
		self.reserve(&label, count);
		label
	}
}

/// Render the multivariant playlist. The first automatic rendition in each audio codec group is default.
///
/// A `"` or control character in a name, language, codec, or URI is percent-encoded, as is a leading
/// `#` on a variant's URI line, so none can break out of its attribute or line.
///
/// Lists at most 8 MiB, of which audio renditions take half. Entries that don't fit are omitted
/// with a warning.
pub fn render(playlist: Playlist<'_>) -> String {
	let mut out = String::new();
	let _ = writeln!(out, "#EXTM3U");
	let _ = writeln!(out, "#EXT-X-VERSION:{VERSION}");
	// Every segment opens on a group, and every group on a keyframe.
	let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");

	let mut room = limit::Room::new(limit::MASTER / 2);
	let mut subtitle_labels = Labels::default();
	let mut subtitle_lines = Vec::new();
	for variant in playlist.subtitles {
		let (label, count) = subtitle_labels.next(quoted_string(&variant.name));
		let uri = quoted_string(&variant.uri);
		let autoselect = if variant.autoselect { "YES" } else { "NO" };
		let language = variant
			.lang
			.as_deref()
			.filter(|lang| !lang.trim().is_empty())
			.map(|lang| format!(",LANGUAGE=\"{}\"", quoted_string(lang)))
			.unwrap_or_default();
		let characteristics = if variant.caption {
			format!(",CHARACTERISTICS=\"{CAPTION_CHARACTERISTICS}\"")
		} else {
			String::new()
		};
		let line =
			format!("NAME=\"{label}\",DEFAULT=NO,AUTOSELECT={autoselect}{language}{characteristics},URI=\"{uri}\"");
		if room.take(TAG + line.len()) {
			subtitle_labels.reserve(&label, count);
			subtitle_lines.push(line);
		}
	}
	room.warn("master subtitles");
	let has_subtitles = !subtitle_lines.is_empty();
	for line in subtitle_lines {
		let _ = writeln!(out, "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"text\",{line}");
	}

	let mut groups = BTreeMap::<&str, AudioGroup>::new();
	let mut listed = Vec::new();
	for variant in playlist.audio {
		if groups.entry(&variant.codec).or_default().add(variant, &mut room) {
			listed.push(variant);
		}
	}
	room.warn("master audio");
	groups.retain(|_, group| !group.lines.is_empty());

	let groups: Vec<_> = groups.into_iter().filter(|(_, group)| group.has_autoselect).collect();
	let multiple = groups.len() > 1;
	let groups: Vec<_> = (groups.into_iter().enumerate())
		.map(|(index, (codec, group))| {
			let id = if multiple {
				format!("{AUDIO_GROUP}-{index}")
			} else {
				AUDIO_GROUP.to_string()
			};
			for line in &group.lines {
				let _ = writeln!(out, "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{id}\",{line}");
			}
			(id, group.bandwidth, quoted_string(codec), group.has_opt_in)
		})
		.collect();

	// Each video is listed with every audio group or not at all.
	let mut room = limit::Room::new(limit::MASTER.saturating_sub(out.len()));
	let codecs: usize = groups.iter().map(|(_, _, codec, _)| codec.len()).sum();
	let mut unplayable = true;
	for variant in playlist.video {
		let (codec, uri) = (quoted_string(&variant.codec), uri_line(&variant.uri));
		if !room.take(codecs + groups.len().max(1) * (TAG + codec.len() + uri.len())) {
			continue;
		}
		unplayable = false;
		let mut entry = |added: u64, codecs: &str, group: &str| {
			let _ = write!(
				out,
				"#EXT-X-STREAM-INF:BANDWIDTH={}",
				variant.bandwidth.saturating_add(added)
			);
			if let (Some(width), Some(height)) = (variant.width, variant.height) {
				let _ = write!(out, ",RESOLUTION={width}x{height}");
			}
			let subtitles = if has_subtitles { ",SUBTITLES=\"text\"" } else { "" };
			let _ = writeln!(out, ",CODECS=\"{codec}{codecs}\"{group}{subtitles}\n{uri}");
		};
		if groups.is_empty() {
			entry(0, "", "");
		}
		for (id, bandwidth, codec, _) in &groups {
			entry(*bandwidth, &format!(",{codec}"), &format!(",AUDIO=\"{id}\""));
		}
	}

	// Audio-only broadcast: still expose a playable variant per audio rendition.
	if unplayable {
		let has_autoselect = listed.iter().any(|variant| variant.autoselect);
		for variant in listed {
			if has_autoselect && !variant.autoselect {
				continue;
			}
			let (codec, uri) = (quoted_string(&variant.codec), uri_line(&variant.uri));
			if room.take(TAG + codec.len() + uri.len()) {
				let group = groups
					.iter()
					.find(|(_, _, group_codec, has_opt_in)| *has_opt_in && group_codec == &codec)
					.filter(|_| variant.autoselect)
					.map(|(id, _, _, _)| format!(",AUDIO=\"{id}\""))
					.unwrap_or_default();
				let subtitles = if has_subtitles { ",SUBTITLES=\"text\"" } else { "" };
				let _ = writeln!(
					out,
					"#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{codec}\"{group}{subtitles}\n{uri}",
					variant.bandwidth,
				);
			}
		}
	}
	room.warn("master");

	out
}

#[cfg(test)]
mod label_test;

#[cfg(test)]
mod limit_test;

#[cfg(test)]
mod tests {
	use super::*;

	fn video(name: &str, width: Option<u32>, height: Option<u32>) -> VideoVariant {
		VideoVariant::new(rendition_uri("run", Kind::Video, name, None), 2_500_000, "avc1.42c01f")
			.with_resolution(width, height)
	}

	fn audio(name: &str, bandwidth: u64, codec: &str) -> AudioVariant {
		AudioVariant::new(name, rendition_uri("run", Kind::Audio, name, None), bandwidth, codec)
	}

	#[test]
	fn blank_audio_metadata_is_absent() {
		let mut blank = audio("  ", 128_000, "mp4a.40.2");
		blank.lang = Some("  ".into());
		let out = render(Playlist::new(&[], &[blank]));
		assert!(!out.contains("LANGUAGE="));
		assert!(out.contains(r#"NAME="Audio""#));
	}

	#[test]
	fn subtitles_are_declared_in_the_master() {
		let subtitles = [TextVariant::new("English", "text/en/media.m3u8").with_lang(Some("en".into()))];
		let video = [video("video", None, None)];
		let out = render(Playlist::new(&video, &[]).with_subtitles(&subtitles));
		assert!(out.contains("TYPE=SUBTITLES"));
		assert!(out.contains("SUBTITLES=\"text\""));
		assert!(out.contains("text/en/media.m3u8"));
	}

	#[test]
	fn renders_video_and_audio() {
		let out = render(Playlist::new(
			&[video("video", Some(1280), Some(720))],
			&[audio("audio", 128_000, "mp4a.40.2")],
		));
		assert!(out.starts_with("#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-INDEPENDENT-SEGMENTS\n"));
		assert!(out.contains(
			"#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"@run/audio/audio/media.m3u8\"\n"
		));
		assert!(out.contains(
			"#EXT-X-STREAM-INF:BANDWIDTH=2628000,RESOLUTION=1280x720,CODECS=\"avc1.42c01f,mp4a.40.2\",AUDIO=\"aud\"\n"
		));
		assert!(out.contains("\n@run/video/video/media.m3u8\n"));
	}

	#[test]
	fn renders_each_variant_at_its_own_uri() {
		let mut hd = video("hd", None, None);
		hd.uri = "hd/media.m3u8".into();
		let mut main = audio("main", 128_000, "opus");
		main.uri = "https://cdn.example/main/media.m3u8?jwt=abc".into();

		let out = render(Playlist::new(&[hd], &[main]));
		assert!(out.contains("\nhd/media.m3u8\n"));
		assert!(out.contains("URI=\"https://cdn.example/main/media.m3u8?jwt=abc\""));
	}

	#[test]
	fn separates_audio_codecs_into_accurate_variants() {
		let out = render(Playlist::new(
			&[video("video", Some(1280), Some(720))],
			&[
				audio("aac-low", 96_000, "mp4a.40.2"),
				audio("aac-high", 128_000, "mp4a.40.2"),
				audio("opus", 160_000, "opus"),
			],
		));
		assert!(out.contains("GROUP-ID=\"aud-0\",NAME=\"aac-low\",DEFAULT=YES"));
		assert!(out.contains("GROUP-ID=\"aud-0\",NAME=\"aac-high\",DEFAULT=NO"));
		assert!(out.contains("GROUP-ID=\"aud-1\",NAME=\"opus\",DEFAULT=YES"));
		assert!(out.contains("BANDWIDTH=2628000,RESOLUTION=1280x720,CODECS=\"avc1.42c01f,mp4a.40.2\",AUDIO=\"aud-0\""));
		assert!(out.contains("BANDWIDTH=2660000,RESOLUTION=1280x720,CODECS=\"avc1.42c01f,opus\",AUDIO=\"aud-1\""));
		assert_eq!(out.matches("\n@run/video/video/media.m3u8\n").count(), 2);
	}

	#[test]
	fn opt_in_audio_does_not_create_a_video_group() {
		let mut commentary = audio("commentary", 96_000, "opus");
		commentary.autoselect = false;
		let out = render(Playlist::new(&[video("video", None, None)], &[commentary]));
		assert!(!out.contains("#EXT-X-MEDIA:"), "{out}");
		assert!(out.contains("CODECS=\"avc1.42c01f\"\n"), "{out}");
		assert!(!out.contains("AUDIO="), "{out}");
	}

	#[test]
	fn first_automatic_audio_is_default_after_opt_in() {
		let mut commentary = audio("commentary", 96_000, "opus");
		commentary.autoselect = false;
		let out = render(Playlist::new(
			&[video("video", None, None)],
			&[commentary, audio("main", 128_000, "opus")],
		));
		assert!(out.contains("NAME=\"commentary\",DEFAULT=NO,AUTOSELECT=NO"), "{out}");
		assert!(out.contains("NAME=\"main\",DEFAULT=YES,AUTOSELECT=YES"), "{out}");
	}

	#[test]
	fn audio_only_skips_opt_in_when_automatic_audio_exists() {
		let mut commentary = audio("commentary", 96_000, "opus");
		commentary.autoselect = false;
		let out = render(Playlist::new(&[], &[commentary, audio("main", 128_000, "opus")]));
		assert!(!out.contains("commentary/media.m3u8\n"), "{out}");
		assert!(out.contains("main/media.m3u8\n"), "{out}");
	}

	#[test]
	fn audio_only_is_playable() {
		let out = render(Playlist::new(&[], &[audio("audio", 128_000, "opus")]));
		assert!(out.contains("#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"opus\"\n"));
		assert!(out.contains("\n@run/audio/audio/media.m3u8\n"));
	}

	#[test]
	fn rendition_names_are_percent_encoded_in_uris() {
		assert_eq!(
			rendition_uri("run", Kind::Video, "cam#1/main?alt", Some("jwt=abc.def")),
			"@run/video/cam%231%2Fmain%3Falt/media.m3u8?jwt=abc.def"
		);
		assert_eq!(
			rendition_uri("run", Kind::Audio, "audio #1", None),
			"@run/audio/audio%20%231/media.m3u8"
		);
	}

	#[test]
	fn identities_round_trip_through_playlist_urls() {
		use crate::export::{Resource, Route};

		for (identity, encoded) in [
			("a/b?%23#", "a%2Fb%3F%2523%23"),
			("音声\"\n&", "%E9%9F%B3%E5%A3%B0%22%0A%26"),
			("~0123_-.abc", "~0123_-.abc"),
		] {
			let uri = rendition_uri(identity, Kind::Video, "hd", Some("jwt=abc"));
			assert_eq!(uri, format!("@{encoded}/video/hd/media.m3u8?jwt=abc"));
			let mut variant = video("hd", None, None);
			variant.uri = uri;
			let playlist = render(Playlist::new(&[variant], &[]));
			let uri = playlist.lines().find(|line| !line.starts_with('#')).unwrap();
			let url = url::Url::parse("https://example.com/live/master.m3u8")
				.unwrap()
				.join(uri)
				.unwrap();
			assert_eq!(url.query(), Some("jwt=abc"));
			assert_eq!(url.fragment(), None);
			assert_eq!(
				Route::parse(url.path()).unwrap(),
				Route {
					broadcast: moq_net::Path::from_static("live"),
					include: None,
					resource: Resource::Media {
						token: identity.into(),
						kind: Kind::Video,
						rendition: "hd".into(),
					},
				}
			);
		}
	}

	#[test]
	fn names_and_uris_cannot_inject() {
		let mut variant = audio("音声\"\nINJECT\u{7f}\u{85}\u{1f3b5}", 128_000, "opus");
		variant.uri = "a\"\n#EXT-X-INJECT".into();

		let out = render(Playlist::new(&[], &[variant]));

		assert!(out.contains("NAME=\"音声%22%0AINJECT%7F%C2%85🎵\""), "{out}");
		assert!(out.contains("URI=\"a%22%0A#EXT-X-INJECT\""));
		assert!(!out.contains("\nINJECT"));
		assert!(!out.contains("\n#EXT-X-INJECT"));
	}

	#[test]
	fn audio_names_stay_unique_after_quoting_and_catalog_qualification() {
		let out = render(Playlist::new(
			&[],
			&[
				audio("guest/main", 128_000, "opus"),
				audio("guest/main", 128_000, "opus"),
				audio("a\"", 128_000, "opus"),
				audio("a%22", 128_000, "opus"),
			],
		));
		let names: Vec<_> = out
			.lines()
			.filter(|line| line.starts_with("#EXT-X-MEDIA:"))
			.map(|line| line.split("NAME=\"").nth(1).unwrap().split('"').next().unwrap())
			.collect();
		assert_eq!(names.len(), 4);
		assert_eq!(names.iter().collect::<std::collections::BTreeSet<_>>().len(), 4);
	}

	#[test]
	fn codecs_and_uri_lines_cannot_inject() {
		let mut hd = video("hd", None, None);
		hd.codec = "avc1\"\n#EXT-X-ENDLIST".into();
		hd.uri = "#EXT-X-ENDLIST".into();
		let out = render(Playlist::new(&[hd], &[]));
		assert!(
			out.contains("CODECS=\"avc1%22%0A#EXT-X-ENDLIST\"\n%23EXT-X-ENDLIST\n"),
			"{out}"
		);
		assert!(!out.contains("\n#EXT-X-ENDLIST"), "{out}");

		let mut main = audio("main", 128_000, "opus\"\n#EXT-X-ENDLIST");
		main.uri = "#frag".into();
		let out = render(Playlist::new(&[], &[main]));
		assert!(out.contains("CODECS=\"opus%22%0A#EXT-X-ENDLIST\"\n%23frag\n"), "{out}");
		assert!(!out.contains("\n#EXT-X-ENDLIST"), "{out}");
	}
}
