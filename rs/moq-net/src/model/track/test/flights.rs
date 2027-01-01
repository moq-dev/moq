//! Groups shed or evicted mid-delivery, and the flights that refetch their frames.

use super::*;

/// Frame `index` of the groups below: 16 KiB naming its index.
fn numbered(index: u32) -> bytes::Bytes {
	bytes::Bytes::from(index.to_le_bytes().repeat(4096))
}

/// One live group grows through a pool far smaller than it: pool debt sheds its front,
/// memory stays near the pool, a reader that keeps up reads every frame, and a late
/// reader is `Evicted`.
#[test]
#[cfg(feature = "async")]
fn a_live_group_sheds_its_front_under_pressure() {
	const POOL: u64 = 4 * 1024 * 1024;
	let pool = cache::Pool::new(cache::Config::default().with_capacity(POOL));
	let producer = track_producer_pooled("test", pool.clone());
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	let mut reader = live.consume();
	let mut late = live.consume();
	// 48 MiB, past the 32 MiB tail: pool debt sheds first.
	for index in 0..3_000 {
		live.write_frame(Frame::new(live.key_time(), numbered(index))).unwrap();
		let frame = reader.read_frame().now_or_never().unwrap();
		let frame = frame.unwrap_or_else(|err| panic!("frame {index}: {err}")).unwrap();
		assert_eq!(frame.payload, numbered(index));
		assert!(pool.used() < 2 * POOL, "frame {index}: {} bytes held", pool.used());
	}
	assert!(matches!(
		late.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert!(!live.handle().is_aborted(), "shedding never ends the group");
}

/// A join onto a group whose first frame was shed asks for a new group on a track that
/// opts into refresh, rather than reading a group it could only see `Evicted` in.
#[test]
fn a_join_past_a_shed_first_frame_wants_a_new_group() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(256 * 1024));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool,
			..Default::default()
		}),
		"test",
		Info::default().with_refresh(Refresh::default().with_ratio(1_000_000)),
	);
	let mut live = producer.append_next().unwrap();
	for index in 0..1_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	let _subscriber = producer.subscribe(None);
	assert_eq!(producer.demand().wanted_start(), Some(1));
}

/// A reader that reaches a shed frame of the newest group asks for a new group on a
/// track that opts into refresh.
#[test]
#[cfg(feature = "async")]
fn a_reader_at_a_shed_frame_wants_a_new_group() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(256 * 1024));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool,
			..Default::default()
		}),
		"test",
		Info::default().with_refresh(Refresh::default().with_ratio(1_000_000)),
	);
	// Joined before the group grew, so the join asks for nothing.
	let _subscriber = producer.subscribe(None);
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	for index in 0..1_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	assert_eq!(producer.demand().wanted_start(), Some(0), "nothing asked yet");
	assert!(matches!(
		reader.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert_eq!(producer.demand().wanted_start(), Some(1), "the reader asked");

	let _joined = producer.subscribe(None);
	assert_eq!(
		producer.demand().wanted_start(),
		Some(1),
		"a join asks for the same group"
	);
}

/// The frame a read takes right now, as its number in [`numbered`].
#[cfg(feature = "async")]
fn read_numbered(reader: &mut group::Consumer) -> Option<u32> {
	let frame = reader.read_frame().now_or_never()?;
	let frame = frame.expect("read failed").expect("the group ended");
	Some(u32::from_le_bytes(frame.payload[..4].try_into().unwrap()))
}

/// [`read_numbered`], peeking first as a reader that reserves memory does: the peek answers for
/// the very frame the read then takes, and waits when it would.
#[cfg(feature = "async")]
fn peek_numbered(reader: &mut group::Consumer) -> Option<u32> {
	let index = reader.index();
	let peeked = reader.peek_frame().now_or_never();
	assert_eq!(reader.index(), index, "a peek takes nothing");
	let Some(peeked) = peeked else {
		assert!(reader.read_frame().now_or_never().is_none(), "the read waits too");
		return None;
	};
	let peeked = peeked.expect("peek failed").expect("the group ended");
	let frame = reader.read_frame().now_or_never().expect("peeked");
	let frame = frame.expect("read failed").expect("the group ended");
	assert_eq!(peeked.size, frame.payload.len() as u64);
	assert_eq!(peeked.timestamp, frame.timestamp);
	Some(u32::from_le_bytes(frame.payload[..4].try_into().unwrap()))
}

/// Both ways to read the frames of the groups below.
#[cfg(feature = "async")]
const READS: [fn(&mut group::Consumer) -> Option<u32>; 2] = [read_numbered, peek_numbered];

/// Read the warm head a reflyable copy kept below the front it shed, in order from frame 0,
/// returning how many frames it held: where a reader joining at frame 0 boards a flight.
#[cfg(feature = "async")]
fn read_warm(reader: &mut group::Consumer) -> u32 {
	let index = read_front(reader);
	assert!(index > 0, "a warm head");
	index
}

/// Read what a copy still holds of its front, in order until pending: its warm head, or
/// nothing once pool debt dropped that too.
#[cfg(feature = "async")]
fn read_front(reader: &mut group::Consumer) -> u32 {
	let mut index = 0;
	while let Some(frame) = read_numbered(reader) {
		assert_eq!(frame, index, "the warm head holds the group's front in order");
		index += 1;
	}
	index
}

/// A reader partway through a live group the pool evicted with a frame still arriving is
/// owed the rest: it boards a flight from the frame it reached, as after a shed.
#[test]
#[cfg(feature = "async")]
fn a_reader_of_a_group_evicted_while_arriving_boards_a_flight() {
	READS.into_iter().for_each(evicted_while_arriving);
}

#[cfg(feature = "async")]
fn evicted_while_arriving(read: fn(&mut group::Consumer) -> Option<u32>) {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(0)))
		.unwrap();
	assert_eq!(read(&mut reader), Some(0));
	let handle = live.handle();
	let payload = numbered(1);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	handle.shed_all();

	assert_eq!(read(&mut reader), None, "aboard, waiting on the handler");
	assert!(
		reader.poll_finished(&kio::Waiter::noop()).is_pending(),
		"the copy's eviction is not the group's end"
	);
	let fill = match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("a flight is asked"),
	};
	assert_eq!(fill.start(), Position { group: 0, frame: 1 });
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	flight
		.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(1)))
		.unwrap();
	assert_eq!(read(&mut reader), Some(1), "the rest of the group");
	flight.finish().unwrap();
	assert!(
		matches!(reader.poll_finished(&kio::Waiter::noop()), Poll::Ready(Ok(2))),
		"the flight's end"
	);
	drop(arriving);
}

/// A frame taken still arriving, partly read when the pool evicts its copy, reads the
/// rest of its bytes from a flight of the group from that frame.
#[test]
#[cfg(feature = "async")]
fn a_frame_evicted_while_arriving_resumes_on_a_flight() {
	let noop = kio::Waiter::noop();
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let handle = live.handle();
	let payload = numbered(0);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	let Poll::Ready(Ok(Some(mut frame))) = reader.poll_next_frame(&noop) else {
		panic!("the arriving frame");
	};
	assert!(matches!(frame.poll_read_chunk(&noop), Poll::Ready(Ok(Some(chunk))) if chunk == payload[..2]));
	handle.shed_all();

	let (flag, waiter) = Flag::waiter();
	assert!(frame.poll_read_chunk(&waiter).is_pending(), "boarding a flight");
	let fill = match requests.poll_requested_fill(&noop) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("a flight is asked"),
	};
	assert_eq!(fill.start(), Position { group: 0, frame: 0 });
	let flight = fill.accept(0, None).unwrap().expect("a fresh group");
	let demand = flight.handle();
	let mut flying = flight.create_frame(frame_info(&payload)).unwrap();
	flying.write(payload.slice(..8)).unwrap();
	assert!(flag.take(), "the flight woke the read");
	let mut rest = Vec::new();
	let mut read = |frame: &mut crate::frame::Consumer| loop {
		match frame.poll_read_chunk(&noop) {
			Poll::Ready(Ok(Some(chunk))) => rest.extend_from_slice(&chunk),
			Poll::Ready(Ok(None)) => return true,
			Poll::Pending => return false,
			other => panic!("the rest of the frame: {:?}", other.map(|res| res.map(|_| ()))),
		}
	};
	assert!(!read(&mut frame), "the flight's frame is still arriving");
	// The handler serves a flight its readers took for as long as its group is read.
	assert!(
		demand.poll_unwanted(&noop).is_pending(),
		"the frame being read keeps its flight wanted"
	);
	flying.write(payload.slice(8..)).unwrap();
	assert!(read(&mut frame), "the rest of the frame");
	assert_eq!(rest, payload[2..], "past the bytes already read");
	drop(arriving);
}

/// A caller that only awaits the end of a group the pool evicted mid-frame boards the
/// flight for the rest itself, so the flight wakes it and the group ends when the flight
/// does.
#[test]
#[cfg(feature = "async")]
fn the_end_of_a_group_evicted_while_arriving_waits_on_its_flight() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(0)))
		.unwrap();
	assert_eq!(read_numbered(&mut reader), Some(0));
	let handle = live.handle();
	let payload = numbered(1);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	handle.shed_all();

	let (flag, waiter) = Flag::waiter();
	assert!(
		reader.poll_finished(&waiter).is_pending(),
		"the copy's eviction is not the group's end"
	);
	let fill = match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("the end asks a flight"),
	};
	assert_eq!(fill.start(), Position { group: 0, frame: 1 });
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	assert!(flag.take(), "the accepted flight woke the end");
	assert!(reader.poll_finished(&waiter).is_pending(), "the flight is open");
	flight
		.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(1)))
		.unwrap();
	flight.finish().unwrap();
	assert!(flag.take(), "the flight's finish woke the end");
	// The cursor's own index, as for any finished group, and the frame it has yet to
	// read comes from the flight.
	assert!(
		matches!(reader.poll_finished(&waiter), Poll::Ready(Ok(1))),
		"the flight's end"
	);
	assert_eq!(read_numbered(&mut reader), Some(1), "read from the flight");
	drop(arriving);
}

/// A reader of a compressed group that fell off, awaiting only its end, boards a flight
/// from frame 0 to rebuild the decoder, and the end it reports is its own frame, not the
/// flight's frame 0.
#[test]
#[cfg(feature = "async")]
fn the_end_of_a_compressed_group_on_its_flight_stays_where_the_reader_is() {
	let producer = track_producer("test", Info::default().with_compression(Compression::Deflate));
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let mut behind = live.consume();
	for index in 0..3_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut reader), Some(index));
		if index < 10 {
			assert_eq!(read_numbered(&mut behind), Some(index));
		}
	}

	// The live copy shed frame 10, which the decoder is past.
	let waiter = kio::Waiter::noop();
	assert!(behind.poll_finished(&waiter).is_pending(), "boarding a flight");
	let fill = asked(&requests).expect("the end asks a flight");
	assert_eq!(fill.start(), Position { group: 0, frame: 0 }, "from frame 0");
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	for index in 0..12 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
	}
	flight.finish().unwrap();
	assert!(
		matches!(behind.poll_finished(&waiter), Poll::Ready(Ok(10))),
		"the reader's own frame"
	);
	assert_eq!(read_numbered(&mut behind), Some(10), "read from the flight");
}

/// A group the pool evicted while it arrived, whose flight the handler refuses as too
/// old, ends `Old`: the frames are gone because the group is stale, which a reader skips
/// as within its budget, not because the cache lost them.
#[test]
#[cfg(feature = "async")]
fn a_flight_refused_as_stale_ends_the_group_old() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(0)))
		.unwrap();
	assert_eq!(read_numbered(&mut reader), Some(0));
	let handle = live.handle();
	let payload = numbered(1);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	handle.shed_all();

	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_finished(&waiter).is_pending(), "boarding a flight");
	let fill = match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("the end asks a flight"),
	};
	// As a session reads the refusal off the wire.
	fill.refuse_groups(0..1, Error::Stream(StreamError::Old));
	assert!(flag.take(), "the refusal woke the end");
	assert!(
		matches!(
			reader.poll_finished(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Old)))
		),
		"stale, not evicted"
	);
	drop(arriving);
}

/// A read or end waiting on the flight for a group evicted mid-frame gives up once the
/// reader's budget does: the evicted copy has no frame left for the budget to judge.
#[test]
#[cfg(feature = "async")]
fn a_wait_on_a_flight_ends_on_the_budget() {
	for end_only in [false, true] {
		let noop = kio::Waiter::noop();
		let mut producer = track_producer("test", Info::timed());
		let requests = producer.requests().partial_groups();
		let mut subscriber = producer.subscribe(None);
		let mut live = producer.append_next().unwrap();
		live.write_frame(Frame::new(live.key_time(), numbered(0))).unwrap();
		let mut reader = subscriber
			.recv_group()
			.now_or_never()
			.unwrap()
			.unwrap()
			.expect("group 0");
		assert_eq!(read_numbered(&mut reader), Some(0));
		let handle = live.handle();
		let payload = numbered(1);
		let info = frame::Info {
			size: payload.len() as u64,
			timestamp: live.key_time(),
		};
		let mut arriving = live.create_frame(info).unwrap();
		arriving.write(payload.slice(..2)).unwrap();
		handle.shed_all();

		let poll = |reader: &mut group::Consumer| match end_only {
			true => reader.poll_finished(&noop).map(|res| res.map(drop)),
			false => reader.poll_next_frame(&noop).map(|res| res.map(drop)),
		};
		assert!(poll(&mut reader).is_pending(), "boarding a flight");
		let _fill = asked(&requests).expect("a flight is asked");
		append_at(&mut producer, 1000);
		assert!(
			matches!(poll(&mut reader), Poll::Ready(Err(Error::Stream(StreamError::Old)))),
			"end only: {end_only}"
		);
		drop(arriving);
	}
}

/// A frame of a sparse copy, taken still arriving, ends with its copy's eviction: a
/// flight asks from the frame's ordinal, which names another Object on that copy.
#[test]
#[cfg(feature = "async")]
fn a_sparse_frame_evicted_while_arriving_asks_no_flight() {
	let noop = kio::Waiter::noop();
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let live = producer.append_next().unwrap();
	live.set_wire(group::Wire {
		sparse: true,
		first_object: true,
		first_id: 0,
		extensions: false,
		has_end: false,
		hole: None,
		last: None,
	})
	.unwrap();
	let mut reader = live.consume();
	let handle = live.handle();
	let payload = numbered(0);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	let Poll::Ready(Ok(Some(mut frame))) = reader.poll_next_frame(&noop) else {
		panic!("the arriving frame");
	};
	assert!(matches!(frame.poll_read_chunk(&noop), Poll::Ready(Ok(Some(_)))));
	handle.shed_all();

	assert!(matches!(
		frame.poll_read_chunk(&noop),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert!(asked(&requests).is_none(), "no flight is asked");
	drop(arriving);
}

/// Only the pool's eviction boards a flight, not an abort that merely carries its error.
#[test]
#[cfg(feature = "async")]
fn an_abort_with_the_eviction_error_asks_no_flight() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(0)))
		.unwrap();
	assert_eq!(read_numbered(&mut reader), Some(0));
	live.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();

	assert!(matches!(
		reader.poll_finished(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert!(asked(&requests).is_none(), "no flight is asked");
}

/// A late joiner of a live group that shed its front boards a flight from frame 0,
/// served by the track's handler, reads it as the handler writes it, and hands over to
/// the live copy once that copy holds its frame within reach of the live reader. The
/// flight is then unwanted, so its handler stops.
#[test]
#[cfg(feature = "async")]
fn a_late_joiner_rides_a_flight_and_hands_over() {
	READS.into_iter().for_each(late_joiner_rides);
}

#[cfg(feature = "async")]
fn late_joiner_rides(read: fn(&mut group::Consumer) -> Option<u32>) {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let mut late = live.consume();
	// 48 MiB, half again the live tail.
	const FRAMES: u32 = 3_000;
	for index in 0..FRAMES {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut reader), Some(index));
	}

	// The front was shed past the warm head: the late reader reads that at once, then asks
	// the handler for a flight from where it ends.
	let warm = read_warm(&mut late);
	let fill = match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("a flight is asked"),
	};
	assert_eq!(
		fill.start(),
		Position {
			group: 0,
			frame: warm as u64
		}
	);
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	assert_eq!(read(&mut late), None, "aboard, waiting on the handler");
	let unwanted = |flight: &group::Producer| flight.handle().poll_unwanted(&kio::Waiter::noop()).is_ready();
	assert!(!unwanted(&flight), "ridden");

	// The handler writes as the rider reads, until the rider leaves for the live copy.
	let mut index = warm;
	while !unwanted(&flight) {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read(&mut late), Some(index));
		index += 1;
		assert!(index < FRAMES, "handed over before the flight caught up");
	}
	// The live writer runs its whole (local, 2 MiB) window ahead of the live reader at once:
	// the rider, as far behind that reader as it was admitted, keeps its frame.
	let mut written = FRAMES;
	while live
		.poll_ready(&kio::Waiter::noop(), &frame_info(&numbered(0)))
		.is_ready()
	{
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(written)))
			.unwrap();
		written += 1;
	}
	assert!(written > FRAMES + 100, "a whole window: {written}");
	while index < written {
		assert_eq!(read(&mut late), Some(index), "frame {index} from the live copy");
		index += 1;
	}
	assert_eq!(read(&mut late), None, "at the live edge");
}

/// A plain reader of a compressed group that fell off boards a flight from frame 0,
/// since every later frame builds on the ones before it, and skips the frames before its
/// own as the handler writes them. It then hands over to the live copy.
#[test]
#[cfg(feature = "async")]
fn a_compressed_flight_starts_at_frame_0_and_its_rider_skips_ahead() {
	READS.into_iter().for_each(compressed_rider_skips);
}

#[cfg(feature = "async")]
fn compressed_rider_skips(read: fn(&mut group::Consumer) -> Option<u32>) {
	let producer = track_producer("test", Info::default().with_compression(Compression::Deflate));
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let mut behind = live.consume();
	const FRAMES: u32 = 3_000;
	for index in 0..FRAMES {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut reader), Some(index));
		if index < 10 {
			assert_eq!(read(&mut behind), Some(index));
		}
	}

	// The live reader's inflated copy shed frame 10, which the decoder is past.
	assert_eq!(read(&mut behind), None);
	let fill = asked(&requests).expect("a flight");
	assert_eq!(fill.start(), Position { group: 0, frame: 0 }, "from frame 0");
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	let unwanted = |flight: &group::Producer| flight.handle().poll_unwanted(&kio::Waiter::noop()).is_ready();
	for index in 0..10 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read(&mut behind), None, "frame {index} is skipped");
	}
	let mut index = 10;
	while !unwanted(&flight) {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read(&mut behind), Some(index));
		index += 1;
		assert!(index < FRAMES, "handed over before the flight caught up");
	}
	while index < FRAMES {
		assert_eq!(read(&mut behind), Some(index), "frame {index} from the live copy");
		index += 1;
	}
	assert_eq!(read(&mut behind), None, "at the live edge");
}

/// A plain reader past slices its copy shed before inflating them boards a flight from frame 0,
/// though the copy still stores its frame, and inflates its way there a bounded batch per poll.
#[test]
#[cfg(feature = "async")]
fn a_reader_past_uninflated_slices_boards_a_flight() {
	let info = Info::default().with_compression(Compression::Deflate);
	let producer = track_producer("test", info);
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	const FRAMES: u32 = 200;
	for index in 0..FRAMES {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	let live = live.finish().unwrap();
	let mut reader = live.consume();
	reader.skip_to(u64::from(FRAMES) - 1);
	// Everything but the last few slices.
	assert!(live.handle().shed(u64::MAX, 6_000) > 0);
	assert_eq!(read_numbered(&mut reader), None);
	let fill = asked(&requests).expect("a flight");
	assert_eq!(fill.start(), Position { group: 0, frame: 0 });
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	for index in 0..FRAMES {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
	}
	let mut polls = 0;
	let read = loop {
		let before = crate::model::flate::INFLATED.get();
		let read = read_numbered(&mut reader);
		let inflated = crate::model::flate::INFLATED.get() - before;
		assert!(inflated <= 1 << 20, "one poll inflated {inflated} bytes");
		polls += 1;
		if read.is_some() || polls > FRAMES {
			break read;
		}
	};
	assert_eq!(read, Some(FRAMES - 1));
	assert!(polls >= FRAMES * 16 / 1024, "{polls} polls");
}

/// A reader still inflating its way to a frame its group holds is not stalled, so its budget
/// never gives up on it, as on no group with frames in hand.
#[test]
#[cfg(feature = "async")]
fn inflating_toward_a_held_frame_never_expires() {
	let info = Info::timed().with_compression(Compression::Deflate);
	let producer = track_producer("test", info);
	producer.received();
	elapse(&producer, Duration::ZERO);
	let mut subscriber = producer.subscribe(replay().with_max(Duration::from_millis(1)));
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	let frame = bytes::Bytes::from(vec![0; 1 << 20]);
	for _ in 0..4 {
		group.write_frame(Frame::new(Timestamp::ZERO, frame.clone())).unwrap();
	}
	let mut reader = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
	reader.skip_to(3);
	// Far past the budget, with the group still open.
	let next = Timestamp::from_secs(10).unwrap();
	let mut newer = producer.create_empty(group::Info { start: 10_000 }).unwrap();
	newer.write_frame(Frame::new(next, frame.clone())).unwrap();
	elapse(&producer, Duration::from_secs(10));
	let waiter = kio::Waiter::noop();
	let mut polls = 0;
	while polls < 3 {
		assert!(reader.poll_read_frame(&waiter).is_pending(), "poll {polls}");
		polls += 1;
	}
	assert!(matches!(reader.poll_read_frame(&waiter), Poll::Ready(Ok(Some(read))) if read.payload == frame));
	// Out of frames, it is.
	assert!(matches!(
		reader.poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
}

/// The size of `payload` as a frame, for [`group::Producer::poll_ready`], which weighs
/// nothing else.
#[cfg(feature = "async")]
fn frame_info(payload: &bytes::Bytes) -> frame::Info {
	frame::Info {
		size: payload.len() as u64,
		timestamp: Timestamp::unscaled(0),
	}
}

/// A live group of `frames` numbered frames past its tail, read along by a live reader,
/// on a track with a handler.
#[cfg(feature = "async")]
fn shed_live_group(frames: u32) -> (Producer, Requests, group::Producer, group::Consumer) {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	for index in 0..frames {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut reader), Some(index));
	}
	(producer, requests, live, reader)
}

/// Joiners at the same shed frame share one flight; one joining later boards it while
/// its frame is within reach of the flight's fastest rider, and asks a flight of its
/// own once it is not.
#[test]
#[cfg(feature = "async")]
fn joiners_within_reach_share_one_flight() {
	let (_producer, requests, live, _reader) = shed_live_group(3_000);
	let (mut first, mut second) = (live.consume(), live.consume());
	let warm = read_warm(&mut first);
	assert_eq!(read_warm(&mut second), warm);
	let fill = asked(&requests).expect("a flight");
	assert_eq!(
		fill.start(),
		Position {
			group: 0,
			frame: warm.into()
		}
	);
	assert!(asked(&requests).is_none(), "the second joiner shares it");
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	// 8 MiB in, half the reach.
	for index in warm..warm + 500 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut first), Some(index));
	}
	let mut near = live.consume();
	for index in 0..warm {
		assert_eq!(read_numbered(&mut near), Some(index), "the warm head");
	}
	assert_eq!(read_numbered(&mut near), Some(warm), "boards the flight at once");
	assert_eq!(read_numbered(&mut second), Some(warm));
	assert!(asked(&requests).is_none(), "one upstream fill");
	// 17 MiB in, past the reach.
	for index in warm + 500..warm + 1_100 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut first), Some(index));
	}
	let mut far = live.consume();
	assert_eq!(read_warm(&mut far), warm, "too far behind the flight's rider");
	let own = asked(&requests).expect("a flight of its own");
	assert_eq!(
		own.start(),
		Position {
			group: 0,
			frame: warm.into()
		}
	);
}

/// The fastest cursor releases the window once. A consumer pin replaces it, and
/// demotion releases it even if a reader remains.
#[test]
#[cfg(feature = "async")]
fn unread_window_follows_the_fastest_reader() {
	let (pool, producer) = pooled(4 * 1024 * 1024);
	let _requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut fast = live.consume();
	let mut slow = fast.clone();
	let fixed = pool.pinned();
	write_numbered(&mut live, 0..2, None);
	assert!(pool.pinned() >= fixed + 2 * numbered(0).len() as u64);
	// Take a single frame without prefetching the second.
	assert!(matches!(
		fast.poll_next_frame(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(_)))
	));
	let one = pool.pinned();
	assert!(one >= fixed + numbered(1).len() as u64);
	assert!(matches!(
		slow.poll_next_frame(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(_)))
	));
	assert_eq!(pool.pinned(), one);
	live.handle().cache_mark(cache::Mark::Pinned, true);
	assert_eq!(pool.pinned(), live.handle().cache_size());
	live.handle().cache_mark(cache::Mark::Pinned, false);
	assert_eq!(pool.pinned(), one);
	assert_eq!(read_numbered(&mut fast), Some(1));
	assert_eq!(pool.pinned(), fixed);
	write_numbered(&mut live, 2..3, None);
	let _next = producer.append_next().unwrap();
	assert_eq!(pool.pinned(), fixed);
}

/// A copy no flight refills keeps what its fastest reader has yet to take once its writer
/// paces, so those bytes count as pinned, a reader from before that included. Finishing pins
/// the whole copy instead, never both.
#[test]
#[cfg(feature = "async")]
fn a_paced_edge_pins_its_unread_window() {
	let noop = kio::Waiter::noop();
	let (pool, producer) = pooled(4 * 1024 * 1024);
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let fixed = pool.pinned();
	write_numbered(&mut live, 0..4, None);
	assert_eq!(pool.pinned(), fixed, "an unpaced writer's copy sheds anything");

	assert!(live.poll_paced(&noop, 0, crate::model::pace::AHEAD).is_ready());
	let payload = numbered(0).len() as u64;
	assert!(pool.pinned() >= fixed + 4 * payload, "the reader joined before pacing");
	pool.resize(0);
	assert_eq!(live.handle().shed_growing(u64::MAX, u64::MAX), 0, "nothing was taken");
	assert_eq!(read_numbered(&mut reader), Some(0));
	assert!(
		live.handle().shed_growing(u64::MAX, u64::MAX) >= payload,
		"one was taken"
	);
	for index in 1..4 {
		assert_eq!(read_numbered(&mut reader), Some(index));
	}
	assert_eq!(pool.pinned(), fixed, "all of it was taken");

	write_numbered(&mut live, 4..6, None);
	assert!(pool.pinned() >= fixed + 2 * payload);
	let handle = live.handle();
	live.finish().unwrap();
	assert_eq!(pool.pinned(), handle.cache_size(), "a finished edge counts once");
	drop(reader);
	assert_eq!(pool.pinned(), handle.cache_size());
	drop((handle, producer));
	assert_eq!((pool.pinned(), pool.used()), (0, 0));
}

/// Only the last delivery to shed a canonical frame frees its payload.
#[test]
#[cfg(feature = "async")]
fn shed_credits_canonical_payload_once() {
	let (pool, producer) = pooled(4 * 1024 * 1024);
	let mut live = producer.append_next().unwrap();

	let handle = live.handle();
	let content = handle.activate_content().unwrap().unwrap();
	let empty = content.cost();
	write_numbered(&mut live, 0..3, None);
	let mut other = group::Producer::new(
		group::Info { start: live.start },
		Info::default(),
		producer.state.read().cache.clone(),
	);
	other.handle().share_content(content.clone());
	write_numbered(&mut other, 0..2, None);
	let payload = numbered(0).len() as u64;
	let before = pool.used();
	let freed = other.handle().shed(payload, payload);
	assert!(freed < payload);
	assert_eq!(freed, before - pool.used());
	let before = pool.used();
	assert_eq!(handle.shed(payload - 1, payload), 0);
	assert_eq!(pool.used(), before);
	let freed = handle.shed(2 * payload, payload);
	assert!(freed >= payload);
	assert_eq!(freed, before - pool.used());
	other.handle().shed_all();
	handle.shed_all();
	assert_eq!(content.cost(), empty, "the last release frees the weak index too");
}

/// A flight sheds its front under pool debt like the copy it replays, so a pool far
/// smaller than one tail holds a live group and its flight near the pool.
#[test]
#[cfg(feature = "async")]
fn pool_debt_sheds_a_flight() {
	const POOL: u64 = 4 * 1024 * 1024;
	let pool = cache::Pool::new(cache::Config::default().with_capacity(POOL));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"test",
		Info::default(),
	);
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut late = live.consume();
	// Past the live tail: what the late reader has yet to take within a pacing window stays
	// under pool debt, but not the front a writer that never paced left past it, and the
	// warm head survives even when the window alone overflows the pool.
	for index in 0..3_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	assert!(pool.pinned() > POOL, "unread window: {}", pool.pinned());
	let warm = read_warm(&mut late);
	let mut flight = asked(&requests)
		.expect("a flight")
		.accept(0, None)
		.unwrap()
		.expect("a fresh group");
	assert_eq!(read_numbered(&mut late), None);
	for index in warm..warm + 1_000 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut late), Some(index));
		// The late reader's pacing window on the live copy stays (Tier 0) until it boards, and
		// the first payment after that frees it: a payment settles a batch of writes.
		if index >= warm + 32 {
			assert!(pool.used() < 2 * POOL, "frame {index}: {} bytes held", pool.used());
		}
	}
	assert!(pool.used().abs_diff(POOL) < group::WARM, "{} bytes held", pool.used());
	assert_eq!(live.handle().warm(), warm as usize);
}

/// A reader waiting on the flight it asked for still goes stale: its budget gives up on
/// the group once a newer one supersedes it, though the handler never answered.
#[test]
#[cfg(feature = "async")]
fn a_reader_boarding_a_flight_goes_stale() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests().partial_groups();
	let mut sub = producer.subscribe(None);
	let mut live = producer.append_next().unwrap();
	for index in 0..3_000u32 {
		let at = Timestamp::from_millis(index.into()).unwrap();
		live.write_frame(Frame::new(at, numbered(index))).unwrap();
	}
	let mut late = sub.recv_group().now_or_never().unwrap().unwrap().expect("group 0");
	read_warm(&mut late);
	assert!(late.read_frame().now_or_never().is_none(), "boarding");
	let _flight = asked(&requests).expect("a flight, never answered");
	let mut newer = producer.append_next().unwrap();
	newer
		.write_frame(Frame::new(Timestamp::from_millis(100_000).unwrap(), numbered(0)))
		.unwrap();
	assert!(matches!(
		late.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Old)))
	));
}

/// A flight asks upstream with its rider's priority, a subscriber's or a fetch's, as any
/// other fill does, so a late joiner's replay is not ranked below live
/// traffic. It asks oldest first whatever the rider's order, since it holds one group.
#[test]
#[cfg(feature = "async")]
fn a_flight_asks_with_its_riders_priority() {
	let budget = Duration::from_secs(10);
	let producer = track_producer("test", Info::default());
	let requests = producer.requests().partial_groups();
	let mut sub = producer.subscribe(
		Subscription::default()
			.prioritized(5)
			.with_max(budget)
			.ordered(Order::Descending),
	);
	let mut live = producer.append_next().unwrap();
	for index in 0..3_000u32 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	let mut late = sub.recv_group().now_or_never().unwrap().unwrap().expect("group 0");
	let warm = read_warm(&mut late);
	assert_eq!(read_numbered(&mut late), None, "boarding");
	let fill = asked(&requests).expect("a flight");
	assert_eq!(
		fill.start(),
		Position {
			group: 0,
			frame: warm.into()
		}
	);
	assert_eq!(fill.priority(), 5);
	assert_eq!(fill.order(), Order::Ascending);
	drop(late);
	drop(fill);

	let fetch = group::Fetch::default().with_priority(-3);
	let mut fetched = producer
		.consume()
		.fetch_group(0, fetch)
		.now_or_never()
		.expect("cached")
		.expect("group 0");
	read_warm(&mut fetched);
	assert_eq!(read_numbered(&mut fetched), None, "boarding");
	let fill = asked(&requests).expect("a flight");
	assert_eq!(fill.priority(), -3);
}

/// Pool debt sheds a flight even once the cached copy of its group was evicted whole.
#[test]
#[cfg(feature = "async")]
fn pool_debt_sheds_a_flight_without_its_cached_group() {
	const POOL: u64 = 4 * 1024 * 1024;
	let pool = cache::Pool::new(cache::Config::default().with_capacity(POOL));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"test",
		Info::default(),
	);
	let requests = producer.requests().partial_groups();
	let mut old = producer.append_next().unwrap();
	let mut late = old.consume();
	// Past the live tail, so the late reader finds its frame shed.
	for index in 0..3_000 {
		old.write_frame(Frame::new(crate::Timestamp::unscaled(old.start), numbered(index)))
			.unwrap();
	}
	let warm = read_front(&mut late);
	let mut flight = asked(&requests)
		.expect("a flight")
		.accept(0, None)
		.unwrap()
		.expect("a fresh group");
	assert_eq!(read_numbered(&mut late), None);
	// A newer group leaves group 0 cold, and its cached copy goes whole once one write owes
	// more than the floor it keeps: until then the newer group's own front pays first.
	let mut newer = producer.append_next().unwrap();
	for index in 0..1_000 {
		newer
			.write_frame(Frame::new(crate::Timestamp::unscaled(newer.start), numbered(index)))
			.unwrap();
	}
	newer
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(newer.start),
			bytes::Bytes::from(vec![0u8; 2 * 1024 * 1024]),
		))
		.unwrap();
	assert!(!producer.state.read().data.lookup.contains_key(&0), "group 0 evicted");
	for index in warm..warm + 1_000 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert!(pool.used() < 2 * POOL, "frame {index}: {} bytes held", pool.used());
	}
	// Ending every copy frees what they held, though the read still holds their slots, but for
	// the record that the newer group, dropped unfinished, was lost.
	flight.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop((late, old, newer));
	assert_eq!(pool.used(), miss::LOST_OVERHEAD);
}

/// A handler that refuses a flight leaves the reader where a track without one does: a
/// track that opts into refresh asks for a new group, and the read is `Evicted`.
#[test]
#[cfg(feature = "async")]
fn a_refused_flight_falls_back_to_refresh() {
	let producer = track_producer(
		"test",
		Info::default().with_refresh(Refresh::default().with_ratio(1_000_000)),
	);
	let requests = producer.requests().partial_groups();
	// Joined before the group grew, so the join asks for nothing.
	let _subscriber = producer.subscribe(None);
	let mut live = producer.append_next().unwrap();
	let mut late = live.consume();
	for index in 0..3_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	read_warm(&mut late);
	assert_eq!(read_numbered(&mut late), None, "asks a flight");
	assert_eq!(producer.demand().wanted_start(), Some(0), "nothing refreshed yet");
	asked(&requests)
		.expect("a flight")
		.refuse_groups(0..1, Error::Stream(StreamError::NotFound));
	assert!(matches!(
		late.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert_eq!(
		producer.demand().wanted_start(),
		Some(1),
		"the reader asked for a new group"
	);
}

/// A full pool can still pay from cold history without throttling a replay.
#[test]
#[cfg(feature = "async")]
fn a_flight_keeps_reading_ahead_with_cold_history() {
	let (pool, producer) = pooled(4 * 1024 * 1024);
	let mut cold = producer.append_next().unwrap();
	write_numbered(&mut cold, 0..128, None);
	cold.finish().unwrap();
	let live = producer.append_next().unwrap();
	let mut flight = producer
		.modify()
		.unwrap()
		.insert_flight(live.start, group::Bounds::default(), None)
		.unwrap();
	let _rider = flight.consume();
	write_numbered(&mut flight, 0..1, None);
	pool.resize(pool.used());
	let frame = frame_info(&numbered(1));
	assert!(flight.poll_ready(&kio::Waiter::noop(), &frame).is_ready());
	assert!(flight.room(0, crate::model::pace::LOCAL).unwrap() >= frame.size);
}

/// Fresh history is skipped for whole-group eviction. Once a payment reaches flights,
/// stop counting that history toward the next burst.
#[test]
#[cfg(feature = "async")]
fn a_flight_slows_when_debt_skips_fresh_history() {
	let (pool, producer) = pooled(4 * 1024 * 1024);
	let mut cold = producer.append_next().unwrap();
	write_numbered(&mut cold, 0..128, None);
	cold.finish().unwrap();
	let live = producer.append_next().unwrap();
	let mut state = producer.modify().unwrap();
	let flight = state.insert_flight(live.start, group::Bounds::default(), None).unwrap();
	drop(state);
	let _rider = flight.consume();
	pool.resize(pool.used());
	// An older sample elsewhere in the pool leaves this track above the mean.
	pool.access_insert(0);
	assert!(flight.room(0, crate::model::pace::LOCAL).unwrap() > 0);
	let mut state = producer.modify().unwrap();
	state.data.eviction.debt = 1;
	state.pay_debt(&pool, 1, Payment::Write);
	drop(state);
	pool.access_remove(0);
	assert_eq!(flight.room(0, crate::model::pace::LOCAL), Some(0));
}

/// A burst from upstream must not evict the very frames its rider is catching up on.
#[test]
#[cfg(feature = "async")]
fn a_flight_paces_under_pool_debt() {
	let (pool, producer) = pooled(4 * 1024 * 1024);
	let requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut fast = live.consume();
	write_numbered(&mut live, 0..1_000, Some(&mut fast));
	let mut rider = live.consume();
	let warm = read_front(&mut rider);
	let fill = asked(&requests).unwrap();
	let mut flight = fill.accept(0, None).unwrap().unwrap();
	assert_eq!(read_numbered(&mut rider), None);
	let mut next = warm;
	let waiter = kio::Waiter::noop();
	for index in warm..warm + 200 {
		let payload = numbered(index);
		while flight
			.poll_paced(&waiter, payload.len() as u64, crate::model::pace::AHEAD)
			.is_pending()
		{
			assert_eq!(read_numbered(&mut rider), Some(next));
			next += 1;
		}
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), payload))
			.unwrap();
	}
	for index in next..warm + 200 {
		assert_eq!(read_numbered(&mut rider), Some(index));
	}
	// The same flight can read ahead again once the pool has space.
	pool.resize(None);
	assert_eq!(
		flight.room(0, crate::model::pace::AHEAD),
		Some(crate::model::pace::AHEAD)
	);
	write_numbered(&mut flight, warm + 200..1_000, Some(&mut rider));
	flight.finish().unwrap();
	live.finish().unwrap();
	assert!(matches!(rider.poll_finished(&waiter), Poll::Ready(Ok(1_000))));
	assert!(asked(&requests).is_none());
}

/// A rider that falls off its flight's tail never holds the flight's writer back, and
/// boards a flight of its own from the frame it fell off at.
#[test]
#[cfg(feature = "async")]
fn a_slow_rider_falls_off_and_flies_on_its_own() {
	// Long enough that the fast rider reaches the live copy's tail only past the flight's.
	let (_producer, requests, live, _reader) = shed_live_group(5_000);
	let (mut fast, mut slow) = (live.consume(), live.consume());
	let warm = read_warm(&mut fast);
	assert_eq!(read_warm(&mut slow), warm);
	let mut flight = asked(&requests)
		.unwrap()
		.accept(0, None)
		.unwrap()
		.expect("a fresh group");
	assert_eq!(read_numbered(&mut fast), None);
	assert_eq!(read_numbered(&mut slow), None);
	assert_eq!(read_numbered(&mut slow), None);
	// Past the flight's 32 MiB tail, so it sheds the slow rider's frame.
	for index in warm..warm + 2_500 {
		let payload = numbered(index);
		assert!(
			flight
				.poll_ready(&kio::Waiter::noop(), &frame_info(&payload))
				.is_ready(),
			"frame {index}: paced by the fast rider only"
		);
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), payload))
			.unwrap();
		assert_eq!(read_numbered(&mut fast), Some(index));
	}
	assert_eq!(read_numbered(&mut slow), None, "fell off");
	let own = asked(&requests).expect("a flight of its own");
	assert_eq!(
		own.start(),
		Position {
			group: 0,
			frame: warm.into()
		}
	);
}

/// A track with untimed frames caching into a pool of `capacity` bytes.
#[cfg(feature = "async")]
fn pooled(capacity: u64) -> (cache::Pool, Producer) {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(capacity));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"test",
		Info::default(),
	);
	(pool, producer)
}

/// Write numbered frames `frames` to `group`, each read at once by `reader` if any.
#[cfg(feature = "async")]
fn write_numbered(group: &mut group::Producer, frames: std::ops::Range<u32>, mut reader: Option<&mut group::Consumer>) {
	for index in frames {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), numbered(index)))
			.unwrap();
		if let Some(reader) = reader.as_deref_mut() {
			assert_eq!(read_numbered(reader), Some(index));
		}
	}
}

/// Under pool pressure a reflyable live edge sheds what its reader took (Tier 3) before a
/// cold group goes (Tier 4), while a copy no flight could refill mid-group keeps its live
/// group and gives up the cold group first.
#[test]
#[cfg(feature = "async")]
fn read_live_frames_go_before_cold_groups_only_when_reflyable() {
	const POOL: u64 = 4 * 1024 * 1024;
	for reflyable in [true, false] {
		let (pool, producer) = pooled(POOL);
		let requests = producer.requests();
		let _requests = match reflyable {
			true => requests.partial_groups(),
			false => requests,
		};
		let mut cold = producer.append_next().unwrap();
		write_numbered(&mut cold, 0..64, None);
		cold.finish().unwrap();
		let mut live = producer.append_next().unwrap();
		let mut reader = live.consume();
		write_numbered(&mut live, 0..512, Some(&mut reader));
		assert_eq!(
			producer.state.read().data.lookup.contains_key(&0),
			reflyable,
			"reflyable={reflyable}: the cold group"
		);
		assert!(
			pool.used() < 2 * POOL,
			"reflyable={reflyable}: {} bytes held",
			pool.used()
		);
		if reflyable {
			assert!(live.handle().warm() > 0, "the live edge keeps its warm head");
		}
	}
}

/// With room in the pool, a reflyable live group keeps its whole tail: shedding what its
/// readers took waits for pressure, so a later reader reads it all from the copy.
#[test]
#[cfg(feature = "async")]
fn spare_ram_keeps_a_read_live_tail() {
	let producer = track_producer("test", None);
	let _requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	write_numbered(&mut live, 0..1_500, Some(&mut reader));
	let mut late = live.consume();
	for index in 0..1_500 {
		assert_eq!(read_numbered(&mut late), Some(index));
	}
	assert_eq!(live.handle().warm(), 0, "nothing shed");
}

/// Past its 32 MiB tail with every reader gone, a reflyable copy keeps only its warm head and
/// a 1 MiB floor from then on, where one no flight could refill keeps the whole tail.
#[test]
#[cfg(feature = "async")]
fn an_unwatched_reflyable_tail_keeps_its_floor() {
	const MIB: u64 = 1024 * 1024;
	for reflyable in [true, false] {
		let producer = track_producer("test", None);
		let requests = producer.requests();
		let requests = match reflyable {
			true => requests.partial_groups(),
			false => requests,
		};
		let mut live = producer.append_next().unwrap();
		let mut reader = live.consume();
		write_numbered(&mut live, 0..1, Some(&mut reader));
		drop(reader);
		write_numbered(&mut live, 1..2_200, None);
		let used = producer.broadcast.pool.used();
		match reflyable {
			true => assert!(used < 3 * MIB, "the head and the floor: {used}"),
			false => assert!(used > 30 * MIB, "the whole tail: {used}"),
		}
		// Growing on stays at the floor rather than refilling the tail.
		write_numbered(&mut live, 2_200..2_400, None);
		let used = producer.broadcast.pool.used();
		if reflyable {
			assert!(used < 3 * MIB, "still the head and the floor: {used}");
			let mut late = live.consume();
			read_warm(&mut late);
			assert_eq!(read_numbered(&mut late), None, "boards a flight");
			assert!(asked(&requests).is_some());
		}
	}
}

/// The floor waits for the tail to pass its cap: a copy whose front only a pool shed keeps
/// growing past the floor once its reader leaves.
#[test]
#[cfg(feature = "async")]
fn a_pool_shed_front_alone_never_sets_the_floor() {
	const MIB: u64 = 1024 * 1024;
	let producer = track_producer("test", None);
	let _requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	write_numbered(&mut live, 0..200, Some(&mut reader));
	let handle = live.handle();
	assert!(
		handle.shed_read(u64::MAX, u64::MAX) > 0,
		"a pool sheds what the reader took"
	);
	assert!(handle.warm() > 0);
	drop(reader);
	let used = producer.broadcast.pool.used();
	write_numbered(&mut live, 200..600, None);
	let grown = producer.broadcast.pool.used() - used;
	assert!(grown > 5 * MIB, "the tail grows under its cap: {grown}");
}

/// Tier 3 follows the slowest reader as it moves and leaves, then the floor once none is
/// left, though it looks for that reader only after one changed.
#[test]
#[cfg(feature = "async")]
fn what_every_reader_took_follows_the_slowest() {
	let producer = track_producer("test", None);
	let _requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let (mut slow, mut fast) = (live.consume(), live.consume());
	for index in 0..300 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		if index < 100 {
			assert_eq!(read_numbered(&mut slow), Some(index));
		}
		if index < 200 {
			assert_eq!(read_numbered(&mut fast), Some(index));
		}
	}
	let handle = live.handle();
	let shed = |expected: &str| {
		handle.shed_read(u64::MAX, u64::MAX);
		let start = handle.tail_start();
		assert!(handle.warm() > 0, "{expected}");
		start
	};
	assert_eq!(shed("behind the slow reader"), 100);
	assert_eq!(shed("nothing moved"), 100);
	for index in 100..150 {
		assert_eq!(read_numbered(&mut slow), Some(index));
	}
	let start = shed("the slow reader moved");
	assert!((150..200).contains(&start), "{start}");
	drop(slow);
	assert_eq!(shed("the slow reader left"), 200);
	drop(fast);
	assert!(shed("none left: the floor") > 200);
}

/// A copy keeps its warm head once no handler could refill it, since a joiner at frame 0 would
/// find it evicted rather than board a flight.
#[test]
#[cfg(feature = "async")]
fn a_warm_head_stays_once_no_handler_refills_it() {
	let (_producer, requests, live, _reader) = shed_live_group(3_000);
	let handle = live.handle();
	let warm = handle.warm() as u32;
	assert!(warm > 0);
	drop(requests);
	assert_eq!(handle.drop_warm(u64::MAX), 0);
	let mut late = live.consume();
	for index in 0..warm {
		assert_eq!(read_numbered(&mut late), Some(index));
	}
}

/// A reader's view of what a copy holds counts its warm head beside the tail run past the gap
/// a shed left, never that gap.
#[test]
#[cfg(feature = "async")]
fn content_counts_the_warm_head_and_the_tail() {
	let (_producer, _requests, live, _reader) = shed_live_group(3_000);
	let handle = live.handle();
	let warm = handle.warm();
	assert!(warm > 0);
	let start = handle.tail_start();
	let tail = handle.committed() - start;
	assert!(start > warm && tail > 0, "a gap between the head and the tail");
	assert_eq!(live.consume().content().frames, (warm + tail) as u64);
	let whole = handle.content_range(0, usize::MAX);
	assert_eq!(whole.frames, (warm + tail) as u64);
	assert_eq!(whole.bytes, (warm + tail) as u64 * 4 * 4096);
	assert_eq!(handle.content_range(warm, start), Default::default(), "the shed gap");
}

/// A compressed group's flight starts at frame 0, so it neither sheds early nor keeps a warm
/// head; an uncompressed one with the same handler does.
#[test]
fn only_an_uncompressed_group_refills_mid_group() {
	for (info, reflies) in [
		(Info::default(), true),
		(Info::default().with_compression(Compression::Deflate), false),
	] {
		let producer = track_producer("test", info);
		let _requests = producer.requests().partial_groups();
		let group = producer.append_next().unwrap();
		assert_eq!(group.handle().reflies(), reflies);
	}
}

/// The refresh ratio weighs every byte written past frame 0, so the middle a pool sheds
/// behind the warm head still counts, and a shed frame 0 still asks a refresh.
#[test]
#[cfg(feature = "async")]
fn the_refresh_ratio_counts_frames_shed_behind_the_warm_head() {
	const POOL: u64 = 2 * 1024 * 1024;
	let (_pool, producer) = pooled(POOL);
	let _requests = producer.requests().partial_groups();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let head = 1536 * 1024;
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), vec![1u8; head]))
		.unwrap();
	assert_eq!(
		reader
			.read_frame()
			.now_or_never()
			.unwrap()
			.unwrap()
			.unwrap()
			.payload
			.len(),
		head
	);
	let handle = live.handle();
	write_numbered(&mut live, 0..64, Some(&mut reader));
	assert_eq!(handle.warm(), 1, "the middle shed behind frame 0");
	assert!(!handle.over_refresh(1), "a megabyte written past a frame 0 of 1.5");
	write_numbered(&mut live, 64..128, Some(&mut reader));
	assert!(handle.over_refresh(1), "two past it, though the copy holds less");
	assert_eq!(handle.drop_warm(1), 0, "a head larger than the debt stays");
	assert!(handle.drop_warm(u64::MAX) > 0);
	assert!(handle.over_refresh(u32::MAX), "frame 0 shed");
}

/// The live edge's warm head goes before flights (Tier 1b) only when a live join would ask a
/// fresh group anyway: the track refreshes, its newest group is past the ratio if one is set,
/// and the interval old if one is set. A static group the interval old while under its ratio
/// stays in Tier 1a, as does any group of a track that never refreshes.
#[test]
fn a_warm_head_goes_early_only_when_a_join_would_refresh() {
	let joins = |producer: &Producer| producer.state.read().joins_refresh();
	let producer = track_producer("test", None);
	refresh_group(&producer, 1_000);
	assert!(!joins(&producer), "no refresh");

	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	refresh_group(&producer, 3);
	assert!(!joins(&producer), "under the ratio");
	refresh_group(&producer, 4);
	assert!(joins(&producer), "past the ratio");

	let interval = Duration::from_secs(5);
	let producer = track_producer(
		"test",
		Info::default().with_refresh(Refresh::default().with_interval(interval)),
	);
	elapse(&producer, Duration::ZERO);
	refresh_group(&producer, 0);
	assert!(!joins(&producer), "younger than the interval");
	elapse(&producer, interval);
	assert!(joins(&producer), "the interval old");

	let refresh = Refresh::default().with_ratio(1).with_interval(interval);
	let producer = track_producer("test", Info::default().with_refresh(refresh));
	elapse(&producer, Duration::ZERO);
	refresh_group(&producer, 4);
	assert!(!joins(&producer), "past the ratio, younger than the interval");
	elapse(&producer, interval);
	assert!(joins(&producer), "both");
	refresh_group(&producer, 3);
	elapse(&producer, interval);
	assert!(!joins(&producer), "the interval old, under the ratio");
}

/// Joiners a few frames apart share a flight still pending, the later one skipping what it
/// already read; one further on than [`fill::NEAR`] asks its own.
#[test]
#[cfg(feature = "async")]
fn joiners_a_few_frames_apart_share_a_pending_flight() {
	let (_producer, requests, live, _reader) = shed_live_group(3_000);
	let mut first = live.consume();
	let warm = read_warm(&mut first);
	assert_eq!(read_numbered(&mut first), None, "boarding");
	let mut near = live.consume();
	near.skip_to(u64::from(warm) + 5);
	assert_eq!(read_numbered(&mut near), None, "boarding the same flight");
	let mut far = live.consume();
	far.skip_to(u64::from(warm) + super::super::fill::NEAR + 1);
	assert_eq!(read_numbered(&mut far), None, "boarding its own");

	let flight = asked(&requests).expect("the shared flight");
	assert_eq!(
		flight.start(),
		Position {
			group: 0,
			frame: warm.into()
		}
	);
	let own = asked(&requests).expect("the far reader's flight");
	assert_eq!(
		own.start(),
		Position {
			group: 0,
			frame: u64::from(warm) + super::super::fill::NEAR + 1
		}
	);
	assert!(asked(&requests).is_none(), "nothing more");

	let mut flight = flight.accept(0, None).unwrap().expect("a fresh group");
	for index in warm..warm + 10 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut first), Some(index));
		// Dropping the frames below its own, the later joiner still reports its own frame,
		// which an archive snapshots as the next frame's number.
		if index < warm + 4 {
			assert_eq!(read_numbered(&mut near), None, "still catching up");
			assert_eq!(near.index(), u64::from(warm) + 5, "at {index}");
		}
	}
	for index in warm + 5..warm + 10 {
		assert_eq!(read_numbered(&mut near), Some(index), "from its own frame");
	}
}

/// A later joiner partway through dropping the frames a shared flight started it on below its
/// own: the flight wrote only its first frame, so the rider holds `own - 4` frames to drop.
#[cfg(feature = "async")]
struct StalledRider {
	_held: (Producer, group::Producer, group::Consumer, group::Consumer),
	flight: group::Producer,
	near: group::Consumer,
	warm: u32,
	own: u64,
}

#[cfg(feature = "async")]
impl StalledRider {
	fn new() -> Self {
		let (producer, requests, live, reader) = shed_live_group(3_000);
		let mut first = live.consume();
		let warm = read_warm(&mut first);
		assert_eq!(read_numbered(&mut first), None, "boarding");
		let mut near = live.consume();
		let own = u64::from(warm) + 5;
		near.skip_to(own);
		assert_eq!(read_numbered(&mut near), None, "boarding the same flight");
		let flight = asked(&requests)
			.expect("the shared flight")
			.accept(0, None)
			.unwrap()
			.expect("a fresh group");
		let mut rider = Self {
			_held: (producer, live, reader, first),
			flight,
			near,
			warm,
			own,
		};
		rider.write(warm);
		assert_eq!(read_numbered(&mut rider.near), None, "still catching up");
		assert_eq!(rider.near.index(), own);
		rider
	}

	fn write(&mut self, index: u32) {
		let time = crate::Timestamp::unscaled(self.flight.start);
		self.flight.write_frame(Frame::new(time, numbered(index))).unwrap();
	}

	/// What a read returns now: `Some(Some(frame))`, `Some(None)` at its cap, `None` parked.
	fn read(&mut self) -> Option<Option<u32>> {
		let frame = self.near.read_frame().now_or_never()?.expect("read failed");
		Some(frame.map(|frame| u32::from_le_bytes(frame.payload[..4].try_into().unwrap())))
	}
}

/// A later joiner still dropping the frames a shared flight started it on positions by the
/// frame it returns next: a skip to it or below keeps it, a skip past it lands there, and a
/// range from it yields it once, as on a reader with no flight.
#[test]
#[cfg(feature = "async")]
fn positioning_a_rider_catching_up_keeps_its_own_frame() {
	type Position = fn(group::Consumer, u64) -> group::Consumer;
	let cases: [(&str, Position, &[Option<u32>]); 6] = [
		(
			"skip to its own frame",
			|mut near, own| {
				near.skip_to(own);
				near
			},
			&[Some(5), Some(6)],
		),
		(
			"skip below it",
			|mut near, own| {
				near.skip_to(own - 2);
				near
			},
			&[Some(5), Some(6)],
		),
		(
			"skip past it",
			|mut near, own| {
				near.skip_to(own + 2);
				near
			},
			&[Some(7), Some(8)],
		),
		(
			"range of its own frame",
			|near, own| near.with_range(own..own + 1),
			&[Some(5), None],
		),
		(
			"range from below it",
			|near, own| near.with_range(own - 3..own + 2),
			&[Some(5), Some(6), None],
		),
		("range ending at it", |near, own| near.with_range(..own), &[None]),
	];
	for (case, position, expect) in cases {
		let mut rider = StalledRider::new();
		let (warm, own) = (rider.warm, rider.own);
		rider.near = position(rider.near, own);
		for index in warm + 1..warm + 10 {
			rider.write(index);
		}
		let got: Vec<_> = expect.iter().map(|_| rider.read()).collect();
		let expect: Vec<_> = expect
			.iter()
			.map(|frame| Some(frame.map(|frame| warm + frame)))
			.collect();
		assert_eq!(got, expect, "{case}");
	}
}

/// A rider capped at the frame it returns next ends there at once, its read and its end
/// alike, though the flight has yet to bring the frames it drops first; raising the cap
/// resumes the catch-up at its own frame.
#[test]
#[cfg(feature = "async")]
fn a_rider_capped_where_it_stands_ends_before_catching_up() {
	for (case, cap) in [
		(
			"an empty range",
			(|near, own| near.with_range(own..own)) as fn(group::Consumer, u64) -> group::Consumer,
		),
		("a range ending at it", |near, own| near.with_range(..own)),
	] {
		let mut rider = StalledRider::new();
		let (warm, own) = (rider.warm, rider.own);
		rider.near = cap(rider.near, own);
		assert_eq!(rider.read(), Some(None), "{case}: the read ends");
		let finished = rider.near.poll_finished(&kio::Waiter::noop());
		assert!(
			matches!(finished, Poll::Ready(Ok(index)) if index == own),
			"{case}: {finished:?}"
		);

		rider.near = rider.near.with_range(own..own + 2);
		assert_eq!(rider.read(), None, "{case}: catching up again");
		for index in warm + 1..warm + 10 {
			rider.write(index);
		}
		let got = [rider.read(), rider.read(), rider.read()];
		let want = [Some(Some(warm + 5)), Some(Some(warm + 6)), Some(None)];
		assert_eq!(got, want, "{case}");
	}
}
