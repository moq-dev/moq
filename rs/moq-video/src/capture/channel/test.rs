use super::*;
use crate::frame::I420;

/// A throwaway frame tagged via its width, so a test can identify which frame
/// `recv` returned without building real pixel data.
fn frame(id: u32) -> Surface {
	Surface::I420(I420 {
		width: id,
		height: 2,
		data: Vec::new(),
		color: None,
	})
}

#[tokio::test]
async fn recv_returns_frames_in_order() {
	let chan = FrameChannel::new();
	chan.push(frame(1));
	assert_eq!(chan.recv().await.unwrap().unwrap().surface.width(), 1);
	chan.push(frame(2));
	assert_eq!(chan.recv().await.unwrap().unwrap().surface.width(), 2);
}

#[tokio::test]
async fn slow_consumer_receives_only_the_latest_frame() {
	let chan = FrameChannel::new();
	for id in 1..=6 {
		chan.push(frame(id));
	}
	assert_eq!(chan.recv().await.unwrap().unwrap().surface.width(), 6);
	assert_eq!(chan.skipped(), 5);
}

#[tokio::test]
async fn close_returns_none_after_the_pending_frame() {
	let chan = FrameChannel::new();
	chan.push(frame(1));
	chan.close();
	assert_eq!(chan.recv().await.unwrap().unwrap().surface.width(), 1);
	assert!(chan.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn failure_discards_a_pending_frame_and_surfaces_the_cause() {
	let chan = FrameChannel::new();
	chan.push(frame(1));
	chan.fail(Error::SourceUnavailable("window closed".to_string()));

	assert!(matches!(
		chan.recv().await,
		Err(Error::SourceUnavailable(reason)) if reason == "window closed"
	));
	assert!(chan.recv().await.unwrap().is_none());
}

/// A terminal state set while the consumer is between building its `Notified`
/// and registering it must still wake that consumer, so the wakeup has to
/// leave a permit behind rather than only signalling registered waiters.
#[tokio::test]
async fn closing_retains_a_wakeup_for_a_consumer_that_has_not_parked() {
	let chan = FrameChannel::new();
	// A permit consumed by nobody stands in for the unregistered consumer.
	chan.close();
	chan.notify.notified().await;

	let chan = FrameChannel::new();
	chan.fail(Error::SourceUnavailable("stream stopped".to_string()));
	chan.notify.notified().await;
}

/// Cancelling a parked `recv` (as the encode loop's `select!` does each time a
/// frame loses the race) must not drop a wakeup: a later `recv` still sees the
/// next frame. Frames live in the queue, not the notification, so this holds.
#[tokio::test]
async fn recv_is_cancel_safe() {
	let chan = FrameChannel::new();
	// Poll `recv` to Pending (registering its waker), then cancel it.
	tokio::select! {
		_ = chan.recv() => panic!("no frame pushed yet"),
		_ = std::future::ready(()) => {}
	}
	chan.push(frame(7));
	assert_eq!(chan.recv().await.unwrap().unwrap().surface.width(), 7);
}

#[tokio::test]
async fn timestamp_is_captured_before_queued_delay() {
	let chan = FrameChannel::new();
	let captured = chan.epoch.saturating_add(std::time::Duration::from_millis(12));
	chan.push_at(frame(1), captured);
	assert_eq!(
		chan.recv().await.unwrap().unwrap().timestamp.as_micros().unwrap(),
		12_000
	);
}

#[kio::test]
async fn callback_delay_does_not_move_capture_time() {
	let chan = FrameChannel::new();
	let host = Duration::from_secs(10);
	for (id, pts, delay) in [(1, 20, 0), (2, 40, 40), (3, 90, 0)] {
		let captured = host + Duration::from_millis(pts);
		let arrived = captured + Duration::from_millis(delay);
		kio::clock::sleep_until(chan.epoch.saturating_add(arrived - host)).await;
		chan.push_at(frame(id), captured_at(Some(captured), Some(arrived), Instant::now()));
		assert_eq!(next(&chan).await, (id, u128::from(pts)));
	}
}

#[kio::test]
async fn camera_pts_cannot_rewind_after_arrival_fallback() {
	let chan = FrameChannel::new();
	kio::clock::sleep(Duration::from_millis(50)).await;
	let now = Instant::now();
	let host = Some(Duration::from_secs(10));
	chan.push_at(frame(1), captured_at(None, host, now));
	assert_eq!(next(&chan).await, (1, 50));
	for (id, pts) in [(2, 9_960), (3, 9_960), (4, 9_950)] {
		chan.push_at(frame(id), captured_at(Some(Duration::from_millis(pts)), host, now));
		let frame = chan.recv().await.unwrap().unwrap();
		assert_eq!(frame.timestamp.as_micros().unwrap(), 50_000 + u128::from(id - 1));
	}
}

#[test]
fn invalid_host_times_fall_back_to_arrival() {
	let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let early = Some(Duration::from_secs(1));
	let late = Some(Duration::from_secs(3));
	assert_eq!(captured_at(early, None, now), now);
	assert_eq!(captured_at(late, early, now), now);
	assert_eq!(captured_at(early, late, now), now);
}

#[test]
fn live_pts_can_look_back_as_far_as_the_first_frame_wait() {
	let now = Instant::ZERO.saturating_add(Duration::from_secs(60));
	let pts = Some(Duration::ZERO);
	assert_eq!(
		now - captured_at(pts, Some(FIRST_FRAME_TIMEOUT), now),
		FIRST_FRAME_TIMEOUT
	);
	let stale = FIRST_FRAME_TIMEOUT + Duration::from_nanos(1);
	assert_eq!(captured_at(pts, Some(stale), now), now);
}

#[tokio::test]
async fn native_timestamps_keep_deltas_without_exposing_the_device_epoch() {
	let chan = FrameChannel::new();
	let first_source = Timestamp::from_micros(9_000_000).unwrap();
	chan.push_native(frame(1), first_source);
	let first = chan.recv().await.unwrap().unwrap().timestamp;
	chan.push_native(frame(2), Timestamp::from_micros(9_033_367).unwrap());
	let second = chan.recv().await.unwrap().unwrap().timestamp;
	assert_eq!(second.as_micros().unwrap() - first.as_micros().unwrap(), 33_367);
	assert!(first.as_micros().unwrap() < 9_000_000);
}

/// A device clock that restarts at zero mid-stream must not rewind the stream's
/// timeline: the sample re-anchors to arrival and the device's spacing resumes from there.
#[tokio::test]
async fn native_timestamps_reanchor_when_the_device_clock_restarts() {
	let chan = FrameChannel::new();
	let us = |micros| Timestamp::from_micros(micros).unwrap();
	let at = |millis| chan.epoch.saturating_add(std::time::Duration::from_millis(millis));

	chan.push_native_at(frame(1), us(0), at(0));
	// Real time passes with the device clock, so the mapping stays at arrival.
	chan.push_native_at(frame(2), us(20_000), at(20));
	assert_eq!(
		chan.recv().await.unwrap().unwrap().timestamp.as_micros().unwrap(),
		20_000
	);

	chan.push_native_at(frame(3), us(0), at(25));
	let restarted = chan.recv().await.unwrap().unwrap().timestamp;
	assert_eq!(restarted.as_micros().unwrap(), 25_000, "re-anchored to arrival");

	chan.push_native_at(frame(4), us(33_000), at(58));
	let next = chan.recv().await.unwrap().unwrap().timestamp;
	assert_eq!(next.as_micros().unwrap() - restarted.as_micros().unwrap(), 33_000);
}

/// A backlog drained faster than real time maps ahead of arrival, so a device
/// clock restart during the drain must re-anchor above the last delivered
/// timestamp rather than at arrival.
#[tokio::test]
async fn native_timestamps_reanchor_above_a_fast_drain() {
	let chan = FrameChannel::new();
	let us = |micros| Timestamp::from_micros(micros).unwrap();
	let at = |millis| chan.epoch.saturating_add(std::time::Duration::from_millis(millis));

	chan.push_native_at(frame(1), us(0), at(0));
	chan.push_native_at(frame(2), us(40_000), at(1));
	let drained = chan.recv().await.unwrap().unwrap().timestamp;
	assert_eq!(drained.as_micros().unwrap(), 40_000);

	chan.push_native_at(frame(3), us(0), at(2));
	let restarted = chan.recv().await.unwrap().unwrap().timestamp;
	assert!(restarted > drained, "{restarted:?} rewound behind {drained:?}");

	chan.push_native_at(frame(4), us(33_000), at(3));
	let next = chan.recv().await.unwrap().unwrap().timestamp;
	assert_eq!(
		next.as_micros().unwrap() - restarted.as_micros().unwrap(),
		33_000,
		"the device's spacing resumes"
	);
}

/// A device clock that jumps to the last representable timestamp leaves no room
/// for a later re-anchor, which must end the stream with an error rather than
/// panic the pump thread and leave the consumer parked.
#[tokio::test]
async fn a_device_clock_at_the_end_of_the_timeline_fails_the_stream() {
	let chan = FrameChannel::new();
	let us = |micros| Timestamp::from_micros(micros).unwrap();
	let at = |millis| chan.epoch.saturating_add(std::time::Duration::from_millis(millis));

	chan.push_native_at(frame(1), us(0), at(0));
	chan.push_native_at(frame(2), us((1 << 61) - 1), at(1));
	chan.push_native_at(frame(3), us(0), at(2));

	assert!(matches!(chan.recv().await, Err(Error::TimeOverflow(_))));
	assert!(chan.recv().await.unwrap().is_none());
}

/// A driver that reports one constant timestamp must not stamp every frame
/// identically: each sample falls back to its arrival.
#[tokio::test]
async fn a_stalled_device_clock_falls_back_to_arrival() {
	let chan = FrameChannel::new();
	let constant = Timestamp::from_micros(0).unwrap();
	let at = |millis| chan.epoch.saturating_add(std::time::Duration::from_millis(millis));

	chan.push_native_at(frame(1), constant, at(0));
	let first = chan.recv().await.unwrap().unwrap().timestamp;
	chan.push_native_at(frame(2), constant, at(5));
	let second = chan.recv().await.unwrap().unwrap().timestamp;
	assert!(second > first, "a stalled device clock repeated {first:?}");
	assert_eq!(second.as_micros().unwrap(), 5_000);
}

/// The frame `recv` returns, as (id, timestamp in milliseconds).
async fn next(chan: &FrameChannel) -> (u32, u128) {
	let frame = chan.recv().await.unwrap().unwrap();
	(frame.surface.width(), frame.timestamp.as_micros().unwrap() / 1_000)
}

/// Whether `recv` returns anything within `wait`.
async fn quiet(chan: &FrameChannel, wait: std::time::Duration) -> bool {
	kio::clock::timeout(wait, chan.recv()).await.is_err()
}

#[tokio::test(start_paused = true)]
async fn a_still_source_repeats_at_the_floor_not_its_frame_rate() {
	let chan = FrameChannel::repeating(std::time::Duration::from_millis(16));
	chan.push(frame(1));
	assert_eq!(next(&chan).await, (1, 0));
	for repeat in 1..=4 {
		assert_eq!(next(&chan).await, (1, repeat * 250));
	}
}

#[tokio::test(start_paused = true)]
async fn changes_keep_their_cadence_and_postpone_the_repeat() {
	let chan = FrameChannel::repeating(std::time::Duration::from_millis(33));
	for step in 0..10 {
		chan.push(frame(step));
		assert_eq!(next(&chan).await, (step, u128::from(step) * 33));
		tokio::time::advance(std::time::Duration::from_millis(33)).await;
	}
	// The last change was at 297 ms, so its repeat waits until 547 ms.
	assert_eq!(next(&chan).await, (9, 547));
}

/// A repeating channel holds a change that comes early until its slot, where a
/// newer one replaces it, so a burst's last change goes out, then repeats.
/// Only a frame replaced after its slot came counts as skipped.
#[tokio::test(start_paused = true)]
async fn a_repeating_channel_keeps_the_last_change_of_a_burst() {
	let chan = FrameChannel::repeating(std::time::Duration::from_millis(100));
	chan.push(frame(1));
	assert_eq!(next(&chan).await, (1, 0));
	tokio::time::advance(std::time::Duration::from_millis(10)).await;
	chan.push(frame(2));
	tokio::time::advance(std::time::Duration::from_millis(30)).await;
	chan.push(frame(3));
	assert!(
		quiet(&chan, std::time::Duration::from_millis(50)).await,
		"returned before its slot"
	);
	assert_eq!(next(&chan).await, (3, 40));
	assert_eq!(
		kio::clock::Instant::now()
			.saturating_duration_since(chan.epoch)
			.as_millis(),
		100
	);
	assert_eq!(chan.skipped(), 0, "a frame held for its slot was not missed");
	assert_eq!(next(&chan).await, (3, 350));
	// Past its slot, a frame the consumer has not reached is missed when replaced.
	tokio::time::advance(std::time::Duration::from_millis(200)).await;
	chan.push(frame(4));
	chan.push(frame(5));
	assert_eq!(chan.skipped(), 1);
	assert_eq!(next(&chan).await.0, 5);
}

/// A repeating channel that ends still hands over the frame waiting for its slot.
#[tokio::test(start_paused = true)]
async fn a_repeating_channel_hands_over_its_waiting_frame_on_close() {
	let chan = FrameChannel::repeating(std::time::Duration::from_millis(100));
	chan.push(frame(1));
	next(&chan).await;
	chan.push(frame(2));
	chan.close();
	assert!(quiet(&chan, Duration::from_millis(99)).await);
	assert_eq!(next(&chan).await.0, 2);
	assert!(chan.recv().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_source_slower_than_the_floor_repeats_at_its_own_interval() {
	let chan = FrameChannel::repeating(std::time::Duration::from_secs(1));
	chan.push(frame(1));
	next(&chan).await;
	assert_eq!(next(&chan).await, (1, 1_000));
}

/// The encode loop cancels `recv` whenever demand or the bitrate target moves,
/// which must not push the repeat back.
#[tokio::test(start_paused = true)]
async fn a_cancelled_recv_keeps_the_repeat_due() {
	let chan = FrameChannel::repeating(std::time::Duration::from_millis(33));
	chan.push(frame(1));
	next(&chan).await;
	for _ in 0..4 {
		assert!(quiet(&chan, std::time::Duration::from_millis(60)).await);
	}
	assert_eq!(next(&chan).await, (1, 250));
}

#[tokio::test(start_paused = true)]
async fn a_forgotten_picture_waits_for_the_next_change() {
	let chan = FrameChannel::repeating(std::time::Duration::from_millis(33));
	chan.push(frame(1));
	next(&chan).await;
	assert_eq!(next(&chan).await, (1, 250));
	// Pushed but not yet read when the source invalidated it.
	chan.push(frame(9));
	chan.forget();
	assert!(quiet(&chan, std::time::Duration::from_secs(5)).await);
	chan.push(frame(2));
	assert_eq!(next(&chan).await, (2, 5_250));
	assert_eq!(next(&chan).await, (2, 5_500));
}

/// A frame captured just before a repeat was stamped, but pushed after it.
#[tokio::test(start_paused = true)]
async fn a_frame_captured_before_a_repeat_goes_after_it() {
	let chan = FrameChannel::repeating(std::time::Duration::from_millis(33));
	chan.push(frame(1));
	next(&chan).await;
	assert_eq!(next(&chan).await, (1, 250));
	chan.push_at(
		frame(2),
		chan.epoch.saturating_add(std::time::Duration::from_millis(240)),
	);
	let late = chan.recv().await.unwrap().unwrap();
	assert_eq!(late.timestamp.as_micros().unwrap(), 250_001);
	// A forgotten picture still keeps the stream from rewinding.
	chan.forget();
	chan.push_at(
		frame(3),
		chan.epoch.saturating_add(std::time::Duration::from_millis(245)),
	);
	assert_eq!(
		chan.recv().await.unwrap().unwrap().timestamp.as_micros().unwrap(),
		250_002
	);
}

#[tokio::test(start_paused = true)]
async fn a_repeating_channel_still_ends() {
	let chan = FrameChannel::repeating(std::time::Duration::from_millis(33));
	chan.push(frame(1));
	next(&chan).await;
	chan.close();
	assert!(chan.recv().await.unwrap().is_none());

	let chan = FrameChannel::repeating(std::time::Duration::from_millis(33));
	chan.push(frame(1));
	next(&chan).await;
	chan.fail(Error::SourceUnavailable("window closed".to_string()));
	assert!(chan.recv().await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_camera_channel_never_repeats() {
	let chan = FrameChannel::new();
	chan.push(frame(1));
	next(&chan).await;
	assert!(quiet(&chan, std::time::Duration::from_secs(5)).await);
}

/// A repeat is the same picture again, which the encoder must still emit as a
/// frame for the player to see the screen as live. Keyframes still come on the
/// join interval, which is measured in time rather than frames.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn repeats_reach_an_active_subscriber() {
	use crate::encode::{Backend, Config, Encoder, Publisher};

	let chan = FrameChannel::repeating(std::time::Duration::from_millis(20));
	chan.push(Surface::I420(I420 {
		width: 320,
		height: 240,
		data: vec![0x80; 320 * 240 * 3 / 2],
		color: None,
	}));
	let mut config = Config::new(320, 240, crate::FrameRate::integer(50));
	config.backend = Backend::Software;
	let mut encoder = Encoder::new(&config).unwrap();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let track = broadcast
		.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = track.subscribe(None);
	let rendition = config.probe().await.unwrap();
	let container = moq_mux::catalog::hang::Wire::try_from(&rendition).unwrap();
	let mut subscriber = moq_mux::container::Consumer::new(subscriber, container);
	let reserved = catalog.reserve().with_interval(config.effective_join());
	let mut producer = Publisher::new(track, reserved, rendition).unwrap();
	assert!(producer.demand().wanted());

	for step in 0..10u128 {
		let frame = chan.recv().await.unwrap().unwrap();
		for encoded in encoder.encode_all(&frame).unwrap() {
			producer.publish(&encoded).unwrap();
		}
		let received = loop {
			if let moq_mux::container::Read::Frame { frame, .. } = subscriber.read().await.unwrap().unwrap() {
				break frame;
			}
		};
		assert_eq!(received.timestamp.as_micros().unwrap(), step * 250_000);
		// The default join is 2 s, eight repeats.
		assert_eq!(received.keyframe, step % 8 == 0, "frame {step}");
	}
}

#[tokio::test(start_paused = true)]
async fn repeats_and_changes_share_one_frame_per_second() {
	let chan = FrameChannel::repeating(crate::FrameRate::integer(1).interval());
	chan.push(frame(0));
	let mut delivered = Vec::new();
	for tick in 0..100 {
		// A new picture just after every other repeat, then another still period.
		if tick % 21 == 11 {
			chan.push_native(frame(tick), chan.now());
		}
		tokio::select! {
			biased;
			(id, _) = next(&chan) => delivered.push(id),
			_ = std::future::ready(()) => {}
		}
		tokio::time::advance(Duration::from_millis(100)).await;
	}
	assert_eq!(delivered.len(), 10, "{delivered:?}");
	assert_eq!(delivered, [0, 0, 11, 11, 32, 32, 53, 53, 74, 74]);
}

/// A millisecond timer wakes just after each fractional deadline. Those
/// fractions must not add up to a whole lost picture on an active display.
#[tokio::test(start_paused = true)]
async fn timer_rounding_does_not_accumulate_at_sixty_fps() {
	let interval = crate::FrameRate::integer(60).interval();
	let chan = FrameChannel::repeating(interval);
	for id in 0..120 {
		let elapsed = chan.epoch.elapsed();
		tokio::time::advance((interval * id).saturating_sub(elapsed)).await;
		chan.push(frame(id));
		let tick = (interval * id).as_nanos().div_ceil(1_000_000);
		tokio::time::advance(Duration::from_millis(tick as u64).saturating_sub(chan.epoch.elapsed())).await;
		tokio::select! {
			biased;
			(actual, _) = next(&chan) => assert_eq!(actual, id),
			_ = std::future::ready(()) => panic!("missed frame {id}"),
		}
	}
}
