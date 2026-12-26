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
		depth: Duration::from_secs(16),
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
		depth: Duration::from_secs(16),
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

/// A window shorter than one rounded target still holds the suggested live position.
#[test]
fn presentation_delay_stays_within_a_short_window() {
	let manifest = Manifest {
		identity: "run".into(),
		availability_start: Some(Wall::UNIX_EPOCH),
		publish: Wall::UNIX_EPOCH,
		window: Duration::from_millis(1_200),
		finished: false,
		video: vec![video(vec![(0, 1_200)], false)],
		audio: Vec::new(),
	};

	let out = render_manifest(&manifest, None);
	assert!(out.contains(" minimumUpdatePeriod=\"PT2.000S\""));
	assert!(out.contains(" timeShiftBufferDepth=\"PT1.200S\""));
	assert!(out.contains(" suggestedPresentationDelay=\"PT1.200S\""), "{out}");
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

/// A manifest of one representation listing `segments` in `timescale` units.
fn extreme(segments: Vec<(u64, u64)>, timescale: u32, finished: bool) -> String {
	let mut rep = video(segments, finished);
	rep.timescale = timescale;
	render_manifest(
		&Manifest {
			identity: "run".into(),
			availability_start: Some(Wall::UNIX_EPOCH),
			publish: Wall::UNIX_EPOCH,
			window: Duration::MAX,
			finished,
			video: vec![rep],
			audio: Vec::new(),
		},
		None,
	)
}

/// A finished presentation past the 584 years of nanoseconds a `u64` counts keeps its length, and
/// one whose last segment would end past `u64::MAX` ends there.
#[test]
fn extreme_presentation_durations_do_not_wrap() {
	for (segment, timescale, expected) in [
		((u64::MAX - 1_000, 1_000), 1_000, "PT18446744073709551.615S"),
		((u64::MAX, u64::MAX), 1_000, "PT18446744073709551.615S"),
		((u64::MAX, u64::MAX), 1, "PT18446744073709551615.000S"),
		((u64::MAX, 1), u32::MAX, "PT4294967297.000S"),
		((u64::MAX - 1, 1), 0, "PT18446744073709551615.000S"),
	] {
		let out = extreme(vec![segment], timescale, true);
		assert!(
			out.contains(&format!(" mediaPresentationDuration=\"{expected}\"")),
			"{segment:?} at {timescale}: {out}"
		);
	}
}

/// Three of the longest segment is a delay no `u64` of seconds holds.
#[test]
fn an_extreme_target_does_not_wrap_the_delay() {
	let out = extreme(vec![(0, u64::MAX)], 1, false);
	for attribute in [
		"minimumUpdatePeriod",
		"suggestedPresentationDelay",
		"maxSegmentDuration",
	] {
		assert!(
			out.contains(&format!(" {attribute}=\"PT18446744073709551615.000S\"")),
			"{attribute}: {out}"
		);
	}
}
