//! Hand-written HLS multivariant (master) playlist generation.
//!
//! Each variant carries its own URI, so a caller with a different layout (a VOD
//! recorder writing `<name>/media.m3u8`, say) reuses the grouping and attribute
//! rules. [`Broadcaster::master_playlist`](super::Broadcaster::master_playlist)
//! renders the live layout, relative to `/<broadcast>/master.m3u8`: each rendition under the
//! publisher identity it lists, by its token (`@<token>/<kind>/<rendition>/media.m3u8`), with the
//! rendition name percent-encoded as one segment.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use super::Kind;

/// The lowest version the playlist and its media comply with (RFC 8216 4.3.1.2): no master tag
/// needs more, and every rendition's fMP4 segments need 6.
const VERSION: u32 = 6;
const AUDIO_GROUP: &str = "aud";

/// RFC 3986 unreserved characters, which are safe in one URL path segment.
///
/// The HLS playlists and DASH manifest encode identities and rendition names with this set,
/// so each stays one segment in both layouts.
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
	id: &str,
	identity: &str,
	rendition: &super::Rendition,
	query: Option<&str>,
) -> String {
	let mut uri = format!(
		"@{}/include/{}/{}/{}/@{}/media.m3u8",
		utf8_percent_encode(parent, PATH_SEGMENT),
		utf8_percent_encode(id, PATH_SEGMENT),
		rendition.kind.as_str(),
		utf8_percent_encode(&rendition.name, PATH_SEGMENT),
		utf8_percent_encode(identity, PATH_SEGMENT)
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

/// An audio rendition entry for the master playlist.
#[derive(Clone, Debug)]
pub struct AudioVariant {
	/// Rendition name, rendered as the `NAME` attribute.
	pub name: String,
	/// Media-playlist URI, relative to the master or absolute, including any query.
	pub uri: String,
	/// `BANDWIDTH` attribute, in bits per second.
	pub bandwidth: u64,
	/// RFC 6381 codec string (e.g. `mp4a.40.2`).
	pub codec: String,
}

// AudioVariant is publicly constructible. Keep its live metadata alongside it
// until the next breaking release can add a language field.
pub(crate) struct LiveAudio {
	pub variant: AudioVariant,
	pub lang: Option<String>,
}

type Audio<'a> = (&'a AudioVariant, Option<&'a str>);

struct AudioGroup<'a> {
	id: String,
	bandwidth: u64,
	codec: &'a str,
	variants: Vec<Audio<'a>>,
}

fn group_audio<'a>(audio: impl Iterator<Item = Audio<'a>>) -> Vec<AudioGroup<'a>> {
	let mut codecs = BTreeMap::<&str, Vec<Audio<'_>>>::new();
	for (variant, lang) in audio {
		codecs.entry(&variant.codec).or_default().push((variant, lang));
	}

	let multiple = codecs.len() > 1;
	codecs
		.into_iter()
		.enumerate()
		.map(|(index, (codec, variants))| AudioGroup {
			id: if multiple {
				format!("{AUDIO_GROUP}-{index}")
			} else {
				AUDIO_GROUP.to_string()
			},
			bandwidth: variants
				.iter()
				.map(|(variant, _)| variant.bandwidth)
				.max()
				.unwrap_or_default(),
			codec,
			variants,
		})
		.collect()
}

fn render_video(out: &mut String, variant: &VideoVariant, audio: Option<&AudioGroup<'_>>) {
	let bandwidth = variant
		.bandwidth
		.saturating_add(audio.map_or(0, |group| group.bandwidth));
	let codecs = audio.map_or_else(
		|| variant.codec.clone(),
		|group| format!("{},{}", variant.codec, group.codec),
	);
	let mut line = format!("#EXT-X-STREAM-INF:BANDWIDTH={bandwidth}");
	if let (Some(width), Some(height)) = (variant.width, variant.height) {
		let _ = write!(line, ",RESOLUTION={width}x{height}");
	}
	let _ = write!(line, ",CODECS=\"{}\"", quoted_string(&codecs));
	if let Some(group) = audio {
		let _ = write!(line, ",AUDIO=\"{}\"", group.id);
	}
	let _ = writeln!(out, "{line}");
	let _ = writeln!(out, "{}", uri_line(&variant.uri));
}

/// Render the multivariant playlist. The first rendition in each audio codec group is default.
///
/// A `"` or control character in a name, codec, or URI is percent-encoded, as is a leading
/// `#` on a variant's URI line, so none can break out of its attribute or line.
pub fn render(video: &[VideoVariant], audio: &[AudioVariant]) -> String {
	render_inner(video, audio.iter().map(|variant| (variant, None)))
}

pub(crate) fn render_live(video: &[VideoVariant], audio: &[LiveAudio]) -> String {
	render_inner(video, audio.iter().map(|audio| (&audio.variant, audio.lang.as_deref())))
}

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
	fn unique(&mut self, mut label: String) -> String {
		let text = label.trim_end_matches('~').len();
		let count = label.len() - text;
		label.truncate(text);
		if !self.taken.contains_key(&label) {
			self.taken.insert(label.clone(), HashMap::new());
		}
		let taken = self.taken.get_mut(&label).expect("inserted above");
		let mut free = count;
		while let Some(&next) = taken.get(&free) {
			free = next;
		}
		// Point every count passed at the next one to try, so no later label walks them again.
		let mut passed = count;
		while let Some(next) = taken.insert(passed, free + 1) {
			passed = next;
		}
		label.extend(std::iter::repeat_n('~', free));
		label
	}
}

fn render_inner<'a>(video: &[VideoVariant], audio: impl Iterator<Item = Audio<'a>> + Clone) -> String {
	let mut out = String::new();
	let _ = writeln!(out, "#EXTM3U");
	let _ = writeln!(out, "#EXT-X-VERSION:{VERSION}");
	// Every segment opens on a group, and every group on a keyframe.
	let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");

	let audio_groups = group_audio(audio.clone());
	for group in &audio_groups {
		let mut labels = Labels::default();
		let mut languages = std::collections::BTreeSet::new();
		for (index, &(variant, lang)) in group.variants.iter().enumerate() {
			// RFC 8216 §4.3.4.1.1: only one automatic choice per language,
			// including the group of renditions with no declared language.
			let language = lang.filter(|lang| !lang.trim().is_empty()).map(quoted_string);
			let autoselect = if languages.insert(language.as_deref().map(str::to_ascii_lowercase)) {
				"YES"
			} else {
				"NO"
			};
			let default = if index == 0 { "YES" } else { "NO" };
			let label = if variant.name.trim().is_empty() {
				"Audio".to_owned()
			} else {
				quoted_string(&variant.name)
			};
			let name = labels.unique(label);
			let _ = write!(
				out,
				"#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{}\",NAME=\"{name}\",DEFAULT={default},AUTOSELECT={autoselect}",
				group.id,
			);
			if let Some(language) = language {
				let _ = write!(out, ",LANGUAGE=\"{language}\"");
			}
			let _ = writeln!(out, ",URI=\"{}\"", quoted_string(&variant.uri));
		}
	}

	for variant in video {
		if audio_groups.is_empty() {
			render_video(&mut out, variant, None);
		} else {
			for group in &audio_groups {
				render_video(&mut out, variant, Some(group));
			}
		}
	}

	// Audio-only broadcast: still expose a playable variant per audio rendition.
	if video.is_empty() {
		for (variant, _) in audio {
			let _ = writeln!(
				out,
				"#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{}\"",
				variant.bandwidth,
				quoted_string(&variant.codec)
			);
			let _ = writeln!(out, "{}", uri_line(&variant.uri));
		}
	}

	out
}

#[cfg(test)]
mod label_test;

#[cfg(test)]
mod tests {
	use super::*;

	fn video(name: &str, width: Option<u32>, height: Option<u32>) -> VideoVariant {
		VideoVariant {
			uri: rendition_uri("run", Kind::Video, name, None),
			bandwidth: 2_500_000,
			width,
			height,
			codec: "avc1.42c01f".into(),
		}
	}

	fn audio(name: &str, bandwidth: u64, codec: &str) -> AudioVariant {
		AudioVariant {
			name: name.into(),
			uri: rendition_uri("run", Kind::Audio, name, None),
			bandwidth,
			codec: codec.into(),
		}
	}

	#[test]
	fn blank_audio_metadata_is_absent() {
		let out = render_live(
			&[],
			&[LiveAudio {
				variant: audio("  ", 128_000, "mp4a.40.2"),
				lang: Some("  ".into()),
			}],
		);
		assert!(!out.contains("LANGUAGE="));
		assert!(out.contains(r#"NAME="Audio""#));
	}

	#[test]
	fn renders_video_and_audio() {
		let out = render(
			&[video("video", Some(1280), Some(720))],
			&[audio("audio", 128_000, "mp4a.40.2")],
		);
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

		let out = render(&[hd], &[main]);
		assert!(out.contains("\nhd/media.m3u8\n"));
		assert!(out.contains("URI=\"https://cdn.example/main/media.m3u8?jwt=abc\""));
	}

	#[test]
	fn separates_audio_codecs_into_accurate_variants() {
		let out = render(
			&[video("video", Some(1280), Some(720))],
			&[
				audio("aac-low", 96_000, "mp4a.40.2"),
				audio("aac-high", 128_000, "mp4a.40.2"),
				audio("opus", 160_000, "opus"),
			],
		);
		assert!(out.contains("GROUP-ID=\"aud-0\",NAME=\"aac-low\",DEFAULT=YES"));
		assert!(out.contains("GROUP-ID=\"aud-0\",NAME=\"aac-high\",DEFAULT=NO"));
		assert!(out.contains("GROUP-ID=\"aud-1\",NAME=\"opus\",DEFAULT=YES"));
		assert!(out.contains("BANDWIDTH=2628000,RESOLUTION=1280x720,CODECS=\"avc1.42c01f,mp4a.40.2\",AUDIO=\"aud-0\""));
		assert!(out.contains("BANDWIDTH=2660000,RESOLUTION=1280x720,CODECS=\"avc1.42c01f,opus\",AUDIO=\"aud-1\""));
		assert_eq!(out.matches("\n@run/video/video/media.m3u8\n").count(), 2);
	}

	#[test]
	fn audio_only_is_playable() {
		let out = render(&[], &[audio("audio", 128_000, "opus")]);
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
			let playlist = render(&[variant], &[]);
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

		let out = render(&[], &[variant]);

		assert!(out.contains("NAME=\"音声%22%0AINJECT%7F%C2%85🎵\""), "{out}");
		assert!(out.contains("URI=\"a%22%0A#EXT-X-INJECT\""));
		assert!(!out.contains("\nINJECT"));
		assert!(!out.contains("\n#EXT-X-INJECT"));
	}

	#[test]
	fn audio_names_stay_unique_after_quoting_and_catalog_qualification() {
		let out = render(
			&[],
			&[
				audio("guest/main", 128_000, "opus"),
				audio("guest/main", 128_000, "opus"),
				audio("a\"", 128_000, "opus"),
				audio("a%22", 128_000, "opus"),
			],
		);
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
		let out = render(&[hd], &[]);
		assert!(
			out.contains("CODECS=\"avc1%22%0A#EXT-X-ENDLIST\"\n%23EXT-X-ENDLIST\n"),
			"{out}"
		);
		assert!(!out.contains("\n#EXT-X-ENDLIST"), "{out}");

		let mut main = audio("main", 128_000, "opus\"\n#EXT-X-ENDLIST");
		main.uri = "#frag".into();
		let out = render(&[], &[main]);
		assert!(out.contains("CODECS=\"opus%22%0A#EXT-X-ENDLIST\"\n%23frag\n"), "{out}");
		assert!(!out.contains("\n#EXT-X-ENDLIST"), "{out}");
	}
}
