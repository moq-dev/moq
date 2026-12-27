//! A finished copy asks upstream for the time starts its readers wait on a bounded number at a
//! time, and every wait still gets its answer.

use super::*;
use crate::transport::poll::SendStream as _;
use std::sync::atomic::{AtomicBool, Ordering};

const PROBED: Version = Version::Lite07;

/// Whether the copy's task was woken since it last ran.
#[derive(Default)]
struct Woken(AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

/// One probe's SUBSCRIBE, as upstream sees it.
struct Ask {
	id: u64,
	time: u64,
	stream: Stream<crate::transport::memory::Session, Version>,
}

impl Ask {
	/// Say the range starts at group `start`.
	fn start(&mut self, start: u64) {
		let start = lite::SubscribeResponse::Start(lite::SubscribeStart {
			id: 0,
			start: Some(start),
			largest: lite::Edge::Unknown,
		});
		self.stream.writer.buffer(&start).unwrap();
		assert!(self.stream.writer.poll_flush(&kio::Waiter::noop()).is_ready());
	}

	/// Say the publisher never produced `groups`.
	fn skip(&mut self, groups: std::ops::Range<u64>) {
		let skip = lite::SubscribeResponse::Skip(lite::SubscribeSkip { groups });
		self.stream.writer.buffer(&skip).unwrap();
		assert!(self.stream.writer.poll_flush(&kio::Waiter::noop()).is_ready());
	}

	/// Whether the copy gave the probe up.
	fn cancelled(&mut self) -> bool {
		self.stream.writer.poll_closed(&kio::Waiter::noop()).is_ready()
	}
}

/// A finished copy, its upstream, and the readers waiting on it.
struct Copy {
	serve: TrackServe,
	finished: FinishedServe,
	uni: UniAccept,
	peer: crate::transport::memory::Session,
	track: track::Producer,
	woken: Arc<Woken>,
	/// Held between runs, as dropping it forgets what it waits on.
	waiter: kio::Waiter,
}

impl Copy {
	fn new() -> Self {
		let (session, peer) = crate::transport::memory::pair(Default::default());
		let serve = serve_over(session, PROBED);
		let broadcast = crate::broadcast::Info::new().produce();
		let mut serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), track::Info::timed());
		serving.serving.finish_at(Position::group(1_000_000)).unwrap();
		let woken = Arc::new(Woken(AtomicBool::new(true)));
		Self {
			uni: UniAccept::new(serve.subscriber.clone(), Vec::new(), None),
			serve,
			peer,
			track: serving.serving.clone(),
			finished: FinishedServe {
				serving: Some(serving.serving),
				demand: serving.demand,
				dynamic: serving.dynamic,
				fetches: serving.fetches,
				range_fills: RangeFills::per_run(),
				asks: Vec::new(),
				priority: 0,
				probes: Default::default(),
				next_probe: 0,
				placed: Default::default(),
				asked: Default::default(),
				doubts: Default::default(),
				closed: serving.closed,
			},
			waiter: kio::Waiter::new(std::task::Waker::from(woken.clone())),
			woken,
		}
	}

	/// A reader of the one group containing `time`, already waiting.
	fn seek(&self, time: u64) -> track::Ordered {
		let range = track::Range {
			start: track::Start::Time(time),
			end: Some(time),
			..Default::default()
		};
		let mut reader = self
			.track
			.subscribe(Subscription::default().with_ranges([range]).with_max(None))
			.ordered();
		assert!(reader.next_group().now_or_never().is_none(), "{time} waits on upstream");
		reader
	}

	/// Run the copy only while something woke it.
	fn run(&mut self) {
		while self.woken.0.swap(false, Ordering::Relaxed) {
			assert!(self.finished.poll(&self.serve, &self.waiter).is_pending());
		}
	}

	/// The probes that reached upstream since last asked.
	async fn asked(&mut self) -> Vec<Ask> {
		let mut asks = Vec::new();
		while let Poll::Ready(stream) = Stream::poll_accept(&self.peer, PROBED, &kio::Waiter::noop()) {
			let mut stream = stream.unwrap();
			let ty: lite::ControlType = kio::wait(|waiter| stream.reader.poll_decode(waiter)).await.unwrap();
			assert!(matches!(ty, lite::ControlType::Subscribe));
			let Recv::Message(ask) = kio::wait(|waiter| {
				stream.reader.poll_recv_with(waiter, |r| {
					lite::Subscribe::decode(r, PROBED).map(lite::Subscribe::into_owned)
				})
			})
			.await
			else {
				panic!("a probe without its SUBSCRIBE");
			};
			let Some(lite::Anchor::Time(time)) = ask.ranges[0].start else {
				panic!("not a time probe: {:?}", ask.ranges);
			};
			asks.push(Ask {
				id: ask.id,
				time,
				stream,
			});
		}
		asks
	}

	/// Send group `key` on `ask`'s subscription: whole through `end`, or still arriving.
	async fn send(&mut self, ask: &Ask, key: u64, end: Option<u64>) -> impl Sized + use<> {
		let mut bytes = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut bytes, PROBED.into());
		lite::DataType::Group.encode(&mut encoder, PROBED).unwrap();
		lite::Group {
			subscribe: ask.id,
			key,
			frame_start: 0,
		}
		.encode(&mut encoder, PROBED)
		.unwrap();
		encoder.varint(2).unwrap();
		encoder.u8(b'x');
		if let Some(end) = end {
			encoder.varint(0).unwrap();
			encoder.varint(end - key).unwrap();
		}
		let mut group = kio::wait(|waiter| self.peer.poll_open_uni(waiter, Default::default()))
			.await
			.unwrap();
		let written = kio::wait(|waiter| group.poll_write(waiter, &bytes)).await.unwrap();
		assert_eq!(written, bytes.len());
		if end.is_some() {
			group.finish().unwrap();
		}
		assert!(self.uni.poll(&kio::Waiter::noop()).is_pending());
		group
	}
}

/// However many times readers wait on, at most the cap is asked at once, and each probe refused
/// lets the next go until every reader has its answer.
#[kio::test]
async fn a_backlog_of_seeks_probes_a_bounded_number_at_a_time() {
	let mut copy = Copy::new();
	let mut readers: Vec<_> = (0..4 * MAX_UNPLACED_PROBES as u64 + 5)
		.map(|n| copy.seek(10 + n * 10))
		.collect();
	copy.run();
	let mut open = copy.asked().await;
	assert_eq!(open.len(), MAX_UNPLACED_PROBES);

	let mut probed = open.len();
	while let Some(ask) = open.pop() {
		ask.stream.writer.abort(&Error::Stream(crate::StreamError::Internal));
		copy.run();
		let more = copy.asked().await;
		probed += more.len();
		open.extend(more);
		assert_eq!(copy.finished.probes.len(), open.len());
		assert_eq!(
			open.len(),
			MAX_UNPLACED_PROBES.min(readers.len() - (probed - open.len()))
		);
	}
	assert_eq!(probed, readers.len(), "each time is asked once");
	for reader in &mut readers {
		assert!(matches!(reader.next_group().now_or_never(), Some(Err(_))));
	}
}

/// A probe upstream placed takes no slot, however long its group takes to arrive and though its
/// readers stopped asking.
#[kio::test]
async fn a_slow_group_holds_no_probe_slot() {
	let mut copy = Copy::new();
	let mut readers: Vec<_> = (1..=MAX_UNPLACED_PROBES as u64).map(|n| copy.seek(n * 10)).collect();
	copy.run();
	let mut open = copy.asked().await;
	assert_eq!(open.len(), MAX_UNPLACED_PROBES);
	let _seek = copy.seek(5_000);
	copy.run();
	assert!(copy.asked().await.is_empty(), "every slot is taken");

	let mut arriving = Vec::new();
	let mut reading = Vec::new();
	let mut waiting = Vec::new();
	for (ask, reader) in open.iter_mut().zip(&mut readers) {
		ask.start(ask.time);
		copy.run();
		arriving.push(copy.send(ask, ask.time, None).await);
		copy.run();
		// Before the reader it placed takes the group, so an idle one strands nobody.
		waiting.extend(copy.asked().await);
		assert_eq!(waiting.len(), 1, "the first to land let the waiting seek go");
		let group = reader.next_group().now_or_never().expect("placed").unwrap().unwrap();
		assert_eq!(group.start, ask.time);
		reading.push(group);
	}
	copy.run();
	assert!(copy.finished.placed.is_empty(), "nobody asks a time any more");

	let _seeks: Vec<_> = (1..MAX_UNPLACED_PROBES as u64).map(|n| copy.seek(5_000 + n)).collect();
	copy.run();
	let more = copy.asked().await;
	assert_eq!(more.len(), MAX_UNPLACED_PROBES - 1);
	assert_eq!(copy.finished.probes.len(), 2 * MAX_UNPLACED_PROBES);
	assert!(!open.iter_mut().any(Ask::cancelled), "the slow groups still arrive");
}

/// Seeks queued behind a full set of probes ask nothing once a group that landed holds their
/// times.
#[kio::test]
async fn a_landed_group_answers_the_seeks_queued_in_its_span() {
	let mut copy = Copy::new();
	let mut readers: Vec<_> = (0..100).map(|n| copy.seek(1_000 + n)).collect();
	copy.run();
	let mut open = copy.asked().await;
	assert_eq!(open.len(), MAX_UNPLACED_PROBES);

	open[0].start(1_000);
	let _group = copy.send(&open[0], 1_000, Some(2_000)).await;
	for reader in &mut readers {
		let group = reader.next_group().now_or_never().expect("placed").unwrap().unwrap();
		assert_eq!(group.start, 1_000);
	}
	copy.run();
	assert!(copy.asked().await.is_empty(), "no other time was asked");
	assert!(copy.finished.probes.is_empty());
}

/// Readers that leave give their slots to the ones still waiting.
#[kio::test]
async fn withdrawn_seeks_free_their_slots() {
	let mut copy = Copy::new();
	let mut readers: Vec<_> = (0..2 * MAX_UNPLACED_PROBES as u64).map(|n| copy.seek(10 + n)).collect();
	copy.run();
	let mut first = copy.asked().await;
	assert_eq!(first.len(), MAX_UNPLACED_PROBES);

	readers.drain(..MAX_UNPLACED_PROBES);
	copy.run();
	assert!(first.iter_mut().all(Ask::cancelled));
	let times: Vec<_> = copy.asked().await.iter().map(|ask| ask.time).collect();
	let queued: Vec<_> = (0..MAX_UNPLACED_PROBES as u64)
		.map(|n| 10 + MAX_UNPLACED_PROBES as u64 + n)
		.collect();
	assert_eq!(times, queued);
}

/// A probe nobody asks any more, kept for the group it is delivering, gives its slot up once
/// upstream says where it starts, though that places no reader.
#[kio::test]
async fn an_unasked_probe_frees_its_slot_once_placed() {
	let mut copy = Copy::new();
	let mut readers: Vec<_> = (0..=MAX_UNPLACED_PROBES as u64).map(|n| copy.seek(10 + n)).collect();
	copy.run();
	let mut open = copy.asked().await;
	assert_eq!(open.len(), MAX_UNPLACED_PROBES);

	let _group = copy.send(&open[0], 10, None).await;
	copy.run();
	readers.remove(0);
	copy.run();
	assert!(!open[0].cancelled(), "its group still arrives");
	assert!(copy.asked().await.is_empty(), "upstream has yet to place it");

	open[0].start(10);
	copy.run();
	assert_eq!(copy.asked().await.len(), 1);
}

/// Seeks that keep arriving below a queued one don't hold it back.
#[kio::test]
async fn a_queued_seek_goes_before_later_lower_ones() {
	let mut copy = Copy::new();
	let mut readers: Vec<_> = (0..MAX_UNPLACED_PROBES as u64).map(|n| copy.seek(1_000 + n)).collect();
	readers.push(copy.seek(5_000));
	copy.run();
	let mut open = copy.asked().await;
	assert_eq!(open.len(), MAX_UNPLACED_PROBES);

	readers.push(copy.seek(10));
	open.remove(0)
		.stream
		.writer
		.abort(&Error::Stream(crate::StreamError::Internal));
	copy.run();
	let times: Vec<_> = copy.asked().await.iter().map(|ask| ask.time).collect();
	assert_eq!(times, [5_000]);
}

/// A probe frees its slot once its tail records the group's stream, even when the copy ran
/// between the cache taking the group and that.
#[kio::test]
async fn a_landing_recorded_after_the_copy_ran_frees_its_slot() {
	let mut copy = Copy::new();
	let _readers: Vec<_> = (0..=MAX_UNPLACED_PROBES as u64)
		.map(|n| copy.seek(1_005 + n * 10))
		.collect();
	copy.run();
	let mut open = copy.asked().await;
	assert_eq!(open.len(), MAX_UNPLACED_PROBES);

	open[0].start(1_000);
	copy.run();
	// The two halves of `TrackEntry::open`, which the copy's task can run between.
	let _group = copy.track.create_fetched(1_000).unwrap();
	copy.run();
	assert!(copy.asked().await.is_empty(), "the landing is not recorded yet");
	let tail = copy.serve.subscriber.subscribes.lock()[&open[0].id].tail.clone();
	let _reading = Reading::open(&tail, Some(1_000), copy.serve.subscriber.runtime.now());
	copy.run();
	assert_eq!(copy.asked().await.len(), 1);
}

/// A probe's answer names a group retracted since, so the time is asked again, both for a reader
/// still waiting on it as the retraction lands and for one that comes later.
#[kio::test]
async fn a_retracted_answer_is_asked_again() {
	for placed in [false, true] {
		let mut copy = Copy::new();
		let mut reader = copy.seek(1_500);
		copy.run();
		let mut first = copy.asked().await.pop().expect("a probe");
		first.start(1_000);
		let _group = copy.send(&first, 1_000, None).await;
		copy.run();
		if placed {
			let group = reader.next_group().now_or_never().expect("placed").unwrap().unwrap();
			assert_eq!(group.start, 1_000);
		}
		copy.track.skip_groups(1_000..1_001);

		let _later = copy.seek(1_500);
		copy.run();
		let asked: Vec<_> = copy.asked().await.iter().map(|ask| ask.time).collect();
		assert_eq!(asked, [1_500], "placed first: {placed}");
	}
}

/// The group a probe's answer names is skipped before the copy places anyone there, whether or not
/// any of it arrived, so the time is asked again and the group below places the reader.
#[kio::test]
async fn an_answer_skipped_before_it_places_is_asked_again() {
	for arrived in [true, false] {
		let mut copy = Copy::new();
		let mut reader = copy.seek(1_500);
		copy.run();
		let mut first = copy.asked().await.pop().expect("a probe");
		first.start(1_000);
		let _group = match arrived {
			true => Some(copy.send(&first, 1_000, None).await),
			false => None,
		};
		first.skip(1_000..1_001);
		copy.run();

		let mut again = (copy.asked().await.pop()).unwrap_or_else(|| panic!("asked again, arrived: {arrived}"));
		assert_eq!(again.time, 1_500, "arrived: {arrived}");
		again.start(500);
		let _below = copy.send(&again, 500, None).await;
		copy.run();
		let group = reader.next_group().now_or_never().expect("placed").unwrap().unwrap();
		assert_eq!(group.start, 500, "arrived: {arrived}");
	}
}

/// With no room left for another skip, one above the group a probe's answer names casts doubt on it, so
/// the time is asked again. The same answer then stands until that group is skipped too, which has it
/// asked once more, and the group below places the reader.
#[kio::test]
async fn a_doubted_answer_skipped_later_is_asked_again() {
	let mut copy = Copy::new();
	for run in 0..track::MAX_FINAL_RUNS as u64 + 1 {
		copy.track.skip_groups(10_000 + 2 * run..10_001 + 2 * run);
	}
	let mut reader = copy.seek(1_500);
	copy.run();
	let mut first = copy.asked().await.pop().expect("a probe");
	copy.track.skip_groups(1_200..1_201);
	first.start(1_000);
	copy.run();
	let mut second = copy.asked().await.pop().expect("asked again in doubt");
	second.start(1_000);
	copy.run();
	second.skip(1_300..1_301);
	copy.run();
	assert!(copy.asked().await.is_empty(), "another group's skip changes nothing");

	second.skip(1_000..1_001);
	copy.run();
	let mut third = copy.asked().await.pop().expect("asked again for certain");
	third.start(500);
	let _below = copy.send(&third, 500, None).await;
	copy.run();
	let group = reader.next_group().now_or_never().expect("placed").unwrap().unwrap();
	assert_eq!(group.start, 500);
	assert!(copy.asked().await.is_empty(), "nothing more is asked");
}
