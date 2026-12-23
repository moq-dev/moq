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

/// A stream that takes every write, sending and acknowledging prefixes the test moves, or that
/// cannot see either. It counts the polls waiting on acknowledgment, which stay pending.
#[derive(Clone, Default)]
struct Acking(std::sync::Arc<std::sync::Mutex<AckingState>>);

#[derive(Default)]
struct AckingState {
	report: Option<Box<dyn FnMut(u64, u64) + Send + Sync>>,
	written: u64,
	sent: u64,
	acked: u64,
	unsupported: bool,
	reset: bool,
	waits: usize,
	offsets: usize,
}

impl Acking {
	fn unsupported() -> Self {
		let stream = Self::default();
		stream.0.lock().unwrap().unsupported = true;
		stream
	}

	fn send(&self, through: u64) {
		self.0.lock().unwrap().sent = through;
	}

	fn ack(&self, through: u64) {
		let mut state = self.0.lock().unwrap();
		state.acked = through;
		state.sent = state.sent.max(through);
	}

	/// A reset the session makes, which shortens the offset to what it still delivers.
	fn preempt(&self, delivers: u64) {
		let mut state = self.0.lock().unwrap();
		state.reset = true;
		state.written = delivers;
	}

	fn waits(&self) -> usize {
		std::mem::take(&mut self.0.lock().unwrap().waits)
	}

	/// The offsets minted since last asked, each a transport query.
	fn offsets(&self) -> usize {
		std::mem::take(&mut self.0.lock().unwrap().offsets)
	}
}

impl crate::transport::poll::SendStream for Acking {
	type Error = Stopped;
	type Group = crate::transport::poll::Ungrouped;
	type Offset = u64;

	fn offset(&self) -> u64 {
		let mut state = self.0.lock().unwrap();
		state.offsets += 1;
		state.written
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

	fn observe_acks(&self, offset: &u64, mut report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		let mut state = self.0.lock().unwrap();
		if state.unsupported {
			return;
		}
		report(offset.saturating_sub(state.sent), offset.saturating_sub(state.acked));
		if state.sent > state.acked {
			state.report = Some(report);
		}
	}

	fn unsent(&self, offset: &u64) -> u64 {
		let state = self.0.lock().unwrap();
		match state.unsupported {
			// As the trait's default answers.
			true => 0,
			false => offset.saturating_sub(state.sent),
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
		if self.0.lock().unwrap().reset {
			Poll::Ready(Err(Stopped(0)))
		} else {
			Poll::Pending
		}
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

/// A writer over `stream` billing to a session's egress on a fresh registry, past a one-byte
/// header, with the session's readout.
fn session_billing(
	stream: &Acking,
) -> (
	Writer<Acking, crate::lite::Version>,
	impl Fn() -> crate::stats::Presence + use<>,
	crate::stats::Session,
) {
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let (writer, session) = registered_billing(stream, &registry);
	(writer, move || presence(&registry), session)
}

/// The readout of the only session on `registry`.
fn presence(registry: &crate::stats::Registry) -> crate::stats::Presence {
	let mut sessions = registry.snapshot().sessions();
	assert_eq!(sessions.len(), 1, "one tier");
	sessions.pop().unwrap().1
}

/// A writer over `stream` billing to the egress of a session on `registry`, past a one-byte header.
fn registered_billing(
	stream: &Acking,
	registry: &crate::stats::Registry,
) -> (Writer<Acking, crate::lite::Version>, crate::stats::Session) {
	use crate::stats::{SessionInfo, Tier};
	let session = registry
		.tier(Tier::default())
		.session(SessionInfo::new(crate::Path::from_static("demo")));
	// Transmitted payload pairs with a wire counter, so the session reports one.
	drop(session.wire(crate::transport::Wire::new()));
	let mut meter = session.egress(crate::Path::from_static("demo/live")).meter();
	let mut writer = Writer::new(stream.clone(), crate::lite::Version::Lite05);
	writer.bill(meter.delegate());
	writer.buffer_varint(0).unwrap();
	(writer, session)
}

/// Buffer and flush a frame of `size`, writing only its first `written` bytes of payload.
fn write_frame(writer: &mut Writer<Acking, crate::lite::Version>, size: u64, written: usize) {
	writer.buffer_varint(size).unwrap();
	writer.frame(size, None);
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
	assert_eq!(billed(&registry), (348, 3), "with what arrived of the frame it cut");
}

/// A late ACK proves the first frame and only part of the second. The reset
/// discards queued data, and losing the remaining packets never bills them.
#[test]
fn reset_bills_only_proven_delivery() {
	let stream = Acking::default();
	let (mut writer, registry) = billing(&stream);
	write_frame(&mut writer, 100, 100);
	write_frame(&mut writer, 100, 100);
	stream.send(1 + 102 + 2 + 80);
	writer.abort(&Error::Stream(StreamError::Cancel));
	assert_eq!(billed(&registry), (0, 0));
	let mut report = stream.0.lock().unwrap().report.take().unwrap();
	report(20, 60);
	assert_eq!(billed(&registry), (140, 1));
	report(20, 60);
	drop(report);
	assert_eq!(billed(&registry), (140, 1));
}

#[test]
fn excluded_egress_counts_partial_delivery_across_reset() {
	use crate::stats::{Config, Registry, SessionInfo, Tier};

	let mut config = Config::new();
	let total = config.track_excluded_egress(".stats".parse().unwrap(), Tier::default());
	let registry = Registry::new(config);
	let session = registry
		.tier(Tier::default())
		.session(SessionInfo::new(crate::Path::empty()));
	let stream = Acking::default();
	let mut writer = Writer::new(stream.clone(), crate::lite::Version::Lite05);
	writer.bill(
		session
			.egress(crate::Path::from_static(".stats/node"))
			.meter()
			.delegate(),
	);
	writer.buffer_varint(0).unwrap();
	write_frame(&mut writer, 100, 100);
	write_frame(&mut writer, 100, 100);
	stream.send(1 + 102 + 2 + 80);
	stream.ack(1 + 102 + 2 + 30);
	writer.abort(&Error::Stream(StreamError::Cancel));
	assert_eq!(total.bytes(), 130);
	let mut report = stream.0.lock().unwrap().report.take().unwrap();
	report(20, 60);
	report(20, 60);
	assert_eq!(total.bytes(), 140);
	assert_eq!(billed(&registry), (0, 0));
}

/// Tiny frames queued together cost records for the bytes waiting rather than one per frame, and
/// a stream keeps none of the room once its burst drained.
#[test]
fn tiny_frames_cost_records_per_byte() {
	const FRAMES: u64 = 10_000;
	let stream = Acking::default();
	let (mut writer, registry) = billing(&stream);
	let waiter = &kio::Waiter::noop();
	for _ in 0..FRAMES {
		write_frame(&mut writer, 0, 0);
	}
	let held = |writer: &Writer<Acking, _>| {
		let billing = writer.billing.as_ref().unwrap();
		let Ack::Asking(asked) = &billing.ack else {
			panic!("still asking")
		};
		(billing.delivery.records(), asked.len(), asked.capacity())
	};
	let ((records, _), offsets, _) = held(&writer);
	assert!(
		records <= 1 + FRAMES as usize / 128 && offsets <= records + 1,
		"{records} records and {offsets} offsets"
	);

	// Its newest frame still waits, which must not keep the room either.
	stream.ack(writer.written() - 1);
	writer.poll_settle(waiter);
	let ((records, room), offsets, offset_room) = held(&writer);
	assert_eq!((records, offsets), (1, 1));
	assert!(room <= 8 && offset_room <= 8, "{room} and {offset_room}");

	stream.ack(writer.written());
	writer.poll_settle(waiter);
	assert_eq!((billed(&registry), billed_groups(&registry)), ((0, FRAMES), 1));
}

/// Tiny frames that each went out before the next was written bill as each is acknowledged.
#[test]
fn tiny_frames_sent_apart_bill_apart() {
	let stream = Acking::default();
	let (mut writer, registry) = billing(&stream);
	let waiter = &kio::Waiter::noop();
	for _ in 0..10 {
		write_frame(&mut writer, 3, 3);
		stream.send(writer.written());
	}
	for frame in 1..=10 {
		stream.ack(1 + 4 * frame);
		writer.poll_settle(waiter);
		assert_eq!(billed(&registry), (3 * frame, frame));
	}
}

/// A finished stream let go of before the peer acknowledged it all, as when the session ends,
/// bills the delivered prefix of frames that share an offset.
#[test]
fn a_finished_stream_bills_the_prefix_it_delivered() {
	let stream = Acking::default();
	let (mut writer, registry) = billing(&stream);
	for _ in 0..10 {
		write_frame(&mut writer, 3, 3);
	}
	let closing = writer.closing().unwrap();
	stream.ack(1 + 4 * 6 + 2);
	drop(closing);
	assert_eq!(billed(&registry), (3 * 6 + 1, 6));
}

/// An object that carries no frame, as one ending a group, never counts as a dropped frame, even
/// when queued right behind a tiny one.
#[test]
fn an_object_without_a_frame_is_never_dropped() {
	use crate::{Path, Timestamp, stats};
	let registry = stats::Registry::new(Default::default());
	let session = registry
		.tier(Default::default())
		.session(stats::SessionInfo::new(Path::empty()))
		.with_peer_acks(true);
	let scope = session.egress(Path::from_static("live"));
	let sub = scope.subscribe();
	let mut writer = Writer::new(Acking::default(), crate::lite::Version::Lite07);
	writer.bill(scope.meter().for_group(Some(&sub), 0).delegate());
	for (size, timestamp) in [(10, Some(Timestamp::ZERO)), (0, None)] {
		writer.buffer_varint(size).unwrap();
		writer.frame(size, timestamp);
		writer.buffer_raw(&vec![0; size as usize]);
		assert!(writer.poll_flush(&kio::Waiter::noop()).is_ready());
	}
	drop(writer);
	let mut report = stats::Report::default();
	registry.report(&mut report, kio::clock::now());
	let dropped = report.traffic[0].publisher.dropped;
	assert_eq!((dropped.frames, dropped.bytes), (1, 10));
}

/// One thing a stream or its transport does.
#[derive(Clone, Copy, Debug)]
enum Step {
	/// Write a frame of this size, the first of a group or not.
	Frame(u16, bool),
	/// The transport sends this many more of the bytes it took.
	Send(u16),
	/// The peer acknowledges this many more of the bytes sent.
	Ack(u16),
}

proptest::proptest! {
	#![proptest_config(proptest::prelude::ProptestConfig {
		cases: if cfg!(miri) { 4 } else { 256 },
		failure_persistence: None,
		..Default::default()
	})]

	/// Whatever the frame sizes and packet boundaries, the totals are those of the delivered
	/// prefix by byte once the stream resets, and of what went out. Until then they only trail
	/// it, by at most the 128 bytes of tiny frames that can share an offset.
	#[test]
	fn totals_match_the_delivered_prefix(steps in {
		use proptest::prelude::*;
		let size = || prop_oneof![4 => 0..8u16, 2 => 0..300u16, 1 => 0..3000u16];
		prop::collection::vec(prop_oneof![
			4 => (size(), prop::bool::weighted(0.1)).prop_map(|(size, opens)| Step::Frame(size, opens)),
			1 => size().prop_map(Step::Send),
			1 => size().prop_map(Step::Ack),
		], 0..200)
	}, late in 0..2000u64) {
		let stream = Acking::default();
		let registry = crate::stats::Registry::new(crate::stats::Config::new());
		let (mut writer, _session) = registered_billing(&stream, &registry);
		let waiter = &kio::Waiter::noop();
		// Each frame's payload and whether it opens a group.
		let mut frames: Vec<(u64, u64, bool)> = Vec::new();
		let (mut sent, mut acked) = (0, 0);
		let payload = |frames: &[(u64, u64, bool)], through: u64| -> u64 {
			frames.iter().map(|&(start, end, _)| end.min(through).saturating_sub(start)).sum()
		};
		for step in steps {
			match step {
				Step::Frame(size, opens) => {
					if opens {
						writer.group();
					}
					write_frame(&mut writer, size.into(), size.into());
					let end = writer.written();
					frames.push((end - u64::from(size), end, opens || frames.is_empty()));
				}
				Step::Send(bytes) => {
					sent = (sent + u64::from(bytes)).min(writer.written());
					stream.send(sent);
				}
				Step::Ack(bytes) => {
					acked = (acked + u64::from(bytes)).min(sent);
					stream.ack(acked);
				}
			}
			writer.poll_settle(waiter);
			let presence = presence(&registry);
			proptest::prop_assert_eq!(presence.transmitted_bytes, Some(payload(&frames, sent)));
			// Between the prefix by whole frame, less one shared record, and by byte.
			let whole = frames.iter().rev().find(|frame| frame.1 <= acked).map_or(0, |frame| frame.1);
			proptest::prop_assert!(presence.sent_bytes <= payload(&frames, acked));
			proptest::prop_assert!(presence.sent_bytes + 128 >= payload(&frames, whole));
		}
		let written = writer.written();
		drop(writer);
		let report = stream.0.lock().unwrap().report.take();
		if let Some(mut report) = report {
			acked = (acked + late).min(sent);
			report(written - sent, written - acked);
		}
		let presence = presence(&registry);
		proptest::prop_assert_eq!(presence.transmitted_bytes, Some(payload(&frames, sent)));
		proptest::prop_assert_eq!(presence.sent_bytes, payload(&frames, acked));
		let delivered = || frames.iter().filter(|frame| frame.1 <= acked);
		proptest::prop_assert_eq!(billed(&registry), (presence.sent_bytes, delivered().count() as u64));
		proptest::prop_assert_eq!(billed_groups(&registry), delivered().filter(|frame| frame.2).count() as u64);
	}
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

/// Payload counts as transmitted once the transport sent it, to the byte, ahead of its
/// acknowledgment: a reset keeps what went out unacknowledged as transmitted while billing
/// none of it, and what was still queued counts neither way.
#[test]
fn egress_counts_transmitted_payload() {
	let stream = Acking::default();
	let (mut writer, readout, _session) = session_billing(&stream);
	let waiter = &kio::Waiter::noop();
	let counts = || {
		let presence = readout();
		(presence.sent_bytes, presence.transmitted_bytes)
	};

	// The header, then two 100-byte frames, each behind a two-byte size.
	write_frame(&mut writer, 100, 100);
	write_frame(&mut writer, 100, 100);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!(counts(), (0, Some(0)), "queued in the transport is not sent");

	// Into the second frame: its sent half counts, though no frame is acknowledged.
	stream.send(1 + 102 + 2 + 50);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!(counts(), (0, Some(150)));

	// An acknowledgment bills what was transmitted already, and counts it once.
	stream.ack(1 + 102);
	assert!(writer.poll_closed(waiter).is_pending());
	assert_eq!(counts(), (100, Some(150)));

	// A reset: the sent part of the third frame stays transmitted, the queued rest does not.
	write_frame(&mut writer, 100, 100);
	stream.send(1 + 2 * 102 + 2 + 30);
	writer.abort(&Error::Stream(StreamError::Cancel));
	stream.ack(u64::MAX);
	assert_eq!(counts(), (100, Some(230)));
}

/// A reset the session makes shortens the stream's offset, which must not turn the queued
/// rest into transmitted payload.
#[test]
fn egress_counts_transmitted_payload_through_a_preemption() {
	let stream = Acking::default();
	let (mut writer, readout, _session) = session_billing(&stream);
	write_frame(&mut writer, 100, 100);
	write_frame(&mut writer, 100, 100);
	stream.send(1 + 102 + 2 + 30);
	stream.preempt(0);
	writer.poll_settle(&kio::Waiter::noop());
	let presence = readout();
	assert_eq!((presence.sent_bytes, presence.transmitted_bytes), (0, Some(130)));
}

/// A frame's header flushed apart from its payload mints no offset: only the write ending
/// the frame does, and a write ending mid-payload, which a reset may cut.
#[test]
fn egress_mints_no_offset_for_a_header() {
	let stream = Acking::default();
	let (mut writer, readout, _session) = session_billing(&stream);
	let waiter = &kio::Waiter::noop();
	write_frame(&mut writer, 100, 100);
	stream.offsets();

	writer.buffer_varint(100).unwrap();
	writer.frame(100, None);
	assert!(writer.poll_flush(waiter).is_ready());
	assert_eq!(stream.offsets(), 0, "the header alone");

	writer.buffer_raw(&[b'x'; 40]);
	assert!(writer.poll_flush(waiter).is_ready());
	assert_eq!(stream.offsets(), 1, "the write within the payload");

	writer.buffer_raw(&[b'x'; 60]);
	assert!(writer.poll_flush(waiter).is_ready());
	assert_eq!(stream.offsets(), 1, "the write ending the frame");

	stream.send(1 + 2 * 102);
	writer.poll_settle(waiter);
	assert_eq!(readout().transmitted_bytes, Some(200));
}

/// A transport that cannot see transmissions counts the payload the stream took as sent.
#[test]
fn egress_counts_taken_payload_transmitted_without_visibility() {
	let stream = Acking::unsupported();
	let (mut writer, readout, _session) = session_billing(&stream);
	write_frame(&mut writer, 100, 100);
	write_frame(&mut writer, 100, 60);
	writer.poll_settle(&kio::Waiter::noop());
	let presence = readout();
	assert_eq!((presence.sent_bytes, presence.transmitted_bytes), (160, Some(160)));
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

/// Each new frame on the same open stream can advance lag. The peer may
/// acknowledge several together, and can stop in the middle of any one.
#[kio::test]
async fn viewer_lag_follows_frame_offsets_across_reports() {
	use crate::{Path, Timestamp, frame::Frame, stats, track};
	use std::time::Duration;

	for peer_acks in [true, false] {
		let registry = stats::Registry::new(Default::default());
		let session = registry
			.tier(Default::default())
			.session(stats::SessionInfo::new(Path::empty()))
			.with_peer_acks(peer_acks);
		let track = track::Producer::new(Default::default(), "video", track::Info::timed());
		let mut sub = track
			.consume()
			.with_stats(session.egress(Path::from_static("live")))
			.subscribe(None)
			.await
			.unwrap();
		let report = || {
			let mut report = stats::Report::default();
			registry.report(&mut report, kio::clock::now());
			report.traffic[0].publisher
		};
		let frame = |ms| Frame::new(Timestamp::from_millis(ms).unwrap(), vec![0; 10]);
		let mut group = track.append_group(frame(0)).unwrap();
		let mut read = sub.recv_group().await.unwrap().unwrap();
		let stream = if peer_acks {
			Acking::default()
		} else {
			Acking::unsupported()
		};
		let mut writer = Writer::new(stream.clone(), crate::lite::Version::Lite07);
		writer.bill(read.delegate());
		let mut send = |writer: &mut Writer<Acking, _>, written: usize| {
			let Poll::Ready(Ok(Some(frame))) = read.poll_read_frame(&kio::Waiter::noop()) else {
				panic!("frame ready")
			};
			writer.buffer_varint(10).unwrap();
			writer.frame(10, Some(frame.timestamp));
			writer.buffer_raw(&[0; 10][..written]);
			assert!(writer.poll_flush(&kio::Waiter::noop()).is_ready());
			writer.poll_settle(&kio::Waiter::noop());
		};
		send(&mut writer, 10);
		stream.ack(writer.written());
		writer.poll_settle(&kio::Waiter::noop());
		kio::clock::sleep(Duration::from_secs(1)).await;
		let first = report();
		assert_eq!(first.lag.buckets()[0], if peer_acks { 10 } else { 0 });
		for ms in [100, 200, 300] {
			group.write_frame(frame(ms)).unwrap();
			send(&mut writer, 10);
		}
		let stalled = report();
		assert_eq!(stalled.lag.buckets()[3], if peer_acks { 30 } else { 0 });
		stream.ack(writer.written());
		writer.poll_settle(&kio::Waiter::noop());
		group.write_frame(frame(350)).unwrap();
		send(&mut writer, 10);
		group.write_frame(frame(360)).unwrap();
		send(&mut writer, 4);
		// A header the transport never took contributes no content.
		writer.buffer_varint(10).unwrap();
		writer.frame(10, Some(Timestamp::from_millis(370).unwrap()));
		drop(writer);
		let last = report();
		let json = serde_json::to_value(last).unwrap();
		if peer_acks {
			assert_eq!(last.lag.buckets(), &[10, 20, 0, 30, 0, 0, 0, 0]);
			assert_eq!(json["dropped"], serde_json::json!({"groups":1, "frames":2, "bytes":14}));
			assert_eq!((last.frames, last.bytes), (4, 40));
		} else {
			assert!(json.get("lag").is_none() && json.get("dropped").is_none());
			assert_eq!((last.frames, last.bytes), (5, 54));
		}
		assert_eq!(serde_json::from_value::<stats::Traffic>(json).unwrap(), last);
	}
}

#[test]
fn viewer_lag_stop_after_fin_settles_partial_payload() {
	let stream = Acking::default();
	let (mut writer, registry) = billing(&stream);
	writer.frame(10, Some(crate::Timestamp::ZERO));
	writer.buffer_raw(&[0; 10]);
	assert!(writer.poll_flush(&kio::Waiter::noop()).is_ready());
	writer.finish().unwrap();
	stream.send(11);
	stream.ack(5);
	stream.preempt(11);
	assert!(matches!(writer.poll_close(&kio::Waiter::noop()), Poll::Ready(Err(_))));
	assert_eq!(billed(&registry), (4, 0));
}

#[test]
fn viewer_lag_reset_preserves_late_acknowledgments() {
	use crate::{Path, Timestamp, stats};
	let registry = stats::Registry::new(Default::default());
	let session = registry
		.tier(Default::default())
		.session(stats::SessionInfo::new(Path::empty()))
		.with_peer_acks(true);
	let scope = session.egress(Path::from_static("live"));
	let sub = scope.subscribe();
	let stream = Acking::default();
	let mut writer = Writer::new(stream.clone(), crate::lite::Version::Lite07);
	writer.bill(scope.meter().for_group(Some(&sub), 0).delegate());
	for ms in 0..3 {
		writer.buffer_varint(10).unwrap();
		writer.frame(10, Some(Timestamp::from_millis(ms).unwrap()));
		writer.buffer_raw(&[0; 10]);
		assert!(writer.poll_flush(&kio::Waiter::noop()).is_ready());
	}
	stream.ack(11);
	stream.send(30);
	drop(writer);
	let mut observer = stream.0.lock().unwrap().report.take().unwrap();
	// One additional full frame and four bytes of the third arrived.
	observer(3, 6);
	drop(observer);
	let mut report = stats::Report::default();
	registry.report(&mut report, kio::clock::now());
	let traffic = report.traffic[0].publisher;
	assert_eq!((traffic.frames, traffic.bytes), (2, 24));
	assert_eq!(
		(traffic.dropped.frames, traffic.dropped.bytes, traffic.dropped.groups),
		(1, 6, 1)
	);
}
