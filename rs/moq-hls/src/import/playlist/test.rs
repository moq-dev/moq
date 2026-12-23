//! The reader against `m3u8-rs`, which read these playlists before it, over the playlists the
//! crate's other tests and fuzz seeds import plus generated ones. [`differences`] lists every
//! input on which the two are meant to disagree.

use super::*;
use m3u8_rs::{AlternativeMediaType, MasterPlaylist, MediaPlaylist};
use moq_mux::fuzz::measure;
use proptest::prelude::*;

/// What the importer uses of a media playlist.
#[derive(Debug, PartialEq)]
struct Seen {
	target_duration: u64,
	media_sequence: u64,
	discontinuity_sequence: u64,
	end_list: bool,
	segments: Vec<Listed>,
}

/// A segment's URI, byte range, discontinuity, gap, and map.
type Listed = (
	String,
	Option<ByteRange>,
	bool,
	bool,
	Option<(String, Option<ByteRange>)>,
);

fn read(text: &str) -> Result<Seen> {
	let media = Media::parse(text.as_bytes())?;
	let segments: Vec<Listed> = media
		.segments()
		.map(|segment| {
			let segment = segment?;
			let map = segment.map.map(|map| (map.uri.to_string(), map.byte_range));
			Ok((
				segment.uri.to_string(),
				segment.byte_range,
				segment.discontinuity,
				segment.gap,
				map,
			))
		})
		.collect::<Result<_>>()?;
	assert_eq!(media.count, segments.len());
	Ok(Seen {
		target_duration: media.target_duration,
		media_sequence: media.media_sequence,
		discontinuity_sequence: media.discontinuity_sequence,
		end_list: media.end_list,
		segments,
	})
}

fn range(range: Option<&m3u8_rs::ByteRange>) -> Option<ByteRange> {
	range.map(|range| ByteRange {
		length: range.length,
		offset: range.offset,
	})
}

/// `m3u8-rs`'s reading of `text`.
fn oracle(text: &str) -> Seen {
	let playlist: MediaPlaylist = m3u8_rs::parse_media_playlist_res(text.as_bytes()).unwrap();
	let segments = playlist.segments.iter().map(|segment| {
		(
			segment.uri.clone(),
			range(segment.byte_range.as_ref()),
			segment.discontinuity,
			segment.unknown_tags.iter().any(|tag| tag.tag == "X-GAP"),
			segment
				.map
				.as_ref()
				.map(|map| (map.uri.clone(), range(map.byte_range.as_ref()))),
		)
	});
	Seen {
		target_duration: playlist.target_duration,
		media_sequence: playlist.media_sequence,
		discontinuity_sequence: playlist.discontinuity_sequence,
		end_list: playlist.end_list,
		segments: segments.collect(),
	}
}

/// `m3u8-rs`'s reading of a master playlist. It drops an entry with an empty quoted attribute, so
/// the importer blanked empty names and languages for it.
fn oracle_master(text: &str) -> MasterPlaylist {
	let text = text
		.replace("NAME=\"\"", "NAME=\" \"")
		.replace("LANGUAGE=\"\"", "LANGUAGE=\" \"");
	m3u8_rs::parse_master_playlist_res(text.as_bytes()).unwrap()
}

fn blank(value: &str) -> &str {
	if value.is_empty() { " " } else { value }
}

/// Assert both readers agree on `text`, whichever kind of playlist it is.
fn agree(text: &str) {
	let master = Master::parse(text.as_bytes()).unwrap();
	assert_eq!(master.is_some(), m3u8_rs::is_master_playlist(text.as_bytes()), "{text}");
	let Some(master) = master else {
		assert_eq!(read(text).unwrap(), oracle(text), "{text}");
		return;
	};

	let expected = oracle_master(text);
	let variants: Vec<Variant> = master.variants().collect();
	let expected_variants: Vec<Variant> = expected
		.variants
		.iter()
		.filter(|variant| !variant.is_i_frame && !variant.uri.is_empty())
		.map(|variant| Variant {
			uri: &variant.uri,
			bandwidth: variant.average_bandwidth.unwrap_or(variant.bandwidth),
			codecs: variant.codecs.as_deref(),
			resolution: variant.resolution.map(|resolution| Resolution {
				width: resolution.width,
				height: resolution.height,
			}),
			audio: variant.audio.as_deref(),
		})
		.collect();
	assert_eq!(variants, expected_variants, "{text}");

	for group in ["aud", "aac", "other"] {
		let audio: Vec<Audio> = master
			.audio(group)
			.map(|audio| Audio {
				name: blank(audio.name),
				language: audio.language.map(blank),
				..audio
			})
			.collect();
		let expected: Vec<Audio> = expected
			.alternatives
			.iter()
			.filter(|entry| entry.media_type == AlternativeMediaType::Audio && entry.group_id == group)
			.map(|entry| Audio {
				uri: entry.uri.as_deref(),
				name: &entry.name,
				language: entry.language.as_deref(),
				default: entry.default,
			})
			.collect();
		assert_eq!(audio, expected, "{text}");
	}
}

/// The shapes the crate's other tests import, and what deployed packagers write around them.
const MEDIA: &[&str] = &[
	"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n0.ts\n",
	"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"media.mp4\",BYTERANGE=\"800@0\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@800\nmedia.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:200\nmedia.mp4\n",
	"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n0.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"other.mp4\"\n#EXTINF:1,\n1.m4s\n",
	"#EXTM3U\n#EXT-X-VERSION:8\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\n0.m4s\n#EXT-X-GAP\n#EXTINF:2,\n1.m4s\n",
	"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:1,\n1.m4s\n#EXTINF:1,\n2.m4s\n#EXT-X-ENDLIST",
	"#EXTM3U\n#EXT-X-TARGETDURATION:2\n",
	"#EXTM3U",
	// Low latency: a server that blocks reloads, parts, a preload hint, and a rendition report.
	r#"#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:4
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0,CAN-SKIP-UNTIL=24.0
#EXT-X-PART-INF:PART-TARGET=0.33334
#EXT-X-MEDIA-SEQUENCE:266
#EXT-X-DISCONTINUITY-SEQUENCE:3
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MAP:URI="init.mp4"
#EXT-X-PROGRAM-DATE-TIME:2019-02-14T02:13:36.106Z
#EXTINF:4.00008,
fileSequence266.mp4?token=a,b=c
#EXT-X-PART:DURATION=0.33334,URI="filePart267.0.mp4",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.33334,URI="filePart267.1.mp4",BYTERANGE="100@0"
#EXTINF:4.00008,title

fileSequence267.mp4
#EXT-X-PART:DURATION=0.33334,URI="filePart268.0.mp4",INDEPENDENT=YES
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="filePart268.1.mp4"
#EXT-X-RENDITION-REPORT:URI="../1M/waitForMSN.php",LAST-MSN=273,LAST-PART=2
"#,
	// Encryption, date ranges, and ad markers.
	r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-START:TIME-OFFSET=-12.5,PRECISE=YES
#EXT-X-TARGETDURATION:6
## Created by a packager
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://key?a=1,2",KEYFORMAT="com.apple.streamingkeydelivery",KEYFORMATVERSIONS="1"
#EXT-X-MAP:URI="https://example.com/init.mp4?sig=a=b,c"
#EXT-X-DATERANGE:ID="ad",START-DATE="2020-01-02T21:55:44.000Z",DURATION=15.0,X-COM-AD="a, b"
#EXT-X-CUE-OUT:DURATION=30
#EXTINF:6.006,
	https://example.com/a/0.m4s?sig=x%3D
#EXT-X-CUE-IN
#EXT-X-KEY:METHOD=AES-128,URI="k",IV=0x00000000000000000000000000000001
#EXT-X-BITRATE:900
#EXTINF:6.006,
1.m4s
"#,
];

const MASTERS: &[&str] = &[
	"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",URI=\"audio.m3u8\"\n",
	"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS=\"mp4a.40.2,avc1.4d401f\"\nvideo.m3u8\n",
	r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",NAME="Ignored",URI="unused.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="",LANGUAGE="",URI="one.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Español, latino",LANGUAGE="es-419",DEFAULT=YES,AUTOSELECT=YES,CHANNELS="2",URI="es.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",LANGUAGE="en",DEFAULT=NO
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="aud",NAME="English",FORCED=NO,URI="subs.m3u8"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="aud",NAME="English",INSTREAM-ID="CC1"
#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI="skd://key"
#EXT-X-SESSION-DATA:DATA-ID="com.example.title",VALUE="Title"
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=90000,BANDWIDTH=100000,RESOLUTION=640x360,FRAME-RATE=29.970,CODECS="avc1.4d401f",AUDIO="aud",CLOSED-CAPTIONS=NONE
low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=500000, RESOLUTION=1280x720, CODECS="avc1.4d401f,mp4a.40.2", AUDIO="aud"
# the best one

high.m3u8?a=1,b="2"
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=50000,RESOLUTION=640x360,CODECS="avc1.4d401f",URI="iframe.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000,HDCP-LEVEL=TYPE-0,VIDEO-RANGE=SDR
plain.m3u8
"#,
	// An entry whose attributes cannot be read is passed over.
	"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",URI=\"unnamed.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",URI=\"\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",DEFAULT=MAYBE\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=en\n",
];

#[test]
fn agrees_on_the_playlists_the_tests_import() {
	let seeds = crate::import::fuzz::playlists();
	assert!(!seeds.is_empty());
	let seeds = seeds.into_iter().map(|seed| String::from_utf8(seed).unwrap());
	let corpus = MEDIA.iter().chain(MASTERS).map(|text| text.to_string());
	for text in corpus.chain(seeds) {
		agree(&text);
		agree(&text.replace('\n', "\r\n"));
	}
}

/// One line of a media playlist, well formed or with a header value neither reader takes.
fn media_line() -> impl Strategy<Value = String> {
	let count = || prop_oneof![0..100u64, Just(u64::MAX)];
	let range = || {
		(count(), proptest::option::of(count())).prop_map(|(length, offset)| match offset {
			Some(offset) => format!("{length}@{offset}"),
			None => length.to_string(),
		})
	};
	let uri = || "[a-z0-9]{1,6}(/[a-z]{1,3})?\\.m4s(\\?[a-z]=[a-z0-9,=\"]{0,5})?";
	prop_oneof![
		6 => uri(),
		3 => (0..20u32, "[a-z ]{0,6}").prop_map(|(duration, title)| format!("#EXTINF:{duration}.5,{title}")),
		2 => range().prop_map(|range| format!("#EXT-X-BYTERANGE:{range}")),
		1 => (uri(), range()).prop_map(|(uri, range)| {
			format!("#EXT-X-MAP:URI=\"{}\",BYTERANGE=\"{range}\"", uri.replace('"', ""))
		}),
		1 => uri().prop_map(|uri| format!("#EXT-X-MAP:X-A=1, URI=\"{}\"", uri.replace('"', ""))),
		1 => count().prop_map(|value| format!("#EXT-X-TARGETDURATION:{value}")),
		1 => count().prop_map(|value| format!("#EXT-X-MEDIA-SEQUENCE:{value}")),
		1 => count().prop_map(|value| format!("#EXT-X-DISCONTINUITY-SEQUENCE:{value}")),
		4 => proptest::sample::select(vec![
			"",
			"  ",
			"#",
			"# comment",
			"#EXT-X-DISCONTINUITY",
			"#EXT-X-GAP",
			"#EXT-X-ENDLIST",
			"#EXT-X-MEDIA-SEQUENCE:x",
			"#EXT-X-TARGETDURATION:99999999999999999999",
			"#EXT-X-KEY:METHOD=AES-128,URI=\"key\"",
			"#EXT-X-PROGRAM-DATE-TIME:2020-01-02T21:55:44.000Z",
			"#EXT-X-PART:DURATION=0.5,URI=\"part.m4s\"",
			"#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part.m4s\"",
			"#EXT-X-SKIP:SKIPPED-SEGMENTS=3",
			"#EXT-X-PLAYLIST-TYPE:EVENT",
		]).prop_map(str::to_string),
	]
}

/// One entry of a master playlist, a variant with its URI.
fn master_entry() -> impl Strategy<Value = String> {
	let group = || proptest::sample::select(vec!["aud", "aac", "subs"]);
	let attributes = proptest::sample::subsequence(
		vec![
			"RESOLUTION=1280x720",
			"RESOLUTION=1280",
			"CODECS=\"avc1.4d401f,mp4a.40.2\"",
			"CODECS=\"\"",
			"AVERAGE-BANDWIDTH=5",
			"AUDIO=\"aud\"",
			"FRAME-RATE=30",
			"X-OTHER=\"a,b=c\"",
			"BANDWIDTH=7",
		],
		0..5,
	);
	let variant = (0..1_000_000u64, attributes, "[a-z]{1,5}", any::<bool>()).prop_filter_map(
		"a variant both read",
		|(bandwidth, attributes, uri, comment)| {
			// What `m3u8-rs` does with the URI of a variant it cannot read is in `differences`.
			let unreadable = ["RESOLUTION=1280", "CODECS=\"\""];
			if attributes.iter().any(|attribute| unreadable.contains(attribute)) {
				return None;
			}
			let mut line = format!("#EXT-X-STREAM-INF:BANDWIDTH={bandwidth}");
			for attribute in attributes {
				line.push(',');
				line.push_str(attribute);
			}
			let comment = if comment { "# comment\n\n" } else { "" };
			Some(format!("{line}\n{comment}{uri}.m3u8"))
		},
	);
	let attributes = proptest::sample::subsequence(
		vec![
			"NAME=\"en\"",
			"NAME=\"\"",
			"LANGUAGE=\"en\"",
			"LANGUAGE=\"\"",
			"LANGUAGE=en",
			"DEFAULT=YES",
			"DEFAULT=NO",
			"DEFAULT=\"YES\"",
			"URI=\"a.m3u8\"",
			"URI=\"\"",
			"AUTOSELECT=YES",
		],
		0..8,
	);
	let kind = proptest::sample::select(vec!["AUDIO", "AUDIO", "AUDIO", "SUBTITLES", "VIDEO"]);
	let media = (kind, group(), attributes.prop_shuffle()).prop_map(|(kind, group, attributes)| {
		let attributes: String = attributes.iter().map(|attribute| format!(",{attribute}")).collect();
		format!("#EXT-X-MEDIA:TYPE={kind},GROUP-ID=\"{group}\"{attributes}")
	});
	let other = proptest::sample::select(vec![
		"",
		"# comment",
		"#EXT-X-INDEPENDENT-SEGMENTS",
		"#EXT-X-VERSION:6",
		"#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=1,URI=\"iframe.m3u8\"",
	]);
	prop_oneof![3 => variant, 3 => media, 1 => other.prop_map(str::to_string)]
}

proptest! {
	#[test]
	fn agrees_on_generated_media(
		lines in proptest::collection::vec(media_line(), 0..40),
		ending in proptest::sample::select(vec!["\n", "\r\n"]),
	) {
		let text: String = ["#EXTM3U".to_string()].iter().chain(&lines).flat_map(|line| [line, ending]).collect();
		prop_assert_eq!(read(&text).unwrap(), oracle(&text));
	}

	#[test]
	fn agrees_on_generated_masters(
		entries in proptest::collection::vec(master_entry(), 0..12),
		ending in proptest::sample::select(vec!["\n", "\r\n"]),
	) {
		let text: String = ["#EXTM3U".to_string()].iter().chain(&entries).flat_map(|entry| [entry, "\n"]).collect();
		agree(&text.replace('\n', ending));
	}

	/// Any bytes read or are refused, and what is read agrees with itself.
	#[test]
	fn reads_any_text(bytes in "(#EXTM3U)?[\r\n\t #EXT:=,\"@0-9a-zé-]{0,80}") {
		let _ = read(&bytes);
		if let Ok(Some(master)) = Master::parse(bytes.as_bytes()) {
			master.variants().count();
			master.audio("aud").count();
		}
	}
}

fn uris(seen: &Seen) -> Vec<&str> {
	seen.segments.iter().map(|segment| segment.0.as_str()).collect()
}

/// Every way this reader is meant to differ from `m3u8-rs`, each shown on both.
mod differences {
	use super::*;

	/// What follows a tag's value on its line is not a segment.
	#[test]
	fn a_tag_ends_with_its_line() {
		for (text, phantom) in [
			("#EXTM3U\n#EXTINF:6,Artist, Title\n0.m4s\n", "Title"),
			("#EXTM3U\n#EXT-X-TARGETDURATION:6.5\n0.m4s\n", ".5"),
			("#EXTM3U url-tvg=\"x\"\n0.m4s\n", "url-tvg=\"x\""),
			("#EXTM3U\n#EXT-X-DISCONTINUITY-LIKE\n0.m4s\n", "-LIKE"),
		] {
			assert_eq!(uris(&oracle(text)), [phantom, "0.m4s"], "{text}");
			assert_eq!(uris(&read(text).unwrap()), ["0.m4s"], "{text}");
		}
		// The whole seconds are what both read of it.
		assert_eq!(read("#EXTM3U\n#EXT-X-TARGETDURATION:6.5\n").unwrap().target_duration, 6);
	}

	/// Nor is an unterminated last line that starts with `#`.
	#[test]
	fn a_last_tag_needs_no_line_ending() {
		let text = "#EXTM3U\n0.m4s\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"1.m4s\"";
		assert_eq!(oracle(text).segments.len(), 2);
		assert_eq!(uris(&read(text).unwrap()), ["0.m4s"]);
	}

	/// An attribute without a value does not run on into the next lines.
	#[test]
	fn an_attribute_list_ends_with_its_line() {
		let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",FLAG\n0.m4s?a=b\n1.m4s\n";
		assert_eq!(uris(&oracle(text)), ["1.m4s"]);
		assert_eq!(uris(&read(text).unwrap()), ["0.m4s?a=b", "1.m4s"]);
	}

	/// Blanks around a comma, or a name without a value, do not hide the attributes after them.
	#[test]
	fn an_attribute_is_never_hidden() {
		let map = |list: &str| {
			let text = format!("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"{list}\n0.m4s\n");
			read(&text).map(|seen| seen.segments[0].4.clone().unwrap().1)
		};
		let range = ByteRange {
			length: 100,
			offset: Some(0),
		};
		for list in [" ,", " , ", ",,", ",FLAG,", "junk,", " ", ""] {
			let list = format!("{list}BYTERANGE=\"100@0\"");
			assert_eq!(map(&list).unwrap(), Some(range), "{list}");
		}
		for list in [
			",X-A=\"open,BYTERANGE=\"100@0\"",
			",BYTERANGE=\"100@0",
			" junk BYTERANGE=\"100@0\"",
			",BYTERANGE =\"100@0\"",
		] {
			assert!(matches!(map(list), Err(Error::ParsePlaylist(_))), "{list}");
		}

		let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\" ,URI=\"a.m3u8\"\n\
			#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"avc1.4d401f\" ,AUDIO=\"aud\"\nv.m3u8\n";
		let expected = oracle_master(text);
		assert_eq!(
			(&expected.alternatives[0].uri, &expected.variants[0].audio),
			(&None, &None)
		);
		let master = Master::parse(text.as_bytes()).unwrap().unwrap();
		assert_eq!(master.audio("aud").next().unwrap().uri, Some("a.m3u8"));
		assert_eq!(master.variants().next().unwrap().audio, Some("aud"));
	}

	/// Trailing blanks are not part of a tag's name.
	#[test]
	fn a_gap_may_have_trailing_blanks() {
		let text = "#EXTM3U\n#EXT-X-GAP \n0.m4s\n";
		assert!(!oracle(text).segments[0].3);
		assert!(read(text).unwrap().segments[0].3);
	}

	/// A map or byte range that cannot be read fails the playlist, where `m3u8-rs` dropped the tag
	/// and left the segments after it to import other bytes.
	#[test]
	fn an_unreadable_map_or_range_is_refused() {
		for tag in [
			"#EXT-X-MAP:URI=init.mp4",
			"#EXT-X-MAP:URI=\"\"",
			"#EXT-X-MAP:BYTERANGE=\"1@0\"",
			"#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"x\"",
			"#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=1",
			"#EXT-X-BYTERANGE:x",
			"#EXT-X-BYTERANGE:99999999999999999999",
		] {
			let text = format!("#EXTM3U\n{tag}\n0.m4s\n");
			assert_eq!(uris(&oracle(&text)), ["0.m4s"], "{text}");
			// Refused whole, before any of its segments import, wherever the tag is.
			for text in [text, format!("#EXTM3U\n0.m4s\n{tag}\n")] {
				let refused = Media::parse(text.as_bytes());
				assert!(matches!(refused, Err(Error::ParsePlaylist(_))), "{text}");
			}
		}
		// It made a segment of the rest of this one.
		assert_eq!(
			uris(&oracle("#EXTM3U\n#EXT-X-BYTERANGE:10 @5\n0.m4s\n")),
			["@5", "0.m4s"]
		);
		assert!(read("#EXTM3U\n#EXT-X-BYTERANGE:10 @5\n0.m4s\n").is_err());
	}

	/// Text that is not UTF-8 is refused, where `m3u8-rs` ended the media playlist there.
	#[test]
	fn text_must_be_utf8() {
		let text = b"#EXTM3U\n0.m4s\n\xff.m4s\n2.m4s\n";
		assert_eq!(m3u8_rs::parse_media_playlist_res(text).unwrap().segments.len(), 1);
		assert!(matches!(Media::parse(text), Err(Error::ParsePlaylist(_))));
		assert!(matches!(Master::parse(text), Err(Error::ParsePlaylist(_))));
	}

	/// A bare carriage return ends a line, where `m3u8-rs` ended the playlist there.
	#[test]
	fn a_carriage_return_ends_a_line() {
		let text = "#EXTM3U\r0.m4s\r1.m4s\r";
		assert!(oracle(text).segments.is_empty());
		assert_eq!(uris(&read(text).unwrap()), ["0.m4s", "1.m4s"]);
	}

	fn variants(text: &str) -> Vec<&str> {
		let master = Master::parse(text.as_bytes()).unwrap().unwrap();
		master.variants().map(|variant| variant.uri).collect()
	}

	fn oracle_variants(text: &str) -> Vec<String> {
		oracle_master(text)
			.variants
			.into_iter()
			.map(|variant| variant.uri)
			.collect()
	}

	/// A URI belongs to the `EXT-X-STREAM-INF` before it, where `m3u8-rs` gave any other URI to
	/// the last variant it read.
	#[test]
	fn a_variant_keeps_its_own_uri() {
		for extra in ["#EXT-X-STREAM-INF:CODECS=\"avc1.4d401f\"\nb.m3u8\n", "b.m3u8\n"] {
			let text = format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n{extra}");
			assert_eq!(oracle_variants(&text), ["b.m3u8"], "{text}");
			assert_eq!(variants(&text), ["a.m3u8"], "{text}");
		}
		// Nor does an attribute stand in for the URI line.
		let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,URI=\"a.m3u8\"\n";
		assert_eq!(oracle_variants(text), ["a.m3u8"]);
		assert!(variants(text).is_empty());
	}

	/// An attribute the importer does not use cannot drop an entry.
	#[test]
	fn an_unused_attribute_is_not_checked() {
		let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,FRAME-RATE=\"30\"\na.m3u8\n";
		assert!(oracle_variants(text).is_empty());
		assert_eq!(variants(text), ["a.m3u8"]);

		let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",FORCED=NO\n";
		assert!(oracle_master(text).alternatives.is_empty());
		let master = Master::parse(text.as_bytes()).unwrap().unwrap();
		assert_eq!(master.audio("aud").count(), 1);
	}
}

/// Reading a playlist allocates nothing, whether its text is segments, tags, or attributes.
#[test]
fn reading_holds_only_the_text() {
	let shapes: [(&str, String); 3] = [
		("segments", "#EXTINF:1,\n0.m4s\n".to_string()),
		("tags", "#EXT-X-DISCONTINUITY\n#EXT-X-CUE-IN\n".to_string()),
		(
			"attributes",
			format!("#EXT-X-MAP:URI=\"a\"{}\n0.m4s\n", ",A=1".repeat(100)),
		),
	];
	for (shape, entry) in shapes {
		for count in [10, 1_000, 10_000] {
			let text = format!("#EXTM3U\n{}", entry.repeat(count));
			let (_, usage) = measure(|| {
				let media = Media::parse(text.as_bytes()).unwrap();
				assert!(media.segments().all(|segment| segment.is_ok()));
			});
			assert_eq!(usage.allocated, 0, "{count} {shape}");
		}
	}
}
