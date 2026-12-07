use super::*;
use crate::lite::test_transport::{Log, SinkSend};

#[derive(Debug, Clone, thiserror::Error)]
#[error("stream stopped with {0}")]
struct Stopped(u32);

impl crate::transport::Error for Stopped {
	fn session_error(&self) -> Option<(u32, String)> {
		None
	}

	fn stream_error(&self) -> Option<u32> {
		Some(self.0)
	}
}

impl crate::transport::poll::SendStream for Stopped {
	type Error = Self;
	type Group = crate::transport::poll::Ungrouped;
	type Offset = ();

	fn offset(&self) -> Self::Offset {}

	fn poll_write(&mut self, _: &kio::Waiter, _: &[u8]) -> Poll<Result<usize, Self::Error>> {
		Poll::Ready(Err(self.clone()))
	}

	fn set_priority(&mut self, _: i64) {}

	fn set_group(&mut self, group: &Self::Group) {
		match *group {}
	}

	fn finish(&mut self) -> Result<(), Self::Error> {
		Err(self.clone())
	}

	fn reset(&mut self, _: u32) {}

	fn reset_at(&mut self, _: &(), _: u32) {}

	fn poll_closed(&self, _: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		Poll::Ready(Err(self.clone()))
	}
}

#[kio::test]
async fn raw_payload_stop_uses_the_negotiated_registry() {
	for (version, expected) in [
		(
			crate::Version::ietf(crate::ietf::Version::Draft22),
			Error::Stream(crate::StreamError::GoingAway),
		),
		(
			crate::Version::lite(crate::lite::Version::Lite05),
			Error::Stream(crate::StreamError::GoingAway),
		),
	] {
		let mut writer = Writer::new(Stopped(0x4), version);
		let err = writer.write_all(&mut b"payload".as_slice()).await.unwrap_err();
		assert!(
			matches!(
				(&err, &expected),
				(
					Error::Stream(crate::StreamError::Unknown(4)),
					Error::Stream(crate::StreamError::Unknown(4))
				) | (
					Error::Stream(crate::StreamError::GoingAway),
					Error::Stream(crate::StreamError::GoingAway)
				)
			),
			"{version} decoded the STOP_SENDING with the wrong registry: {err:?}"
		);
	}
}

#[test]
fn set_priority_forwards_send_order() {
	let log = Log::default();
	let mut writer = Writer::new(SinkSend::new(log.clone()), crate::lite::Version::Lite05);

	for send_order in 0u8..=255 {
		writer.set_priority(send_order.into());
	}

	assert_eq!(log.priorities(), (0i64..=255).collect::<Vec<_>>());
}

/// A message the stream has not taken whole cannot be finished, so closing resets rather
/// than hand the peer a truncated message.
#[kio::test]
async fn closing_an_unflushed_message_resets() {
	let log = Log::default();
	let budget = kio::Producer::new(0);
	let mut writer = Writer::new(
		SinkSend::stepped(log.clone(), budget.consume()),
		crate::lite::Version::Lite05,
	);
	writer.buffer_varint(5).unwrap();
	assert!(writer.poll_flush(&kio::Waiter::noop()).is_pending());
	assert!(!writer.is_flushed());

	assert!(matches!(writer.close().await, Err(Error::Stream(StreamError::Cancel))));
	assert_eq!(log.resets(), vec![StreamError::Cancel.to_code()]);
	assert!(
		!log.trail()
			.iter()
			.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish))
	);
}

/// A stream that takes every write, acknowledging a prefix the test moves, or that cannot
/// see acknowledgments. It counts the polls waiting on acknowledgment, which stay pending.
#[derive(Clone, Default)]
struct Acking(std::sync::Arc<std::sync::Mutex<AckingState>>);

#[derive(Default)]
struct AckingState {
	written: u64,
	acked: u64,
	unsupported: bool,
	reset: bool,
	waits: usize,
}

impl Acking {
	fn unsupported() -> Self {
		let stream = Self::default();
		stream.0.lock().unwrap().unsupported = true;
		stream
	}

	fn ack(&self, through: u64) {
		self.0.lock().unwrap().acked = through;
	}

	fn waits(&self) -> usize {
		std::mem::take(&mut self.0.lock().unwrap().waits)
	}
}

impl crate::transport::poll::SendStream for Acking {
	type Error = Stopped;
	type Group = crate::transport::poll::Ungrouped;
	type Offset = u64;

	fn offset(&self) -> u64 {
		self.0.lock().unwrap().written
	}

	fn poll_acked(&self, _: &kio::Waiter, offset: &u64) -> Poll<Result<(), Self::Error>> {
		let mut state = self.0.lock().unwrap();
		match () {
			// As the trait's default answers.
			_ if state.unsupported || *offset <= state.acked => Poll::Ready(Ok(())),
			_ if state.reset => Poll::Ready(Err(Stopped(0))),
			_ => {
				state.waits += 1;
				Poll::Pending
			}
		}
	}

	fn poll_write(&mut self, _: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		self.0.lock().unwrap().written += buf.len() as u64;
		Poll::Ready(Ok(buf.len()))
	}

	fn set_priority(&mut self, _: i64) {}

	fn set_group(&mut self, group: &Self::Group) {
		match *group {}
	}

	fn finish(&mut self) -> Result<(), Self::Error> {
		Ok(())
	}

	fn reset(&mut self, _: u32) {
		self.0.lock().unwrap().reset = true;
	}

	fn reset_at(&mut self, _: &u64, _: u32) {
		self.0.lock().unwrap().reset = true;
	}

	fn poll_closed(&self, _: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		Poll::Pending
	}
}

/// The payload bytes and frames `registry` billed.
fn billed(registry: &crate::stats::Registry) -> (u64, u64) {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
		.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
}

/// A writer over `stream` that bills to a fresh registry, past a one-byte header.
fn billing(stream: &Acking) -> (Writer<Acking, crate::lite::Version>, crate::stats::Registry) {
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let mut writer = Writer::new(stream.clone(), crate::lite::Version::Lite05);
	writer.bill(registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default()));
	writer.buffer_varint(0).unwrap();
	(writer, registry)
}

/// Buffer and flush a frame of `size`, writing only its first `written` bytes of payload.
fn write_frame(writer: &mut Writer<Acking, crate::lite::Version>, size: u64, written: usize) {
	writer.buffer_varint(size).unwrap();
	writer.frame(size);
	writer.buffer_raw(&vec![b'x'; written]);
	assert!(writer.poll_flush(&kio::Waiter::noop()).is_ready());
}

/// A frame bills once the transport acknowledges an offset past it, not as the stream takes
/// it: each write that ends a frame asks about its own offset, so a frame acknowledged before
/// a reset still bills, and nothing the reset discarded does. A park with nothing else to ask
/// about asks about a frame still being written, billing its acknowledged bytes.
#[test]
fn egress_bills_acknowledged_payload() {
	let stream = Acking::default();
	let (mut writer, registry) = billing(&stream);
	let waiter = &kio::Waiter::noop();

	// The header, then two 100-byte frames, each behind a two-byte size, written apart.
	write_frame(&mut writer, 100, 100);
	write_frame(&mut writer, 100, 100);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!(
		billed(&registry),
		(0, 0),
		"the stream took it all, the transport acknowledged none"
	);
	assert_eq!(stream.waits(), 1, "the wait for the peer waits on acknowledgment too");

	// Into the second frame: the first bills, though both went out before the park.
	stream.ack(1 + 102 + 50);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!(billed(&registry), (100, 1));

	// All of it: nothing is left to wait on.
	stream.waits();
	stream.ack(1 + 2 * 102);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!(billed(&registry), (200, 2));
	assert_eq!(stream.waits(), 0);

	// Half of a frame, then a park, which asks about the half.
	write_frame(&mut writer, 100, 50);
	assert!(writer.poll_closed(waiter).is_pending());
	stream.ack(1 + 3 * 102);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!(
		billed(&registry),
		(250, 2),
		"the acknowledged half bills, not the frame"
	);

	// A reset bills what was acknowledged by then, and nothing after.
	writer.buffer_raw(&[b'x'; 50]);
	assert!(writer.poll_flush(waiter).is_ready());
	write_frame(&mut writer, 100, 100);
	stream.ack(1 + 3 * 102 + 50);
	writer.abort(&Error::Stream(StreamError::Cancel));
	stream.ack(u64::MAX);
	assert_eq!(billed(&registry), (300, 3));
}

/// The groups `registry` billed.
fn billed_groups(registry: &crate::stats::Registry) -> u64 {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.map(|(_, _, traffic)| traffic.groups)
		.sum()
}

/// Each group a stream carries, as an IETF fetch stream carries several, counts with its
/// first delivered frame: never before it, and never for a group reset before one.
#[test]
fn egress_counts_each_group_with_its_first_delivered_frame() {
	let stream = Acking::default();
	let (mut writer, registry) = billing(&stream);
	let waiter = &kio::Waiter::noop();

	// Two frames of the first group, then one of the second.
	write_frame(&mut writer, 100, 100);
	write_frame(&mut writer, 100, 100);
	writer.group();
	write_frame(&mut writer, 100, 100);

	stream.ack(1 + 50);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!(billed_groups(&registry), 0, "half a frame delivers no group");
	stream.ack(1 + 2 * 102);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!((billed(&registry), billed_groups(&registry)), ((200, 2), 1));
	stream.ack(1 + 3 * 102);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!((billed(&registry), billed_groups(&registry)), ((300, 3), 2));

	// A third group reset before its frame was acknowledged counts nothing.
	writer.group();
	write_frame(&mut writer, 100, 100);
	writer.abort(&Error::Stream(StreamError::Cancel));
	stream.ack(u64::MAX);
	assert_eq!((billed(&registry), billed_groups(&registry)), ((300, 3), 2));
}

/// A transport that cannot see acknowledgments bills the bytes the stream took.
#[test]
fn egress_bills_taken_payload_without_acknowledgments() {
	let stream = Acking::unsupported();
	let (mut writer, registry) = billing(&stream);
	write_frame(&mut writer, 100, 100);
	write_frame(&mut writer, 100, 60);
	writer.poll_settle(&kio::Waiter::noop());
	assert_eq!(billed(&registry), (160, 1));
}

/// Writes some bytes, then errors: the shape of a partial encode.
#[derive(Debug)]
struct Poison;

impl<V> Encode<V> for Poison {
	fn encode(&self, w: &mut Encoder<'_>, _: V) -> Result<(), EncodeError> {
		w.control = Some(crate::stats::Message::Probe);
		w.slice(b"junk");
		Err(EncodeError::BoundsExceeded)
	}
}

/// A failed encode must leave the buffer exactly as it was: flushing its
/// partial bytes would desynchronize the stream for every later message.
#[test]
fn a_failed_encode_leaves_no_partial_bytes() {
	let mut writer = Writer::new(SinkSend::new(Log::default()), crate::lite::Version::Lite05);

	writer.buffer_varint(5).unwrap();
	writer.buffer(&Poison).unwrap_err();
	writer.buffer_varint(7).unwrap();

	let log = writer.stream.as_ref().unwrap().log.clone();
	let waiter = &kio::Waiter::noop();
	assert!(writer.poll_flush(waiter).is_ready());
	assert_eq!(*log.writes.lock().unwrap(), vec![5, 7], "the partial encode leaked");

	// A control message's type goes with its body: a bare type would make the next
	// message, or a FIN, a torn one.
	let mut writer = Writer::new(SinkSend::new(Log::default()), crate::ietf::Version::Draft18);
	writer.buffer_varint(5).unwrap();
	writer.buffer_message(0x2, &Poison).unwrap_err();
	writer.buffer_varint(7).unwrap();

	let log = writer.stream.as_ref().unwrap().log.clone();
	assert!(writer.poll_flush(waiter).is_ready());
	assert_eq!(*log.writes.lock().unwrap(), vec![5, 7], "the message type leaked");
}

#[test]
fn control_body_counts_successful_encodes_once_before_transport_delivery() {
	use crate::{
		lite,
		stats::{Message, Registry, Tier, Totals},
	};
	let stats = Registry::new(Default::default());
	let session = stats
		.tier(Tier::new(crate::Path::from_static("internal")))
		.session(crate::stats::SessionInfo::new(crate::Path::from_static("")));
	let gate = kio::Producer::new(false);
	let mut writer =
		Writer::new(SinkSend::gated(Log::default(), gate.consume()), lite::Version::Lite07).with_stats(&session);
	writer.buffer(&lite::ControlType::Probe).unwrap();
	let msg = lite::Probe {
		bitrate: Some(1_000_000),
		rtt: Some(12),
	};
	let size = msg.encode_bytes(lite::Version::Lite07).unwrap().len() as u64;
	writer.buffer(&msg).unwrap();
	writer.buffer(&Poison).unwrap_err();
	assert!(writer.poll_flush(&kio::Waiter::noop()).is_pending());
	assert!(writer.poll_flush(&kio::Waiter::noop()).is_pending());
	assert_eq!(
		stats.snapshot().control(),
		vec![(
			Tier::new(crate::Path::from_static("internal")),
			Message::Probe,
			Totals {
				tx: size,
				tx_messages: 1,
				..Default::default()
			}
		)]
	);
	writer
		.buffer(&lite::Track {
			broadcast: crate::Path::from_static("test"),
			identity: None,
			node: None,
			track: "video".into(),
		})
		.unwrap();
	let track_info = || {
		stats
			.snapshot()
			.control()
			.into_iter()
			.find(|(_, class, _)| *class == Message::TrackInfo)
			.unwrap()
			.2
			.tx
	};
	let before = track_info();
	let properties = lite::ietf::TrackProperties::default();
	writer.buffer(&properties).unwrap();
	assert_eq!(
		track_info() - before,
		properties.encode_bytes(lite::Version::Lite07).unwrap().len() as u64,
		"negotiated track-property extensions are control bodies too"
	);

	writer
		.buffer(&lite::SubscribeStart {
			id: 0,
			start: Some(3),
			largest: lite::Edge::Unknown,
		})
		.unwrap();
	writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 }).unwrap();
	assert_eq!(
		stats.snapshot().control().len(),
		4,
		"classes do not collapse into the same counter"
	);
}

/// A flush interrupted mid-message resumes where it left off, so an
/// abandoned wrapper future never desynchronizes the stream.
#[test]
fn flush_resumes_after_pending() {
	let gate = kio::Producer::new(false);
	let mut writer = Writer::new(
		SinkSend::gated(Log::default(), gate.consume()),
		crate::lite::Version::Lite05,
	);
	let log = writer.stream.as_ref().unwrap().log.clone();

	writer.buffer_varint(5).unwrap();
	let waiter = &kio::Waiter::noop();
	assert!(writer.poll_flush(waiter).is_pending());
	assert!(log.writes.lock().unwrap().is_empty());

	// The bytes survive the Pending (and a second message queued behind them).
	writer.buffer_varint(7).unwrap();
	let Ok(mut open) = gate.write() else {
		panic!("gate closed")
	};
	*open = true;
	drop(open);
	assert!(writer.poll_flush(waiter).is_ready());
	assert_eq!(
		*log.writes.lock().unwrap(),
		vec![5, 7],
		"the flush lost or reordered bytes"
	);
}
