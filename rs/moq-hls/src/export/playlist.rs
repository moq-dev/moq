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

use super::limit;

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
	/// Whether it is a finished recording no later render changes (`EXT-X-PLAYLIST-TYPE:VOD`).
	pub vod: bool,
	/// The publisher run every segment URL carries (`seg/{generation}.{tag}.{segment}.m4s`).
	pub generation: Option<Arc<str>>,
	/// Fixed LL-HLS part target for this rendition URI.
	pub part_target: Option<Duration>,
	/// Largest part target in the multivariant playlist, for a common hold-back.
	pub hold_back: Option<Duration>,
	/// Parts of the proven-open segment, followed by a preload hint for its next part.
	pub open: Option<OpenSegment>,
	/// Answer a live low-latency playlist with a delta update, skipping what its player already has.
	pub skip: bool,
}

/// What a media playlist served over HTTP adds to a plain render.
#[derive(Clone, Copy)]
pub(crate) struct LowLatency {
	/// Largest part target in the multivariant playlist, for a common hold-back.
	pub hold_back: Duration,
	/// Whether the player asked for a delta update (`_HLS_skip`).
	pub skip: bool,
}

/// The span before the end of the last whole segment that a delta update never skips
/// (`CAN-SKIP-UNTIL`): six target durations, RFC 8216bis's minimum.
///
/// Safari refuses to play a playlist that advertises less.
fn skip_boundary(target_duration: u64) -> Duration {
	Duration::from_secs(target_duration.saturating_mul(6))
}

/// How many of the listed segments start within `boundary` of the end, given their durations
/// newest first.
pub(crate) fn recent(boundary: Duration, durations: impl Iterator<Item = Duration>) -> usize {
	let mut span = Duration::ZERO;
	durations
		.take_while(|duration| {
			span = span.saturating_add(*duration);
			span <= boundary
		})
		.count()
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
	/// Its parts, listed while it is recent.
	pub parts: Vec<Part>,
}

/// One LL-HLS part of a segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Part {
	/// The window it spans, whatever its frames do.
	pub duration: Duration,
	/// Whether the fragment starts at a random-access point.
	pub independent: bool,
	/// The tag it was first listed under, when its segment was then cut short under another (see
	/// [`segments::cut`](super::segments::cut)): its URL still serves it.
	pub tag: Option<Arc<str>>,
}

/// The open segment's closed parts.
pub(crate) struct OpenSegment {
	pub segment: u64,
	pub tag: String,
	/// The init hash used by this open segment, or the current rendition's init.
	pub map: Option<String>,
	/// Whether a discontinuity starts this open segment.
	pub discontinuity: bool,
	pub parts: Vec<Part>,
}

/// Refuse a playlist that has grown past its limit.
fn check_len(out: &str) -> crate::Result<()> {
	match out.len() > limit::MEDIA {
		true => Err(crate::Error::RangeTooLong),
		false => Ok(()),
	}
}

/// Write a segment's `parts`, each at the `uri` its tag and position name.
fn write_parts(out: &mut String, tag: &str, uri: impl Fn(&str, usize) -> String, parts: &[Part]) -> crate::Result<()> {
	for (index, part) in parts.iter().enumerate() {
		check_len(out)?;
		let uri = uri(part.tag.as_deref().unwrap_or(tag), index);
		let independent = if part.independent { ",INDEPENDENT=YES" } else { "" };
		let _ = writeln!(
			out,
			"#EXT-X-PART:DURATION={:.5},URI=\"{uri}\"{independent}",
			part.duration.as_secs_f64(),
		);
	}
	Ok(())
}

/// Render a media playlist for one rendition from a [`Snapshot`], mapping `init.{init}.mp4`
/// except where a segment names another [`map`](Segment::map).
///
/// `query` is an optional query string (without the leading `?`, e.g. `jwt=<token>`)
/// appended to every child URL (the init map and each segment), so a stock player that
/// does not replay request headers still carries a credential on its follow-up requests.
///
/// Fails with [`RangeTooLong`](crate::Error::RangeTooLong) once that makes it over [`limit::MEDIA`].
pub(crate) fn render_media(snapshot: &Snapshot, init: &str, query: Option<&str>) -> crate::Result<String> {
	let segments = &snapshot.segments;
	// The same URL appears in a quoted map attribute and on its own segment line.
	let suffix = query
		.map(|q| format!("?{}", super::master::quoted_string(q)))
		.unwrap_or_default();
	let generation = snapshot
		.generation
		.as_deref()
		.map(|g| format!("{g}."))
		.unwrap_or_default();

	// EXT-X-GAP needs a newer protocol version; only require it when actually used.
	let version = if snapshot.part_target.is_some() {
		10
	} else if segments.iter().any(|s| s.gap) {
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
	if snapshot.vod {
		let _ = writeln!(out, "#EXT-X-PLAYLIST-TYPE:VOD");
	}
	if let Some(target) = snapshot.part_target {
		let target = (target.as_secs_f64() * 100_000.0).ceil() / 100_000.0;
		let _ = writeln!(out, "#EXT-X-PART-INF:PART-TARGET={target:.5}");
		let hold_back = ((snapshot.hold_back.unwrap_or(Duration::ZERO).as_secs_f64() * 3.0).max(target * 3.0)
			* 100_000.0)
			.ceil() / 100_000.0;
		let control = if snapshot.finished {
			String::new()
		} else {
			let boundary = skip_boundary(snapshot.target_duration).as_secs();
			format!("CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL={boundary},")
		};
		let _ = writeln!(out, "#EXT-X-SERVER-CONTROL:{control}PART-HOLD-BACK={hold_back:.5}");
	}
	if snapshot.discontinuity_sequence > 0 {
		let _ = writeln!(out, "#EXT-X-DISCONTINUITY-SEQUENCE:{}", snapshot.discontinuity_sequence);
	}
	// Only segments too old to list parts, so every part tag stays.
	let skipped = if snapshot.skip && !snapshot.finished && snapshot.part_target.is_some() {
		let boundary = skip_boundary(snapshot.target_duration);
		let recent = recent(boundary, segments.iter().rev().map(|s| s.duration));
		// Even one overrunning the boundary by itself: no player holds the newest segment yet.
		segments.len().saturating_sub(recent.max(1))
	} else {
		0
	};
	fn map<'a>(segment: &'a Segment, init: &'a str) -> &'a str {
		segment.map.as_deref().unwrap_or(init)
	}
	let mut current = segments.first().map_or_else(
		|| {
			snapshot
				.open
				.as_ref()
				.map_or(init, |open| open.map.as_deref().unwrap_or(init))
		},
		|segment| map(segment, init),
	);
	if skipped > 0 {
		let _ = writeln!(out, "#EXT-X-SKIP:SKIPPED-SEGMENTS={skipped}");
		// The first segment left restates its map and wall clock, whose tags may be skipped.
		current = "";
	} else if !current.is_empty() {
		// A recording that lists only gaps has no init to map.
		let _ = writeln!(out, "#EXT-X-MAP:URI=\"init.{current}.mp4{suffix}\"");
	}

	// The wall clock a player derives for the next segment from the last one stated.
	let mut derived: Option<Wall> = None;
	for segment in &segments[skipped..] {
		check_len(&out)?;
		if segment.discontinuity {
			let _ = writeln!(out, "#EXT-X-DISCONTINUITY");
		}
		// A new init follows the discontinuity its reconfigure starts (RFC 8216 4.3.2.5).
		if map(segment, init) != current {
			current = map(segment, init);
			let _ = writeln!(out, "#EXT-X-MAP:URI=\"init.{current}.mp4{suffix}\"");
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
			// A publisher's clock may sit at the end of `Wall`'s range; the next segment then
			// restates its own.
			derived = pdt.checked_add(segment.duration);
		}
		if segment.gap {
			let _ = writeln!(out, "#EXT-X-GAP");
		}
		if snapshot.part_target.is_some() {
			let uri =
				|tag: &str, index: usize| format!("part/{generation}{tag}.{}.{}.m4s{suffix}", segment.segment, index);
			write_parts(&mut out, &segment.tag, uri, &segment.parts)?;
		}
		let _ = writeln!(out, "#EXTINF:{:.5},", segment.duration.as_secs_f64());
		let _ = writeln!(out, "seg/{generation}{}.{}.m4s{suffix}", segment.tag, segment.segment);
	}
	if !snapshot.finished
		&& let Some(open) = &snapshot.open
	{
		let open_map = open.map.as_deref().unwrap_or(init);
		if open.discontinuity {
			let _ = writeln!(out, "#EXT-X-DISCONTINUITY");
		}
		if open_map != current {
			current = open_map;
			let _ = writeln!(out, "#EXT-X-MAP:URI=\"init.{current}.mp4{suffix}\"");
		}
		let uri = |tag: &str, index: usize| format!("part/{generation}{tag}.{}.{}.m4s{suffix}", open.segment, index);
		write_parts(&mut out, &open.tag, uri, &open.parts)?;
		let uri = uri(&open.tag, open.parts.len());
		let _ = writeln!(out, "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"{uri}\"");
	}

	if snapshot.finished {
		let _ = writeln!(out, "#EXT-X-ENDLIST");
	}

	check_len(&out)?;
	Ok(out)
}

/// Render a standalone WebVTT media playlist. Text segments carry their cues directly and have
/// no CMAF init map or low-latency parts.
pub(crate) fn render_text_media(snapshot: &Snapshot, query: Option<&str>) -> crate::Result<String> {
	let suffix = query
		.map(|q| format!("?{}", super::master::quoted_string(q)))
		.unwrap_or_default();
	let generation = snapshot
		.generation
		.as_deref()
		.map(|g| format!("{g}."))
		.unwrap_or_default();
	let version = if snapshot.segments.iter().any(|segment| segment.gap) {
		8
	} else {
		3
	};
	let mut out = String::new();
	let _ = writeln!(out, "#EXTM3U");
	let _ = writeln!(out, "#EXT-X-VERSION:{version}");
	let _ = writeln!(out, "#EXT-X-TARGETDURATION:{}", snapshot.target_duration);
	let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{}", snapshot.media_sequence);
	if snapshot.vod {
		let _ = writeln!(out, "#EXT-X-PLAYLIST-TYPE:VOD");
	}
	if snapshot.discontinuity_sequence > 0 {
		let _ = writeln!(out, "#EXT-X-DISCONTINUITY-SEQUENCE:{}", snapshot.discontinuity_sequence);
	}
	for segment in &snapshot.segments {
		check_len(&out)?;
		if segment.discontinuity {
			let _ = writeln!(out, "#EXT-X-DISCONTINUITY");
		}
		if let Some(pdt) = segment.program_date_time {
			let _ = writeln!(
				out,
				"#EXT-X-PROGRAM-DATE-TIME:{}",
				humantime::format_rfc3339_millis(pdt.into())
			);
		}
		if segment.gap {
			let _ = writeln!(out, "#EXT-X-GAP");
		}
		let _ = writeln!(out, "#EXTINF:{:.5},", segment.duration.as_secs_f64());
		let _ = writeln!(out, "seg/{generation}{}.{}.vtt{suffix}", segment.tag, segment.segment);
	}
	if snapshot.finished {
		let _ = writeln!(out, "#EXT-X-ENDLIST");
	}
	check_len(&out)?;
	Ok(out)
}

#[cfg(test)]
mod test;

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
					parts: Vec::new(),
				},
				Segment {
					segment: 11,
					tag: "ab12cd34".into(),
					map: None,
					duration: Duration::from_millis(1960),
					gap: false,
					discontinuity: false,
					program_date_time: Some(Wall::UNIX_EPOCH + Duration::from_millis(1_751_846_402_123)),
					parts: Vec::new(),
				},
			],
			finished: false,
			vod: false,
			generation: None,
			part_target: None,
			hold_back: None,
			open: None,
			skip: false,
		};

		let out = render_media(&snapshot, "0123abcd", None).unwrap();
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
		let signed = render_media(&snapshot, "0123abcd", Some("jwt=abc.def")).unwrap();
		assert!(signed.contains("#EXT-X-MAP:URI=\"init.0123abcd.mp4?jwt=abc.def\"\n"));
		assert!(signed.contains("\nseg/ab12cd34.10.m4s?jwt=abc.def\n"));
		assert!(signed.contains("\nseg/ab12cd34.11.m4s?jwt=abc.def\n"));
	}

	#[test]
	fn renders_quoted_byte_range_parts() {
		let snapshot = Snapshot {
			target_duration: 2,
			media_sequence: 4,
			discontinuity_sequence: 0,
			segments: vec![Segment {
				segment: 4,
				tag: "r7-abcd".into(),
				map: None,
				duration: Duration::from_secs(2),
				gap: false,
				discontinuity: false,
				program_date_time: None,
				parts: vec![
					Part {
						duration: Duration::from_millis(500),
						independent: true,
						tag: None,
					},
					Part {
						duration: Duration::from_millis(500),
						independent: false,
						tag: None,
					},
				],
			}],
			finished: false,
			vod: false,
			generation: None,
			part_target: Some(Duration::from_millis(500)),
			hold_back: None,
			open: None,
			skip: false,
		};
		let out = render_media(&snapshot, "init", Some("jwt=abc")).unwrap();
		assert!(out.contains("#EXT-X-PART-INF:PART-TARGET=0.50000\n"));
		assert!(out.contains("CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12,PART-HOLD-BACK=1.50000"));
		assert!(out.contains("URI=\"part/r7-abcd.4.0.m4s?jwt=abc\",INDEPENDENT=YES"));
		assert!(out.contains("URI=\"part/r7-abcd.4.1.m4s?jwt=abc\""));
		assert!(out.contains("seg/r7-abcd.4.m4s?jwt=abc"));
	}

	#[test]
	fn renders_open_parts_and_preload_hint() {
		let snapshot = Snapshot {
			target_duration: 2,
			media_sequence: 8,
			discontinuity_sequence: 0,
			segments: vec![Segment {
				segment: 8,
				tag: "abcd".into(),
				map: None,
				duration: Duration::from_secs(2),
				gap: false,
				discontinuity: false,
				program_date_time: None,
				parts: Vec::new(),
			}],
			finished: false,
			vod: false,
			generation: None,
			part_target: Some(Duration::from_millis(500)),
			hold_back: None,
			open: Some(OpenSegment {
				segment: 9,
				tag: "abcd".into(),
				map: None,
				discontinuity: false,
				parts: vec![Part {
					duration: Duration::from_millis(500),
					independent: true,
					tag: None,
				}],
			}),
			skip: false,
		};
		let out = render_media(&snapshot, "init", Some("jwt=x")).unwrap();
		assert!(out.contains("#EXT-X-PART:DURATION=0.50000,URI=\"part/abcd.9.0.m4s?jwt=x\",INDEPENDENT=YES"));
		assert!(out.contains("#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part/abcd.9.1.m4s?jwt=x\""));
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
			parts: Vec::new(),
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
			vod: false,
			generation: None,
			part_target: None,
			hold_back: None,
			open: None,
			skip: false,
		};

		let out = render_media(&snapshot, "0123abcd", None).unwrap();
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
			parts: Vec::new(),
		};
		let snapshot = Snapshot {
			target_duration: 4,
			media_sequence: 0,
			discontinuity_sequence: 0,
			segments: vec![segment(0, at(0)), segment(1, at(2_050)), segment(2, at(4_000))],
			finished: false,
			vod: false,
			generation: None,
			part_target: None,
			hold_back: None,
			open: None,
			skip: false,
		};

		let out = render_media(&snapshot, "0123abcd", None).unwrap();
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
				parts: Vec::new(),
			}],
			finished: false,
			vod: false,
			generation: Some("run-7".into()),
			part_target: None,
			hold_back: None,
			open: None,
			skip: false,
		};

		let out = render_media(&snapshot, "0123abcd", Some("jwt=x")).unwrap();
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
				parts: Vec::new(),
			}],
			finished: true,
			vod: false,
			generation: None,
			part_target: None,
			hold_back: None,
			open: None,
			skip: false,
		};

		let out = render_media(&snapshot, "0123abcd", None).unwrap();
		assert!(out.contains("#EXT-X-ENDLIST\n"));
		assert!(!out.contains("PROGRAM-DATE-TIME"));
	}

	#[test]
	fn finished_low_latency_playlist_keeps_part_hold_back() {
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
				parts: vec![Part {
					duration: Duration::from_millis(500),
					independent: true,
					tag: None,
				}],
			}],
			finished: true,
			vod: false,
			generation: None,
			part_target: Some(Duration::from_millis(500)),
			hold_back: Some(Duration::from_millis(500)),
			open: None,
			skip: false,
		};

		let out = render_media(&snapshot, "init", None).unwrap();
		assert!(out.contains("#EXT-X-PART-INF:PART-TARGET=0.50000\n"));
		assert!(out.contains("#EXT-X-SERVER-CONTROL:PART-HOLD-BACK=1.50000\n"));
		assert!(out.contains("#EXT-X-ENDLIST\n"));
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
			parts: Vec::new(),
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
			vod: false,
			generation: None,
			part_target: None,
			hold_back: None,
			open: None,
			skip: false,
		};

		let out = render_media(&snapshot, "11111111", None).unwrap();
		assert!(
			out.contains(
				"#EXT-X-MAP:URI=\"init.00000000.mp4\"\n#EXTINF:2.00000,\nseg/ab12cd34.3.m4s\n#EXTINF:2.00000,\nseg/ab12cd34.4.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init.11111111.mp4\"\n#EXTINF:2.00000,\nseg/ab12cd34.5.m4s\n"
			),
			"{out}"
		);
		assert_eq!(out.matches("EXT-X-MAP").count(), 2, "{out}");
	}
}
