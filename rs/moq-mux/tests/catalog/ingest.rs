use moq_mux::*;

/// A stop reaches every clone, stays fired, and a default one never fires on its own.
#[tokio::test]
async fn a_stop_reaches_every_clone_and_stays_fired() {
	let stop = Stop::default();
	let clone = stop.clone();
	let mut waiting = std::pin::pin!(clone.stopped());
	assert!(futures_util::poll!(&mut waiting).is_pending());
	assert!(!Stop::default().is_stopped());

	stop.stop();
	assert!(futures_util::poll!(&mut waiting).is_ready());
	assert!(clone.is_stopped());
	clone.stopped().await;
	// A fired ingest config hands the fired stop on to every session it is cloned into.
	let ingest = {
		let mut value = Ingest::default();
		value.stop = stop;
		value
	};
	assert!(ingest.clone().stop.is_stopped());
}

/// A gateway's publisher is bounded as a native session is, with no number of its own to drift.
#[test]
fn live_edges_default_to_a_sessions() {
	let limit = moq_net::session::Limits::default().live_edges;
	assert!(limit.is_some());
	assert_eq!(Ingest::default().live_edges, limit);
}
