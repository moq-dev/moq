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
	/// How far back its live timeline stays available. Not rendered; [`Manifest`] callers use it to
	/// pick [`Manifest::window`].
	pub depth: Duration,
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
	/// The shortest depth of the live representations (`MPD@timeShiftBufferDepth`, dynamic only).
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
	let timescale = u64::from(timescale.max(1));
	// The remainder is below a `u32`, so its nanoseconds fit a `u64` and come to less than a second.
	let nanos = units % timescale * 1_000_000_000 / timescale;
	Duration::new(units / timescale, nanos as u32)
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
				Some(duration(t.saturating_add(*d), rep.timescale))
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
		let delay = Duration::from_secs(target.saturating_mul(3)).min(window);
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
mod test;
