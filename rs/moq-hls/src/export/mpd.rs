//! Hand-written MPEG-DASH manifest (MPD) generation.
//!
//! Rendered purely from HLS records, exactly like the HLS playlists: each record is one complete
//! segment carrying its own `pts` and `duration` in milliseconds, which map 1:1 onto a
//! `SegmentTimeline`'s `S@t`/`S@d`. Segments are addressed by `$Time$`
//! (the record's `pts`) rather than `$Number$`: with explicit `t` on every `S`, a rendition
//! that skips a span (a gap) or a client that joins mid-window never mis-addresses a segment
//! the way positional numbering would.
//!
//! URIs are relative to the manifest (`/<broadcast>/manifest.mpd`), under the publisher identity
//! it lists, by its token (`@<token>/<kind>/<rendition>/...`). The rendition name is
//! percent-encoded as one path segment, using the HLS master's set, and the finished URL
//! is then XML-escaped, so a name containing `/` still resolves under the broadcast. The
//! `Representation` id keeps the raw name, percent-encoding only what XML cannot carry. The
//! resources are shared byte-for-byte with the HLS routes; only the time-addressed segment
//! alias `seg/t<pts>.m4s` is DASH's own.

use kio::clock::Wall;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;

use percent_encoding::utf8_percent_encode;

use super::master::PATH_SEGMENT;
use super::{Kind, limit};

/// One DASH representation: master-level metadata plus its segment timeline.
pub(crate) struct Representation {
	/// Rendition name. URLs carry it as one percent-encoded path segment; the id keeps it raw,
	/// but for what XML cannot carry.
	pub name: String,
	/// Whether this is a video or audio rendition (also the URL path component).
	pub kind: Kind,
	/// `@bandwidth`, in bits per second.
	pub bandwidth: u64,
	/// RFC 6381 codec string for `@codecs`.
	pub codec: String,
	/// Coded width for `@width` (video only).
	pub width: Option<u32>,
	/// Coded height for `@height` (video only).
	pub height: Option<u32>,
	/// Frames per second for `@frameRate` (video only).
	pub framerate: Option<f64>,
	/// Samples per second for `@audioSamplingRate` (audio only).
	pub sample_rate: Option<u32>,
	/// Channel count for `AudioChannelConfiguration` (audio only).
	pub channel_count: Option<u32>,
	/// The records' timescale (units per second), for `SegmentTemplate@timescale`.
	pub timescale: u32,
	/// `(t, d)` per listed segment in `timescale` units, oldest first: the record's `pts` and
	/// `duration` verbatim. Gap segments (no content for this rendition) and zero-duration
	/// segments (unrequestable: they'd sit exactly at the presentation end) are omitted; the
	/// next entry's explicit `t` conveys the hole.
	pub segments: Vec<(u64, u64)>,
	/// Whether this rendition's window has ended (the broadcast finished). Not rendered;
	/// [`Manifest`] callers use it to pick static vs dynamic.
	pub ended: bool,
	/// The init segment's content hash (`init.{init}.mp4`).
	pub init: String,
	/// The [`tag`](super::segments::tag) of the record track numbering the segments.
	pub tag: String,
	/// The publisher run every segment URL carries (`seg/{generation}.{tag}.t$Time$.m4s`).
	pub generation: Option<Arc<str>>,
}

/// Everything a manifest render needs; built by `Broadcaster::manifest`.
pub(crate) struct Manifest {
	/// The publisher identity every representation's URLs are under.
	pub identity: Arc<str>,
	/// The wall-clock time of timeline `pts` 0 (`MPD@availabilityStartTime`). Required while
	/// live (`type="dynamic"`); ignored once [`finished`](Self::finished).
	pub availability_start: Option<Wall>,
	/// When this render happened (`MPD@publishTime`, dynamic only).
	pub publish: Wall,
	/// The playlist window (`MPD@timeShiftBufferDepth`, dynamic only).
	pub window: Duration,
	/// The broadcast ended: render a `static` presentation instead of a `dynamic` one.
	pub finished: bool,
	/// Video representations, in catalog order.
	pub video: Vec<Representation>,
	/// Audio representations, in catalog order.
	pub audio: Vec<Representation>,
}

/// Escape a string for use inside an XML attribute value.
///
/// XML 1.0 has no way to write most control characters, even as a reference, so those are
/// percent-encoded.
fn escape(value: &str) -> String {
	let mut out = String::with_capacity(value.len());
	for c in value.chars() {
		match c {
			'&' => out.push_str("&amp;"),
			'<' => out.push_str("&lt;"),
			'>' => out.push_str("&gt;"),
			'"' => out.push_str("&quot;"),
			'\'' => out.push_str("&apos;"),
			'\t' | '\n' | '\r' => out.push(c),
			// Outside the Char production (XML 1.0 section 2.2).
			'\0'..'\u{20}' | '\u{fffe}' | '\u{ffff}' => {
				out.extend(utf8_percent_encode(c.encode_utf8(&mut [0; 4]), PATH_SEGMENT));
			}
			_ => out.push(c),
		}
	}
	out
}

/// An exact `xs:duration` with at least millisecond precision (`PT2.000S`).
fn xs_duration(duration: Duration) -> String {
	let nanos = format!("{:09}", duration.subsec_nanos());
	let fraction = nanos.trim_end_matches('0');
	format!("PT{}.{:0<3}S", duration.as_secs(), fraction)
}

/// `@frameRate` must be an integer or a fraction; approximate a fractional rate over 1000
/// (29.97 -> `29970/1000`).
fn frame_rate(rate: f64) -> Option<String> {
	if !rate.is_finite() || rate <= 0.0 {
		return None;
	}
	if rate.fract() == 0.0 {
		Some(format!("{}", rate as u64))
	} else {
		Some(format!("{}/1000", (rate * 1000.0).round() as u64))
	}
}

/// `units` of `timescale` as a [`Duration`].
fn duration(units: u64, timescale: u32) -> Duration {
	Duration::from_nanos((u128::from(units) * 1_000_000_000 / u128::from(timescale.max(1))) as u64)
}

/// The largest listed segment duration in whole seconds, for `MPD@maxSegmentDuration` (and the
/// update cadence). Like HLS's target duration, derived from the segments when the publisher
/// declared no bound.
fn max_segment_duration<'a>(representations: impl Iterator<Item = &'a Representation>) -> u64 {
	representations
		.flat_map(|rep| {
			let timescale = rep.timescale.max(1) as u64;
			rep.segments.iter().map(move |(_, d)| d.div_ceil(timescale))
		})
		.max()
		.unwrap_or(0)
		.max(1)
}

fn render_representation(out: &mut String, identity: &str, rep: &Representation, query: Option<&str>) {
	let kind = rep.kind.as_str();
	// The id is the raw name. The URL encodes it first, as one path segment: a slash left
	// raw would name a different broadcast, and XML-escaping before encoding would turn `&`
	// into `&amp;` inside that segment. Only the identity and name are encoded, leaving `$Time$` literal.
	let id = escape(&rep.name);
	let identity = utf8_percent_encode(identity, PATH_SEGMENT);
	let segment = utf8_percent_encode(&rep.name, PATH_SEGMENT);
	let generation = rep
		.generation
		.as_deref()
		.map(|generation| format!("{generation}."))
		.unwrap_or_default();
	let suffix = query.map(|query| format!("?{query}")).unwrap_or_default();
	let initialization = escape(&format!("@{identity}/{kind}/{segment}/init.{}.mp4{suffix}", rep.init));
	let media = escape(&format!(
		"@{identity}/{kind}/{segment}/seg/{generation}{}.t$Time$.m4s{suffix}",
		rep.tag
	));

	let mut attrs = format!(
		"id=\"{kind}/{id}\" bandwidth=\"{}\" codecs=\"{}\"",
		rep.bandwidth,
		escape(&rep.codec)
	);
	if let (Some(width), Some(height)) = (rep.width, rep.height) {
		let _ = write!(attrs, " width=\"{width}\" height=\"{height}\"");
	}
	if let Some(rate) = rep.framerate.and_then(frame_rate) {
		let _ = write!(attrs, " frameRate=\"{rate}\"");
	}
	if let Some(sample_rate) = rep.sample_rate {
		let _ = write!(attrs, " audioSamplingRate=\"{sample_rate}\"");
	}
	let _ = writeln!(out, "      <Representation {attrs}>");

	if let Some(channels) = rep.channel_count {
		let _ = writeln!(
			out,
			"        <AudioChannelConfiguration schemeIdUri=\"urn:mpeg:dash:23003:3:audio_channel_configuration:2011\" value=\"{channels}\"/>"
		);
	}

	let _ = writeln!(
		out,
		"        <SegmentTemplate timescale=\"{}\" initialization=\"{initialization}\" media=\"{media}\">",
		rep.timescale.max(1)
	);
	let _ = writeln!(out, "          <SegmentTimeline>");
	for (t, d) in &rep.segments {
		// Explicit `t` on every S: durations never accumulate into the address, so a gap (an
		// omitted segment) or timescale rounding can't shift what `$Time$` resolves to.
		let _ = writeln!(out, "            <S t=\"{t}\" d=\"{d}\"/>");
	}
	let _ = writeln!(out, "          </SegmentTimeline>");
	let _ = writeln!(out, "        </SegmentTemplate>");
	let _ = writeln!(out, "      </Representation>");
}

fn render_adaptation_sets<'a>(
	out: &mut String,
	identity: &str,
	kind: Kind,
	representations: impl Iterator<Item = &'a Representation>,
	query: Option<&str>,
	mut room: limit::Room,
) {
	// Representations in one AdaptationSet must be seamlessly switchable, so group by codec
	// (mirroring the HLS master's audio groups).
	let mut codecs = BTreeMap::<&str, Vec<&Representation>>::new();
	for rep in representations {
		if rep.segments.is_empty() {
			// Nothing listable (yet, or a gap-only window): a Representation with an empty
			// SegmentTimeline is unplayable, so leave it out of this render.
			continue;
		}
		codecs.entry(&rep.codec).or_default().push(rep);
	}

	let (content, mime) = match kind {
		Kind::Video => ("video", "video/mp4"),
		Kind::Audio => ("audio", "audio/mp4"),
	};
	// Groups open on keyframes. `segmentAlignment` is left out (false): each rendition lists
	// its own records, which line up only where the publisher's keyframes do.
	let open = format!("    <AdaptationSet contentType=\"{content}\" mimeType=\"{mime}\" startWithSAP=\"1\">\n");
	let close = "    </AdaptationSet>\n";
	for representations in codecs.values() {
		let mut set = String::new();
		for rep in representations {
			// A representation repeats both twice, so one that can't fit isn't rendered.
			let least = 2 * (rep.name.len() + query.map_or(0, str::len));
			if !room.holds(least) {
				continue;
			}
			let mut entry = String::new();
			render_representation(&mut entry, identity, rep, query);
			// The first one brings the set around it.
			let around = if set.is_empty() { open.len() + close.len() } else { 0 };
			if room.take(around + entry.len()) {
				set.push_str(&entry);
			}
		}
		if set.is_empty() {
			continue;
		}
		out.extend([&open, &set, close]);
	}
	room.warn("manifest");
}

/// Render the manifest.
///
/// `query` is an optional query string (without the leading `?`, e.g. `jwt=<token>`) appended
/// to every child URL (each representation's init and media templates), so a stock player that
/// does not replay request headers still carries a credential on its follow-up requests. The
/// representations that don't fit in [`limit::MASTER`] are left out with a warning.
pub(crate) fn render_manifest(manifest: &Manifest, query: Option<&str>) -> String {
	let representations = || manifest.video.iter().chain(&manifest.audio);
	let target = max_segment_duration(representations());

	let mut out = String::new();
	let _ = writeln!(out, "<?xml version=\"1.0\" encoding=\"utf-8\"?>");
	let _ = write!(
		out,
		"<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" profiles=\"urn:mpeg:dash:profile:isoff-live:2011\""
	);
	if manifest.finished {
		// Segment times stay absolute content time in both states, so a player that followed the live presentation keeps the
		// same segment-to-time mapping when the manifest turns static; DASH forbids shifting
		// representation timing across MPD updates. The duration therefore spans from pts 0,
		// and a fresh static viewer starts at the earliest listed S@t (players seek to the
		// first timeline entry, not to 0).
		let duration = representations()
			.filter_map(|rep| {
				let (t, d) = rep.segments.last()?;
				Some(duration(t + d, rep.timescale))
			})
			.max()
			.unwrap_or_default();
		let _ = write!(
			out,
			" type=\"static\" mediaPresentationDuration=\"{}\"",
			xs_duration(duration)
		);
	} else {
		let availability = manifest.availability_start.unwrap_or(Wall::UNIX_EPOCH);
		// Reload cadence and live delay follow HLS conventions: players refresh about once
		// per segment and sit a few segments behind the live edge (bounded by the window).
		let update = Duration::from_secs(target);
		let window = manifest.window;
		let delay = Duration::from_secs(3 * target).min(window.max(update));
		let _ = write!(
			out,
			" type=\"dynamic\" availabilityStartTime=\"{}\" publishTime=\"{}\" minimumUpdatePeriod=\"{}\" timeShiftBufferDepth=\"{}\" suggestedPresentationDelay=\"{}\"",
			humantime::format_rfc3339_millis(availability.into()),
			humantime::format_rfc3339_millis(manifest.publish.into()),
			xs_duration(update),
			xs_duration(window),
			xs_duration(delay),
		);
	}
	let _ = writeln!(
		out,
		" minBufferTime=\"{}\" maxSegmentDuration=\"{}\">",
		xs_duration(Duration::from_secs(target)),
		xs_duration(Duration::from_secs(target)),
	);

	// Every segment carries its absolute content time, so one period starting at pts 0 holds them.
	let _ = writeln!(out, "  <Period id=\"0\" start=\"{}\">", xs_duration(Duration::ZERO));
	let end = "  </Period>\n</MPD>\n";
	// Half each, so neither kind leaves out the other.
	let half = (limit::MASTER - out.len() - end.len()) / 2;
	for (kind, representations) in [(Kind::Video, &manifest.video), (Kind::Audio, &manifest.audio)] {
		let room = limit::Room::new(half);
		render_adaptation_sets(&mut out, &manifest.identity, kind, representations.iter(), query, room);
	}
	out.push_str(end);
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn video(segments: Vec<(u64, u64)>, ended: bool) -> Representation {
		Representation {
			name: "video0".into(),
			kind: Kind::Video,
			bandwidth: 2_500_000,
			codec: "avc1.42c01f".into(),
			width: Some(1280),
			height: Some(720),
			framerate: Some(30.0),
			sample_rate: None,
			channel_count: None,
			timescale: 1000,
			segments,
			ended,
			init: "0123abcd".into(),
			tag: "ab12cd34".into(),
			generation: None,
		}
	}

	#[test]
	fn a_manifest_leaves_out_what_does_not_fit() {
		let render = |count: usize, query: &str| {
			let named = |at| Representation {
				name: format!("video{at}"),
				..video(vec![(0, 2_000)], true)
			};
			let manifest = Manifest {
				identity: "run".into(),
				availability_start: None,
				publish: Wall::UNIX_EPOCH,
				window: Duration::from_secs(16),
				finished: true,
				video: (0..count).map(named).collect(),
				audio: Vec::new(),
			};
			render_manifest(&manifest, Some(query))
		};
		// Each `&` takes five bytes, twice for each representation.
		let query = "&".repeat(8_000);
		assert_eq!(render(40, &query).matches("<Representation ").count(), 40);
		let out = render(256, &query);
		assert!(out.len() < limit::MASTER / 2 + 2_000, "{}", out.len());
		let listed = out.matches("<Representation ").count();
		assert!(listed > 40 && listed < 256, "{listed}");
		assert_eq!(render(256, "jwt=a").matches("<Representation ").count(), 256);
	}

	/// Each representation has an adaptation set of its own here, which counts too.
	#[test]
	fn a_manifest_of_both_kinds_stays_within_the_limit() {
		let named = |at: usize, rep: Representation| Representation {
			name: format!("{at}{}", "&".repeat(1_000)),
			codec: format!("codec{at}"),
			..rep
		};
		let segments = || vec![(0, 2_000)];
		let manifest = Manifest {
			identity: "run".into(),
			availability_start: None,
			publish: Wall::UNIX_EPOCH,
			window: Duration::from_secs(16),
			finished: true,
			video: (0..128).map(|at| named(at, video(segments(), true))).collect(),
			audio: (0..128).map(|at| named(at, audio(segments(), true))).collect(),
		};
		// Lengths at which more or fewer fit, some of which leave next to no room.
		let longest = (3_000..3_100)
			.step_by(10)
			.map(|len| render_manifest(&manifest, Some(&"&".repeat(len))).len())
			.max()
			.unwrap();
		assert!(longest <= limit::MASTER, "{longest}");
		assert!(longest > limit::MASTER - 100_000, "{longest}");
	}

	#[test]
	fn durations_render_exactly() {
		assert_eq!(xs_duration(Duration::from_nanos(6_000_000_001)), "PT6.000000001S");
		assert_eq!(xs_duration(Duration::from_secs(6)), "PT6.000S");
	}

	fn audio(segments: Vec<(u64, u64)>, ended: bool) -> Representation {
		Representation {
			name: "audio0".into(),
			kind: Kind::Audio,
			bandwidth: 128_000,
			codec: "mp4a.40.2".into(),
			width: None,
			height: None,
			framerate: None,
			sample_rate: Some(48_000),
			channel_count: Some(2),
			timescale: 1000,
			segments,
			ended,
			init: "4567cdef".into(),
			tag: "ab12cd34".into(),
			generation: None,
		}
	}

	#[test]
	fn renders_dynamic_manifest() {
		let manifest = Manifest {
			identity: "run".into(),
			availability_start: Some(Wall::UNIX_EPOCH + Duration::from_millis(1_751_846_400_123)),
			publish: Wall::UNIX_EPOCH + Duration::from_millis(1_751_846_410_000),
			window: Duration::from_secs(16),
			finished: false,
			video: vec![video(vec![(0, 2_000), (2_000, 2_000)], false)],
			audio: vec![audio(vec![(0, 2_000), (2_000, 2_000)], false)],
		};

		let out = render_manifest(&manifest, None);
		assert!(out.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n"));
		assert!(out.contains(" type=\"dynamic\""));
		assert!(out.contains(" availabilityStartTime=\"2025-07-07T00:00:00.123Z\""));
		assert!(out.contains(" publishTime=\"2025-07-07T00:00:10.000Z\""));
		assert!(out.contains(" timeShiftBufferDepth=\"PT16.000S\""));
		assert!(out.contains(" minimumUpdatePeriod=\"PT2.000S\""));
		assert!(out.contains(" suggestedPresentationDelay=\"PT6.000S\""));
		assert!(out.contains(" maxSegmentDuration=\"PT2.000S\""));
		assert!(out.contains("<AdaptationSet contentType=\"video\" mimeType=\"video/mp4\" startWithSAP=\"1\">"));
		assert!(out.contains(
			"<Representation id=\"video/video0\" bandwidth=\"2500000\" codecs=\"avc1.42c01f\" width=\"1280\" height=\"720\" frameRate=\"30\">"
		));
		assert!(out.contains(
			"<Representation id=\"audio/audio0\" bandwidth=\"128000\" codecs=\"mp4a.40.2\" audioSamplingRate=\"48000\">"
		));
		assert!(out.contains(
			"<AudioChannelConfiguration schemeIdUri=\"urn:mpeg:dash:23003:3:audio_channel_configuration:2011\" value=\"2\"/>"
		));
		assert!(out.contains(
			"<SegmentTemplate timescale=\"1000\" initialization=\"@run/video/video0/init.0123abcd.mp4\" media=\"@run/video/video0/seg/ab12cd34.t$Time$.m4s\">"
		));
		assert!(out.contains("<S t=\"0\" d=\"2000\"/>"));
		assert!(out.contains("<S t=\"2000\" d=\"2000\"/>"));
		assert!(!out.contains("mediaPresentationDuration"));
	}

	#[test]
	fn renders_static_manifest_when_finished() {
		let manifest = Manifest {
			identity: "run".into(),
			availability_start: None,
			publish: Wall::UNIX_EPOCH,
			window: Duration::from_secs(16),
			finished: true,
			// The window starts mid-broadcast: presentation time stays anchored at pts 0 (no
			// presentationTimeOffset), so the duration spans the lead-in and a live session
			// keeps its segment-to-time mapping across the live-to-static reload.
			video: vec![video(vec![(10_000, 2_000), (12_000, 2_500)], true)],
			audio: Vec::new(),
		};

		let out = render_manifest(&manifest, None);
		assert!(out.contains(" type=\"static\""));
		assert!(out.contains(" mediaPresentationDuration=\"PT14.500S\""));
		assert!(out.contains(" maxSegmentDuration=\"PT3.000S\""));
		assert!(!out.contains("presentationTimeOffset"));
		assert!(!out.contains("availabilityStartTime"));
		assert!(!out.contains("minimumUpdatePeriod"));
		assert!(!out.contains("timeShiftBufferDepth"));
	}

	#[test]
	fn query_rides_child_urls_escaped() {
		let manifest = Manifest {
			identity: "run".into(),
			availability_start: Some(Wall::UNIX_EPOCH),
			publish: Wall::UNIX_EPOCH,
			window: Duration::from_secs(16),
			finished: false,
			video: vec![video(vec![(0, 2_000)], false)],
			audio: Vec::new(),
		};

		let out = render_manifest(&manifest, Some("jwt=abc.def&x=1"));
		assert!(out.contains("initialization=\"@run/video/video0/init.0123abcd.mp4?jwt=abc.def&amp;x=1\""));
		assert!(out.contains("media=\"@run/video/video0/seg/ab12cd34.t$Time$.m4s?jwt=abc.def&amp;x=1\""));
	}

	#[test]
	fn generation_rides_every_media_url() {
		let mut rep = video(vec![(0, 2_000)], false);
		rep.generation = Some("run-7".into());
		let manifest = Manifest {
			identity: "run".into(),
			availability_start: Some(Wall::UNIX_EPOCH),
			publish: Wall::UNIX_EPOCH,
			window: Duration::from_secs(16),
			finished: false,
			video: vec![rep],
			audio: Vec::new(),
		};

		let out = render_manifest(&manifest, None);
		assert!(out.contains("initialization=\"@run/video/video0/init.0123abcd.mp4\""));
		assert!(out.contains("media=\"@run/video/video0/seg/run-7.ab12cd34.t$Time$.m4s\""));
	}

	#[test]
	fn fractional_frame_rate_renders_as_fraction() {
		assert_eq!(frame_rate(30.0).as_deref(), Some("30"));
		assert_eq!(frame_rate(29.97).as_deref(), Some("29970/1000"));
		assert_eq!(frame_rate(0.0), None);
	}

	#[test]
	fn empty_and_gap_only_representations_are_omitted() {
		let manifest = Manifest {
			identity: "run".into(),
			availability_start: Some(Wall::UNIX_EPOCH),
			publish: Wall::UNIX_EPOCH,
			window: Duration::from_secs(16),
			finished: false,
			video: vec![video(vec![(0, 2_000)], false)],
			audio: vec![audio(Vec::new(), false)],
		};

		let out = render_manifest(&manifest, None);
		assert!(out.contains("id=\"video/video0\""));
		assert!(!out.contains("id=\"audio/audio0\""), "an empty timeline is unplayable");
	}

	fn render_named(name: &str, query: Option<&str>) -> String {
		let mut rep = video(vec![(0, 2_000)], false);
		rep.name = name.into();
		render_manifest(
			&Manifest {
				identity: "run".into(),
				availability_start: Some(Wall::UNIX_EPOCH),
				publish: Wall::UNIX_EPOCH,
				window: Duration::from_secs(16),
				finished: false,
				video: vec![rep],
				audio: Vec::new(),
			},
			query,
		)
	}

	#[test]
	fn rendition_name_is_one_percent_encoded_path_segment() {
		// A raw slash under broadcast `live` would route to broadcast `live/video`,
		// rendition `1080p`. The id keeps that slash; the URLs do not.
		let out = render_named("video/1080p", Some("jwt=abc.def&x=1"));
		assert!(out.contains("id=\"video/video/1080p\""), "{out}");
		assert!(
			out.contains("initialization=\"@run/video/video%2F1080p/init.0123abcd.mp4?jwt=abc.def&amp;x=1\""),
			"{out}"
		);
		assert!(
			out.contains("media=\"@run/video/video%2F1080p/seg/ab12cd34.t$Time$.m4s?jwt=abc.def&amp;x=1\""),
			"{out}"
		);
		assert!(!out.contains("initialization=\"@run/video/video/1080p/"), "{out}");

		let cases = [
			("cam?1", "cam%3F1"),
			("cam#1", "cam%231"),
			("100%", "100%25"),
			("price$9", "price%249"),
		];
		for (name, segment) in cases {
			let out = render_named(name, None);
			assert!(
				out.contains(&format!("id=\"video/{name}\"")),
				"id stays raw for {name}: {out}"
			);
			assert!(
				out.contains(&format!("initialization=\"@run/video/{segment}/init.0123abcd.mp4\"")),
				"init for {name}: {out}"
			);
			assert!(
				out.contains(&format!("media=\"@run/video/{segment}/seg/ab12cd34.t$Time$.m4s\"")),
				"media for {name}: {out}"
			);
		}
	}

	/// A name with characters XML cannot carry leaves the manifest well-formed, for every
	/// rendition in it: the id percent-encodes them as the URLs do.
	#[test]
	fn a_name_xml_cannot_carry_leaves_the_manifest_well_formed() {
		let unwritable = (0..0x20).filter(|c| ![9, 10, 13].contains(c)).chain([0xfffe, 0xffff]);
		for c in unwritable.map(|c| char::from_u32(c).unwrap()) {
			let out = render_named(&format!("a{c}b"), None);
			assert!(!out.contains(c), "{c:?}: {out}");
			let encoded = utf8_percent_encode(&c.to_string(), PATH_SEGMENT).to_string();
			assert!(out.contains(&format!("id=\"video/a{encoded}b\"")), "{c:?}: {out}");
		}
		assert!(render_named("a\u{1}b", None).contains("id=\"video/a%01b\""));
		assert!(render_named("a\tb音", None).contains("id=\"video/a\tb音\""));
	}

	#[test]
	fn identities_round_trip_through_manifest_urls() {
		use crate::export::{Resource, Route};

		let identity = "a/b?%23#音声\"\n&";
		let manifest = Manifest {
			identity: identity.into(),
			availability_start: Some(Wall::UNIX_EPOCH),
			publish: Wall::UNIX_EPOCH,
			window: Duration::from_secs(16),
			finished: false,
			video: vec![video(vec![(0, 2_000)], false)],
			audio: Vec::new(),
		};
		let out = render_manifest(&manifest, Some("jwt=abc"));
		let base = url::Url::parse("https://example.com/live/manifest.mpd").unwrap();
		for attribute in ["initialization", "media"] {
			let marker = format!("{attribute}=\"");
			let uri = out.split_once(&marker).unwrap().1.split('"').next().unwrap();
			assert!(
				uri.starts_with("@a%2Fb%3F%2523%23%E9%9F%B3%E5%A3%B0%22%0A%26/"),
				"{uri}"
			);
			let url = base.join(&uri.replace("$Time$", "0")).unwrap();
			assert_eq!(url.query(), Some("jwt=abc"));
			assert_eq!(url.fragment(), None);
			let route = Route::parse(url.path()).unwrap();
			assert_eq!(route.broadcast.as_str(), "live");
			match route.resource {
				Resource::Init {
					token: actual,
					rendition,
					..
				}
				| Resource::Segment {
					token: actual,
					rendition,
					..
				} => {
					assert_eq!(actual, identity);
					assert_eq!(rendition, "video0");
				}
				other => panic!("unexpected resource: {other:?}"),
			}
		}
	}

	#[test]
	fn finished_url_is_xml_escaped_after_encoding() {
		let out = render_named("a&b\"c", Some("x=1&y=2"));
		assert!(out.contains("id=\"video/a&amp;b&quot;c\""), "{out}");
		assert!(
			out.contains("initialization=\"@run/video/a%26b%22c/init.0123abcd.mp4?x=1&amp;y=2\""),
			"{out}"
		);
		assert!(
			out.contains("media=\"@run/video/a%26b%22c/seg/ab12cd34.t$Time$.m4s?x=1&amp;y=2\""),
			"{out}"
		);
		assert!(!out.contains("&amp;amp;"), "{out}");
		assert!(!out.contains("%26amp"), "{out}");
	}
}
