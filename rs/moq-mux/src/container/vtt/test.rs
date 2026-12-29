use super::*;

/// Parsed cue times are in microseconds, and a timestamp equals only one of its own scale.
fn ms(value: u64) -> Timestamp {
	Timestamp::from_micros(value * 1000).unwrap()
}

#[test]
fn frames_parse_into_cues() {
	let payload = "WEBVTT\r\nKind: captions\r\n\r\nNOTE a comment\r\n\r\nSTYLE\n::cue { color: red }\n\nintro\n00:01.000 --> 00:00:02.500 align:start   line:0\n<i>hello</i>\nthere\n\n00:00:03.000 --> 00:00:04.000\nnext\n\nNOTE-12\n00:00:05.000 --> 00:00:06.000\nlast\n";
	let cues = parse(payload).unwrap();
	assert_eq!(cues.len(), 3);
	assert_eq!(
		cues[0],
		Cue {
			start: ms(1000),
			end: ms(2500),
			id: "intro".into(),
			settings: "align:start line:0".into(),
			text: "<i>hello</i>\nthere".into(),
		}
	);
	assert_eq!(cues[1], Cue::new(ms(3000), ms(4000), "next"));
	// A cue identifier may start with a block keyword.
	assert_eq!(cues[2].id, "NOTE-12");
	assert!(parse("not webvtt").is_err());
	assert!(parse("WEBVTT\n\n00:00.000 --> bad\ntext").is_err());
}

#[test]
fn segments_repeat_crossing_cues() {
	let cues = [
		Cue::new(ms(500), ms(2500), "crosses"),
		Cue::new(ms(2500), ms(3000), "second"),
	];
	assert_eq!(
		segment(&cues, ms(0)..ms(2000)).unwrap(),
		"WEBVTT\n\n00:00:00.500 --> 00:00:02.500\ncrosses\n\n"
	);
	assert_eq!(
		segment(&cues, ms(2000)..ms(4000)).unwrap(),
		"WEBVTT\n\n00:00:00.500 --> 00:00:02.500\ncrosses\n\n00:00:02.500 --> 00:00:03.000\nsecond\n\n"
	);
	assert_eq!(segment(&cues, ms(4000)..ms(6000)).unwrap(), HEADER);
}

#[test]
fn parse_and_write_round_trip() {
	let cue = Cue {
		start: ms(61_001),
		end: ms(3_600_000),
		id: "7".into(),
		settings: "position:10%".into(),
		text: "a &amp; b\n<v Speaker 1>c".into(),
	};
	let mut file = HEADER.to_string();
	write(&mut file, &cue).unwrap();
	assert_eq!(parse(&file).unwrap(), [cue]);
}

/// A transcript exports each final segment once nothing before it can still change, and drops
/// a segment its utterance left unfinished.
#[tokio::test(start_paused = true)]
async fn transcript_sidecar_writes_final_segments() {
	use crate::container::Frame;
	use crate::container::test_util::Live;

	let mut live = Live::text(hang::catalog::TextConfig::new(hang::catalog::TextFormat::Transcript));
	let mut export = Export::new(live.source().await, live.catalog_stream().await);
	let revision = |at: u64, id: u64, done: bool, end: f64, text: &str, keyframe: bool| {
		let start = at as f64 / 1000.0;
		let payload =
			format!(r#"{{"id":{id},"final":{done},"start":{start},"end":{end},"text":"{text}","speaker":1}}"#);
		Frame::new(Timestamp::from_millis(at).unwrap(), payload.into_bytes()).with_keyframe(keyframe)
	};
	let next = async |export: &mut Export<_>| {
		kio::clock::timeout(std::time::Duration::from_millis(1), export.next())
			.await
			.map(|chunk| String::from_utf8(chunk.unwrap().unwrap().to_vec()).unwrap())
	};
	assert_eq!(next(&mut export).await.unwrap(), HEADER);

	live.track.write(revision(1000, 0, false, 1.2, "hel", true)).unwrap();
	assert!(next(&mut export).await.is_err());
	// A final segment goes out with its own frame, even with no later frame to settle it.
	live.track.write(revision(1000, 0, true, 1.5, "hello", false)).unwrap();
	assert_eq!(
		next(&mut export).await.unwrap(),
		"00:00:01.000 --> 00:00:01.500\n<v Speaker 2>hello\n\n"
	);
	live.track.write(revision(1000, 1, false, 1.1, "x", false)).unwrap();
	live.track.write(revision(1600, 1, false, 2.0, "wor", false)).unwrap();
	assert!(next(&mut export).await.is_err());
	// The utterance ends with segment 1 unfinished; the next one's final segment follows.
	live.track.cut(None).unwrap();
	live.track.write(revision(5000, 0, true, 5.5, "next", true)).unwrap();
	live.track.finish_in_place().unwrap();
	live.catalog.finish().unwrap();
	assert_eq!(
		next(&mut export).await.unwrap(),
		"00:00:05.000 --> 00:00:05.500\n<v Speaker 2>next\n\n"
	);
	assert!(export.next().await.unwrap().is_none());
}

/// An empty span shows no cue, even inside one, and an unscaled one is no time.
#[test]
fn an_empty_segment_holds_no_cue() {
	let cues = [Cue::new(ms(0), ms(2000), "around")];
	assert_eq!(segment(&cues, ms(1000)..ms(1000)).unwrap(), HEADER);
	assert!(segment(&cues, Timestamp::unscaled(0)..Timestamp::unscaled(1)).is_err());
}

/// A cue ending where the next starts still does in milliseconds, in both formats.
#[test]
fn back_to_back_cues_do_not_overlap() {
	let us = |value: u64| Timestamp::from_micros(value).unwrap();
	let cue = Cue::new(us(1_000_400), us(2_000_600), "a");
	let mut vtt = String::new();
	write(&mut vtt, &cue).unwrap();
	assert!(vtt.starts_with("00:00:01.000 --> 00:00:02.000\n"), "{vtt}");
	let mut srt = String::new();
	crate::container::srt::write(&mut srt, 1, &cue).unwrap();
	assert!(srt.starts_with("1\n00:00:01,000 --> 00:00:02,000\n"), "{srt}");
	let mut short = String::new();
	write(&mut short, &Cue::new(us(1_000_400), us(1_000_600), "a")).unwrap();
	assert!(short.starts_with("00:00:01.000 --> 00:00:01.001\n"), "{short}");
}

/// A time that doesn't fit is an error, never another time.
#[test]
fn times_that_do_not_fit_are_refused() {
	assert!(write(&mut String::new(), &Cue::new(Timestamp::unscaled(0), ms(1), "key")).is_err());
	let max = "WEBVTT\n\n00:00.000 --> 640511947:00:00.000\nlast\n";
	assert!(parse(max).is_ok());
	assert!(parse(&max.replace("640511947", "640511948")).is_err());
}
