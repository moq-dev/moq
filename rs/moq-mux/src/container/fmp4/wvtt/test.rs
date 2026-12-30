use super::*;

fn cue(text: &str) -> Cue {
	Cue::new(Timestamp::ZERO, Timestamp::ZERO, text)
}

/// Each sample as `(start, end, cue texts)`.
fn spans(samples: impl IntoIterator<Item = Sample>) -> Vec<(u64, u64, Vec<String>)> {
	samples
		.into_iter()
		.map(|sample| {
			let texts = sample.cues.into_iter().map(|cue| cue.text).collect();
			(sample.start, sample.end, texts)
		})
		.collect()
}

fn drained(splitter: &mut Splitter) -> Vec<Sample> {
	std::iter::from_fn(|| splitter.drain().unwrap()).collect()
}

fn texts(values: &[&str]) -> Vec<String> {
	values.iter().map(|value| value.to_string()).collect()
}

#[test]
fn gaps_between_cues_are_empty_samples() {
	let mut splitter = Splitter::default();
	assert!(splitter.push(1000, 2000, cue("a")));
	assert!(splitter.push(3000, 4000, cue("b")));
	assert_eq!(
		spans(drained(&mut splitter)),
		[
			(1000, 2000, texts(&["a"])),
			(2000, 3000, texts(&[])),
			(3000, 4000, texts(&["b"]))
		]
	);
	assert!(splitter.drain().unwrap().is_none());
}

#[test]
fn overlapping_cues_split_where_the_showing_set_changes() {
	let mut splitter = Splitter::default();
	assert!(splitter.push(0, 3000, cue("long")));
	assert!(splitter.push(1000, 2000, cue("inner")));
	assert!(splitter.push(2500, 4000, cue("late")));
	assert!(splitter.push(2500, 2500, cue("empty")));
	assert_eq!(
		spans(drained(&mut splitter)),
		[
			(0, 1000, texts(&["long"])),
			(1000, 2000, texts(&["long", "inner"])),
			(2000, 2500, texts(&["long"])),
			(2500, 3000, texts(&["long", "late"])),
			(3000, 4000, texts(&["late"]))
		]
	);
}

#[test]
fn samples_wait_until_settled() {
	let mut splitter = Splitter::default();
	assert!(splitter.push(1000, 2000, cue("a")));
	assert!(
		splitter.next(1500).unwrap().is_none(),
		"a cue starting before 2000 may still arrive"
	);
	assert_eq!(spans(splitter.next(2000).unwrap()), [(1000, 2000, texts(&["a"]))]);
	// The run after the last cue ends only at the next one.
	assert!(splitter.next(10_000).unwrap().is_none());
	assert!(splitter.push(5000, 6000, cue("b")));
	assert_eq!(spans(splitter.next(5000).unwrap()), [(2000, 5000, texts(&[]))]);
	assert!(splitter.next(5999).unwrap().is_none());
	assert_eq!(spans(splitter.next(6000).unwrap()), [(5000, 6000, texts(&["b"]))]);
}

/// A cue reaching back before what was written keeps only its part still to come.
#[test]
fn cues_before_the_written_samples_are_cut() {
	let mut splitter = Splitter::default();
	assert!(splitter.push(1000, 2000, cue("a")));
	assert!(splitter.next(2000).unwrap().is_some());
	assert!(splitter.push(500, 1500, cue("past")));
	assert!(splitter.push(1500, 3000, cue("straddles")));
	assert_eq!(spans(drained(&mut splitter)), [(2000, 3000, texts(&["straddles"]))]);
}

/// Overlapping cues repeat in every sample they span, so the cues held are bounded; written
/// ones free their share.
#[test]
fn held_cues_are_bounded() {
	let mut splitter = Splitter::default();
	let text = "x".repeat(MAX_CUE_BYTES / 4);
	let mut held = 0;
	while splitter.push(held, u64::MAX, cue(&text)) {
		held += 1;
	}
	assert_eq!(held, 3);
	assert!(splitter.bytes <= MAX_CUE_BYTES);
	assert!(splitter.next(1).unwrap().is_some());
	assert!(splitter.push(5, 6, cue("small")), "refused only past the bound");
	let mut writer = Writer::new(&TextConfig::new(TextFormat::Vtt)).unwrap();
	writer.splitter = splitter;
	assert!(
		writer
			.push(Cue::new(Timestamp::ZERO, Timestamp::from_millis(1000).unwrap(), text))
			.is_err()
	);
}

#[test]
fn a_cue_with_an_unparsable_timestamp_is_refused_on_entry() {
	let mut writer = Writer::new(&TextConfig::new(TextFormat::Vtt)).unwrap();
	let end = Timestamp::from_millis(1000).unwrap();
	assert!(writer.push(Cue::new(Timestamp::ZERO, end, "I <3 you")).is_ok());
	assert!(!writer.holds(), "nothing reaches a sample");
	assert!(writer.push(Cue::new(Timestamp::ZERO, end, "I &lt;3 you")).is_ok());
}

#[test]
fn payloads_carry_cue_boxes() {
	let mut first = Cue::new(Timestamp::ZERO, Timestamp::ZERO, "hi <00:00:01.500>there");
	first.id = "7".into();
	first.settings = "align:start".into();
	let sample = Sample {
		start: 1000,
		end: 2000,
		cues: vec![first, cue("b")],
	};
	let mut expected = Vec::new();
	let boxed = |kind: &[u8], body: &[u8]| [&((body.len() + 8) as u32).to_be_bytes(), kind, body].concat();
	let first = [
		boxed(b"iden", b"7"),
		boxed(b"ctim", b"00:00:01.000"),
		boxed(b"sttg", b"align:start"),
		boxed(b"payl", b"hi <00:00:01.500>there"),
	]
	.concat();
	expected.extend(boxed(b"vttc", &first));
	expected.extend(boxed(b"vttc", &boxed(b"payl", b"b")));
	assert_eq!(payload(&sample).unwrap(), expected);

	let empty = Sample {
		start: 0,
		end: 1,
		cues: Vec::new(),
	};
	assert_eq!(payload(&empty).unwrap(), boxed(b"vtte", b""));

	// A later sample of the same cue has passed its transition, so it carries neither.
	let later = Sample {
		start: 1500,
		end: 2000,
		cues: vec![cue("hi <00:00:01.500>there")],
	};
	assert_eq!(payload(&later).unwrap(), boxed(b"vttc", &boxed(b"payl", b"hi there")));

	// Clipping a timestamp alone on its line drops the line, so no empty line ends the cue early.
	let karaoke = Sample {
		start: 1500,
		end: 2000,
		cues: vec![cue("hi\n<00:00:01.500>\nthere")],
	};
	assert_eq!(
		payload(&karaoke).unwrap(),
		boxed(b"vttc", &boxed(b"payl", b"hi\nthere"))
	);
}

#[test]
fn successive_overlaps_cannot_repeat_one_cue_forever() {
	let mut splitter = Splitter::default();
	assert!(splitter.push(0, u64::MAX, cue("long")));
	for start in 0..MAX_COPIES as u64 {
		assert!(splitter.push(start, start + 1, cue("short")));
		let sample = splitter.next(start + 1).unwrap().unwrap();
		assert_eq!(sample.cues.len(), 2);
	}
	assert!(splitter.drain().unwrap().is_none());
}

/// A later rendition continuing the track shows its cues within its own window.
#[test]
fn a_new_window_replaces_the_last() {
	let mut config = TextConfig::new(TextFormat::Vtt);
	config.end = Some(14_000);
	let mut writer = Writer::new(&config).unwrap();
	let frame = Frame::new(
		Timestamp::from_millis(20_000).unwrap(),
		bytes::Bytes::from_static(b"WEBVTT\n\n00:20.000 --> 00:21.000\nlater\n"),
	);
	writer.decode(&frame).unwrap();
	assert!(!writer.holds());
	config.end = Some(30_000);
	writer.reformat(&config).unwrap();
	writer.decode(&frame).unwrap();
	assert!(writer.holds());
}
