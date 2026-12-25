use super::*;

#[test]
fn lookahead_moves_only_the_excess_and_survives_reset() {
	let start = Instant::ZERO;
	let clock = Producer::new(Duration::ZERO);
	let ms = |time| Timestamp::from_millis(time).unwrap();
	for bound in [0, 30_000] {
		let clock = clock
			.clone()
			.with_lookahead(Duration::from_millis(bound))
			.reset(Duration::ZERO);
		let track = clock.track(Kind::Audio);
		assert!(track.received(ms(0), start));
		let video = clock.track(Kind::Video);
		assert!(!video.received(ms(bound), start));
		assert!(!track.received(ms(bound), start));
		assert!(track.received(ms(bound + 1), start));
		assert_eq!(
			clock.due(ms(bound + 1)),
			start.checked_add(Duration::from_millis(bound))
		);
	}
}

#[test]
fn lookahead_keeps_the_burst_on_its_first_deadline() {
	let delay = Duration::from_millis(200);
	let clock = Producer::new(delay);
	let clock = clock.with_lookahead(Duration::from_secs(30));
	let track = clock.track(Kind::Audio);
	for index in 0..400 {
		let timestamp = Timestamp::from_millis(index * 20).unwrap();
		let arrival = Instant::ZERO.saturating_add(Duration::from_micros(index * 3750));
		assert_eq!(track.received(timestamp, arrival), index == 0);
		assert_eq!(
			clock.due(timestamp),
			Instant::ZERO.checked_add(delay + Duration::from_millis(index * 20))
		);
	}
}

const DELAY: Duration = Duration::from_millis(100);

/// Longer than any test runs, for audio that never stops sounding.
const LASTING: Duration = Duration::from_secs(60);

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
fn bounds_floor_and_cap_the_shared_delay_and_survive_reset() {
	let floor = Duration::from_millis(200);
	let cap = Duration::from_millis(300);
	let clock = Producer::new(Duration::ZERO).with_bounds(Some(floor), Some(cap));
	let reader = clock.consume();
	assert_eq!(reader.delay(), floor);
	let track = clock.track(Kind::Audio);
	track.set_delay(Delay {
		network: Duration::from_secs(1),
		extra: Duration::ZERO,
	});
	assert_eq!(reader.delay(), cap);
	let clock = clock.reset(Duration::ZERO);
	assert_eq!(clock.consume().delay(), floor);
}

fn ms(millis: u64) -> Timestamp {
	Timestamp::from_millis(millis).unwrap()
}

#[derive(serde::Deserialize)]
struct Case {
	name: String,
	delay: u64,
	audio: Option<Target>,
	video: Option<Target>,
	runs: Vec<Run>,
}

#[derive(serde::Deserialize)]
struct Target {
	network: u64,
	extra: u64,
}

#[derive(serde::Deserialize)]
struct Run {
	tracks: Vec<String>,
	start: u64,
	every: u64,
	frames: u64,
	offsets: Vec<u64>,
	resolved: Option<u64>,
	reference: u64,
}

/// Each case plays runs of arrivals and checks where the reference sits after each.
#[test]
fn the_reference_conforms_to_the_corpus() {
	// Media starts this far into the track, so it is never negative.
	const MEDIA: u64 = 100_000;
	let cases: Vec<Case> =
		serde_json::from_str(include_str!("../../../../doc/concept/audio-jitter/clock/corpus.json")).unwrap();
	let base = Instant::ZERO.saturating_add(Duration::from_secs(5));
	for case in cases {
		let delay = Duration::from_millis(case.delay);
		let clock = Producer::new(delay);
		let audio = clock.track(Kind::Audio);
		let video = clock.track(Kind::Video);
		for (track, target) in [(&audio, case.audio), (&video, case.video)] {
			if let Some(target) = target {
				track.set_delay(Delay {
					network: Duration::from_millis(target.network),
					extra: Duration::from_millis(target.extra),
				});
			}
		}
		for (index, run) in case.runs.iter().enumerate() {
			for i in 0..run.frames {
				let arrival = run.start + i * run.every;
				let offset = run.offsets[(i as usize) % run.offsets.len()];
				let track = match run.tracks[(i as usize) % run.tracks.len()].as_str() {
					"audio" => &audio,
					"video" => &video,
					other => panic!("unknown track {other}"),
				};
				track.received(
					ms(MEDIA + arrival - offset),
					base.saturating_add(Duration::from_millis(arrival)),
				);
			}
			// The reference's offset is when media `MEDIA` is due, less the delay, after `base`.
			let due = clock.due(ms(MEDIA)).unwrap();
			assert_eq!(
				due.duration_since(base).saturating_sub(clock.consume().delay()),
				Duration::from_millis(run.reference),
				"{} run {index}",
				case.name
			);
			if let Some(resolved) = run.resolved {
				assert_eq!(
					clock.consume().delay(),
					Duration::from_millis(resolved),
					"{} delay",
					case.name
				);
			}
		}
	}
}

/// Earlier arrivals pull the reference forward so playback converges on the
/// live edge without giving up the delay; late ones leave it alone.
#[test]
fn the_earliest_arrival_sets_the_schedule() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let video = clock.track(Kind::Video);
	assert_eq!(clock.due(ms(0)), None, "nothing anchors before the first frame");

	assert!(video.received(ms(0), start), "the first anchor");
	assert_eq!(clock.due(ms(0)), Some(start.saturating_add(DELAY)));

	// 40ms of media later, but only 20ms of wall clock: the first frame was
	// 20ms late, so the schedule moves onto this one.
	let now = start.saturating_add(Duration::from_millis(20));
	assert!(video.received(ms(40), now), "an early frame left the schedule alone");
	assert_eq!(clock.due(ms(40)), Some(now.saturating_add(DELAY)));

	// A frame that merely arrives late keeps its media instant. The delay is
	// the room it has to be late in.
	let late = now.saturating_add(Duration::from_millis(70));
	assert!(!video.received(ms(80), late), "a late arrival moved the schedule");
	assert_eq!(clock.due(ms(80)), Some(now.saturating_add(Duration::from_millis(140))));
}

#[test]
fn due_before_the_clock_origin_saturates_after_delay() {
	let clock = Producer::new(Duration::from_millis(250));
	let video = clock.track(Kind::Video);
	video.received(ms(300), Instant::ZERO);
	assert_eq!(
		clock.due(ms(200)),
		Some(Instant::ZERO.saturating_add(Duration::from_millis(150)))
	);
	assert_eq!(clock.due(ms(0)), Some(Instant::ZERO));
	let due = clock.due(ms(200)).unwrap();
	assert_eq!(clock.consume().position(due), Some(Duration::from_millis(200)));
}

/// The required decoupling: audio stalled by congestion arrives late, which
/// neither holds video back nor moves it, while both share one schedule in
/// the steady state.
#[test]
fn stalled_audio_no_longer_holds_video() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let audio = clock.track(Kind::Audio);
	let video = clock.track(Kind::Video);
	audio.received(ms(0), start);
	video.received(ms(0), start);
	let steady = clock.due(ms(1_000));
	assert_eq!(
		steady,
		Some(start.saturating_add(DELAY).saturating_add(Duration::from_secs(1)))
	);

	// Video keeps arriving on time while audio stalls for 500ms, then audio
	// lands in a late burst and resets its timeline on a fresh sink.
	for frame in 1..=25 {
		let at = start.saturating_add(Duration::from_millis(frame * 40));
		assert!(!video.received(ms(frame * 40), at));
	}
	let resumed = start.saturating_add(Duration::from_millis(1_000));
	for frame in 0..25 {
		assert!(!audio.received(ms(500 + frame * 20), resumed), "late audio moved video");
	}
	audio.reset();
	assert!(!audio.received(ms(1_000), resumed.saturating_add(Duration::from_millis(100))));
	assert_eq!(clock.due(ms(1_000)), steady, "stalled audio held video");
}

/// A video tune-in burst is the live edge: nothing owns the schedule, so it
/// moves every track onto it, audio included.
#[test]
fn a_video_burst_moves_audio_onto_the_live_edge() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let audio = clock.track(Kind::Audio);
	let video = clock.track(Kind::Video);
	audio.received(ms(1_000), start);
	assert!(video.received(ms(4_000), start));
	assert_eq!(clock.due(ms(4_000)), Some(start.saturating_add(DELAY)));
}

/// A track that resets gives up its arrivals: the schedule falls back to the
/// earliest track left, and with none left the next frame anchors afresh.
#[test]
fn a_reset_hands_the_schedule_to_the_tracks_left() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let audio = clock.track(Kind::Audio);
	let video = clock.track(Kind::Video);
	video.received(ms(0), start);
	// Audio runs 30ms ahead of video, so it holds the schedule.
	audio.received(ms(30), start);
	assert_eq!(clock.due(ms(30)), Some(start.saturating_add(DELAY)));

	audio.reset();
	assert_eq!(
		clock.due(ms(30)),
		Some(start.saturating_add(DELAY).saturating_add(Duration::from_millis(30)))
	);

	video.reset();
	assert_eq!(clock.due(ms(30)), None);
	let now = start.saturating_add(Duration::from_secs(5));
	audio.received(ms(500), now);
	assert_eq!(clock.due(ms(500)), Some(now.saturating_add(DELAY)));

	// The last track to go leaves its schedule for what it queued, until
	// another anchors afresh.
	drop(audio);
	assert_eq!(clock.due(ms(500)), Some(now.saturating_add(DELAY)));
	let later = now.saturating_add(Duration::from_secs(5));
	video.received(ms(0), later);
	assert_eq!(clock.due(ms(0)), Some(later.saturating_add(DELAY)));
}

/// Playback holds the deepest target a live track asks for, and the default
/// while none asks.
#[test]
fn the_delay_is_the_largest_target_held() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let audio = clock.track(Kind::Audio);
	let video = clock.track(Kind::Video);
	video.received(ms(0), start);
	assert_eq!(reader.delay(), DELAY);

	assert!(audio.set_delay(Delay {
		network: Duration::from_millis(60),
		extra: Duration::ZERO
	}));
	assert_eq!(reader.delay(), Duration::from_millis(60));
	assert_eq!(clock.due(ms(0)), Some(start.saturating_add(Duration::from_millis(60))));
	assert!(video.set_delay(Delay {
		network: Duration::from_millis(80),
		extra: Duration::ZERO
	}));
	assert!(
		!audio.set_delay(Delay {
			network: Duration::from_millis(70),
			extra: Duration::ZERO
		}),
		"a shallower target moved the delay"
	);
	assert_eq!(reader.delay(), Duration::from_millis(80));

	drop(video);
	assert_eq!(reader.delay(), Duration::from_millis(70));
	drop(audio);
	assert_eq!(reader.delay(), DELAY);
}

#[test]
fn presentation_selects_due_frames_on_the_current_schedule() {
	let clock = Producer::new(Duration::from_millis(40));
	let reader = clock.consume();
	let audio = clock.track(Kind::Audio);
	let video = clock.track(Kind::Video);
	let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
	video.received(ms(0), now);
	let frames = [ms(0), ms(20), ms(40)];
	assert_eq!(reader.present(frames, now), None);
	assert_eq!(
		reader.present(frames, now.saturating_add(Duration::from_millis(60))),
		Some(1)
	);
	// Audio arrives 40ms ahead; stale video deadlines no longer apply.
	audio.received(ms(40), now);
	assert_eq!(reader.present(frames, now), Some(0));
	assert_eq!(
		reader.present(frames, now.saturating_add(Duration::from_millis(39))),
		Some(1)
	);
	assert_eq!(
		reader.present(frames, now.saturating_add(Duration::from_millis(40))),
		Some(2)
	);
	// Neither a stall nor a future-only queue invents a new picture.
	assert_eq!(reader.present([], now.saturating_add(Duration::from_secs(1))), None);
	assert_eq!(
		reader.present([ms(200)], now.saturating_add(Duration::from_millis(100))),
		None
	);
}

/// A second track of one kind, such as another audio rendition, holds its own place: its
/// reset, target, and drop leave the first's untouched.
#[test]
fn tracks_of_one_kind_keep_their_own_places() {
	let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let first = clock.track(Kind::Audio);
	first.received(ms(0), now);
	first.set_delay(Delay {
		network: Duration::from_millis(500),
		extra: Duration::ZERO,
	});

	let second = clock.track(Kind::Audio);
	second.set_delay(Delay {
		network: Duration::from_millis(100),
		extra: Duration::ZERO,
	});
	assert_eq!(reader.delay(), Duration::from_millis(500), "the larger target holds");
	second.reset();
	assert_eq!(
		reader.due(ms(0)),
		Some(now.saturating_add(Duration::from_millis(500))),
		"the first track's anchor survives the second's reset"
	);
	drop(second);
	assert_eq!(reader.delay(), Duration::from_millis(500));
	assert_eq!(reader.due(ms(0)), Some(now.saturating_add(Duration::from_millis(500))));
}

#[test]
fn replacing_a_broadcast_isolates_its_old_update_handles() {
	let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let previous = clock.clone();
	let old = clock.track(Kind::Audio);
	let clock = clock.reset(DELAY);
	let audio = clock.track(Kind::Audio);
	audio.received(ms(0), now);
	// A JoinSet abort can leave these updates and drops until after the new track started.
	old.received(ms(10_000), now);
	drop(old);
	previous.track(Kind::Audio).received(ms(10_000), now);
	assert_eq!(reader.due(ms(0)), Some(now.saturating_add(DELAY)));
}

/// Counts the wakes a parked poll receives.
struct Wakes(std::sync::atomic::AtomicUsize);

impl std::task::Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	}
}

impl Wakes {
	fn waiter() -> (Arc<Self>, kio::Waiter) {
		let wakes = Arc::new(Self(Default::default()));
		let waiter = kio::Waiter::new(std::task::Waker::from(wakes.clone()));
		(wakes, waiter)
	}

	fn count(&self) -> usize {
		self.0.load(std::sync::atomic::Ordering::Relaxed)
	}
}

/// Parks a waiter on the current schedule, applies `change`, and checks that
/// the waiter woke and resolved to the schedule the change left behind.
fn wakes_on(reader: &Consumer, change: impl FnOnce()) -> Schedule {
	let seen = reader.schedule();
	let (wakes, waiter) = Wakes::waiter();
	assert!(reader.poll_changed(&waiter, seen).is_pending());
	change();
	assert!(wakes.count() > 0, "the change left the waiter asleep");
	let Poll::Ready(moved) = reader.poll_changed(&waiter, seen) else {
		panic!("the change did not resolve the wait");
	};
	assert_ne!(moved, seen);
	assert_eq!(moved, reader.schedule());
	moved
}

/// Every way a due time can move wakes a parked reader.
#[test]
fn the_change_waiter_wakes_on_every_schedule_move() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let audio = clock.track(Kind::Audio);
	let video = clock.track(Kind::Video);

	let anchored = wakes_on(&reader, || assert!(video.received(ms(0), start)));
	assert_eq!(anchored.due(ms(0)), Some(start.saturating_add(DELAY)));

	// Audio arrives 20ms ahead of video's schedule and re-pins it.
	let pinned = wakes_on(&reader, || {
		assert!(audio.received(ms(40), start.saturating_add(Duration::from_millis(20))))
	});
	assert_eq!(
		pinned.due(ms(40)),
		Some(start.saturating_add(Duration::from_millis(20) + DELAY))
	);

	let deeper = wakes_on(&reader, || {
		assert!(video.set_delay(Delay {
			network: Duration::from_millis(300),
			extra: Duration::ZERO
		}))
	});
	assert_eq!(deeper.delay(), Duration::from_millis(300));

	// Releasing the deepest target falls back to the default delay.
	let shallower = wakes_on(&reader, || drop(video));
	assert_eq!(shallower.delay(), DELAY);

	// The only anchored track breaks its timeline: nothing is scheduled.
	let reset = wakes_on(&reader, || audio.reset());
	assert_eq!(reset.due(ms(0)), None);

	// A producer reset onto a clock with another delay moves readers onto it.
	let replaced = wakes_on(&reader, || drop(clock.reset(Duration::from_millis(250))));
	assert_eq!(replaced.delay(), Duration::from_millis(250));
}

/// A wait resolves only when a due time moves, not on every signal the
/// clock raises.
#[test]
fn the_change_waiter_ignores_what_leaves_the_schedule_alone() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let audio = clock.track(Kind::Audio);
	let video = clock.track(Kind::Video);
	video.received(ms(0), start);
	assert!(audio.set_delay(Delay {
		network: Duration::from_millis(200),
		extra: Duration::ZERO
	}));

	let seen = reader.schedule();
	let (wakes, waiter) = Wakes::waiter();
	assert!(reader.poll_changed(&waiter, seen).is_pending());

	// A late arrival and a shallower target raise no signal at all.
	assert!(!video.received(ms(40), start.saturating_add(Duration::from_millis(60))));
	assert!(!video.set_delay(Delay {
		network: Duration::from_millis(150),
		extra: Duration::ZERO
	}));
	assert_eq!(wakes.count(), 0, "an unmoved schedule woke the waiter");

	// A target that moves and moves back before the reader looks is no change.
	assert!(audio.set_delay(Delay {
		network: Duration::from_millis(400),
		extra: Duration::ZERO
	}));
	assert!(audio.set_delay(Delay {
		network: Duration::from_millis(200),
		extra: Duration::ZERO
	}));
	assert!(reader.poll_changed(&waiter, seen).is_pending());

	// The reference passing to another anchor on the same line, as the track
	// holding it goes and then as the last one leaves its schedule behind,
	// moves no due time.
	let data = clock.track(Kind::Data);
	assert!(!data.received(ms(40), start.saturating_add(Duration::from_millis(40))));
	drop(video);
	assert!(reader.poll_changed(&waiter, seen).is_pending());
	drop(data);
	assert!(reader.poll_changed(&waiter, seen).is_pending());
}

/// A producer reset onto a clock that schedules the same way leaves the
/// reader waiting, now on the new clock.
#[test]
fn the_change_waiter_follows_a_producer_reset() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let seen = reader.schedule();
	let (wakes, waiter) = Wakes::waiter();
	assert!(reader.poll_changed(&waiter, seen).is_pending());

	let clock = clock.reset(DELAY);
	assert!(wakes.count() > 0, "the reset left the reader on the old clock");
	assert!(reader.poll_changed(&waiter, seen).is_pending());

	let woken = wakes.count();
	let video = clock.track(Kind::Video);
	assert!(video.received(ms(0), start));
	assert!(wakes.count() > woken, "the reader still waits on the old clock");
	assert_eq!(reader.poll_changed(&waiter, seen), Poll::Ready(reader.schedule()));
}

/// A stale clone's reset replaces the clock readers follow, not its own, and
/// wakes them on that one.
#[test]
fn the_change_waiter_follows_a_stale_clone_reset() {
	let clock = Producer::new(DELAY);
	let stale = clock.clone();
	let reader = clock.consume();
	let _current = clock.reset(DELAY);
	let seen = reader.schedule();
	let (wakes, waiter) = Wakes::waiter();
	assert!(reader.poll_changed(&waiter, seen).is_pending());

	let replaced = stale.reset(Duration::from_millis(300));
	assert!(wakes.count() > 0, "the reset left the reader on the clock it replaced");
	let Poll::Ready(moved) = reader.poll_changed(&waiter, seen) else {
		panic!("the reset did not resolve the wait");
	};
	assert_eq!(moved.delay(), Duration::from_millis(300));
	drop(replaced);
}

/// One move wakes every reader of the clock, clones and separate consumers alike.
#[test]
fn the_change_waiter_wakes_every_reader() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let clock = Producer::new(DELAY);
	let first = clock.consume();
	let readers = [first.clone(), first, clock.consume()];
	let video = clock.track(Kind::Video);
	let seen = readers[0].schedule();
	let waiters: Vec<_> = readers
		.iter()
		.map(|reader| {
			let (wakes, waiter) = Wakes::waiter();
			assert!(reader.poll_changed(&waiter, seen).is_pending());
			(wakes, waiter)
		})
		.collect();

	video.received(ms(0), start);
	for (reader, (wakes, waiter)) in readers.iter().zip(&waiters) {
		assert!(wakes.count() > 0, "a reader slept through the move");
		assert_eq!(reader.poll_changed(waiter, seen), Poll::Ready(reader.schedule()));
	}
}

/// Dropping a wait loses nothing: a move made while no wait is pending
/// resolves the next one at once.
#[kio::test]
async fn a_dropped_change_wait_keeps_the_move() {
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let video = clock.track(Kind::Video);
	video.received(ms(0), kio::clock::now());
	let seen = reader.schedule();
	{
		let mut wait = std::pin::pin!(reader.changed(seen));
		assert!(futures::poll!(wait.as_mut()).is_pending());
	}

	assert!(video.set_delay(Delay {
		network: Duration::from_millis(300),
		extra: Duration::ZERO
	}));
	let moved = reader.changed(seen).await;
	assert_eq!(moved.delay(), Duration::from_millis(300));
	assert_eq!(moved, reader.schedule());
}

/// A presenter asleep on a picture's due time wakes when the delay drops,
/// and presents at the new due time instead of the one it slept on.
#[kio::test]
async fn a_presenter_reschedules_when_the_delay_moves() {
	use futures::future::{Either, select};

	let clock = Producer::new(Duration::from_millis(500));
	let reader = clock.consume();
	let video = clock.track(Kind::Video);
	let start = kio::clock::now();
	video.received(ms(0), start);

	let present = async {
		let mut schedule = reader.schedule();
		loop {
			let due = schedule.due(ms(0)).expect("anchored");
			let sleep = std::pin::pin!(kio::clock::sleep_until(due));
			let moved = std::pin::pin!(reader.changed(schedule));
			match select(sleep, moved).await {
				Either::Left(_) => return kio::clock::now(),
				Either::Right((moved, _)) => schedule = moved,
			}
		}
	};
	let lower = async {
		kio::clock::sleep(Duration::from_millis(100)).await;
		assert!(video.set_delay(Delay {
			network: Duration::from_millis(200),
			extra: Duration::ZERO
		}));
	};
	let (presented, ()) = futures::join!(present, lower);
	assert_eq!(presented, start.saturating_add(Duration::from_millis(200)));
}

#[test]
fn measured_delay_moves_the_schedule_until_reset_or_handoff() {
	for reset_video in [true, false] {
		let clock = Producer::new(DELAY);
		let audio = clock.track(Kind::Audio);
		let video = clock.track(Kind::Video);
		video.set_delay(Delay {
			network: DELAY,
			extra: Duration::ZERO,
		});
		audio.received(ms(0), Instant::ZERO);
		video.received(ms(0), Instant::ZERO.saturating_add(Duration::from_millis(50)));
		assert!(video.received(ms(2000), Instant::ZERO.saturating_add(Duration::from_millis(2050))));
		assert_eq!(clock.consume().delay(), Duration::from_millis(150));
		if reset_video {
			video.reset();
		} else {
			drop(audio);
		}
		assert_eq!(clock.consume().delay(), DELAY);
	}
}

#[test]
fn video_eases_only_the_stretchable_part_of_a_rise() {
	let d = Duration::from_millis;
	// Sounding stretch bound, device rise, network rise, part eased.
	for (stretch, device, network, eased) in [
		(None, 250, 0, 250),
		(None, 0, 500, 500),
		(None, 0, 501, 0),
		(Some(0), 250, 0, 0),
		(Some(200), 250, 0, 0),
		(Some(200), 250, 90, 90),
		(Some(0), 0, 90, 0),
		(Some(200), 0, 200, 200),
		(Some(200), 0, 201, 0),
		(Some(600), 0, 501, 0),
	] {
		let mut time = kio::clock::Manual::new();
		let clock = Producer::new(DELAY);
		let reader = clock.consume();
		let video = clock.track(Kind::Video);
		let audio = clock.track(Kind::Audio);
		video.received(ms(0), time.now());
		// Place timestamp zero on the playhead immediately after the
		// device step, when the remaining rise starts slowing the picture.
		let target = time.now().saturating_add(DELAY + d(device + network));
		time.advance(DELAY + d(device + network - eased));
		if let Some(stretch) = stretch {
			audio.set_sounding(d(stretch), time.now().saturating_add(DELAY));
		}
		audio.set_estimated_delay(
			Delay {
				network: DELAY + d(network),
				extra: d(device),
			},
			d(device),
			time.now(),
		);
		let schedule = reader.video();
		let mut previous = time.now();
		assert_eq!(schedule.due(ms(0)), Some(previous));
		for frame in 1..=130 {
			let timestamp = ms(frame * 36);
			let audio_due = target.saturating_add(d(frame * 36));
			assert_eq!(reader.due(timestamp), Some(audio_due));
			assert_eq!(reader.position(audio_due), Some(d(frame * 36)));
			let due = schedule.due(timestamp).unwrap();
			assert_eq!(due, previous.saturating_add(d(40)).min(audio_due));
			assert_eq!(reader.present_video([timestamp], due), Some(0));
			assert_eq!(reader.present_video([timestamp], previous), None);
			previous = due;
		}
		assert_eq!(Some(previous), reader.due(ms(130 * 36)));
	}
}

#[test]
fn cold_join_retargets_from_the_picture_on_screen_and_reset_wakes_video() {
	for stretch in [Duration::ZERO, DELAY] {
		let mut time = kio::clock::Manual::new();
		let clock = Producer::new(DELAY);
		let reader = clock.consume();
		let video = clock.track(Kind::Video);
		let audio = clock.track(Kind::Audio);
		video.received(ms(0), time.now());
		time.advance(DELAY);
		let change = |update: &dyn Fn()| {
			let seen = reader.video();
			let (wakes, waiter) = Wakes::waiter();
			assert!(reader.poll_video_changed(&waiter, seen).is_pending());
			update();
			assert!(wakes.count() > 0);
			assert_eq!(reader.poll_video_changed(&waiter, seen), Poll::Ready(reader.video()));
		};
		change(&|| {
			audio.set_estimated_delay(
				Delay {
					network: DELAY * 2,
					extra: Duration::ZERO,
				},
				Duration::ZERO,
				time.now(),
			);
		});
		audio.set_sounding(stretch, time.now().saturating_add(LASTING));
		time.advance(DELAY * 5);
		let next = ms(486);
		let due = time.now().saturating_add(Duration::from_millis(40));
		assert_eq!(reader.video().due(next), Some(due));
		change(&|| {
			audio.set_estimated_delay(
				Delay {
					network: DELAY * 2,
					extra: DELAY * 2,
				},
				DELAY * 2,
				time.now(),
			);
		});
		assert_eq!(reader.video().due(next), Some(due));
		let target = reader.schedule();
		audio.reset();
		assert_eq!(reader.schedule(), target);
		assert_eq!(reader.video().due(next), Some(due));
		change(&|| video.reset());
		assert_eq!(reader.video().due(next), None);
		video.received(ms(0), time.now());
		assert_eq!(reader.video().due(next), reader.due(next));
	}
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
fn overlapping_audio_renditions_share_the_device_step() {
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let video = clock.track(Kind::Video);
	let audio = clock.track(Kind::Audio);
	let mut time = kio::clock::Manual::new();
	let output = Duration::from_millis(250);
	let delay = Delay {
		network: DELAY,
		extra: output,
	};
	audio.set_estimated_delay(delay, output, time.now());
	audio.set_sounding(DELAY, time.now().saturating_add(LASTING));
	video.received(ms(0), time.now());
	time.advance(DELAY + output);
	let next = clock.track(Kind::Audio);
	assert!(!next.set_estimated_delay(delay, output, time.now()));
	assert_eq!(reader.video().due(ms(0)), Some(time.now()));
	let higher = Delay {
		network: DELAY * 2,
		extra: output,
	};
	next.set_estimated_delay(higher, output, time.now());
	drop(audio);
	assert_eq!(
		reader.video().due(ms(36)),
		time.now().checked_add(Duration::from_millis(40))
	);
	assert_eq!(reader.due(ms(36)), time.now().checked_add(Duration::from_millis(136)));
	let seen = reader.video();
	let (wakes, waiter) = Wakes::waiter();
	assert!(reader.poll_video_changed(&waiter, seen).is_pending());
	next.set_delay(higher);
	assert!(wakes.count() > 0);
	assert_eq!(reader.video().due(ms(36)), reader.due(ms(36)));
}

#[test]
fn a_lower_estimate_above_the_playhead_keeps_easing() {
	let d = Duration::from_millis;
	for stretch in [Duration::ZERO, d(200)] {
		let clock = Producer::new(DELAY);
		let reader = clock.consume();
		let video = clock.track(Kind::Video);
		let audio = clock.track(Kind::Audio);
		let mut time = kio::clock::Manual::new();
		video.received(ms(0), time.now());
		time.advance(DELAY);
		let target = |network| Delay {
			network: d(network),
			extra: d(250),
		};
		audio.set_estimated_delay(target(120), d(250), time.now());
		audio.set_sounding(stretch, time.now().saturating_add(LASTING));
		time.advance(d(1500));
		let old = clock.track(Kind::Audio);
		old.set_estimated_delay(target(105), d(250), time.now());
		audio.set_estimated_delay(target(100), d(250), time.now());
		assert_eq!(reader.delay(), d(355));
		assert_eq!(reader.video().due(ms(1386)), time.now().checked_add(d(40)));
		drop(old);
		assert_eq!(reader.delay(), d(350));
		for frame in 0..=25 {
			assert_eq!(reader.video().due(ms(1350 + frame * 36)), Some(time.now()));
			time.advance(d(40));
		}
		audio.set_estimated_delay(
			Delay {
				network: d(200),
				extra: Duration::ZERO,
			},
			Duration::ZERO,
			time.now(),
		);
		assert_eq!(reader.video().due(ms(2500)), reader.due(ms(2500)));
	}
}

#[test]
fn a_video_only_switch_keeps_easing() {
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let mut time = kio::clock::Manual::new();
	let hold = |track: &Track, network, now| {
		let delay = Delay {
			network,
			extra: Duration::ZERO,
		};
		track.set_estimated_delay(delay, Duration::ZERO, now)
	};
	let old = clock.track(Kind::Video);
	hold(&old, DELAY, time.now());
	old.received(ms(0), time.now());
	time.advance(DELAY);

	// The replacement asks for its delay before its first arrival, then the old track goes.
	let next = clock.track(Kind::Video);
	assert!(hold(&next, DELAY * 3, time.now()));
	drop(old);
	assert_eq!(reader.delay(), DELAY * 3);
	for frame in 0..=50 {
		assert_eq!(reader.video().due(ms(frame * 36)), Some(time.now()));
		time.advance(Duration::from_millis(40));
		if frame == 5 {
			next.received(ms(340), time.now());
		}
	}
	assert_eq!(reader.video().due(ms(51 * 36)), reader.due(ms(51 * 36)));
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

#[test]
fn a_new_timeline_ends_the_rise() {
	let clock = Producer::new(DELAY);
	let reader = clock.consume();
	let video = clock.track(Kind::Video);
	let audio = clock.track(Kind::Audio);
	let mut time = kio::clock::Manual::new();
	audio.received(ms(0), time.now());
	video.received(ms(5000), time.now());
	time.advance(DELAY);
	audio.set_estimated_delay(
		Delay {
			network: DELAY * 2,
			extra: Duration::ZERO,
		},
		Duration::ZERO,
		time.now(),
	);
	assert_ne!(reader.video().due(ms(5010)), reader.due(ms(5010)));
	// Without video, the clock falls back to audio five seconds behind it.
	drop(video);
	assert_eq!(reader.video().due(ms(36)), reader.due(ms(36)));
}

#[test]
fn audio_that_ran_dry_does_not_bound_a_rise() {
	for dry in [true, false] {
		let clock = Producer::new(DELAY);
		let reader = clock.consume();
		let video = clock.track(Kind::Video);
		let audio = clock.track(Kind::Audio);
		let mut time = kio::clock::Manual::new();
		video.received(ms(0), time.now());
		audio.set_sounding(DELAY, time.now().saturating_add(if dry { DELAY } else { DELAY * 2 }));
		time.advance(DELAY);
		video.set_estimated_delay(
			Delay {
				network: DELAY * 4,
				extra: Duration::ZERO,
			},
			Duration::ZERO,
			time.now(),
		);
		let eased = time.now().checked_add(Duration::from_millis(40));
		assert_eq!(reader.video().due(ms(36)), if dry { eased } else { reader.due(ms(36)) });
	}
}
