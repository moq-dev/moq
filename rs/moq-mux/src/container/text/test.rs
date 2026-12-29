use super::*;

#[test]
fn overlap_compares_time_across_scales() {
	let cue = Cue::new(
		Timestamp::from_micros(0).unwrap(),
		Timestamp::from_micros(2_000_000).unwrap(),
		"a",
	);
	let span = |from: u64, to: u64| Timestamp::from_millis(from).unwrap()..Timestamp::from_millis(to).unwrap();
	assert!(!cue.overlaps(&span(2000, 4000)));
	assert!(cue.overlaps(&span(1999, 4000)));
	assert!(!cue.overlaps(&(Timestamp::from_secs(3).unwrap()..Timestamp::from_secs(4).unwrap())));
}

/// An empty cue or span inside the other holds no time, so neither shows during the other.
#[test]
fn empty_spans_overlap_nothing() {
	let ms = |value: u64| Timestamp::from_millis(value).unwrap();
	let cue = Cue::new(ms(0), ms(2000), "a");
	for at in [0, 1000, 2000] {
		assert!(!cue.overlaps(&(ms(at)..ms(at))), "{at}");
		assert!(!Cue::new(ms(at), ms(at), "").overlaps(&(ms(0)..ms(2000))), "{at}");
	}
	assert!(cue.overlaps(&(ms(1000)..ms(1001))));
	assert!(!cue.overlaps(&(Timestamp::unscaled(0)..Timestamp::unscaled(5000))));
}

#[test]
fn inline_timestamps_must_advance_inside_the_cue() {
	let start = Timestamp::from_nanos(250_000_000).unwrap();
	let end = Timestamp::from_nanos(1_500_000_000).unwrap();
	for body in [
		"<00:00.000>",
		"<00:01.250>",
		"<00:00.500><00:00.400>",
		"<000:00.500>",
		"<00:60.000>",
		"<00:00.50>",
	] {
		assert!(rebase(body, start..end, Timestamp::ZERO).is_err(), "{body}");
	}
	assert_eq!(
		rebase("<b>text</b><00:00.500>next", start..end, Timestamp::ZERO).unwrap(),
		"<b>text</b><00:00:00.750>next"
	);
}

#[test]
fn headers_and_cue_fields_cannot_inject_timing() {
	for value in [
		"bad",
		"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:0",
		"WEBVTT\n\n00:00:00.000 --> 00:00:01.000",
	] {
		assert!(header(value).is_err());
	}
	let start = Timestamp::from_micros(0).unwrap();
	let end = Timestamp::from_micros(1_000_000).unwrap();
	for (id, settings, body) in [
		("id\ninjected", "", "body"),
		("", "align:start\n", "body"),
		("", "", "a\n\nb"),
	] {
		assert!(
			append(
				&mut String::new(),
				&Cue {
					start,
					end,
					id: id.into(),
					settings: settings.into(),
					text: body.into(),
				}
			)
			.is_err()
		);
	}
}
