use super::*;

fn ms(value: u64) -> Timestamp {
	Timestamp::from_millis(value).unwrap()
}

fn at(value: u64, scale: u64) -> Timestamp {
	Timestamp::from_scale(value, scale).unwrap()
}

#[test]
fn a_finished_window_covers_what_was_written() {
	let mut reach = Reach::default();
	// Decode order: the first frame written isn't the first presented.
	reach.frame(at(6_006, 90_000), Some(at(3_003, 90_000)));
	reach.frame(at(3_003, 90_000), Some(at(3_003, 90_000)));
	let window = Window::default().close(reach.span()).unwrap();
	assert_eq!((window.start, window.end), (Some(33), Some(101)));

	let window = Window::default().with_timescale(90_000).close(reach.span()).unwrap();
	assert_eq!((window.start, window.end), (Some(3_003), Some(9_009)));
}

#[test]
fn an_unknown_end_is_never_guessed() {
	let mut reach = Reach::default();
	assert_eq!(Window::default().close(reach.span()), None);
	reach.frame(ms(0), Some(ms(10)));
	reach.frame(ms(10), None);
	assert_eq!(Window::default().close(reach.span()), None);
	// Something starting right where another ends is what is unknown, whichever order they arrive in.
	reach.frame(ms(5), Some(ms(5)));
	assert!(reach.span().end.is_none());

	// Until the source says where it stops.
	reach.end(ms(10));
	assert!(reach.span().end.is_none());
	reach.end(ms(20));
	assert_eq!(reach.span().end.unwrap(), ms(20));
}

/// A track whose frames carry no duration lasts as long as its source, when that is known to end.
#[test]
fn an_unknown_end_falls_back_to_the_source() {
	let mut captions = Reach::default();
	captions.frame(ms(12), None);
	let mut video = Reach::default();
	video.frame(ms(0), None);
	video.frame(ms(14), None);
	let mut audio = Reach::default();
	audio.frame(ms(0), Some(ms(15)));

	let mut source = captions;
	source.merge(&video);
	assert!(source.span().end.is_none(), "video outlasts nothing known to end");
	source.merge(&audio);
	assert_eq!(source.span().end, Some(ms(15)));

	captions.until(&source);
	assert_eq!(captions.span().end, Some(ms(15)));
	// One that knows its own end keeps it.
	let mut short = Reach::default();
	short.frame(ms(0), Some(ms(5)));
	short.until(&source);
	assert_eq!(short.span().end, Some(ms(5)));

	// Video starting where the audio ends still has no known end.
	video.frame(ms(15), None);
	source.merge(&video);
	assert!(source.span().end.is_none());
}

#[test]
fn declared_bounds_stand() {
	let span = Span {
		start: Some(ms(100)),
		end: Some(ms(900)),
	};
	let barge = Window::default().with_end(500).close(span).unwrap();
	assert_eq!((barge.start, barge.end), (Some(100), Some(500)));

	// Cut before anything it wrote presented.
	let early = Window::default().with_end(50).close(span).unwrap();
	assert_eq!((early.start, early.end), (Some(50), Some(50)));

	let spliced = Window::default().with_start(1_000).close(span).unwrap();
	assert_eq!((spliced.start, spliced.end), (Some(1_000), Some(1_000)));

	// A declared end needs nothing else known.
	let ended = Window::default().with_end(500).close(Span::default()).unwrap();
	assert_eq!((ended.start, ended.end), (None, Some(500)));
}

#[test]
fn explicit_finish_requires_an_exclusive_reach() {
	let mut reach = Reach::default();
	reach.frame(ms(10), None);
	assert!(reach.finish(ms(9)).is_err());
	assert!(reach.finish(ms(10)).is_err());
	assert!(reach.finish(ms(11)).is_ok());
	assert_eq!(reach.span().end, Some(ms(11)));
}

#[test]
fn explicit_finish_accepts_a_previously_closed_reach() {
	let mut reach = Reach::default();
	reach.frame(ms(10), None);
	reach.end(ms(20));
	assert!(reach.finish(ms(20)).is_ok());
	assert_eq!(reach.span().end, Some(ms(20)));
}

#[test]
fn explicit_finish_preserves_a_non_microsecond_endpoint() {
	let end = at(6_006, 90_000);
	let mut reach = Reach::default();
	reach.frame(at(3_003, 90_000), None);
	reach.end(end);
	assert!(reach.finish(end).is_ok());
	assert_eq!(reach.span().end, Some(end));
}

/// An end is accepted exactly when it is at or past the frame's whole duration, compared as
/// fractions: rounding either term would let the window close before the frame does.
#[test]
fn explicit_finish_covers_a_duration_at_another_scale() {
	use proptest::prelude::*;

	let scale = || {
		prop::sample::select(vec![
			1u64,
			2,
			3,
			1_000,
			44_100,
			48_000,
			90_000,
			1_000_000,
			1_000_000_000,
		])
	};
	proptest!(|(
		(start, start_scale) in (0..1_000_000u64, scale()),
		(duration, duration_scale) in (1..100_000u64, scale()),
		end_scale in scale(),
		offset in -2..3i64,
	)| {
		let [starts, lasts, ends] = [start_scale, duration_scale, end_scale].map(u128::from);
		// The frame ends at `sum / whole` seconds.
		let sum = u128::from(start) * lasts + u128::from(duration) * starts;
		let whole = starts * lasts;
		let end = u64::try_from(sum * ends / whole).unwrap().saturating_add_signed(offset);

		let mut reach = Reach::default();
		reach.frame(at(start, start_scale), Some(at(duration, duration_scale)));
		let covers = u128::from(end) * whole >= sum * ends;
		prop_assert_eq!(reach.finish(at(end, end_scale)).is_ok(), covers);
	});
}

/// A sum too large for the common scale is still exact when it has lower terms.
#[test]
fn a_duration_too_large_for_the_common_scale_is_reduced() {
	// 2^60 ns is about 36 years, and the common scale of the two is 9 GHz.
	let start = 1 << 60;
	let mut reach = Reach::default();
	reach.frame(at(start, 1_000_000_000), Some(at(1, 90_000)));
	// 1 / 90,000 s is 11,111.1 ns.
	assert!(reach.clone().finish(at(start + 11_111, 1_000_000_000)).is_err());
	assert!(reach.finish(at(324_259_173_170_678_837, 281_250_000)).is_ok());
}

/// One without lower terms is never short of the frame's end.
#[test]
fn an_inexpressible_end_rounds_up() {
	// Shares no factor with 9 GHz once the duration is added.
	let start = (1 << 60) + 1;
	let mut reach = Reach::default();
	reach.frame(at(start, 1_000_000_000), Some(at(1, 90_000)));
	assert_eq!(reach.span().end, Some(at(start + 11_112, 1_000_000_000)));
	assert!(reach.finish(at(start + 11_111, 1_000_000_000)).is_err());
	assert!(reach.finish(at(start + 11_112, 1_000_000_000)).is_ok());
}
