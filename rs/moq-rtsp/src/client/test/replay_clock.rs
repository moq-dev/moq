use super::*;

#[tokio::test]
async fn fast_sender_reports_keep_the_audio_offset() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H265, Media::Aac]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(200)));
	let mut session = within("PLAY", server.accept(0)).await;
	let captured = wall_now() - 1_300_000;
	session.video(0, 0, H265_KEYFRAME).await;
	session.aac(1, 0, b"audio").await;
	session.report(0, 0, ntp(captured + 900_000_000)).await;
	session.report(1, 0, ntp(captured + 901_000_000)).await;
	let snapshot = catalog_with(&catalog, 1, 1).await;
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	let audio = subscribe(&broadcast, audio_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	let start = wall_of(&snapshot, &frames(video).await[0]);
	assert_eq!(wall_of(&snapshot, &frames(audio).await[0]) - start, 1_000_000);
}

#[tokio::test]
async fn fast_report_does_not_release_a_replayed_keyframe() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(200)));
	let mut session = within("PLAY", server.accept(0)).await;
	let now = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	session.report(0, 0, ntp(now - 1_000_000)).await;
	session.video(0, 4 * 90_000, &[fake::H265_TRAIL]).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let listed = wall_now();
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	let video = frames(video).await;
	assert_eq!(video.len(), 2);
	assert!((now..=listed).contains(&wall_of(&snapshot, &video[1])));
}

#[tokio::test]
async fn before_catalog_zero_waits_for_a_new_keyframe() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H265]).await;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let clock = moq_mux::Clock::at(kio::clock::now(), kio::clock::wall()).unwrap();
	let config = moq_mux::catalog::Config::default().with_clock(clock);
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
	let client = client(server.url());
	let mut pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});
	let mut session = within("PLAY", server.accept(0)).await;
	session.report(0, 0, ntp(wall_now() - 4_000_000)).await;
	session.video(0, 0, H265_KEYFRAME).await;
	session.video(0, 4 * 90_000, &[fake::H265_TRAIL]).await;
	session.video(0, 4 * 90_000 + FRAME, H265_KEYFRAME).await;
	let snapshot = tokio::select! {
		result = &mut pull => panic!("pull ended on replay: {result:?}"),
		snapshot = catalog_with(&catalog, 1, 0) => snapshot,
	};
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	let video = frames(video).await;
	assert_eq!(video.len(), 1);
	assert!(video[0].keyframe);
}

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

#[tokio::test]
async fn an_unrelated_sender_clock_cannot_move_video() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H265, Media::Aac]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(200)));
	let mut session = within("PLAY", server.accept(0)).await;
	let sent = wall_now();
	let captured = sent - 300_000;
	session.video(0, 0, H265_KEYFRAME).await;
	session.aac(1, 0, b"audio").await;
	session.report(0, 0, ntp(captured)).await;
	session.report(1, 0, ntp(sent + 900_000_000)).await;
	let snapshot = catalog_with(&catalog, 1, 1).await;
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	let audio = subscribe(&broadcast, audio_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	assert_eq!(wall_of(&snapshot, &frames(video).await[0]), captured);
	assert!((sent..=wall_now()).contains(&wall_of(&snapshot, &frames(audio).await[0])));
}

#[tokio::test]
async fn a_pause_between_replay_bursts_does_not_place_the_clock() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(500)));
	let mut session = within("PLAY", server.accept(0)).await;
	let now = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	session.report(0, 0, ntp(now - 1_000_000)).await;
	session.video(0, 90_000, &[fake::H265_TRAIL]).await;
	kio::clock::sleep(Duration::from_millis(40)).await;
	session.video(0, 90_000 + FRAME, &[fake::H265_TRAIL]).await;
	session.video(0, 4 * 90_000, &[fake::H265_TRAIL]).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let listed = wall_now();
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	let video = frames(video).await;
	assert_eq!(video.len(), 4);
	assert!((now..=listed).contains(&wall_of(&snapshot, &video[3])));
}

/// Each sample gives receive time and media time in milliseconds, then expected readiness.
fn check_pace(samples: &[(u64, i64, bool)]) {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let mut stream = test_stream();
	for &(at, pts, expected) in samples {
		let received = kio::clock::Instant::ZERO.saturating_add(Duration::from_millis(at));
		stream.arrived(pts * 90, 90_000, i128::from(at) * 1000, received);
		stream.last = Some((pts * 90, received));
		let StreamClock::Unplaced { arrivals: Some(a), .. } = stream.clock else {
			panic!("missing arrival")
		};
		assert_eq!(a.live, expected, "at {at} ms, PTS {pts} ms");
	}
}

#[test]
fn a_second_burst_revokes_live_pace_while_waiting_for_other_streams() {
	check_pace(&[
		(0, 0, false),
		(1, 1000, false),
		(41, 1033, false),
		(251, 1250, true),
		(252, 4000, false),
	]);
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
		let StreamClock::Unplaced { arrivals: Some(a), .. } = stream.clock else {
			panic!("missing arrival")
		};
		assert!(!a.live, "premature release at frame {frame}");
	}
	assert_eq!(stream.place(0).unwrap() + 4_000_000, arrival);
}

#[test]
fn a_replayed_gop_settles_from_its_live_tail() {
	check_pace(&[(0, 0, false), (5, 1000, false), (254, 1249, false), (255, 1250, true)]);
}

#[test]
fn a_large_keyframe_and_close_p_frame_tolerate_arrival_jitter() {
	check_pace(&[(0, 0, false), (1, 33, false), (250, 283, true)]);
}

#[test]
fn reordered_b_frames_do_not_interrupt_live_pace() {
	// Decode order I P B B at 30 fps. Each B frame arrives after its future reference frame.
	check_pace(&[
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
	]);
}

#[test]
fn a_wall_clock_step_cannot_disguise_a_stall() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let mut stream = test_stream();
	let at = kio::clock::Instant::ZERO;
	stream.arrived(0, 90_000, 0, at);
	// The wall clock stepped back 150 ms, hiding the gap between media and receive time.
	stream.arrived(9_000, 90_000, 100_000, at.saturating_add(SETTLE_WINDOW));
	let StreamClock::Unplaced { arrivals: Some(a), .. } = stream.clock else {
		panic!("missing arrival")
	};
	assert!(!a.live);
}

#[test]
fn aggregated_aac_measures_pace_once_per_packet() {
	// Two 1024-sample frames per packet at 16 kHz.
	check_pace(&[
		(0, 0, false),
		(0, 64, false),
		(128, 128, false),
		(128, 192, false),
		(256, 256, true),
		(256, 320, true),
	]);
}
