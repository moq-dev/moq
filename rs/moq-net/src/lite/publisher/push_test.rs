use super::*;
use crate::frame::Frame;
use crate::lite::test_transport::{Log, Sent, SinkSession};

/// A finished group written whole on `log`, its FIN waiting for the acknowledgement of the peer.
fn finished(log: &Log, reliable: bool) -> GroupWriter {
	let waiter = kio::Waiter::noop();
	log.ack(0);
	let session = crate::driver::Transport::new(SinkSession::new(log.clone()).with_unacked_fin());
	let Poll::Ready(Ok(stream)) = session.poll_open_uni(&mut Default::default(), &waiter, Default::default()) else {
		panic!("the sink opens at once");
	};
	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"hello".as_slice()))
		.unwrap();
	let consumer = group.consume();
	group.finish().unwrap();
	let mut writer = GroupWriter::new(stream, 0, consumer, Some(crate::Timescale::MILLI), reliable).unwrap();
	assert!(writer.poll(&waiter).is_pending());
	assert_eq!(log.trail().last(), Some(&(0, Sent::Finish)));
	writer
}

/// Acknowledge everything `log` took, or all but its last byte.
fn ack(log: &Log, all: bool) {
	let written = log.writes.lock().unwrap().len() as u64;
	log.ack(written - u64::from(!all));
}

/// Cancelling a pushed group after its FIN takes back bytes the peer lacks, but never the FIN
/// alone, which is a clean end.
#[kio::test]
async fn cancelling_after_the_fin_spares_what_was_acknowledged() {
	for all_acked in [true, false] {
		for code in [StreamError::Cancel, StreamError::TooFarBehind] {
			let log = Log::default();
			let writer = finished(&log, false);
			ack(&log, all_acked);
			match code {
				StreamError::Cancel => drop(writer),
				_ => writer.abort(&Error::Stream(code.clone())),
			}
			let expected = match all_acked {
				true => vec![],
				false => vec![code.to_code()],
			};
			assert_eq!(log.resets(), expected, "all_acked: {all_acked}");
		}
	}
}

/// A finished group counts as told to the peer unless a reset could still lose its header.
#[kio::test]
async fn a_finished_group_reports_a_lost_header() {
	for (reliable, all_acked, accounted) in [
		(false, false, false),
		(false, true, true),
		(true, false, true),
		(true, true, true),
	] {
		let log = Log::default();
		let mut writer = finished(&log, reliable);
		ack(&log, all_acked);
		assert_eq!(
			writer.accounts(),
			accounted,
			"reliable: {reliable}, all_acked: {all_acked}"
		);
	}

	// The peer stopped it, having read the header or not, whether or not the stream is polled
	// before it is shed.
	for polled in [false, true] {
		for header_acked in [false, true] {
			let log = Log::default();
			let mut writer = finished(&log, true);
			if header_acked {
				ack(&log, false);
			}
			log.stop_sends(StreamError::Evicted.to_code());
			if polled {
				assert!(matches!(writer.poll(&kio::Waiter::noop()), Poll::Ready(Err(_))));
			}
			for _ in 0..2 {
				assert_eq!(writer.accounts(), header_acked, "polled: {polled}");
			}
			writer.abort(&Error::Stream(StreamError::Cancel));
			assert!(log.resets().is_empty(), "the stream is gone already");
		}
	}
}
