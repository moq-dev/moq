use super::super::video::tests::poster_burst;
use super::*;

#[tokio::test(start_paused = true)]
async fn poster_precedes_scheduled_playback() {
	let delay = Duration::from_secs(1);
	let start = Instant::now();
	let (media, task) = poster_burst(delay).await;
	let mut app = App::new(
		String::new(),
		media.video.clone(),
		media.presentation.consume(),
		media.drained.clone(),
		Default::default(),
		tokio::sync::watch::channel(None).0,
	);
	let report = Arc::new(moq_mux::report::Received::default());
	app.report = Some(Screen {
		report: report.clone(),
		state: ScreenState::Starting,
	});
	assert_eq!(app.select().unwrap().timestamp.as_millis().unwrap(), 0);
	app.shown();
	assert_eq!(Instant::now(), start);
	// The last arrival anchors this burst, so frame zero is scheduled 80 ms before the tail.
	let due = start.saturating_add(delay - Duration::from_millis(80));
	assert_eq!(app.next_redraw, Some(due));
	tokio::time::advance(Duration::from_millis(919)).await;
	task.await.unwrap().unwrap();
	assert!(app.select().is_none());
	app.shown();
	assert!(app.report.as_ref().unwrap().deadline().is_none());
	tokio::time::advance(Duration::from_millis(1)).await;
	assert!(app.select().is_none(), "reuse the poster texture");
	app.shown();
	assert!(app.report.as_ref().unwrap().deadline().is_some());
	assert_eq!(app.next_redraw, Some(due.saturating_add(Duration::from_millis(40))));
	tokio::time::advance(Duration::from_millis(40)).await;
	assert_eq!(app.select().unwrap().timestamp.as_millis().unwrap(), 40);
	app.shown();
	assert_eq!(report.stats().stalls, 0);
}
