//! Hand-written HLS media playlist generation.
//!
//! Each HLS record defines one complete segment with its own duration.
//! URLs carry the record track's tag and record number, and that number is the segment's
//! `EXT-X-MEDIA-SEQUENCE`, so every edge derives it alone. URIs are relative to the media playlist
//! (`/<broadcast>/<kind>/<rendition>/media.m3u8`), so they resolve against the rendition
//! directory.

use kio::clock::Wall;
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;

/// fMP4 segments via `EXT-X-MAP` require protocol version 6.
const VERSION: u32 = 6;

/// `EXT-X-GAP` requires protocol version 8.
const VERSION_GAP: u32 = 8;

/// Everything a media playlist render needs; built by the crate-internal
/// `Rendition::playlist`.
pub(crate) struct Snapshot {
	/// `EXT-X-TARGETDURATION`, in whole seconds.
	pub target_duration: u64,
	/// `EXT-X-MEDIA-SEQUENCE` of the first listed segment.
	pub media_sequence: u64,
	/// `EXT-X-DISCONTINUITY-SEQUENCE` of the first listed segment.
	pub discontinuity_sequence: u64,
	/// Listed segments, oldest first.
	pub segments: Vec<Segment>,
	/// Whether the broadcast ended (`EXT-X-ENDLIST`).
	pub finished: bool,
	/// The publisher run every segment URL carries (`seg/{generation}.{tag}.{segment}.m4s`).
	pub generation: Option<Arc<str>>,
}

/// What a media playlist's segments are.
#[derive(Clone, Copy)]
pub(crate) enum Format<'a> {
	/// CMAF fragments (`.m4s`) decoding under the init `init.{init}.mp4`, except where a segment
	/// names another [`map`](Segment::map).
	Cmaf {
		/// The hash naming the rendition's own init.
		init: &'a str,
	},
	/// Standalone WebVTT files (`.vtt`), which map no init.
	WebVtt,
}

/// One listed segment.
pub(crate) struct Segment {
	/// The source segment number; the URI is `seg/{tag}.{segment}.m4s`.
	pub segment: u64,
	/// The [`tag`](super::segments::tag) of the record track numbering the segment.
	pub tag: String,
	/// The hash of the init segment it decodes under, when that is a predecessor's rather than
	/// the rendition's own: a reconfigure keeps its predecessor's segments listed (RFC 8216
	/// 6.2.2), each under the `EXT-X-MAP` it was muxed for.
	pub map: Option<String>,
	/// `EXTINF` duration.
	pub duration: Duration,
	/// The rendition has no content for this span (`EXT-X-GAP`): the segment keeps its slot in
	/// the rendition's numbering, but a player should not request it.
	pub gap: bool,
	/// Content time jumped before this segment (`EXT-X-DISCONTINUITY`).
	pub discontinuity: bool,
	/// Wall-clock start (`EXT-X-PROGRAM-DATE-TIME`), when the catalog advertises its root
	/// broadcast clock. Rendered on the first segment and wherever the running sum of `EXTINF`s
	/// from the one before no longer gives it, as after a discontinuity or where a segment's media
	/// starts off its grid line by another amount than the segment before's.
	pub program_date_time: Option<Wall>,
}

/// Render a media playlist for one rendition from a [`Snapshot`] of segments in `format`.
///
/// `query` is an optional query string (without the leading `?`, e.g. `jwt=<token>`)
/// appended to every child URL (the init map and each segment), so a stock player that
/// does not replay request headers still carries a credential on its follow-up requests.
pub(crate) fn render_media(snapshot: &Snapshot, format: Format<'_>, query: Option<&str>) -> String {
	let suffix = query.map(|q| format!("?{q}")).unwrap_or_default();
	let generation = snapshot
		.generation
		.as_deref()
		.map(|g| format!("{g}."))
		.unwrap_or_default();

	// EXT-X-GAP needs a newer protocol version; only require it when actually used.
	let version = if snapshot.segments.iter().any(|s| s.gap) {
		VERSION_GAP
	} else {
		VERSION
	};

	let mut out = String::new();
	let _ = writeln!(out, "#EXTM3U");
	let _ = writeln!(out, "#EXT-X-VERSION:{version}");
	// Every segment opens on a group, and every group on a keyframe, also for a player that
	// loads this playlist without the multivariant one.
	let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");
	let _ = writeln!(out, "#EXT-X-TARGETDURATION:{}", snapshot.target_duration);
	let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{}", snapshot.media_sequence);
	if snapshot.discontinuity_sequence > 0 {
		let _ = writeln!(out, "#EXT-X-DISCONTINUITY-SEQUENCE:{}", snapshot.discontinuity_sequence);
	}
	fn map<'a>(segment: &'a Segment, init: &'a str) -> &'a str {
		segment.map.as_deref().unwrap_or(init)
	}
	let (init, extension) = match format {
		Format::Cmaf { init } => (Some(init), "m4s"),
		Format::WebVtt => (None, "vtt"),
	};
	let mut current = init.map(|init| snapshot.segments.first().map_or(init, |segment| map(segment, init)));
	if let Some(current) = current {
		let _ = writeln!(out, "#EXT-X-MAP:URI=\"init.{current}.mp4{suffix}\"");
	}

	// The wall clock a player derives for the next segment from the last one stated.
	let mut derived: Option<Wall> = None;
	for segment in &snapshot.segments {
		if segment.discontinuity {
			let _ = writeln!(out, "#EXT-X-DISCONTINUITY");
		}
		// A new init follows the discontinuity its reconfigure starts (RFC 8216 4.3.2.5).
		if let (Some(init), Some(mapped)) = (init, current.as_mut())
			&& map(segment, init) != *mapped
		{
			*mapped = map(segment, init);
			let _ = writeln!(out, "#EXT-X-MAP:URI=\"init.{mapped}.mp4{suffix}\"");
		}
		// Restated wherever it moves, so a segment keeps its wall clock whichever segment the
		// window starts at.
		if let Some(pdt) = segment.program_date_time {
			if segment.discontinuity || derived != Some(pdt) {
				let _ = writeln!(
					out,
					"#EXT-X-PROGRAM-DATE-TIME:{}",
					humantime::format_rfc3339_millis(pdt.into())
				);
			}
			derived = Some(pdt + segment.duration);
		}
		if segment.gap {
			let _ = writeln!(out, "#EXT-X-GAP");
		}
		let _ = writeln!(out, "#EXTINF:{:.5},", segment.duration.as_secs_f64());
		let _ = writeln!(
			out,
			"seg/{generation}{}.{}.{extension}{suffix}",
			segment.tag, segment.segment
		);
	}

	if snapshot.finished {
		let _ = writeln!(out, "#EXT-X-ENDLIST");
	}

	out
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	#[test]
	fn renders_live_playlist() {
		let snapshot = Snapshot {
			target_duration: 2,
			media_sequence: 10,
			discontinuity_sequence: 0,
			segments: vec![
				Segment {
					segment: 10,
					tag: "ab12cd34".into(),
					map: None,
					duration: Duration::from_secs(2),
					gap: false,
					discontinuity: false,
					program_date_time: Some(Wall::UNIX_EPOCH + Duration::from_millis(1_751_846_400_123)),
				},
				Segment {
					segment: 11,
					tag: "ab12cd34".into(),
					map: None,
					duration: Duration::from_millis(1960),
					gap: false,
					discontinuity: false,
					program_date_time: Some(Wall::UNIX_EPOCH + Duration::from_millis(1_751_846_402_123)),
				},
			],
			finished: false,
			generation: None,
		};

		let out = render_media(&snapshot, Format::Cmaf { init: "0123abcd" }, None);
		assert!(out.starts_with("#EXTM3U\n#EXT-X-VERSION:6\n"));
		assert!(out.contains("#EXT-X-TARGETDURATION:2\n"));
		assert!(out.contains("#EXT-X-MEDIA-SEQUENCE:10\n"));
		assert!(out.contains("#EXT-X-MAP:URI=\"init.0123abcd.mp4\"\n"));
		assert!(out.contains("#EXT-X-PROGRAM-DATE-TIME:2025-07-07T00:00:00.123Z\n"));
		assert_eq!(out.matches("PROGRAM-DATE-TIME").count(), 1, "only the first: {out}");
		assert!(out.contains("#EXTINF:2.00000,\nseg/ab12cd34.10.m4s\n"));
		assert!(out.contains("#EXTINF:1.96000,\nseg/ab12cd34.11.m4s\n"));
		assert!(!out.contains("#EXT-X-ENDLIST"));

		// A credential rides every child URL so a header-less player keeps sending it.
		let signed = render_media(&snapshot, Format::Cmaf { init: "0123abcd" }, Some("jwt=abc.def"));
		assert!(signed.contains("#EXT-X-MAP:URI=\"init.0123abcd.mp4?jwt=abc.def\"\n"));
		assert!(signed.contains("\nseg/ab12cd34.10.m4s?jwt=abc.def\n"));
		assert!(signed.contains("\nseg/ab12cd34.11.m4s?jwt=abc.def\n"));
	}

	// Content that stops and resumes later restates its wall clock: the stop's zero duration
	// carries none of the jump.
	#[test]
	fn a_discontinuity_restates_the_program_date_time() {
		let at = |millis| Some(Wall::UNIX_EPOCH + Duration::from_millis(millis));
		let segment = |segment, duration, gap, discontinuity, program_date_time| Segment {
			segment,
			tag: "ab12cd34".into(),
			map: None,
			duration: Duration::from_millis(duration),
			gap,
			discontinuity,
			program_date_time,
		};
		let snapshot = Snapshot {
			target_duration: 2,
			media_sequence: 0,
			discontinuity_sequence: 0,
			segments: vec![
				segment(0, 2_000, false, false, at(0)),
				segment(1, 0, true, false, at(2_000)),
				segment(2, 2_000, false, true, at(10_000)),
				segment(3, 2_000, false, false, at(12_000)),
			],
			finished: false,
			generation: None,
		};

		let out = render_media(&snapshot, Format::Cmaf { init: "0123abcd" }, None);
		assert!(
			out.contains(
				"seg/ab12cd34.1.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:10.000Z\n#EXTINF:2.00000,\nseg/ab12cd34.2.m4s\n"
			),
			"{out}"
		);
		assert_eq!(out.matches("PROGRAM-DATE-TIME").count(), 2, "{out}");
	}

	// A segment whose media starts off its grid line by another amount than the one before it
	// restates its wall clock, so a reload whose window starts there gives it the same one.
	#[test]
	fn a_moved_media_offset_restates_the_program_date_time() {
		let at = |millis| Some(Wall::UNIX_EPOCH + Duration::from_millis(millis));
		let segment = |segment, program_date_time| Segment {
			segment,
			tag: "ab12cd34".into(),
			map: None,
			duration: Duration::from_secs(2),
			gap: false,
			discontinuity: false,
			program_date_time,
		};
		let snapshot = Snapshot {
			target_duration: 4,
			media_sequence: 0,
			discontinuity_sequence: 0,
			segments: vec![segment(0, at(0)), segment(1, at(2_050)), segment(2, at(4_000))],
			finished: false,
			generation: None,
		};

		let out = render_media(&snapshot, Format::Cmaf { init: "0123abcd" }, None);
		let stated: Vec<_> = out
			.lines()
			.filter_map(|line| line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:"))
			.collect();
		assert_eq!(
			stated,
			[
				"1970-01-01T00:00:00.000Z",
				"1970-01-01T00:00:02.050Z",
				"1970-01-01T00:00:04.000Z"
			],
			"{out}"
		);
	}

	#[test]
	fn generation_rides_every_segment_url() {
		let snapshot = Snapshot {
			target_duration: 2,
			media_sequence: 0,
			discontinuity_sequence: 0,
			segments: vec![Segment {
				segment: 0,
				tag: "ab12cd34".into(),
				map: None,
				duration: Duration::from_secs(2),
				gap: false,
				discontinuity: false,
				program_date_time: None,
			}],
			finished: false,
			generation: Some("run-7".into()),
		};

		let out = render_media(&snapshot, Format::Cmaf { init: "0123abcd" }, Some("jwt=x"));
		assert!(out.contains("#EXT-X-MAP:URI=\"init.0123abcd.mp4?jwt=x\"\n"));
		assert!(out.contains("\nseg/run-7.ab12cd34.0.m4s?jwt=x\n"));
	}

	#[test]
	fn finished_playlist_has_endlist() {
		let snapshot = Snapshot {
			target_duration: 4,
			media_sequence: 0,
			discontinuity_sequence: 0,
			segments: vec![Segment {
				segment: 0,
				tag: "ab12cd34".into(),
				map: None,
				duration: Duration::from_secs(4),
				gap: false,
				discontinuity: false,
				program_date_time: None,
			}],
			finished: true,
			generation: None,
		};

		let out = render_media(&snapshot, Format::Cmaf { init: "0123abcd" }, None);
		assert!(out.contains("#EXT-X-ENDLIST\n"));
		assert!(!out.contains("PROGRAM-DATE-TIME"));
	}

	// A reconfigured rendition keeps its predecessor's segments, each under its own init, and
	// maps the new init after the discontinuity that starts it.
	#[test]
	fn a_predecessor_keeps_its_own_map() {
		let segment = |segment, map: Option<&str>, discontinuity| Segment {
			segment,
			tag: "ab12cd34".into(),
			map: map.map(str::to_string),
			duration: Duration::from_secs(2),
			gap: false,
			discontinuity,
			program_date_time: None,
		};
		let snapshot = Snapshot {
			target_duration: 2,
			media_sequence: 3,
			discontinuity_sequence: 0,
			segments: vec![
				segment(3, Some("00000000"), false),
				segment(4, Some("00000000"), false),
				segment(5, None, true),
			],
			finished: false,
			generation: None,
		};

		let out = render_media(&snapshot, Format::Cmaf { init: "11111111" }, None);
		assert!(
			out.contains(
				"#EXT-X-MAP:URI=\"init.00000000.mp4\"\n#EXTINF:2.00000,\nseg/ab12cd34.3.m4s\n#EXTINF:2.00000,\nseg/ab12cd34.4.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init.11111111.mp4\"\n#EXTINF:2.00000,\nseg/ab12cd34.5.m4s\n"
			),
			"{out}"
		);
		assert_eq!(out.matches("EXT-X-MAP").count(), 2, "{out}");
	}
}
