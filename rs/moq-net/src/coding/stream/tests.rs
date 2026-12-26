use super::*;
use crate::lite::{Version, test_transport::SinkSession};

/// A control stream must set its send order, whether opened or accepted: the accepted half
/// answers on the stream it was handed. quinn schedules strictly by priority and round-robins
/// only within a level, so a rank-0 group with bytes pending is enough to keep it from ever
/// reaching a stream at the transport's default of 0.
#[kio::test]
async fn control_streams_are_prioritised() {
	let gate = kio::Producer::new(true);
	let opened = SinkSession::gated_bi(gate.consume());
	let mut accepted = SinkSession::accepted_bi(gate.consume());
	let logs = [opened.log.clone(), accepted.log.clone()];

	let opened = crate::driver::Transport::new(opened);
	let _opened = Stream::open(&opened, Version::Lite05).await.unwrap();
	let _accepted = Stream::accept(&mut accepted, Version::Lite05).await.unwrap();
	assert_eq!(logs.map(|log| log.priorities()), [[i64::from(CONTROL_SEND_ORDER)]; 2]);
}
