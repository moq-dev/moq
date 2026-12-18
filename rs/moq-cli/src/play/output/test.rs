use super::super::video::tests::poster_burst;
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
	let mut pictures = Pictures::new(media.video.clone(), media.presentation.consume(), media.drained.clone());
	let report = Arc::new(moq_mux::report::Received::default());
	pictures.report = Some(Screen {
		report: report.clone(),
		state: ScreenState::Starting,
	});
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
