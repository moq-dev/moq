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
