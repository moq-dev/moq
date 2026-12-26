use super::*;

#[tokio::test]
async fn live_pace_releases_before_the_report_deadline() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H265]).await;
	let (_broadcast, catalog, pull) = pull(client(server.url()).waiting(10 * WAIT));
	let mut session = within("PLAY", server.accept(0)).await;
	let start = kio::clock::now();
	session.video(0, 0, H265_KEYFRAME).await;
	session.report(0, 0, ntp(wall_now())).await;
	// A frame the host delays past the jitter allowance restarts the window, so pace until it settles.
	let live = async {
		loop {
			kio::clock::sleep(Duration::from_millis(33)).await;
			let elapsed = kio::clock::now().saturating_duration_since(start);
			let pts = u32::try_from(elapsed.as_millis()).unwrap() * 90;
			session.video(0, pts, &[fake::H265_TRAIL]).await;
		}
	};
	tokio::select! {
		() = live => unreachable!("the camera never stops"),
		_ = catalog_with(&catalog, 1, 0) => {}
	}
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
}

/// A stream settles after 250 ms at live pace, and a burst revokes that.
#[test]
fn only_live_pace_settles() {
	// Each sample gives receive time and media time in milliseconds, then expected readiness.
	for (name, samples) in [
		(
			"a second burst while waiting for other streams",
			&[
				(0, 0, false),
				(1, 1000, false),
				(41, 1033, false),
				(251, 1250, true),
				(252, 4000, false),
			][..],
		),
		(
			"a pause between replay bursts",
			&[(0, 0, false), (0, 1000, false), (40, 1033, false), (41, 4000, false)],
		),
		(
			"a replayed GOP's live tail",
			&[(0, 0, false), (5, 1000, false), (254, 1249, false), (255, 1250, true)],
		),
		(
			"arrival jitter around a large keyframe",
			&[(0, 0, false), (1, 33, false), (250, 283, true)],
		),
		(
			// Decode order I P B B at 30 fps. Each B frame arrives after its future reference frame.
			"reordered B frames",
			&[
				(0, 0, false),
				(33, 100, false),
				(67, 33, false),
				(100, 67, false),
				(133, 200, false),
				(167, 133, false),
				(200, 167, false),
				(233, 300, false),
				(267, 233, false),
				(300, 267, false),
				(333, 400, true),
			],
		),
		(
			// Two 1024-sample frames per packet at 16 kHz.
			"aggregated AAC, measured once per packet",
			&[
				(0, 0, false),
				(0, 64, false),
				(128, 128, false),
				(128, 192, false),
				(256, 256, true),
				(256, 320, true),
			],
		),
	] {
		let _clock =
			kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
		let mut stream = test_stream();
		for &(at, pts, expected) in samples {
			let received = kio::clock::Instant::ZERO.saturating_add(Duration::from_millis(at));
			stream.arrived(pts * 90, 90_000, i128::from(at) * 1000, received);
			stream.last = Some((pts * 90, received));
			assert_eq!(live(&stream), expected, "{name}: at {at} ms, PTS {pts} ms");
		}
	}
}

/// Whether `stream` has advanced at live pace for long enough to trust its arrivals.
fn live(stream: &Stream) -> bool {
	let StreamClock::Unplaced { arrivals: Some(a), .. } = stream.clock else {
		panic!("missing arrival")
	};
	a.live
}

/// A stream that pauses, such as motion-triggered video beside continuous audio, returns as far
/// ahead as it paused, which continues the timeline. A camera resetting its RTP clock jumps it.
#[test]
fn only_a_gap_unlike_the_arrivals_is_a_jump() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let mut stream = test_stream();
	let at = kio::clock::Instant::ZERO;
	assert!(!stream.jumped(i64::MAX, 90_000, at), "a first frame");
	let last = 5 * 90_000;
	stream.last = Some((last, at));
	// Milliseconds since the previous frame arrived, and media time since it.
	for (paused, elapsed, jumped) in [
		(0, 10_000, false),
		(0, 10_001, true),
		(60_000, 60_000, false),
		(60_000, 70_000, false),
		(60_000, 70_001, true),
		(60_000, 0, false),
		(0, -1_000, false),
		(0, -1_001, true),
	] {
		let received = at.saturating_add(Duration::from_millis(paused));
		assert_eq!(
			stream.jumped(last + elapsed * 90, 90_000, received),
			jumped,
			"{elapsed} ms ahead after {paused} ms"
		);
	}
}

#[test]
fn a_stalled_replay_cannot_place_live_frames_in_the_future() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let mut stream = test_stream();
	let start = 1_800_000_000_000_000;
	let at = kio::clock::Instant::ZERO;
	stream.arrived(0, 90_000, start, at);
	// Four seconds of replay on a camera three seconds fast looks like one second of latency.
	stream.report(start - 1_000_000);

	// TCP stalls after the keyframe, then delivers the buffered 30 fps frames together.
	let resumed = at.saturating_add(Duration::from_millis(300));
	let arrival = start + 300_000;
	for frame in 1..=120 {
		stream.arrived(frame * i64::from(FRAME), 90_000, arrival, resumed);
		assert!(!live(&stream), "premature release at frame {frame}");
	}
	assert_eq!(stream.place(0).unwrap() + 4_000_000, arrival);
}

#[test]
fn a_wall_clock_step_cannot_disguise_a_stall() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let mut stream = test_stream();
	let at = kio::clock::Instant::ZERO;
	stream.arrived(0, 90_000, 0, at);
	// The wall clock stepped back 150 ms, hiding the gap between media and receive time.
	stream.arrived(9_000, 90_000, 100_000, at.saturating_add(SETTLE_WINDOW));
	assert!(!live(&stream));
}
