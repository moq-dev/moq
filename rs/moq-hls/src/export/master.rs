//! Hand-written HLS multivariant (master) playlist generation.
//!
//! Each variant carries its own URI, so a caller with a different layout (a VOD
//! recorder writing `<name>/media.m3u8`, say) reuses the grouping and attribute
//! rules. [`Broadcaster::master_playlist`](super::Broadcaster::master_playlist)
//! renders the live layout, relative to `/<broadcast>/master.m3u8`: each rendition under the
//! publisher identity it lists, by its token (`@<token>/<kind>/<rendition>/media.m3u8`), with the
//! rendition name percent-encoded as one segment.

use std::collections::BTreeMap;
use std::fmt::Write;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use super::Kind;

/// The lowest version the playlist and its media comply with (RFC 8216 4.3.1.2): no master tag
/// needs more, and every rendition's fMP4 segments need 6.
const VERSION: u32 = 6;
const AUDIO_GROUP: &str = "aud";
const SUBTITLES_GROUP: &str = "subs";
/// The `CHARACTERISTICS` of captions, which transcribe the dialogue and describe the other sounds
/// too, for viewers who can't hear them.
const CAPTION_CHARACTERISTICS: &str =
	"public.accessibility.transcribes-spoken-dialog,public.accessibility.describes-music-and-sound";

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

fn quoted_string(value: &str) -> String {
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

/// A subtitles rendition entry for the master playlist: WebVTT segments every video variant can
/// show.
#[derive(Clone, Debug)]
pub struct SubtitleVariant {
	/// The picker label, rendered as the `NAME` attribute.
	pub name: String,
	/// The BCP-47 language tag (`LANGUAGE`), if known.
	pub language: Option<String>,
	/// Whether it captions every sound rather than only the dialogue (`CHARACTERISTICS`).
	pub caption: bool,
	/// Media-playlist URI, relative to the master or absolute, including any query.
	pub uri: String,
}

struct AudioGroup<'a> {
	id: String,
	bandwidth: u64,
	codec: &'a str,
	variants: Vec<&'a AudioVariant>,
}

fn group_audio(audio: &[AudioVariant]) -> Vec<AudioGroup<'_>> {
	let mut codecs = BTreeMap::<&str, Vec<&AudioVariant>>::new();
	for variant in audio {
		codecs.entry(&variant.codec).or_default().push(variant);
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
				.map(|variant| variant.bandwidth)
				.max()
				.unwrap_or_default(),
			codec,
			variants,
		})
		.collect()
}

fn render_video(out: &mut String, variant: &VideoVariant, audio: Option<&AudioGroup<'_>>, subtitles: bool) {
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
	if subtitles {
		let _ = write!(line, ",SUBTITLES=\"{SUBTITLES_GROUP}\"");
	}
	let _ = writeln!(out, "{line}");
	let _ = writeln!(out, "{}", uri_line(&variant.uri));
}

/// Render the multivariant playlist. The first rendition in each audio codec group is default;
/// every subtitles rendition is offered in one group, none of them on by default.
///
/// A `"` or control character in a name, language, codec, or URI is percent-encoded, as is a
/// leading `#` on a variant's URI line, so none can break out of its attribute or line.
pub fn render(video: &[VideoVariant], audio: &[AudioVariant], subtitles: &[SubtitleVariant]) -> String {
	let mut out = String::new();
	let _ = writeln!(out, "#EXTM3U");
	let _ = writeln!(out, "#EXT-X-VERSION:{VERSION}");
	// Every segment opens on a group, and every group on a keyframe.
	let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");

	let audio_groups = group_audio(audio);
	for group in &audio_groups {
		let mut names = std::collections::BTreeSet::new();
		for (index, variant) in group.variants.iter().enumerate() {
			let default = if index == 0 { "YES" } else { "NO" };
			let mut name = quoted_string(&variant.name);
			while !names.insert(name.clone()) {
				name.push('~');
			}
			let _ = writeln!(
				out,
				"#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{}\",NAME=\"{}\",DEFAULT={default},AUTOSELECT=YES,URI=\"{}\"",
				group.id,
				name,
				quoted_string(&variant.uri)
			);
		}
	}

	let mut names = std::collections::BTreeSet::new();
	for variant in subtitles {
		let mut name = quoted_string(&variant.name);
		while !names.insert(name.clone()) {
			name.push('~');
		}
		let mut line = format!("#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"{SUBTITLES_GROUP}\",NAME=\"{name}\"");
		if let Some(language) = &variant.language {
			let _ = write!(line, ",LANGUAGE=\"{}\"", quoted_string(language));
		}
		let _ = write!(line, ",AUTOSELECT=YES,DEFAULT=NO");
		if variant.caption {
			let _ = write!(line, ",CHARACTERISTICS=\"{CAPTION_CHARACTERISTICS}\"");
		}
		let _ = writeln!(out, "{line},URI=\"{}\"", quoted_string(&variant.uri));
	}
	let subtitled = !subtitles.is_empty();

	for variant in video {
		if audio_groups.is_empty() {
			render_video(&mut out, variant, None, subtitled);
		} else {
			for group in &audio_groups {
				render_video(&mut out, variant, Some(group), subtitled);
			}
		}
	}

	// Audio-only broadcast: still expose a playable variant per audio rendition.
	if video.is_empty() {
		for variant in audio {
			let subtitles = match subtitled {
				true => format!(",SUBTITLES=\"{SUBTITLES_GROUP}\""),
				false => String::new(),
			};
			let _ = writeln!(
				out,
				"#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{}\"{subtitles}",
				variant.bandwidth,
				quoted_string(&variant.codec)
			);
			let _ = writeln!(out, "{}", uri_line(&variant.uri));
		}
	}

	out
}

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
	fn renders_video_and_audio() {
		let out = render(
			&[video("video", Some(1280), Some(720))],
			&[audio("audio", 128_000, "mp4a.40.2")],
			&[],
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
	fn renders_subtitles_for_every_variant() {
		let subtitles = [
			SubtitleVariant {
				name: "English".into(),
				language: Some("en".into()),
				caption: false,
				uri: rendition_uri("run", Kind::Text, "subs", None),
			},
			SubtitleVariant {
				name: "English".into(),
				language: Some("en\"x".into()),
				caption: true,
				uri: rendition_uri("run", Kind::Text, "cc", None),
			},
		];
		let out = render(
			&[video("video", Some(1280), Some(720))],
			&[audio("audio", 128_000, "mp4a.40.2")],
			&subtitles,
		);
		assert!(out.contains(
			"#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",AUTOSELECT=YES,DEFAULT=NO,URI=\"@run/text/subs/media.m3u8\"\n"
		));
		assert!(out.contains(
			"#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English~\",LANGUAGE=\"en%22x\",AUTOSELECT=YES,DEFAULT=NO,CHARACTERISTICS=\"public.accessibility.transcribes-spoken-dialog,public.accessibility.describes-music-and-sound\",URI=\"@run/text/cc/media.m3u8\"\n"
		));
		assert!(out.contains("CODECS=\"avc1.42c01f,mp4a.40.2\",AUDIO=\"aud\",SUBTITLES=\"subs\"\n"));

		// An audio-only variant references them too.
		let out = render(&[], &[audio("audio", 128_000, "opus")], &subtitles[..1]);
		assert!(out.contains("#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"opus\",SUBTITLES=\"subs\"\n"));
	}

	#[test]
	fn renders_each_variant_at_its_own_uri() {
		let mut hd = video("hd", None, None);
		hd.uri = "hd/media.m3u8".into();
		let mut main = audio("main", 128_000, "opus");
		main.uri = "https://cdn.example/main/media.m3u8?jwt=abc".into();

		let out = render(&[hd], &[main], &[]);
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
			&[],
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
		let out = render(&[], &[audio("audio", 128_000, "opus")], &[]);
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
			let playlist = render(&[variant], &[], &[]);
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

		let out = render(&[], &[variant], &[]);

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
			&[],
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
		let out = render(&[hd], &[], &[]);
		assert!(
			out.contains("CODECS=\"avc1%22%0A#EXT-X-ENDLIST\"\n%23EXT-X-ENDLIST\n"),
			"{out}"
		);
		assert!(!out.contains("\n#EXT-X-ENDLIST"), "{out}");

		let mut main = audio("main", 128_000, "opus\"\n#EXT-X-ENDLIST");
		main.uri = "#frag".into();
		let out = render(&[], &[main], &[]);
		assert!(out.contains("CODECS=\"opus%22%0A#EXT-X-ENDLIST\"\n%23frag\n"), "{out}");
		assert!(!out.contains("\n#EXT-X-ENDLIST"), "{out}");
	}
}
