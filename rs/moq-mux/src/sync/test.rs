use super::*;
pub(crate) use crate::test_support::sync::*;

#[test]
fn only_the_inferred_delay_is_capped() {
	use crate::container::DELAY_MAX;

	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let audio = clock.track(Kind::Audio);
	let video = clock.track(Kind::Video);
	audio.received(ms(0), Instant::ZERO);
	let start = Instant::ZERO.saturating_add(DELAY_MAX);
	video.received(ms(0), start);
	video.received(ms(2000), start.saturating_add(FOLLOW));
	video.set_delay(Delay {
		network: DELAY,
		extra: Duration::ZERO,
	});
	assert_eq!(reader.delay(), DELAY_MAX);

	audio.set_delay(Delay {
		network: DELAY,
		extra: DELAY_MAX,
	});
	assert_eq!(reader.delay(), DELAY_MAX + DELAY);
}

#[test]
fn an_earlier_reference_pays_for_the_inferred_delay() {
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let video = clock.track(Kind::Video);
	let audio = clock.track(Kind::Audio);
	let mut time = kio::clock::Manual::new();
	video.set_estimated_delay(
		Delay {
			network: DELAY,
			extra: Duration::ZERO,
		},
		Duration::ZERO,
		time.now(),
	);
	video.received(ms(0), time.now());
	time.advance(FOLLOW);
	video.received(ms(2000), time.now());
	let before = reader.video().due(ms(2100));
	audio.received(ms(2150), time.now());
	assert_eq!(reader.delay(), Duration::from_millis(250));
	assert_eq!(reader.due(ms(2100)), before);
	assert_eq!(reader.video().due(ms(2100)), before);
}

#[test]
fn losing_the_reference_keeps_easing() {
	let d = Duration::from_millis;
	for reset in [true, false] {
		let clock = Producer::new(DELAY);
		let reader = clock.consume();
		let video = clock.track(Kind::Video);
		let audio = clock.track(Kind::Audio);
		let mut time = kio::clock::Manual::new();
		let delay = Delay {
			network: DELAY,
			extra: Duration::ZERO,
		};
		for track in [&video, &audio] {
			track.set_estimated_delay(delay, Duration::ZERO, time.now());
		}
		video.received(ms(0), time.now());
		time.advance(d(200));
		audio.received(ms(0), time.now());
		time.advance(FOLLOW);
		audio.received(ms(2000), time.now());
		assert_eq!(reader.delay(), d(300));
		time.advance(d(1000));

		// Halfway through the rise, the reference passes to audio, 200 ms later. The target stands
		// where it did, so the picture must too.
		let (target, next) = (reader.due(ms(3036)), time.now().checked_add(d(40)));
		assert_eq!(target, time.now().checked_add(d(136)));
		assert_eq!(reader.video().due(ms(3036)), next);
		let video = match reset {
			true => {
				video.reset();
				video
			}
			false => {
				drop(video);
				clock.track(Kind::Video)
			}
		};
		assert_eq!(reader.delay(), DELAY);
		assert_eq!(reader.due(ms(3036)), target);
		assert_eq!(reader.video().due(ms(3036)), next);
		// Video anchoring again leaves it there as well.
		video.received(ms(3200), time.now());
		assert_eq!(reader.video().due(ms(3036)), next);
	}
}
