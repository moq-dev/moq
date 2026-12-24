use crate::frame::Frame;
use std::{collections::VecDeque, sync::Arc};

use futures::FutureExt;

use super::*;
use crate::StreamError;
use crate::transport::poll::{Buffered, Chunks};

/// Records the STOP_SENDING code so a test can assert which registry it came from.
/// Shared with the test, so the codes outlive a dropped reader.
#[derive(Default, Clone)]
struct StopLog {
	stops: Arc<std::sync::Mutex<Vec<u32>>>,
	/// Whether the peer finished the stream; otherwise it parks.
	fin: bool,
}

impl StopLog {
	fn stops(&self) -> Vec<u32> {
		self.stops.lock().unwrap().clone()
	}
}

impl Chunks for StopLog {
	type Error = crate::lite::test_transport::SinkError;

	fn poll_read_chunk(&mut self, _: &kio::Waiter, _: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
		match self.fin {
			true => Poll::Ready(Ok(None)),
			false => Poll::Pending,
		}
	}

	fn stop(&mut self, code: u32) {
		self.stops.lock().unwrap().push(code);
	}
}

fn stop_log<V: StreamCodes>(version: V) -> Reader<Buffered<StopLog>, V> {
	Reader::new(Buffered::new(StopLog::default()), version)
}

/// A control message counts once, when it is consumed: never on a peek, a retry after
/// a short read, or a failed decode, and in full when it spans chunks.
#[test]
fn control_counts_consumed_messages_once() {
	use crate::{
		lite,
		stats::{Message, Registry, Tier, Totals},
	};
	let registry = Registry::new(Default::default());
	let session = registry
		.tier(Tier::default())
		.session(crate::stats::SessionInfo::new(crate::Path::from_static("")));
	let version = lite::Version::Lite07;
	let msg = lite::Probe {
		bitrate: Some(123),
		rtt: Some(4),
	};
	let bytes: &'static [u8] = msg.encode_bytes(version).unwrap().to_vec().leak();
	let size = bytes.len() as u64;
	let (head, tail) = bytes.split_at(2);
	let counted = || registry.snapshot().control();
	let probes = |n: u64| {
		vec![(
			Tier::default(),
			Message::Probe,
			Totals {
				rx: size * n,
				rx_messages: n,
				..Default::default()
			},
		)]
	};

	let mut reader = queue(&[bytes, head], version).with_stats(&session);
	let waiter = &kio::Waiter::noop();
	assert!(matches!(
		reader.poll_decode_peek_maybe::<lite::Probe>(waiter),
		Poll::Ready(Ok(Some(_)))
	));
	assert!(counted().is_empty());
	assert!(matches!(reader.poll_decode::<lite::Probe>(waiter), Poll::Ready(Ok(_))));
	assert_eq!(counted(), probes(1));

	// The second probe arrives in two chunks, so the reader parks and retries.
	assert!(reader.poll_decode::<lite::Probe>(waiter).is_pending());
	assert!(reader.poll_decode::<lite::Probe>(waiter).is_pending());
	assert_eq!(counted(), probes(1));
	reader.stream.get_mut().chunks.push_back(tail);
	assert!(matches!(reader.poll_decode::<lite::Probe>(waiter), Poll::Ready(Ok(_))));
	assert_eq!(counted(), probes(2));

	// A wrapped message counts its type too, as the sender's one encode does.
	let reply = lite::AuthReply::Error(lite::AuthError {
		code: 1,
		reason: "no".into(),
	});
	let reply: &'static [u8] = reply.encode_bytes(version).unwrap().to_vec().leak();
	reader.stream.get_mut().chunks.push_back(reply);
	assert!(matches!(
		reader.poll_decode::<lite::AuthReply>(waiter),
		Poll::Ready(Ok(_))
	));
	let auth = (
		Tier::default(),
		Message::Auth,
		Totals {
			rx: reply.len() as u64,
			rx_messages: 1,
			..Default::default()
		},
	);
	assert_eq!(counted(), [vec![auth.clone()], probes(2)].concat());

	// A body cut short inside its declared size is malformed, and never counted.
	reader.stream.get_mut().chunks.push_back(&[1, 0x80]);
	assert!(matches!(reader.poll_decode::<lite::Probe>(waiter), Poll::Ready(Err(_))));
	assert_eq!(counted(), [vec![auth], probes(2)].concat());
}

/// A read tells a message, a clean end, a stream cut inside a message, and malformed
/// bytes apart, without a caller matching the error.
#[test]
fn a_read_tells_a_cut_stream_from_malformed_bytes() {
	use crate::lite;
	let version = lite::Version::Lite07;
	let waiter = &kio::Waiter::noop();
	let probe = lite::Probe {
		bitrate: Some(123),
		rtt: Some(4),
	};
	let bytes: &'static [u8] = probe.encode_bytes(version).unwrap().to_vec().leak();

	let mut reader = queue(&[bytes], version);
	reader.stream.get_mut().fin = true;
	assert!(matches!(
		reader.poll_recv::<lite::Probe>(waiter),
		Poll::Ready(Recv::Message(_))
	));
	assert!(matches!(
		reader.poll_recv::<lite::Probe>(waiter),
		Poll::Ready(Recv::Ended)
	));

	// The stream finishes inside the message: a cut, not a violation.
	let mut reader = queue(&[&bytes[..2]], version);
	reader.stream.get_mut().fin = true;
	assert!(matches!(
		reader.poll_recv::<lite::Probe>(waiter),
		Poll::Ready(Recv::Truncated(_))
	));

	let mut reader = queue(&[&bytes[..2]], version);
	reader.stream.get_mut().reset = true;
	assert!(matches!(
		reader.poll_recv::<lite::Probe>(waiter),
		Poll::Ready(Recv::Reset(..))
	));

	// A body cut short inside its declared size is malformed.
	let mut reader = queue(&[&[1, 0x80]], version);
	assert!(matches!(
		reader.poll_recv::<lite::Probe>(waiter),
		Poll::Ready(Recv::Malformed(_))
	));
}

/// STOP_SENDING refuses a stream, so it must carry a stream code. Reusing the session
/// table here would have the peer decode it against the wrong registry: `Cancel` would
/// arrive as INTERNAL_ERROR, and `Unauthorized` as DELIVERY_TIMEOUT.
#[test]
fn abort_stops_with_a_stream_code() {
	const VERSION: crate::lite::Version = crate::lite::Version::Lite05;

	for (err, expected) in [
		(Error::Stream(StreamError::Cancel), StreamError::Cancel.to_code()),
		(Error::Lagged, StreamError::TooFarBehind.to_code()),
		(
			Error::Stream(StreamError::Unauthorized),
			StreamError::Unauthorized.to_code(),
		),
	] {
		let mut reader = stop_log(VERSION);
		reader.abort(&err);
		assert_eq!(
			reader.stream.get_ref().stops(),
			vec![expected],
			"{err:?} used the wrong registry"
		);
	}

	// The two registries disagree about 0 and 1, which is what makes the mix-up silent.
	assert_ne!(StreamError::Cancel.to_code(), crate::SessionError::Cancel.to_code());
}

/// And the registry follows the negotiated protocol, not just the stream direction. A
/// group dropped for being old is a moq-lite code with no moq-transport value, so
/// the same abort has to leave a different number on each wire.
#[test]
fn abort_stops_with_the_negotiated_protocols_code() {
	let mut lite = stop_log(crate::lite::Version::Lite05);
	lite.abort(&Error::Stream(StreamError::Old));

	let mut ietf = stop_log(crate::ietf::Version::Draft22);
	ietf.abort(&Error::Stream(StreamError::Old));

	assert_eq!(lite.stream.get_ref().stops(), vec![StreamError::Old.to_code()]);
	assert_eq!(ietf.stream.get_ref().stops(), vec![crate::ietf::error::INTERNAL_ERROR]);
	assert_ne!(lite.stream.get_ref().stops(), ietf.stream.get_ref().stops());
}

/// A requester that walks away by dropping its reader cancels, the same code a dropped
/// [`Writer`](super::super::Writer) resets with, so the peer never reads it as a fault. Once
/// per stream: an explicit abort keeps its own code, and a finished stream has nothing left
/// to stop.
#[test]
fn drop_stops_with_cancel() {
	for version in [
		crate::Version::from(crate::lite::Version::Lite05),
		crate::Version::from(crate::ietf::Version::Draft22),
	] {
		let log = StopLog::default();
		drop(Reader::new(Buffered::new(log.clone()), version));
		assert_eq!(
			log.stops()
				.iter()
				.map(|&code| version.decode_stream_code(code))
				.collect::<Vec<_>>(),
			vec![StreamError::Cancel],
			"{version:?}"
		);
	}

	let log = StopLog::default();
	let mut reader = Reader::new(Buffered::new(log.clone()), crate::lite::Version::Lite05);
	reader.abort(StreamError::Unauthorized);
	drop(reader);
	assert_eq!(log.stops(), vec![StreamError::Unauthorized.to_code()]);

	// Read to the FIN or not, a finished stream has nothing left to stop.
	for read in [false, true] {
		let log = StopLog {
			fin: true,
			..Default::default()
		};
		let mut reader = Reader::new(Buffered::new(log.clone()), crate::lite::Version::Lite05);
		if read {
			assert!(matches!(reader.poll_closed(&kio::Waiter::noop()), Poll::Ready(Ok(()))));
		}
		drop(reader);
		assert!(log.stops().is_empty(), "read: {read}");
	}
}

/// Counts wakes delivered to a parked consumer.
#[derive(Default)]
struct CountWaker(std::sync::atomic::AtomicUsize);

impl std::task::Wake for CountWaker {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	}
}

impl CountWaker {
	fn count(&self) -> usize {
		self.0.load(std::sync::atomic::Ordering::SeqCst)
	}
}

/// A group with one open frame, plus a consumer parked on its payload.
fn parked_frame(
	size: usize,
) -> (
	crate::frame::Producer,
	crate::frame::Consumer,
	kio::Waiter,
	Arc<CountWaker>,
) {
	let group = crate::group::Info { start: 0 }.produce();
	let mut consumer = group.consume();
	let frame = group
		.create_frame(crate::frame::Info {
			size: size as u64,
			timestamp: crate::Timestamp::ZERO,
		})
		.unwrap();

	let payload = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
	let wakes = Arc::new(CountWaker::default());
	let waiter = kio::Waiter::new(wakes.clone().into());

	(frame, payload, waiter, wakes)
}

/// Hands back one queued chunk per poll, then blocks: a stream whose socket has
/// delivered a burst and has nothing more for this turn. Finishes once `fin` is set and
/// the queue is empty, and reports a reset once `reset` is set.
#[derive(Default)]
struct Queue {
	chunks: VecDeque<&'static [u8]>,
	fin: bool,
	reset: bool,
}

impl Chunks for Queue {
	type Error = crate::lite::test_transport::SinkError;

	fn poll_read_chunk(&mut self, _: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
		let Some(chunk) = self.chunks.pop_front() else {
			if self.reset {
				return Poll::Ready(Err(Default::default()));
			}
			return match self.fin {
				true => Poll::Ready(Ok(None)),
				false => Poll::Pending,
			};
		};

		// The caller sizes the read, so a chunk larger than it spans two reads.
		let n = chunk.len().min(max);
		if n < chunk.len() {
			self.chunks.push_front(&chunk[n..]);
		}

		Poll::Ready(Ok(Some(Bytes::from_static(&chunk[..n]))))
	}

	fn stop(&mut self, _code: u32) {}

	fn poll_reset(&mut self, _: &kio::Waiter) -> Poll<Self::Error> {
		match self.reset {
			true => Poll::Ready(Default::default()),
			false => Poll::Pending,
		}
	}
}

fn queue<V: StreamCodes>(chunks: &[&'static [u8]], version: V) -> Reader<Buffered<Queue>, V> {
	Reader::new(
		Buffered::new(Queue {
			chunks: chunks.iter().copied().collect(),
			..Default::default()
		}),
		version,
	)
}

/// How many bytes the reader still has leased.
fn leased<V: StreamCodes>(reader: &mut Reader<Buffered<Queue>, V>) -> usize {
	let waiter = &kio::Waiter::noop();
	match reader.stream.poll_lease(waiter, 0) {
		Poll::Ready(Ok(lease)) => lease.remaining(),
		_ => panic!("a lease of nothing never waits"),
	}
}

/// A peer's EVICTED reset and the transport evicting the stream here read as the same
/// error, but only the local eviction marks the reader, so its group is not taken for
/// the peer's.
#[test]
fn only_a_local_eviction_marks_the_reader() {
	#[derive(Debug, thiserror::Error)]
	#[error("closed")]
	struct Closed {
		kind: crate::transport::CloseKind,
		stream: Option<u32>,
	}

	impl crate::transport::Error for Closed {
		fn session_error(&self) -> Option<(u32, String)> {
			None
		}
		fn stream_error(&self) -> Option<u32> {
			self.stream
		}
		fn close_kind(&self) -> crate::transport::CloseKind {
			self.kind
		}
	}

	let version = crate::lite::Version::Lite05;
	let mut evicted = false;
	let peer = Closed {
		kind: crate::transport::CloseKind::Transport,
		stream: Some(crate::StreamError::Evicted.to_code()),
	};
	let err = read_error(&version, &mut evicted, &Default::default(), peer);
	assert!(matches!(err, Error::Stream(crate::StreamError::Evicted)), "{err:?}");
	assert!(!evicted, "a peer's reset is not this side's eviction");

	let local = Closed {
		kind: crate::transport::CloseKind::Evicted,
		stream: None,
	};
	let err = read_error(&version, &mut evicted, &Default::default(), local);
	assert!(matches!(err, Error::Stream(crate::StreamError::Evicted)), "{err:?}");
	assert!(evicted);
}

/// A message cut across chunks decodes from a copy, waiting for exactly what its
/// prefix declared, and consumes only itself.
#[test]
fn a_message_across_chunks_waits_for_its_body() {
	// A size-prefixed goaway: size 3, then a 2 byte URI.
	let mut reader = queue(&[b"\x03", b"\x02a"], crate::lite::Version::Lite05);
	let waiter = &kio::Waiter::noop();
	let version = crate::lite::Version::Lite05;
	let mut goaway = |r: &mut Decoder<'_>| Ok(crate::lite::Goaway::decode(r, version)?.uri.into_owned());
	assert!(reader.poll_recv_with(waiter, &mut goaway).is_pending());
	assert_eq!(reader.want, 4, "the prefix declared the whole message");

	reader.stream.get_mut().chunks.push_back(b"bnext");
	assert!(matches!(
		reader.poll_recv_with(waiter, &mut goaway),
		Poll::Ready(Recv::Message(uri)) if uri == "ab"
	));
	assert_eq!(leased(&mut reader), 4, "what follows the message stays leased");
	assert!(reader.scratch.is_empty() || reader.scratch.capacity() <= SCRATCH_KEEP);
}

/// A copy that spans chunks is freed when the reader parks for more: the lease still
/// holds those bytes, so keeping the copy would double what a peer can make it hold.
#[test]
fn a_parked_decode_frees_its_copy() {
	const LEN: usize = 70_000;
	let mut head = Vec::new();
	Encoder::new(&mut head, crate::lite::Version::Lite05.into())
		.varint(LEN as u64)
		.unwrap();
	head.extend_from_slice(&[0; 10]);
	let head: &'static [u8] = head.leak();
	let body: &'static [u8] = vec![0; LEN - 10].leak();

	// Two length-prefixed fields: the first spans both chunks, the second never arrives.
	let mut reader = queue(&[head, body], crate::lite::Version::Lite05);
	let waiter = &kio::Waiter::noop();
	let res = reader.poll_with(waiter, true, |r| {
		r.bytes()?;
		r.bytes()?;
		Ok(())
	});
	assert!(res.is_pending());
	const { assert!(SCRATCH_KEEP < LEN) };
	assert!(reader.scratch.capacity() <= SCRATCH_KEEP);
	assert_eq!(
		leased(&mut reader),
		head.len() + body.len(),
		"the lease keeps the bytes"
	);
}

fn refuses_frame<T: for<'a> Decode<'a, V> + Debug, V: StreamCodes + Into<Form> + Copy>(
	prefix: &'static [u8],
	version: V,
	oversized: bool,
) {
	refuses_frame_with(prefix, version, oversized, |r| T::decode(r, version).map(|_| ()));
}

/// [`refuses_frame`] for a message that borrows, which `decode` reads and drops.
fn refuses_frame_with<V: StreamCodes + Into<Form> + Copy>(
	prefix: &'static [u8],
	version: V,
	oversized: bool,
	decode: impl FnMut(&mut Decoder<'_>) -> Result<(), DecodeError>,
) {
	let mut reader = queue(&[prefix, b"following bytes"], version);
	let waiter = &kio::Waiter::noop();
	let result = reader.poll_recv_with(waiter, decode);
	if oversized {
		assert!(
			matches!(
				result,
				Poll::Ready(Recv::Malformed(DecodeError::MessageTooLarge { .. }))
			),
			"{result:?}"
		);
	} else {
		assert!(
			matches!(result, Poll::Ready(Recv::Malformed(DecodeError::InvalidValue))),
			"{result:?}"
		);
	}
	assert_eq!(reader.stream.get_ref().chunks.len(), 1, "read past the complete frame");
	assert_eq!(leased(&mut reader), prefix.len());
}

#[test]
fn malformed_complete_frames_are_refused() {
	use crate::{Version, ietf, lite, setup};
	refuses_frame::<lite::Setup, _>(&[0], lite::Version::Lite05, false);
	refuses_frame_with(&[0], lite::Version::Lite05, false, |r| {
		lite::Goaway::decode(r, lite::Version::Lite05).map(|_| ())
	});
	refuses_frame_with(&[0, 0], ietf::Version::Draft22, false, |r| {
		ietf::GoAway::decode(r, ietf::Version::Draft22).map(|_| ())
	});
	for version in [lite::Version::Lite01, lite::Version::Lite02] {
		refuses_frame::<setup::Client, _>(&[0x20, 0, 0], Version::lite(version), false);
		refuses_frame::<setup::Server, _>(&[0x21, 0, 0], Version::lite(version), false);
	}
}

#[test]
fn oversized_setup_is_refused_at_the_prefix() {
	use crate::lite;
	for version in [lite::Version::Lite05, lite::Version::Lite06] {
		let mut prefix = Vec::new();
		Encoder::new(&mut prefix, version.into()).varint(65536).unwrap();
		refuses_frame::<lite::Setup, _>(prefix.leak(), version, true);
	}
}

#[test]
fn setup_at_the_limit_waits_for_its_body() {
	use crate::{Version, lite, setup};
	for version in [lite::Version::Lite01, lite::Version::Lite02] {
		let mut prefix = vec![0x20];
		Encoder::new(&mut prefix, version.into()).varint(65535).unwrap();
		assert!(matches!(
			setup::Client::decode_slice(&prefix, Version::lite(version)),
			Err(DecodeError::Short)
		));
		prefix[0] = 0x21;
		assert!(matches!(
			setup::Server::decode_slice(&prefix, Version::lite(version)),
			Err(DecodeError::Short)
		));
	}
	for version in [lite::Version::Lite05, lite::Version::Lite06] {
		let mut prefix = Vec::new();
		Encoder::new(&mut prefix, version.into()).varint(65535).unwrap();
		assert!(matches!(
			lite::Setup::decode_slice(&prefix, version),
			Err(DecodeError::Short)
		));
	}
}

#[test]
fn fragmented_setup_waits_for_its_body() {
	let mut reader = queue(&[b"\x01"], crate::lite::Version::Lite05);
	let waiter = &kio::Waiter::noop();
	assert!(reader.poll_decode::<crate::lite::Setup>(waiter).is_pending());
	reader.stream.get_mut().chunks.push_back(b"\x00");
	assert!(matches!(
		reader.poll_decode::<crate::lite::Setup>(waiter),
		Poll::Ready(Ok(_))
	));
	assert_eq!(leased(&mut reader), 0);
}

/// A FIN before the declared payload arrived is a wrong size, not a complete frame.
#[test]
fn a_fin_mid_frame_is_a_wrong_size() {
	let (mut frame, _payload, _waiter, _wakes) = parked_frame(9);
	let mut reader = queue(&[b"foo"], crate::lite::Version::Lite05);
	reader.stream.get_mut().fin = true;
	let waiter = &kio::Waiter::noop();
	assert!(matches!(
		reader.poll_read_frame(waiter, &mut frame),
		Poll::Ready(Err(Error::WrongSize))
	));
}

/// A group 17 MB past an idle reader, so its writer is paced.
fn paced_group() -> (crate::group::Producer, crate::group::Consumer) {
	let mut group = crate::group::Info { start: 0 }.produce();
	let idle = group.consume();
	let payload = Bytes::from(vec![0u8; 1 << 20]);
	for _ in 0..17 {
		group
			.write_frame(Frame::new(crate::Timestamp::ZERO, payload.clone()))
			.unwrap();
	}
	(group, idle)
}

/// A paused stream is not read, so it is watched for a reset instead: one ends the wait
/// at once, whether a frame waits to be admitted or to fill, rather than once the
/// group's reader moves.
#[test]
fn a_reset_ends_a_paused_stream() {
	let noop = &kio::Waiter::noop();

	let (group, _idle) = paced_group();
	let group = crate::recv::Group::new(group);
	let header = crate::frame::Header::from(crate::frame::Info {
		size: 1,
		timestamp: crate::Timestamp::ZERO,
	});
	use crate::transport::{
		memory,
		poll::{SendStream as _, Session as _},
	};
	let (publisher, relay) = memory::pair({
		let mut config = memory::Config::default();
		config.max_concurrent_uni_streams = Some(1);
		config
	});
	let Poll::Ready(Ok(mut send)) = publisher.poll_open_uni(noop, Default::default()) else {
		panic!("first stream has credit");
	};
	assert!(matches!(send.poll_write(noop, b"x"), Poll::Ready(Ok(1))));
	let Poll::Ready(Ok(stream)) = relay.poll_accept_uni(noop) else {
		panic!("group stream available");
	};
	let mut reader = Reader::new(stream, crate::lite::Version::Lite05);
	assert!(reader.poll_admit(noop, &group, &header).is_pending(), "paused to admit");
	send.reset_at(&send.offset(), StreamError::Cancel.to_code());
	let Poll::Ready(Err(err)) = reader.poll_admit(noop, &group, &header) else {
		panic!("reset must reach the paused group");
	};
	assert!(publisher.poll_open_uni(noop, Default::default()).is_pending());
	reader.abort(&err);
	assert!(matches!(
		publisher.poll_open_uni(noop, Default::default()),
		Poll::Ready(Ok(_))
	));

	let (group, _idle) = paced_group();
	let mut frame = group
		.create_frame(crate::frame::Info {
			size: 1,
			timestamp: crate::Timestamp::ZERO,
		})
		.unwrap();
	let mut reader = queue(&[b"x"], crate::lite::Version::Lite05);
	assert!(reader.poll_read_frame(noop, &mut frame).is_pending(), "paused to fill");
	reader.stream.get_mut().reset = true;
	assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Err(_))));
}

/// A frame that arrives whole in a larger chunk, as in a datagram it shares with other
/// frames, is copied out of it when it is at most [`COPY_WHOLE`], so caching it does not
/// keep the rest of the receive allocation alive. A larger one is cached as the chunk.
#[test]
fn a_small_whole_frame_is_copied_out_of_its_chunk() {
	let datagram: &'static [u8] = vec![7u8; 2 * COPY_WHOLE + 2].leak();
	for size in [1, COPY_WHOLE, COPY_WHOLE + 1] {
		let (mut frame, mut payload, waiter, _wakes) = parked_frame(size);
		let mut reader = queue(&[datagram], crate::lite::Version::Lite05);
		let noop = &kio::Waiter::noop();
		assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
		let _group = frame.finish().unwrap();
		let Poll::Ready(Ok(Some(chunk))) = payload.poll_read_chunk(&waiter) else {
			panic!("the committed frame has no payload");
		};
		assert_eq!(chunk, datagram[..size], "size={size}");
		assert_eq!(
			chunk.as_ptr() == datagram.as_ptr(),
			size > COPY_WHOLE,
			"size={size}: copied {}",
			size <= COPY_WHOLE
		);
		assert_eq!(
			leased(&mut reader),
			datagram.len() - size,
			"size={size}: the rest stays leased"
		);
	}
}

/// A consumer parked on the group cannot run until this task yields, so a burst of
/// chunks owes exactly one wake: at the boundary, from whoever wrote them. Every
/// other exit hands the wake to the caller's `finish` or `abort`.
#[test]
fn frame_payload_wakes_once_per_poll_turn() {
	let (mut frame, mut payload, waiter, wakes) = parked_frame(9);
	assert!(payload.poll_read_chunk(&waiter).is_pending());

	let mut reader = queue(&[b"foo", b"bar"], crate::lite::Version::Lite05);
	let noop = &kio::Waiter::noop();

	assert!(reader.poll_read_frame(noop, &mut frame).is_pending());
	assert_eq!(wakes.count(), 1, "two chunks in one turn owe one wake");

	let Poll::Ready(Ok(Some(chunk))) = payload.poll_read_chunk(&waiter) else {
		panic!("the boundary wake did not publish both chunks");
	};
	assert_eq!(chunk, Bytes::from_static(b"foobar"));

	// A turn that reads nothing must not touch the group at all.
	assert!(payload.poll_read_chunk(&waiter).is_pending());
	assert!(reader.poll_read_frame(noop, &mut frame).is_pending());
	assert_eq!(wakes.count(), 1, "an empty poll turn woke a consumer");

	// The tail completes the frame, so the loop returns without a wake of its own.
	// The commit is what publishes it, and the commit is the caller's to make.
	reader.stream.get_mut().chunks.push_back(b"baz");
	assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
	assert_eq!(wakes.count(), 1, "a full frame woke before it was committed");

	let _group = frame.finish().unwrap();
	assert_eq!(wakes.count(), 2);
}

/// Stands in for an egress consumer on another worker: it catches up and re-parks
/// before handing over each chunk, so every wake the drain loop issues while the
/// burst is in flight lands on a parked waiter and is counted.
struct Burst {
	chunks: Queue,
	payload: crate::frame::Consumer,
	waiter: kio::Waiter,
}

impl Chunks for Burst {
	type Error = crate::lite::test_transport::SinkError;

	fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
		// Start each turn with none of the last turn's registrations left.
		self.waiter = kio::Waiter::new(self.waiter.waker().clone());
		while self.payload.poll_read_chunk(&self.waiter).is_ready() {}
		self.chunks.poll_read_chunk(waiter, max)
	}

	fn stop(&mut self, _code: u32) {}
}

/// A sender at line rate can keep the drain loop `Ready` for as long as it likes, so
/// the loop's own boundary is not a bound on how long a parked consumer waits.
/// [`WAKE_BUDGET`] is.
#[test]
fn a_burst_past_the_budget_wakes_before_the_boundary() {
	const CHUNK: &[u8] = &[0u8; 8 * 1024];
	let chunks = 2 * WAKE_BUDGET / CHUNK.len();

	// One byte short, so the loop can never reach its `Ok(())` exit.
	let (mut frame, mut payload, waiter, wakes) = parked_frame(chunks * CHUNK.len() + 1);
	assert!(payload.poll_read_chunk(&waiter).is_pending());

	let mut reader = Reader::new(
		Buffered::new(Burst {
			chunks: Queue {
				chunks: std::iter::repeat_n(CHUNK, chunks).collect(),
				..Default::default()
			},
			payload,
			waiter,
		}),
		crate::lite::Version::Lite05,
	);
	let noop = &kio::Waiter::noop();
	assert!(reader.poll_read_frame(noop, &mut frame).is_pending());

	// Two budgets' worth, and the boundary is owed nothing by the time it arrives.
	assert_eq!(wakes.count(), 2, "the burst was withheld past its budget");
}

/// A leasing stream that keeps the credit of every byte read until a release, the way
/// a QUIC connection window does, counting what is held and what came back.
#[derive(Default)]
struct Credited {
	chunks: VecDeque<Bytes>,
	held: usize,
	released: usize,
	/// The pacing window, or the cap when zero.
	window: u64,
	/// Whether the peer finished the stream behind `chunks`.
	fin: bool,
	/// The window the peer is granted under, as the transport holds it, `None` for the full
	/// credit.
	in_force: Option<u64>,
	/// Every window set, in order.
	windows: Vec<u64>,
	/// The window in force as each release returned its credit.
	released_under: Vec<Option<u64>>,
}

struct CreditedLease<'a> {
	stream: &'a mut Credited,
	window: Option<u64>,
}

impl Drop for CreditedLease<'_> {
	fn drop(&mut self) {
		if let Some(window) = self.window.take() {
			self.stream.set_window(window);
		}
	}
}

impl Pause for Credited {
	fn window(&mut self) -> u64 {
		match self.window {
			0 => crate::model::pace::AHEAD,
			window => window,
		}
	}

	/// Shapes to the room itself, an allowance of none, so a test reads the window.
	fn shaper(&mut self) -> Shaper {
		const STREAM: u64 = u64::MAX / 2;
		Shaper {
			active: true,
			stream: STREAM,
			allowance: 0,
			current: self.in_force.unwrap_or(STREAM),
		}
	}

	fn shape(&mut self, room: Option<u64>, unsealed: u64) {
		if let Some(window) = self.shaper().window(room, unsealed) {
			self.set_window(window);
		}
	}
}

impl RecvStream for Credited {
	type Error = crate::lite::test_transport::SinkError;
	type Lease<'a> = CreditedLease<'a>;

	fn poll_lease(&mut self, _: &kio::Waiter, want: usize) -> Poll<Result<CreditedLease<'_>, Self::Error>> {
		match self.fin || self.chunks.iter().map(Bytes::len).sum::<usize>() >= want {
			true => Poll::Ready(Ok(CreditedLease {
				stream: self,
				window: None,
			})),
			false => Poll::Pending,
		}
	}

	fn set_priority(&mut self, _: i64) {}

	fn stop(&mut self, _: u32) {}

	fn set_window(&mut self, window: u64) -> Option<u64> {
		self.in_force = Some(window);
		self.windows.push(window);
		Some(window)
	}
}

impl Buf for CreditedLease<'_> {
	fn remaining(&self) -> usize {
		self.stream.chunks.iter().map(Bytes::len).sum()
	}

	fn chunk(&self) -> &[u8] {
		self.stream.chunks.front().map_or(&[], |chunk| &chunk[..])
	}

	fn advance(&mut self, n: usize) {
		let front = self.stream.chunks.front_mut().expect("advanced past the lease");
		front.advance(n);
		if front.is_empty() {
			self.stream.chunks.pop_front();
		}
		self.stream.held += n;
	}
}

impl Lease for CreditedLease<'_> {
	fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		self.stream.chunks.iter().map(|chunk| &chunk[..])
	}

	fn is_fin(&self) -> bool {
		self.stream.fin
	}

	fn release(mut self) {
		if let Some(window) = self.window.take() {
			self.stream.set_window(window);
		}
		self.stream.released += std::mem::take(&mut self.stream.held);
		self.stream.released_under.push(self.stream.in_force);
	}

	fn set_window(&mut self, window: u64) {
		self.window = Some(window);
	}
}

/// A frame returns its receive credit as each segment seals, so however large it is,
/// it never holds more than one segment of the window, even when a chunk straddles
/// the boundary.
#[test]
fn a_frame_returns_credit_per_segment() {
	use crate::frame::SEGMENT;
	const SIZE: usize = 2 * SEGMENT + SEGMENT / 2;
	const CHUNK: usize = 100_000;

	let (mut frame, mut payload, waiter, _wakes) = parked_frame(SIZE);
	let data = Bytes::from((0..SIZE).map(|i| (i % 251) as u8).collect::<Vec<_>>());
	let mut reader = Reader::new(Credited::default(), crate::lite::Version::Lite05);
	let noop = &kio::Waiter::noop();

	let mut sent = 0;
	let done = loop {
		let next = (sent + CHUNK).min(SIZE);
		reader.stream.chunks.push_back(data.slice(sent..next));
		sent = next;
		let res = reader.poll_read_frame(noop, &mut frame);
		let stream = &reader.stream;
		if res.is_ready() {
			break res;
		}
		assert_eq!(stream.released, sent / SEGMENT * SEGMENT, "credit returned off a seal");
		assert!(stream.held < SEGMENT, "{} bytes held past a segment", stream.held);
	};
	assert!(matches!(done, Poll::Ready(Ok(()))));
	assert_eq!(reader.stream.released, SIZE);

	let _group = frame.finish().unwrap();
	let mut read = Vec::new();
	while let Poll::Ready(Ok(Some(chunk))) = payload.poll_read_chunk(&waiter) {
		read.extend_from_slice(&chunk);
	}
	assert_eq!(read, data);
}

/// A frame of `size` whose writer is paced at `window` by the idle reader of the one-byte frame
/// before it.
fn paced_frame(
	size: usize,
	window: u64,
) -> (
	crate::frame::Producer,
	crate::group::Consumer,
	Reader<Credited, crate::lite::Version>,
) {
	let mut group = crate::group::Info { start: 0 }.produce();
	let idle = group.consume();
	group
		.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"x")))
		.unwrap();
	let frame = group
		.create_frame(crate::frame::Info {
			size: size as u64,
			timestamp: crate::Timestamp::ZERO,
		})
		.unwrap();
	let stream = Credited {
		window,
		..Default::default()
	};
	(frame, idle, Reader::new(stream, crate::lite::Version::Lite05))
}

/// A stream paced partway through a segment reads on to its seal before pausing, its credit
/// sized to at least the rest of that segment meanwhile. Paused, it drains what it was already
/// granted, holding none of it and granting nothing more, until its reader moves.
#[test]
fn a_paused_stream_drains_what_it_was_granted() {
	use crate::frame::SEGMENT;
	const CHUNK: usize = 100_000;

	let (mut frame, mut idle, mut reader) = paced_frame(2 * SEGMENT, SEGMENT as u64 / 2);
	// One chunk straddles the seal, past which the writer is paced.
	const CHUNKS: usize = SEGMENT / CHUNK + 1;
	for _ in 0..CHUNKS {
		reader.stream.chunks.push_back(Bytes::from(vec![0u8; CHUNK]));
	}
	let wakes = Arc::new(CountWaker::default());
	let waiter = &kio::Waiter::new(wakes.clone().into());
	assert!(reader.poll_read_frame(waiter, &mut frame).is_pending());

	let stream = &mut reader.stream;
	assert_eq!(stream.released, CHUNKS * CHUNK, "drained past the seal");
	assert_eq!(stream.held, 0, "holding nothing taken");
	assert_eq!(
		*stream.released_under,
		[Some(SEGMENT as u64), Some(0)],
		"the next segment to seal, then nothing once paused"
	);

	// Another chunk already on its way drains too.
	stream.chunks.push_back(Bytes::from(vec![0u8; CHUNK]));
	assert!(reader.poll_read_frame(waiter, &mut frame).is_pending());
	assert_eq!(reader.stream.released, (CHUNKS + 1) * CHUNK);
	assert_eq!(reader.stream.in_force, Some(0));

	// The reader catches up, so the peer may send the rest of the frame.
	let woken = wakes.count();
	assert!(idle.read_frame().now_or_never().unwrap().unwrap().is_some());
	assert!(wakes.count() > woken, "the reader moving wakes the stream");
	assert!(reader.poll_read_frame(waiter, &mut frame).is_pending());
	let rest = (2 * SEGMENT - (CHUNKS + 1) * CHUNK) as u64;
	assert!(reader.stream.in_force.unwrap() >= rest, "partway through a segment");
}

/// A stream paused as its frame completes reopens while it waits for the next header, though
/// no writer is waiting on the gate: with no credit, that header could never arrive.
#[test]
fn a_paused_stream_reopens_waiting_for_a_header() {
	const SIZE: usize = 1000;
	let (mut frame, mut idle, mut reader) = paced_frame(SIZE, 100);
	let wakes = Arc::new(CountWaker::default());
	let waiter = &kio::Waiter::new(wakes.clone().into());
	reader.stream.chunks.push_back(Bytes::from(vec![0u8; SIZE]));
	assert!(matches!(
		reader.poll_read_frame(waiter, &mut frame),
		Poll::Ready(Ok(()))
	));
	let _group = frame.finish().unwrap();
	assert_eq!(reader.stream.in_force, Some(0));

	assert!(reader.poll_varint(waiter).is_pending());
	assert_eq!(reader.stream.in_force, Some(0), "still too far ahead");
	let woken = wakes.count();
	for _ in 0..2 {
		assert!(idle.read_frame().now_or_never().unwrap().unwrap().is_some());
	}
	assert!(wakes.count() > woken, "the reader moving wakes the stream");
	assert!(reader.poll_varint(waiter).is_pending());
	assert!(reader.stream.in_force.unwrap() > 0, "the header has credit");
}

/// A paused stream still notices its FIN: one cut short fails the frame.
#[test]
fn a_paused_stream_notices_its_end() {
	let (mut frame, _idle, mut reader) = paced_frame(1000, 100);
	let noop = &kio::Waiter::noop();
	assert!(reader.poll_read_frame(noop, &mut frame).is_pending());
	reader.stream.fin = true;
	assert!(matches!(
		reader.poll_read_frame(noop, &mut frame),
		Poll::Ready(Err(Error::WrongSize))
	));
}

/// Paced, a writer still admits frames that fit the live tail beside all its fastest reader has
/// yet to take, draining the stream without shedding any of those. The first that does not fit
/// leaves the stream unread, granting nothing, until the reader moves.
#[test]
fn a_paused_stream_admits_what_the_tail_holds() {
	const FRAME: usize = 1 << 20;
	let group = crate::group::Info { start: 0 }.produce();
	let mut idle = group.consume();
	let mut group = crate::recv::Group::new(group);
	let info = crate::frame::Info {
		size: FRAME as u64,
		timestamp: crate::Timestamp::ZERO,
	};
	let mut reader = Reader::new(Credited::default(), crate::lite::Version::Lite05);
	let noop = &kio::Waiter::noop();
	let payload = Bytes::from(vec![0u8; FRAME]);
	let mut admitted = 0;
	while let Poll::Ready(res) = reader.poll_admit(noop, &group, &info.into()) {
		res.unwrap();
		let mut frame = group.create_object(info.into()).unwrap();
		reader.stream.chunks.push_back(payload.clone());
		assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
		group.restore(frame.finish().unwrap());
		admitted += 1;
	}
	let ahead = crate::model::pace::AHEAD as usize / FRAME;
	assert!(admitted > ahead, "{admitted} frames, paced at {ahead}");
	assert_eq!(reader.stream.in_force, Some(0), "left unread");
	assert_eq!(reader.stream.released, admitted * FRAME);

	for _ in 0..admitted {
		let frame = idle.read_frame().now_or_never().expect("held").expect("never shed");
		assert_eq!(frame.unwrap().payload.len(), FRAME);
	}
	assert!(matches!(
		reader.poll_admit(noop, &group, &info.into()),
		Poll::Ready(Ok(()))
	));
	assert!(reader.stream.in_force.unwrap() > 0);
}

/// While a reader holds the group back, ingest sizes the stream's credit to the room the
/// group has left, a frame short, since it pauses once the next frame does not fit.
#[test]
fn credit_is_shaped_a_frame_short_of_the_room() {
	const FRAME: usize = 1000;
	const WINDOW: u64 = 100_000;

	let group = crate::group::Info { start: 0 }.produce();
	let _idle = group.consume();
	let mut group = crate::recv::Group::new(group);
	let info = crate::frame::Info {
		size: FRAME as u64,
		timestamp: crate::Timestamp::ZERO,
	};
	let stream = Credited {
		window: WINDOW,
		..Default::default()
	};
	let mut reader = Reader::new(stream, crate::lite::Version::Lite05);
	let noop = &kio::Waiter::noop();
	let mut room = None;
	for _ in 0..3 {
		assert!(matches!(
			reader.poll_admit(noop, &group, &info.into()),
			Poll::Ready(Ok(()))
		));
		let mut frame = group.create_object(info.into()).unwrap();
		reader.stream.chunks.push_back(Bytes::from(vec![0u8; FRAME]));
		assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
		room = frame.room(WINDOW, 0);
		group.restore(frame.finish().unwrap());
	}

	let room = room.expect("a reader holds it back");
	assert!(room <= WINDOW - 3 * FRAME as u64, "the frames took room");
	assert_eq!(
		reader.stream.windows.last(),
		Some(&(room - FRAME as u64)),
		"a frame short, nothing more to seal between frames"
	);
}

/// The window shrinks as the lease goes back, in the same step as the credit returns: a
/// shrink after the hand back could lose the race to a grant the transport builds from the
/// old window, and credit granted cannot be taken back, so the stream would hold more than
/// its allowance once it pauses.
#[test]
fn the_window_shrinks_as_the_credit_returns() {
	const FRAME: usize = 1000;
	const WINDOW: u64 = 100_000;

	let group = crate::group::Info { start: 0 }.produce();
	let _idle = group.consume();
	let mut group = crate::recv::Group::new(group);
	let info = crate::frame::Info {
		size: FRAME as u64,
		timestamp: crate::Timestamp::ZERO,
	};
	let stream = Credited {
		window: WINDOW,
		..Default::default()
	};
	let mut reader = Reader::new(stream, crate::lite::Version::Lite05);
	let noop = &kio::Waiter::noop();
	for _ in 0..3 {
		assert!(matches!(
			reader.poll_admit(noop, &group, &info.into()),
			Poll::Ready(Ok(()))
		));
		let mut frame = group.create_object(info.into()).unwrap();
		reader.stream.chunks.push_back(Bytes::from(vec![0u8; FRAME]));
		assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
		let room = frame.room(WINDOW, 0).expect("a reader holds it back");
		group.restore(frame.finish().unwrap());

		assert_eq!(
			reader.stream.released_under.last(),
			Some(&Some(room - FRAME as u64)),
			"the credit returned under the window the chunk left room for"
		);
	}
}
