use super::super::decode::tests::poster_burst;
use super::*;

fn first(run: &Run, frame: moq_video::Frame, restart: bool) -> Picture {
	let kind = PictureKind::First { frame, restart };
	Picture { run: run.clone(), kind }
}

fn next(run: &Run, frame: moq_video::Frame, restart: bool) -> Picture {
	let kind = PictureKind::Next { frame, restart };
	Picture { run: run.clone(), kind }
}

#[tokio::test]
async fn video_feedback_times_each_stall_from_its_deadline() {
	tokio::time::pause();
	let report = Arc::new(moq_mux::report::Received::default());
	let mut screen = Screen {
		report: report.clone(),
		state: ScreenState::Starting,
	};
	tokio::time::advance(Duration::from_secs(1)).await;
	screen.shown(Instant::now());
	assert_eq!(report.stats().stalls, 0);
	tokio::time::advance(Duration::from_millis(700)).await;
	screen.sample(Instant::now());
	screen.sample(Instant::now());
	assert_eq!(report.stats().stalls, 1);
	assert_eq!(report.stats().stalled, Duration::from_millis(200));
	screen.shown(Instant::now());
	tokio::time::advance(Duration::from_millis(600)).await;
	drop(screen);
	tokio::time::advance(Duration::from_secs(1)).await;
	assert_eq!(report.stats().stalls, 2);
	assert_eq!(report.stats().stalled, Duration::from_millis(300));
}

#[tokio::test(start_paused = true)]
async fn poster_precedes_scheduled_playback() {
	let delay = Duration::from_secs(1);
	let start = Instant::now();
	let (media, task) = poster_burst(delay).await;
	let report = Arc::new(moq_mux::report::Received::default());
	let shared = Arc::new(Shared::new());
	*shared.report.lock().unwrap() = Some(report.clone());
	let mut pictures = Frames::new(media.video.clone(), media.presentation.consume(), shared);
	assert_eq!(pictures.select().unwrap().timestamp.as_millis().unwrap(), 0);
	pictures.shown();
	assert_eq!(Instant::now(), start);
	// The last arrival anchors this burst, so frame zero is scheduled 80 ms before the tail.
	let due = start.saturating_add(delay - Duration::from_millis(80));
	assert_eq!(pictures.next, Some(due));
	tokio::time::advance(Duration::from_millis(919)).await;
	task.await.unwrap().unwrap();
	assert!(pictures.select().is_none());
	pictures.shown();
	assert!(pictures.report.as_ref().unwrap().deadline().is_none());
	tokio::time::advance(Duration::from_millis(1)).await;
	assert!(pictures.select().is_none(), "reuse the poster texture");
	pictures.shown();
	assert!(pictures.report.as_ref().unwrap().deadline().is_some());
	assert_eq!(pictures.next, Some(due.saturating_add(Duration::from_millis(40))));
	tokio::time::advance(Duration::from_millis(40)).await;
	assert_eq!(pictures.select().unwrap().timestamp.as_millis().unwrap(), 40);
	pictures.shown();
	assert_eq!(report.stats().stalls, 0);
}

#[tokio::test(start_paused = true)]
async fn poster_prunes_a_duplicate_from_a_rendition_switch() {
	let schedule = moq_mux::sync::Producer::new(Duration::from_millis(40));
	let track = schedule.track(moq_mux::container::Kind::Video);
	track.received(moq_net::Timestamp::ZERO, Instant::now());
	let picture = |ms: u64| {
		let surface = moq_video::Surface::rgba(&[128; 4 * 4 * 4], moq_video::Size::new(4, 4)).unwrap();
		moq_video::Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), surface)
	};
	let run = Run::default();
	let replacement = Run::default();
	let video = kio::Shared::new(VideoQueue {
		pictures: [
			first(&run, picture(0), false),
			next(&replacement, picture(0), false),
			next(&replacement, picture(40), false),
		]
		.into(),
		..Default::default()
	});
	let shared = Arc::new(Shared::new());
	let report = Arc::new(moq_mux::report::Received::default());
	shared.apply(crate::output::Event::VideoReport(Some(report.clone())));
	let mut frames = Frames::new(video.clone(), schedule.consume(), shared);

	assert_eq!(frames.select().unwrap().timestamp.as_millis().unwrap(), 0);
	frames.shown();
	assert!(frames.select().is_none(), "the poster is not due yet");
	frames.shown();
	assert_eq!(
		video
			.lock()
			.pictures
			.iter()
			.map(|picture| picture.timestamp().as_millis().unwrap())
			.collect::<Vec<_>>(),
		vec![0, 40]
	);

	tokio::time::advance(Duration::from_millis(80)).await;
	assert_eq!(frames.select().unwrap().timestamp.as_millis().unwrap(), 40);
	assert_eq!(report.stats().late, 0, "a duplicate behind a poster is not late");
}

#[tokio::test(start_paused = true)]
async fn restart_behind_a_poster_resets_the_floor() {
	let schedule = moq_mux::sync::Producer::new(Duration::from_millis(40));
	let track = schedule.track(moq_mux::container::Kind::Video);
	track.received(moq_net::Timestamp::ZERO, Instant::now());
	let picture = || {
		let surface = moq_video::Surface::rgba(&[128; 4 * 4 * 4], moq_video::Size::new(4, 4)).unwrap();
		moq_video::Frame::new(moq_net::Timestamp::ZERO, surface)
	};
	let run = Run::default();
	let video = kio::Shared::new(VideoQueue {
		pictures: [first(&run, picture(), false)].into(),
		..Default::default()
	});
	let shared = Arc::new(Shared::new());
	let mut frames = Frames::new(video.clone(), schedule.consume(), shared);
	assert!(frames.select().is_some());
	frames.shown();
	video.lock().pictures.push_back(next(&run, picture(), true));

	assert!(frames.select().is_none(), "the restart marker is not due yet");
	assert!(
		frames.floor.is_none(),
		"a same-run restart behind a poster resets the floor"
	);
}

#[tokio::test(start_paused = true)]
async fn same_timeline_reconnect_drops_a_replayed_poster() {
	let (media, task) = poster_burst(Duration::from_secs(1)).await;
	let shared = Arc::new(Shared::new());
	let mut pictures = Frames::new(media.video.clone(), media.presentation.consume(), shared);
	pictures.select().unwrap();
	pictures.shown();
	task.await.unwrap().unwrap();
	tokio::time::advance(Duration::from_millis(920)).await;
	pictures.select().unwrap();
	pictures.shown();
	let replay = moq_video::Frame::new(
		moq_net::Timestamp::ZERO,
		moq_video::Surface::rgba(&[128; 4 * 4 * 4], moq_video::Size::new(4, 4)).unwrap(),
	);
	let run = Run::default();
	media.video.lock().pictures.push_front(first(&run, replay, false));
	assert!(pictures.select().is_none(), "a reconnect must not replay the poster");
}

/// A consumer without a refresh of its own pulls each picture once it is due: a poster at once,
/// what it fell behind on skipped and counted late, a stall timed from its deadline, and the
/// tail handed out after playback ended.
#[tokio::test(start_paused = true)]
async fn pulled_pictures_pace_skip_report_and_drain_the_tail() {
	let schedule = moq_mux::sync::Producer::new(Duration::from_millis(40));
	let track = schedule.track(moq_mux::container::Kind::Video);
	let start = Instant::now();
	track.received(moq_net::Timestamp::ZERO, start);
	let picture = |ms: u64| {
		let surface = moq_video::Surface::rgba(&[128; 4 * 4 * 4], moq_video::Size::new(4, 4)).unwrap();
		moq_video::Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), surface)
	};
	let run = Run::default();
	let video = kio::Shared::new(VideoQueue {
		pictures: [
			first(&run, picture(0), false),
			next(&run, picture(20), false),
			next(&run, picture(20), false),
			next(&run, picture(60), false),
			next(&run, picture(1000), false),
		]
		.into(),
		..Default::default()
	});
	let shared = Arc::new(Shared::new());
	let report = Arc::new(moq_mux::report::Received::default());
	shared.apply(crate::output::Event::VideoReport(Some(report.clone())));
	let mut frames = Frames::new(video.clone(), schedule.consume(), shared.clone());
	let shown = |frame: Option<moq_video::Frame>| frame.unwrap().timestamp.as_millis().unwrap();

	// The poster arrives before it is due, and its own turn passes without another picture.
	assert_eq!(shown(frames.next().await), 0);
	assert_eq!(start.elapsed(), Duration::ZERO);
	assert_eq!(shown(frames.next().await), 20);
	assert_eq!(start.elapsed(), Duration::from_millis(60));

	// A consumer that falls behind skips what it missed.
	tokio::time::advance(Duration::from_millis(50)).await;
	assert_eq!(shown(frames.next().await), 60);
	assert_eq!(report.stats().late, 1);

	// Playback ends, and the tail is still handed out once due, after a stall.
	shared.apply(crate::output::Event::Ended);
	assert!(!frames.ended(), "a picture is still queued");
	assert_eq!(shown(frames.next().await), 1000);
	assert_eq!(start.elapsed(), Duration::from_millis(1040));
	assert!(frames.next().await.is_none());
	assert!(frames.ended());
	assert!(video.lock().pictures.is_empty());
	assert_eq!(report.stats().stalls, 1);
	assert_eq!(report.stats().stalled, Duration::from_millis(430));
}

#[tokio::test(start_paused = true)]
async fn restart_marker_survives_a_queued_old_segment_tail() {
	let schedule = moq_mux::sync::Producer::new(Duration::ZERO);
	let track = schedule.track(moq_mux::container::Kind::Video);
	track.received(moq_net::Timestamp::ZERO, Instant::now());
	let picture = |ms: u64| {
		let surface = moq_video::Surface::rgba(&[128; 4 * 4 * 4], moq_video::Size::new(4, 4)).unwrap();
		moq_video::Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), surface)
	};
	let run = Run::default();
	let video = kio::Shared::new(VideoQueue {
		pictures: [first(&run, picture(0), false), next(&run, picture(40), false)].into(),
		..Default::default()
	});
	let shared = Arc::new(Shared::new());
	let mut frames = Frames::new(video.clone(), schedule.consume(), shared);
	let floor = |run: &Run| {
		Some(Floor {
			at: moq_net::Timestamp::from_millis(40).unwrap(),
			run: run.clone(),
		})
	};
	frames.floor = floor(&run);
	video.lock().pictures.push_back(next(&run, picture(0), true));
	frames.select();
	assert!(
		frames.floor.is_none(),
		"the marker resets the floor after old tails drain"
	);

	// Another run's restart leaves the picture this one put up.
	frames.floor = floor(&run);
	video.lock().pictures = [first(&Run::default(), picture(0), true)].into();
	assert!(frames.select().is_none(), "an older picture replaced the one on screen");
	assert!(frames.floor.is_some());
}
