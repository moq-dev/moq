use super::super::decode::tests::poster_burst;
use super::*;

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
	let mut pictures = Frames::new(
		media.video.clone(),
		media.presentation.consume(),
		media.drained.clone(),
		shared,
	);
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
	let video = Arc::new(Mutex::new(VecDeque::from([
		Picture::First(picture(0)),
		Picture::Next(picture(20)),
		Picture::Next(picture(40)),
		Picture::Next(picture(60)),
		Picture::Next(picture(1000)),
	])));
	let shared = Arc::new(Shared::new());
	let report = Arc::new(moq_mux::report::Received::default());
	shared.apply(crate::output::Event::VideoReport(Some(report.clone())));
	let mut frames = Frames::new(video.clone(), schedule.consume(), Default::default(), shared.clone());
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
	assert!(video.lock().unwrap().is_empty());
	assert_eq!(report.stats().stalls, 1);
	assert_eq!(report.stats().stalled, Duration::from_millis(430));
}
