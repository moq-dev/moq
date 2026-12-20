use super::*;
use crate::lite::{Version, test_transport::SinkSession};

/// Opening a control stream must set its send order, or a saturated link
/// starves it: quinn schedules strictly by priority and round-robins only
/// within a level, so a rank-0 group with bytes pending is enough to keep
/// the scheduler from ever reaching the transport's default of 0.
#[kio::test]
async fn open_prioritises_the_stream() {
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();
	let session = crate::driver::Transport::new(session);

	let _stream = Stream::open(&session, Version::Lite05).await.unwrap();

	assert_eq!(
		log.priorities(),
		vec![i64::from(CONTROL_SEND_ORDER)],
		"a control stream left at the transport default loses to every group",
	);
}

/// The accepted half answers on the stream it was handed (track info, subscribe
/// responses), so it needs the same order as one we opened. A fix that only
/// covered `open` would leave every reply behind the media.
#[kio::test]
async fn accept_prioritises_the_stream() {
	let gate = kio::Producer::new(true);
	let mut session = SinkSession::accepted_bi(gate.consume());
	let log = session.log.clone();

	let _stream = Stream::accept(&mut session, Version::Lite05).await.unwrap();

	assert_eq!(
		log.priorities(),
		vec![i64::from(CONTROL_SEND_ORDER)],
		"an accepted control stream left at the transport default loses to every group",
	);
}
