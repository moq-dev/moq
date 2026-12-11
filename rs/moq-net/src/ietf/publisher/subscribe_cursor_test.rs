use super::*;
use crate::frame::Frame;
use crate::lite::test_transport::{Log, SinkSession};

/// A subscription's cursor starts at the oldest cached group, so serving it verbatim
/// replays every retained group at once, each on its own stream. Relays reject the burst
/// and players skip straight back to the live edge, so the catch-up is pure waste.
#[kio::test]
async fn a_subscribe_is_served_from_the_live_edge() {
	let log = Log::default();
	let session = SinkSession::new(log.clone());

	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	for key in 0..4 {
		let mut group = track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"frame".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}

	let subscriber = track.subscribe(None);
	let _track = track.finish().unwrap();

	let mut serve = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		subscriber,
		RequestId(1),
		Version::Draft18,
		ServeRange::default(),
	);
	kio::wait(|waiter| serve.poll(waiter)).await.unwrap();

	// `GroupServe` sets the priority once per stream it opens, so this counts groups served.
	assert_eq!(log.priorities().len(), 1, "only group 3 should have been served");
}
