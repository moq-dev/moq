use super::*;

fn ms(value: u64) -> Timestamp {
	Timestamp::from_micros(value * 1000).unwrap()
}

fn frame(at: u64, payload: &str) -> Frame {
	Frame::new(ms(at), bytes::Bytes::copy_from_slice(payload.as_bytes()))
}

fn raw_frame(at: u64, payload: &[u8]) -> Frame {
	Frame::new(ms(at), bytes::Bytes::copy_from_slice(payload))
}

fn texts(cues: &[Cue]) -> Vec<(u128, u128, &str)> {
	cues.iter()
		.map(|cue| {
			(
				cue.start.as_millis().unwrap(),
				cue.end.as_millis().unwrap(),
				cue.text.as_str(),
			)
		})
		.collect()
}

#[test]
fn utf8_cues_end_at_the_next() {
	let mut decoder = Decoder::new(&TextFormat::Utf8).unwrap();
	assert!(decoder.decode(&frame(1000, "hello")).unwrap().is_empty());
	assert_eq!(decoder.settled(), Some(ms(1000)));
	assert_eq!(decoder.pending(), Some(ms(1000)));
	assert_eq!(
		texts(&decoder.decode(&frame(2000, "a < b")).unwrap()),
		[(1000, 2000, "hello")]
	);
	// An empty payload clears the caption without a cue of its own.
	assert_eq!(
		texts(&decoder.decode(&frame(2500, "")).unwrap()),
		[(2000, 2500, "a &lt; b")]
	);
	assert_eq!(decoder.settled(), Some(ms(2500)));
	assert!(decoder.decode(&frame(3000, "last")).unwrap().is_empty());
	let last = decoder.end(ms(4000)).unwrap().unwrap();
	assert_eq!(texts(&[last]), [(3000, 4000, "last")]);
	// Nothing before the declared end can still start.
	assert_eq!(decoder.settled(), Some(ms(4000)));
}

/// Across a lost group the next frame may not be the one that ended the cue, so it ends where its
/// own group declared, or is dropped when that isn't past its start.
#[test]
fn a_held_cue_never_bridges_a_cut() {
	for (end, expected) in [
		(None, None),
		(Some(500), None),
		(Some(1000), None),
		(Some(2000), Some((1000, 2000, "held"))),
	] {
		let mut decoder = Decoder::new(&TextFormat::Utf8).unwrap();
		assert!(decoder.decode(&frame(1000, "held")).unwrap().is_empty());
		decoder.group_end(end.map(ms)).unwrap();
		let cut: Vec<Cue> = decoder.cut().into_iter().collect();
		assert_eq!(texts(&cut), Vec::from_iter(expected), "{end:?}");
		assert_eq!(decoder.pending(), None);
		assert_eq!(decoder.settled(), Some(ms(end.unwrap_or(1000).max(1000))));
		assert!(decoder.decode(&frame(9000, "next")).unwrap().is_empty());
	}

	// A group that ends with nothing lost after it leaves the cue showing until the next.
	let mut decoder = Decoder::new(&TextFormat::Utf8).unwrap();
	assert!(decoder.decode(&frame(1000, "held")).unwrap().is_empty());
	decoder.group_end(Some(ms(2000))).unwrap();
	let cues = decoder.decode(&frame(9000, "next")).unwrap();
	assert_eq!(texts(&cues), [(1000, 9000, "held")]);
	// The next group cut before its cue's end drops that cue, whatever the first declared.
	assert!(decoder.cut().is_none());
}

/// A time that doesn't fit is an error in every format, never zero or another time.
#[test]
fn times_that_do_not_fit_are_refused() {
	let far = Timestamp::from_secs((1 << 61) - 1).unwrap();
	let at = |timestamp, payload: &str| Frame::new(timestamp, bytes::Bytes::copy_from_slice(payload.as_bytes()));
	let decode = |format: TextFormat, frame: Frame| Decoder::new(&format).unwrap().decode(&frame);

	for timestamp in [far, Timestamp::unscaled(1)] {
		let refused = decode(TextFormat::Utf8, at(timestamp, "far"));
		assert!(matches!(refused, Err(Error::Overflow)), "{timestamp:?}");
	}
	let mut long = frame(1000, "long");
	long.duration = Some(far);
	assert!(matches!(decode(TextFormat::Utf8, long), Err(Error::Overflow)));
	let mut decoder = Decoder::new(&TextFormat::Utf8).unwrap();
	decoder.decode(&frame(1000, "held")).unwrap();
	assert!(matches!(decoder.end(far), Err(Error::Overflow)));
	assert!(matches!(decoder.group_end(Some(far)), Err(Error::Overflow)));

	for hours in ["999999999999", "18446744073709551615", "99999999999999999999"] {
		let vtt = format!("WEBVTT\n\n{hours}:00:00.000 --> {hours}:00:01.000\nfar\n");
		assert!(decode(TextFormat::Vtt, frame(0, &vtt)).is_err(), "{hours}");
		let ttml = format!(
			r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="{hours}h" end="{hours}h">far</p></div></body></tt>"#
		);
		// An empty paragraph shows nothing, so make it end later.
		let ttml = ttml.replace(&format!(r#"end="{hours}h""#), &format!(r#"end="{hours}.5h""#));
		assert!(decode(TextFormat::Ttml, frame(0, &ttml)).is_err(), "{hours}");
	}
	let revision = r#"{"id":1,"final":true,"start":0,"end":1e300,"text":"far"}"#;
	assert!(matches!(
		decode(TextFormat::Transcript, frame(0, revision)),
		Err(Error::Overflow)
	));
}

#[test]
fn lenient_decode_skips_bad_payloads_but_fails_on_overflow() {
	let cases = [
		(TextFormat::Vtt, raw_frame(1000, b"not WebVTT")),
		(TextFormat::Ttml, frame(1000, "not XML")),
		(TextFormat::Utf8, raw_frame(1000, &[0xff])),
		(TextFormat::Transcript, raw_frame(1000, b"not JSON")),
	];
	for (format, frame) in cases {
		let mut decoder = Decoder::new(&format).unwrap();
		assert_eq!(decoder.decode_lenient(&frame).unwrap(), None, "{format:?}");
	}

	let mut decoder = Decoder::new(&TextFormat::Vtt).unwrap();
	let vtt = frame(
		1000,
		"WEBVTT\n\n999999999999:00:00.000 --> 999999999999:00:01.000\nfar\n",
	);
	assert!(matches!(decoder.decode_lenient(&vtt), Err(Error::Overflow)));

	let mut decoder = Decoder::new(&TextFormat::Ttml).unwrap();
	let ttml = frame(
		1000,
		r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="999999999999h" end="999999999999.5h">far</p></div></body></tt>"#,
	);
	assert!(matches!(decoder.decode_lenient(&ttml), Err(Error::Overflow)));

	let mut decoder = Decoder::new(&TextFormat::Transcript).unwrap();
	let far = Timestamp::from_secs((1 << 61) - 1).unwrap();
	assert!(matches!(
		decoder.decode_lenient(&Frame::new(far, bytes::Bytes::from_static(b"x"))),
		Err(Error::Overflow)
	));
}

#[test]
fn lenient_decode_skips_an_overfull_transcript_backlog() {
	let mut decoder = Decoder::new(&TextFormat::Transcript).unwrap();
	for id in 0..=MAX_SEGMENTS as u64 {
		let revision = format!(r#"{{"id":{id},"final":false,"start":0,"end":1,"text":"pending"}}"#);
		let result = decoder.decode_lenient(&frame(1000, &revision)).unwrap();
		if id == MAX_SEGMENTS as u64 {
			assert_eq!(result, None);
		} else {
			assert_eq!(result, Some(Vec::new()));
		}
	}
}

#[test]
fn transcripts_export_only_final_segments() {
	let mut decoder = Decoder::new(&TextFormat::Transcript).unwrap();
	let revision = |id: u64, done: bool, start: f64, end: f64, text: &str| {
		format!(r#"{{"id":{id},"final":{done},"start":{start},"end":{end},"text":"{text}"}}"#)
	};
	assert!(
		decoder
			.decode(&frame(1000, &revision(0, false, 1.0, 1.2, "hel")))
			.unwrap()
			.is_empty()
	);
	assert_eq!(decoder.settled(), Some(ms(1000)));
	assert_eq!(decoder.pending(), Some(ms(1000)));
	let cues = decoder
		.decode(&frame(1000, &revision(0, true, 1.0, 1.5, "hello")))
		.unwrap();
	assert_eq!(texts(&cues), [(1000, 1500, "hello")]);
	assert_eq!(decoder.pending(), None);
	// The final cue goes out with its own frame, not at the next one.
	assert!(decoder.ready(ms(1000)));
	assert!(
		decoder
			.decode(&frame(1600, &revision(1, false, 1.6, 2.0, "wor")))
			.unwrap()
			.is_empty()
	);
	assert_eq!(decoder.settled(), Some(ms(1600)));
	// A cue starting where the open segment does waits for it.
	assert!(decoder.ready(ms(1599)));
	assert!(!decoder.ready(ms(1600)));
	// The utterance ended before the segment finalized: it never reaches an export.
	decoder.group_end(None).unwrap();
	assert_eq!(decoder.settled(), Some(ms(1600)));
	assert!(
		decoder
			.decode(&frame(5000, &revision(0, false, 5.0, 5.1, "x")))
			.unwrap()
			.is_empty()
	);
	assert_eq!(decoder.settled(), Some(ms(5000)));
}

#[test]
fn ttml_becomes_a_cue_per_paragraph() {
	let document = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body begin="00:00:01" end="00:00:04"><div>
		<p begin="00:00:00" end="00:00:01">one <span>two</span><br/>three</p>
		<p begin="1.5s">four &amp; five</p>
		<p begin="00:00:02" end="00:00:02"> </p>
	</div></body></tt>"#;
	let mut decoder = Decoder::new(&TextFormat::Ttml).unwrap();
	let cues = decoder.decode(&frame(1000, document)).unwrap();
	assert_eq!(
		texts(&cues),
		[(1000, 2000, "one two\nthree"), (2500, 4000, "four &amp; five")]
	);
}

#[test]
fn unsupported_formats_are_refused() {
	assert!(Decoder::new(&TextFormat::Unknown("cea608".into())).is_err());
}

/// Segments finalize in any order, each cue waiting for the open ones starting before it, and one
/// group may leave only so many open.
#[test]
fn transcript_segments_finalize_in_any_order() {
	let revision = |id: u64, done: bool| format!(r#"{{"id":{id},"final":{done},"start":0,"end":1,"text":"{id}"}}"#);
	let mut decoder = Decoder::new(&TextFormat::Transcript).unwrap();
	decoder.decode(&frame(1000, &revision(0, false))).unwrap();
	decoder.decode(&frame(2000, &revision(1, false))).unwrap();
	assert_eq!(decoder.decode(&frame(2000, &revision(1, true))).unwrap().len(), 1);
	assert_eq!(decoder.pending(), Some(ms(1000)));
	assert!(!decoder.ready(ms(2000)));
	assert_eq!(decoder.decode(&frame(900, &revision(0, true))).unwrap().len(), 1);
	assert!(decoder.ready(ms(2000)));

	for id in 0..MAX_SEGMENTS as u64 {
		decoder.decode(&frame(3000, &revision(id, false))).unwrap();
	}
	let refused = decoder.decode(&frame(3000, &revision(u64::MAX, false)));
	assert!(matches!(refused, Err(Error::TooManySegments)));
}

/// A cue shows only within its rendition's window, wherever its frame lies.
#[test]
fn cues_are_cut_to_the_window() {
	let mut config = TextConfig::new(TextFormat::Vtt);
	(config.start, config.end) = (Some(12_000), Some(14_000));
	let vtt =
		"WEBVTT\n\n00:10.000 --> 00:15.000\nover\n\n00:13.000 --> 00:15.000\nlate\n\n00:14.000 --> 00:15.000\nafter\n";
	let cues = Decoder::of(&config).unwrap().decode(&frame(10_000, vtt)).unwrap();
	assert_eq!(texts(&cues), [(12_000, 14_000, "over"), (13_000, 14_000, "late")]);
}
