use super::*;

/// A stop reaches every clone, stays fired, and a default one never fires on its own.
#[tokio::test]
async fn a_stop_reaches_every_clone_and_stays_fired() {
	let stop = Stop::default();
	let clone = stop.clone();
	let mut waiting = std::pin::pin!(clone.stopped());
	assert!(futures::poll!(&mut waiting).is_pending());
	assert!(!Stop::default().is_stopped());

	stop.stop();
	assert!(futures::poll!(&mut waiting).is_ready());
	assert!(clone.is_stopped());
	clone.stopped().await;
	// A fired ingest config hands the fired stop on to every session it is cloned into.
	let ingest = Ingest {
		stop,
		..Default::default()
	};
	assert!(ingest.clone().stop.is_stopped());
}
