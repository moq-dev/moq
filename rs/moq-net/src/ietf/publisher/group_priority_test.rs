use super::*;
use crate::coding::Decode;
use crate::frame::Frame;
use crate::ietf::priority;
use crate::lite::test_transport::SinkSession;
use crate::model::ProduceTest;

#[kio::test]
async fn standalone_end_of_track_does_not_claim_end_of_group() {
	let log = crate::lite::test_transport::Log::default();
	let session = SinkSession::new(log.clone());
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut serve = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		track.subscribe(None),
		RequestId(0),
		Version::Draft22,
		ServeRange::default(),
	);
	serve.write_end_of_track(track::Position::group(0)).await.unwrap();
	let bytes = log.writes.lock().unwrap().clone();
	let mut decoder = crate::coding::Decoder::new(&bytes, Version::Draft22.into());
	let header = ietf::GroupHeader::decode(&mut decoder, Version::Draft22).unwrap();
	assert!(
		!header.flags.has_end,
		"END_OF_TRACK does not end a group that never existed"
	);
}

/// The standalone END_OF_TRACK stream ranks as the group it ends, not at the raw
/// subscriber priority.
#[kio::test]
async fn standalone_end_of_track_ranks_as_its_group() {
	let log = crate::lite::test_transport::Log::default();
	let queue = PriorityQueue::default();
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut serve = TrackServe::new(
		crate::driver::Transport::new(SinkSession::new(log.clone())),
		track.subscribe(None),
		RequestId(1),
		Version::Draft22,
		ServeRange::default(),
	)
	.ranked(queue.clone());
	let _higher = queue.insert(Priority::new(i8::MAX, 0, 0));
	serve.write_end_of_track(track::Position::group(0)).await.unwrap();
	assert_eq!(log.priorities(), [254], "second, behind the higher priority");
}

/// Cancelled while its FIN waits for the acknowledgement, a marker gives up its rank, but
/// still arrives: it is all its stream carries, so nothing is worth taking back.
#[kio::test]
async fn an_end_of_track_cancelled_after_its_fin_arrives() {
	let log = crate::lite::test_transport::Log::default();
	log.ack(0);
	let queue = PriorityQueue::default();
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut serve = TrackServe::new(
		crate::driver::Transport::new(SinkSession::new(log.clone()).with_unacked_fin()),
		track.subscribe(None),
		RequestId(0),
		Version::Draft22,
		ServeRange::default(),
	)
	.ranked(queue.clone());
	let mut rival = queue.insert(Priority::new(0, 1, 0));
	assert_eq!(rival.current(), 0);

	{
		let mut marker = std::pin::pin!(serve.write_end_of_track(track::Position::group(0)));
		assert!(
			futures_util::poll!(marker.as_mut()).is_pending(),
			"the FIN is unacknowledged"
		);
		assert_eq!(rival.current(), 1, "the marker holds its rank until acknowledged");
	}

	assert!(log.resets().is_empty(), "cancelling left the marker to arrive");
	assert_eq!(rival.current(), 0, "and released its rank");
}

#[kio::test]
async fn exact_end_of_track_survives_the_final_group_fin() {
	use crate::lite::test_transport::Sent;
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for finished in [false, true] {
			let log = crate::lite::test_transport::Log::default();
			let mut track = track::Producer::new(
				Arc::new(crate::broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let mut group = track.create_empty(group::Info { start: 5 }).unwrap();
			for i in 0..5u64 {
				group
					.write_frame(Frame::new(
						crate::Timestamp::from_millis(5 + i).unwrap(),
						b"x".as_slice(),
					))
					.unwrap();
			}
			let mut serve = TrackServe::new(
				crate::driver::Transport::new(SinkSession::new(log.clone())),
				track.subscribe(None),
				RequestId(0),
				version,
				ServeRange::default(),
			);
			assert!(serve.poll(&kio::Waiter::noop()).is_pending());
			let mut group = Some(group);
			if finished {
				group.take().unwrap().finish().unwrap();
				assert!(serve.poll(&kio::Waiter::noop()).is_pending());
				assert!(log.trail().iter().any(|(_, event)| matches!(event, Sent::Finish)));
			}
			track.finish_at(track::Position { group: 5, frame: 5 }).unwrap();
			if let Some(group) = group {
				group.finish().unwrap();
			}
			kio::wait(|waiter| serve.poll(waiter)).await.unwrap();
			if let Some(end) = serve.end() {
				serve.write_end_of_track(end).await.unwrap();
			}
			assert_eq!(serve.opened(), if finished { 2 } else { 1 });
			let marker_stream = usize::from(finished);
			let bytes: Vec<u8> = log
				.trail()
				.into_iter()
				.filter_map(|(id, event)| match event {
					Sent::Write(bytes) if id == marker_stream => Some(bytes),
					_ => None,
				})
				.flatten()
				.collect();
			let mut bytes = bytes::Bytes::from(bytes);
			let header =
				crate::coding::decode_buf(&mut bytes, version, |r, v| ietf::GroupHeader::decode(r, v)).unwrap();
			assert_eq!(header.group_id, 5);
			// Our own group's FIN never claims its end: only END_OF_GROUP says it is whole.
			assert!(!header.flags.has_end);
			// Timestamp Object IDs carry an (empty) properties block on every draft.
			if !finished {
				for _ in 0..5 {
					assert_eq!(&bytes.split_to(4)[..], &[0, 0, 1, b'x'], "{version}");
				}
			}
			// The standalone marker's own stream carries no properties.
			let marker: &[u8] = match finished {
				true => &[5, 0, END_OF_TRACK as u8],
				false => &[0, 0, 0, END_OF_TRACK as u8],
			};
			assert_eq!(&bytes[..], marker, "{version}");
		}
	}
}

/// An inline END_OF_TRACK spares the standalone marker only once its stream is
/// acknowledged: a stream reset after its FIN may never deliver it.
#[kio::test]
async fn an_unacknowledged_inline_end_of_track_is_not_sent() {
	for acked in [true, false] {
		let mut session = SinkSession::new(Default::default());
		if !acked {
			// Its bytes too, or the stale stream would keep waiting for the bare FIN.
			session.log.ack(0);
			session = session.with_unacked_fin();
		}
		let log = session.log.clone();
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut old = track.append_next().unwrap();
		old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
		old.finish().unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("old group");

		// Set directly rather than through the track, which a later group expires.
		let terminal = Arc::new(Terminal::default());
		terminal.end.set(track::Position { group: 0, frame: 1 }).unwrap();
		let mut serve = GroupServe::new(
			crate::driver::Transport::new(session.clone()),
			ietf::GroupHeader {
				track_alias: 0,
				group_id: 0,
				sub_group_id: 0,
				publisher_priority: 0,
				flags: Default::default(),
			},
			Rank::solo(kio::Producer::new(0).consume()),
			group,
			Version::Draft18,
			GroupSlice::default(),
		)
		.terminal(terminal.clone());
		let mut serving = std::pin::pin!(kio::wait(|waiter| serve.poll_serve(waiter)));
		if acked {
			assert!(matches!(futures_util::poll!(serving.as_mut()), Poll::Ready(Ok(()))));
			assert!(terminal.sent.load(Ordering::Relaxed), "an acknowledged marker was sent");
			continue;
		}
		assert!(
			futures_util::poll!(serving.as_mut()).is_pending(),
			"the FIN is unacknowledged"
		);
		let written = log.writes.lock().unwrap().clone();
		assert!(
			written.ends_with(&[0, 0, END_OF_TRACK as u8]),
			"the marker was written: {written:?}"
		);
		assert!(!terminal.sent.load(Ordering::Relaxed), "not until acknowledged");

		kio::clock::sim::advance(Duration::from_secs(1)).await;
		let mut edge = track.append_next().unwrap();
		edge.write_frame(Frame::new(
			crate::Timestamp::from_millis(1000).unwrap(),
			b"edge".as_slice(),
		))
		.unwrap();
		edge.finish().unwrap();
		assert!(matches!(
			futures_util::poll!(serving.as_mut()),
			Poll::Ready(Err(Error::Stream(StreamError::Old)))
		));
		assert!(
			!terminal.sent.load(Ordering::Relaxed),
			"a reset marker leaves the fallback"
		);
	}
}

/// A group of `subscribe` ranked in `queue` at `priority`'s current value.
fn rank_in<G>(queue: &PriorityQueue, priority: &kio::Producer<i8>, subscribe: u64) -> Rank<G> {
	let applied = *priority.read();
	Rank::Queue(Queued {
		handle: queue.insert(Priority::new(applied, subscribe, 0)),
		priority: priority.consume(),
		applied,
		order: Order::Descending,
	})
}

/// The model's `Range::priority` is higher-first ("higher values preempt
/// lower ones"), matching the transport trait's send order, so the higher-priority
/// subscription's group stream must get the higher send order. An inversion here
/// would transmit the LOWEST-priority track first under contention.
#[kio::test]
async fn group_stream_preserves_model_priority() {
	let log = crate::lite::test_transport::Log::default();
	let queue = PriorityQueue::default();

	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(
			crate::Timestamp::from_millis(0).unwrap(),
			b"hello".as_slice(),
		))
		.unwrap();
	let group = group.finish().unwrap();

	let msg = ietf::GroupHeader {
		track_alias: 0,
		group_id: 0,
		sub_group_id: 0,
		publisher_priority: 0,
		flags: Default::default(),
	};

	// Queue both before either opens, so each stream is handed its final rank.
	let high = kio::Producer::new(72);
	let low = kio::Producer::new(-28);
	let mut serves = [(&low, 1), (&high, 0)].map(|(priority, subscribe)| {
		GroupServe::new(
			crate::driver::Transport::new(SinkSession::new(log.clone())),
			msg.clone(),
			rank_in(&queue, priority, subscribe),
			group.consume(),
			Version::Draft18,
			GroupSlice::default(),
		)
	});
	for serve in &mut serves {
		kio::wait(|waiter| serve.poll_serve(waiter)).await.unwrap();
	}

	assert_eq!(
		log.priorities(),
		vec![254, 255],
		"the higher model priority must transmit first"
	);
}

/// The publisher's own ranking of its tracks (`track::Info::priority`) is what a relay
/// prefers when it has no subscriber preference to go on, so it has to reach the wire.
/// It went out as a flat 0 before, which put catalog, audio, and video in one tier for
/// every moq-transport peer.
#[kio::test]
async fn group_header_carries_the_publisher_priority() {
	let header = serve_group_header(track::Info::timed().with_priority(hang_audio_priority())).await;
	assert_eq!(
		header.publisher_priority,
		priority::to_wire(hang_audio_priority()),
		"the wire is lower-first, so audio must encode below video"
	);
	assert!(
		priority::to_wire(hang_audio_priority()) < priority::to_wire(hang_video_priority()),
		"audio outranks video on the wire"
	);
}

/// A track that never set a priority goes out at the midpoint, 127, one step off the
/// draft's usual 128 so it mirrors moq-lite's 128, and not 255, the least urgent value a
/// peer like moxygen would deprioritize.
#[kio::test]
async fn group_header_defaults_to_the_midpoint() {
	let header = serve_group_header(track::Info::timed()).await;
	assert_eq!(header.publisher_priority, 127);
}

/// Drive `serve` beside a sibling that only counts its turns, until `done`, checking every
/// poll stays under `most` by `progress` and leaves the sibling its turn.
/// Each task-set pass returns to the executor so its children's yields reach the task.
async fn serve_beside_a_sibling(
	mut serve: TrackServe,
	mut produce: impl FnMut() -> bool + 'static,
	progress: impl Fn() -> usize,
	most: usize,
	done: usize,
) {
	type Task = Box<dyn FnMut(&kio::Waiter) -> Poll<()>>;
	let mut tasks: kio::Tasks<Task> = kio::Tasks::new();
	tasks.push(Box::new(move |waiter: &kio::Waiter| {
		if produce() {
			return Poll::Ready(());
		}
		waiter.waker().wake_by_ref();
		Poll::Pending
	}));
	let turns = std::sync::Arc::new(AtomicU64::new(0));
	let counted = turns.clone();
	tasks.push(Box::new(move |waiter: &kio::Waiter| {
		counted.fetch_add(1, Ordering::Relaxed);
		waiter.waker().wake_by_ref();
		Poll::Pending
	}));
	tasks.push(Box::new(move |waiter: &kio::Waiter| {
		serve.poll(waiter).map(|res| res.expect("serve"))
	}));

	let mut polls = 0;
	kio::wait(|owner| {
		if progress() >= done {
			return Poll::Ready(());
		}
		let before = progress();
		assert!(tasks.poll(owner).is_pending(), "the serve never ends");
		polls += 1;
		let made = progress() - before;
		assert!(made <= most, "one poll made {made} progress");
		assert_eq!(turns.load(Ordering::Relaxed), polls, "the sibling missed a turn");
		assert!(polls <= 2 * done as u64, "the serve stalled");
		Poll::Pending
	})
	.await;
}

/// A track that always has another group ready yields within its budget.
#[kio::test]
async fn a_busy_track_yields_to_its_siblings() {
	/// `TrackServe`'s passes per poll; each starts at most one group.
	const BUDGET: usize = 32;
	const GROUPS: u64 = 2_000;
	const BATCH: u64 = 1_000;

	let session = SinkSession::new(crate::lite::test_transport::Log::default()).with_unacked_fin();
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let subscriber = track.subscribe(track::Subscription::default().with_max(std::time::Duration::from_secs(3600)));
	let serve = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		subscriber,
		RequestId(0),
		Version::Draft18,
		ServeRange::default(),
	);
	let opened = serve.opened.clone();

	let producer = track.clone();
	let mut appended = 0;
	let produce = move || {
		for _ in 0..BATCH.min(GROUPS - appended) {
			let mut group = producer.create_empty(group::Info { start: appended }).unwrap();
			group
				.write_frame(Frame::new(
					crate::Timestamp::from_millis(appended).unwrap(),
					b"x".as_slice(),
				))
				.unwrap();
			group.finish().unwrap();
			appended += 1;
		}
		appended == GROUPS
	};
	serve_beside_a_sibling(
		serve,
		produce,
		|| opened.load(Ordering::Relaxed) as usize,
		BUDGET,
		GROUPS as usize,
	)
	.await;
}

/// On a transport with send groups, a subscription opens one at its priority and its
/// group streams join it, ranked newest first by key alone: the session-wide queue
/// takes no part. A priority update moves the group once, not each stream.
#[test]
fn grouped_streams_rank_within_their_subscription() {
	let log = crate::lite::test_transport::Log::default();
	let session = SinkSession::new(log.clone()).with_groups().with_unacked_fin();
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.prioritized(3)
			.with_max(std::time::Duration::from_secs(3600)),
	);
	let mut serve = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		subscriber,
		RequestId(0),
		Version::Draft18,
		ServeRange::default(),
	);
	for key in 0..2 {
		let mut group = track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}

	let waiter = kio::Waiter::noop();
	assert!(serve.poll(&waiter).is_pending());
	assert_eq!(log.groups(), [(0, crate::priority::group(3, 0))]);
	assert_eq!(
		log.joins(),
		[(0, 0), (1, 0)],
		"each stream joins the subscription's group"
	);
	assert_eq!(log.orders(), [(0, 3), (1, 1)], "newer groups first");
	assert!(log.priorities().is_empty(), "the session queue ranks no stream");

	serve.set_priority(9).unwrap();
	assert!(serve.poll(&waiter).is_pending());
	assert_eq!(
		log.groups(),
		[(0, crate::priority::group(3, 0)), (0, crate::priority::group(9, 0))],
		"one move for the subscription"
	);
	assert_eq!(log.orders().len(), 2, "the streams keep their place in the group");
}

/// A group with more objects ready than one poll's budget drains over several polls.
#[kio::test]
async fn a_long_group_drains_within_the_budget() {
	/// `GroupServe`'s passes per poll; each writes at most one object.
	const BUDGET: usize = 32;
	const FRAMES: usize = 4_000;
	const PAYLOAD: usize = 100;

	let log = crate::lite::test_transport::Log::default();
	let session = SinkSession::new(log.clone()).with_unacked_fin();
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let subscriber = track.subscribe(track::Subscription::default().with_max(std::time::Duration::from_secs(3600)));
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	for millis in 0..FRAMES as u64 {
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(millis).unwrap(),
				vec![0u8; PAYLOAD],
			))
			.unwrap();
	}
	group.finish().unwrap();
	let serve = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		subscriber,
		RequestId(0),
		Version::Draft18,
		ServeRange::default(),
	);

	// An object's header takes well under a payload more, and a poll may also flush what
	// the last one buffered.
	serve_beside_a_sibling(
		serve,
		|| true,
		|| log.writes.lock().unwrap().len(),
		2 * (BUDGET + 1) * 2 * PAYLOAD,
		FRAMES * PAYLOAD,
	)
	.await;
}

/// A relay ingest publishes a group before it reads the header that describes it, so the
/// egress header waits for that state rather than describing a plain group.
#[kio::test]
async fn a_group_header_waits_for_its_relay_state() {
	let log = crate::lite::test_transport::Log::default();
	let session = SinkSession::new(log.clone());
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		// Keeps a superseded group, so the later group landing does not give up on this one.
		track::Info::default().with_max_age(None),
	);
	let mut serve = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		track.subscribe(Some(track::Subscription::default().with_max(None))),
		RequestId(0),
		Version::Draft18,
		ServeRange::default(),
	);

	let group = track.create_empty(group::Info { start: 0 }).unwrap();
	assert!(futures_util::poll!(kio::wait(|waiter| serve.poll(waiter))).is_pending());
	// A later group is served meanwhile, its stream independent of the one waiting.
	let mut later = track.create_empty(group::Info { start: 1 }).unwrap();
	later
		.write_frame(Frame::new(crate::Timestamp::unscaled(later.start), b"later".as_slice()))
		.unwrap();
	later.finish().unwrap();
	for _ in 0..8 {
		assert!(futures_util::poll!(kio::wait(|waiter| serve.poll(waiter))).is_pending());
		kio::clock::sim::yield_now().await;
	}
	let written = log.writes.lock().unwrap().clone();
	assert!(written.windows(5).any(|window| window == b"later"));

	group
		.set_wire(group::Wire {
			sparse: false,
			first_object: false,
			first_id: 3,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
	let mut frame = group
		.create_object(frame::Header {
			info: frame::Info {
				size: 1,
				timestamp: crate::Timestamp::unscaled(0),
			},
			fields: Some(std::sync::Arc::new(crate::model::object::Fields {
				id: 3,
				properties: Default::default(),
			})),
			inflated: None,
		})
		.unwrap();
	frame.write(b"x".as_slice()).unwrap();
	frame.finish().unwrap().finish().unwrap();
	let _finished = track.finish().unwrap();
	kio::wait(|waiter| serve.poll(waiter)).await.unwrap();

	let mut streams = std::collections::BTreeMap::<usize, Vec<u8>>::new();
	for (stream, sent) in log.trail() {
		if let crate::lite::test_transport::Sent::Write(bytes) = sent {
			streams.entry(stream).or_default().extend(bytes);
		}
	}
	let header = streams
		.into_values()
		.filter_map(|bytes| {
			let mut buf = bytes::Bytes::from(bytes);
			crate::coding::decode_buf(&mut buf, Version::Draft18, |r, v| ietf::GroupHeader::decode(r, v)).ok()
		})
		.find(|header| header.group_id == 0)
		.expect("group 0's header");
	assert!(header.flags.has_extensions);
	assert!(!header.flags.first_object);
}

/// Serve one group of a track with `info` and decode the subgroup header it opens with.
async fn serve_group_header(info: track::Info) -> ietf::GroupHeader {
	let log = crate::lite::test_transport::Log::default();
	let session = SinkSession::new(log.clone());

	let track = track::Producer::new(std::sync::Arc::new(crate::broadcast::Info::default()), "test", info);
	let subscriber = track.subscribe(None);

	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"hello".as_slice()))
		.unwrap();
	group.finish().unwrap();
	let _track = track.finish().unwrap();

	let mut serve = TrackServe::new(
		crate::driver::Transport::new(session.clone()),
		subscriber,
		RequestId(0),
		Version::Draft18,
		ServeRange::default(),
	);
	kio::wait(|waiter| serve.poll(waiter)).await.unwrap();

	let written = log.writes.lock().unwrap().clone();
	let mut buf = bytes::Bytes::from(written);
	crate::coding::decode_buf(&mut buf, Version::Draft18, |r, v| ietf::GroupHeader::decode(r, v))
		.expect("a group header")
}

/// `hang::catalog::PRIORITY` isn't reachable from `moq-net` (hang depends on it, not the
/// other way round), so the two ranks it publishes audio and video at are spelled here.
fn hang_audio_priority() -> i8 {
	80
}

fn hang_video_priority() -> i8 {
	60
}

/// Poll `serve` a few times, yielding between them, so its per-poll budget lets every
/// group that is ready move on.
async fn settle_serve(serve: &mut TrackServe) {
	for _ in 0..8 {
		let _ = serve.poll(&kio::Waiter::noop());
		kio::clock::sim::yield_now().await;
	}
}

/// A peer withholding stream credit makes each subscription hold one group machine,
/// however many tracks it subscribes to and groups they publish: the backlog waits in the
/// cache. Granting credit then serves every group still worth sending.
#[kio::test]
async fn withheld_credit_holds_one_group_machine_per_subscription() {
	for (tracks, groups) in [(1, 1), (1, 64), (16, 1), (16, 64)] {
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume());
		let mut serves: Vec<_> = (0..tracks)
			.map(|id| {
				let track = track::Producer::new(
					std::sync::Arc::new(crate::broadcast::Info::default()),
					"test",
					crate::track::Info::timed(),
				);
				// Nothing goes stale, so only the credit bounds what is held.
				let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
				let serve = TrackServe::new(
					crate::driver::Transport::new(session.clone()),
					subscriber,
					RequestId(id),
					Version::Draft22,
					ServeRange::default(),
				);
				(track, serve)
			})
			.collect();

		for key in 0..groups {
			for (track, serve) in &mut serves {
				let mut group = track.append_next().unwrap();
				group
					.write_frame(Frame::new(crate::Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
					.unwrap();
				group.finish().unwrap();
				settle_serve(serve).await;
			}
			let held = serves.iter().map(|(_, serve)| serve.machines() as u64).sum::<u64>();
			assert_eq!(held, tracks, "{tracks} tracks after {} groups each", key + 1);
		}

		*gate.write().ok().unwrap() = true;
		for (_, serve) in &mut serves {
			settle_serve(serve).await;
			assert_eq!(serve.opened(), groups);
			assert_eq!(serve.machines(), 0, "every group was served");
		}
	}
}

/// A group waiting for stream credit that the cache evicts leaves at once, rather than
/// spending the credit on a reset once it arrives. The next group takes its place.
#[kio::test]
async fn an_evicted_group_waiting_for_credit_leaves_at_once() {
	let gate = kio::Producer::new(false);
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
	let mut serve = TrackServe::new(
		crate::driver::Transport::new(SinkSession::gated_open_uni(gate.consume())),
		subscriber,
		RequestId(0),
		Version::Draft22,
		ServeRange::default(),
	);

	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
		.unwrap();
	settle_serve(&mut serve).await;
	assert_eq!(serve.machines(), 1, "group 0 waits for credit");

	group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	settle_serve(&mut serve).await;
	assert_eq!(serve.machines(), 0, "the evicted group leaves without credit");

	let mut next = track.append_next().unwrap();
	next.write_frame(Frame::new(crate::Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
		.unwrap();
	next.finish().unwrap();
	settle_serve(&mut serve).await;
	assert_eq!(serve.machines(), 1, "group 1 takes its place");

	*gate.write().ok().unwrap() = true;
	settle_serve(&mut serve).await;
	assert_eq!(serve.opened(), 1, "the credit goes to group 1 alone");
}

/// A subgroup left open after its last object bills it once the transport acknowledges it.
/// An acknowledgement never wakes `poll_closed` (as on QUIC), so the serve loop must be
/// waiting on delivery while it waits for an object.
#[kio::test]
async fn an_idle_group_bills_its_last_object_when_acknowledged() {
	const FRAME: usize = 1000;
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let billed = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
			.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
			.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
	};
	let log = crate::lite::test_transport::Log::default();
	log.ack(0);
	let session = SinkSession::new(log.clone());
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut subscriber = track.subscribe(None);
	let mut group = track.append_empty(crate::Timestamp::from_millis(0).unwrap()).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::ZERO, vec![b'x'; FRAME]))
		.unwrap();
	let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
	let consumer = subscriber
		.recv_group()
		.await
		.unwrap()
		.expect("the group")
		.with_meter(meter);

	let mut serve = GroupServe::new(
		crate::driver::Transport::new(session.clone()),
		ietf::GroupHeader {
			track_alias: 0,
			group_id: 0,
			sub_group_id: 0,
			publisher_priority: 0,
			flags: Default::default(),
		},
		Rank::solo(kio::Producer::new(0).consume()),
		consumer,
		Version::Draft18,
		GroupSlice::default(),
	);
	let woken = std::sync::Arc::new(Woken::default());
	let waker = std::task::Waker::from(woken.clone());
	let waiter = kio::Waiter::new(waker);
	assert!(serve.poll_serve(&waiter).is_pending(), "the group stays open");
	assert_eq!(
		log.writes.lock().unwrap().iter().filter(|byte| **byte == b'x').count(),
		FRAME,
		"the transport took the object"
	);
	assert_eq!(billed(), (0, 0), "nothing is acknowledged yet");

	woken.0.store(false, std::sync::atomic::Ordering::Relaxed);
	log.ack(u64::MAX);
	assert!(
		woken.0.load(std::sync::atomic::Ordering::Relaxed),
		"the acknowledgement wakes the serve loop"
	);
	assert!(serve.poll_serve(&waiter).is_pending(), "the group stays open");
	assert_eq!(billed(), (FRAME as u64, 1));
	drop(group);
}

/// A waker that records being woken.
#[derive(Default)]
struct Woken(std::sync::atomic::AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: std::sync::Arc<Self>) {
		self.0.store(true, std::sync::atomic::Ordering::Relaxed);
	}
}

/// A subgroup waiting for stream credit keeps its subscription expiry armed.
#[kio::test]
async fn group_waiting_for_stream_credit_expires() {
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume());
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut subscriber = track.subscribe(None);
	let mut old = track.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
	old.finish().unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");

	let mut serve = GroupServe::new(
		crate::driver::Transport::new(session.clone()),
		ietf::GroupHeader {
			track_alias: 0,
			group_id: 0,
			sub_group_id: 0,
			publisher_priority: 0,
			flags: Default::default(),
		},
		Rank::solo(kio::Producer::new(0).consume()),
		group,
		Version::Draft18,
		GroupSlice::default(),
	);
	let mut serving = std::pin::pin!(kio::wait(|waiter| serve.poll_serve(waiter)));
	assert!(
		futures_util::poll!(serving.as_mut()).is_pending(),
		"stream credit is exhausted"
	);

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(
		crate::Timestamp::from_millis(1000).unwrap(),
		b"edge".as_slice(),
	))
	.unwrap();
	edge.finish().unwrap();

	assert!(matches!(serving.await, Err(Error::Stream(StreamError::Old))));
}

/// A group whose stream opened but whose relay state never settled still expires once a
/// successor lands, rather than holding the stream until its ingest ends.
#[kio::test]
async fn a_group_waiting_for_its_relay_state_expires() {
	let session = SinkSession::new(crate::lite::test_transport::Log::default());
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		track::Info::default(),
	);
	let mut subscriber = track.subscribe(None);
	let _stalled = track.create_empty(group::Info { start: 0 }).unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("stalled group");

	let mut serve = GroupServe::new(
		crate::driver::Transport::new(session.clone()),
		ietf::GroupHeader {
			track_alias: 0,
			group_id: 0,
			sub_group_id: 0,
			publisher_priority: 0,
			flags: Default::default(),
		},
		Rank::solo(kio::Producer::new(0).consume()),
		group,
		Version::Draft18,
		GroupSlice::default(),
	);
	let mut serving = std::pin::pin!(kio::wait(|waiter| serve.poll_serve(waiter)));
	assert!(
		futures_util::poll!(serving.as_mut()).is_pending(),
		"the relay state is unsettled"
	);

	let mut edge = track.create_empty(group::Info { start: 1 }).unwrap();
	edge.write_frame(Frame::new(crate::Timestamp::unscaled(edge.start), b"edge".as_slice()))
		.unwrap();
	edge.finish().unwrap();

	assert!(matches!(serving.await, Err(Error::Stream(StreamError::Old))));
}

/// A local group that never held the requested prefix fails rather than serving its
/// tail as the whole group, with or without an end inside it.
#[kio::test]
async fn a_group_missing_its_prefix_fails() {
	for until in [None, Some(5)] {
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut producer = track.create_empty(group::Info { start: 0 }).unwrap();
		producer.start_at(1).unwrap();
		producer
			.write_frame(Frame::new(crate::Timestamp::ZERO, b"tail".as_slice()))
			.unwrap();
		producer.finish().unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("the group");

		let mut serve = GroupServe::new(
			crate::driver::Transport::new(SinkSession::new(Default::default())),
			ietf::GroupHeader {
				track_alias: 0,
				group_id: 0,
				sub_group_id: 0,
				publisher_priority: 0,
				flags: Default::default(),
			},
			Rank::solo(kio::Producer::new(0).consume()),
			group,
			Version::Draft18,
			GroupSlice { skip: 0, until },
		);
		let served = kio::wait(|waiter| serve.poll_serve(waiter)).await;
		assert!(matches!(served, Err(Error::Lagged)), "until {until:?}: {served:?}");
	}
}

/// Expiry frees a subgroup's stale bytes, but must not race a bare FIN with a reset.
#[kio::test]
async fn expiry_while_waiting_for_fin() {
	for all_acked in [true, false] {
		expire_finished_group(all_acked).await;
	}
}

async fn expire_finished_group(all_acked: bool) {
	let log = crate::lite::test_transport::Log::default();
	log.ack(0);
	let session = SinkSession::new(log.clone()).with_unacked_fin();
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut subscriber = track.subscribe(None);
	let mut old = track.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");

	let mut serve = GroupServe::new(
		crate::driver::Transport::new(session.clone()),
		ietf::GroupHeader {
			track_alias: 0,
			group_id: 0,
			sub_group_id: 0,
			publisher_priority: 0,
			flags: Default::default(),
		},
		Rank::solo(kio::Producer::new(0).consume()),
		group,
		Version::Draft18,
		GroupSlice::default(),
	);
	let mut serving = std::pin::pin!(kio::wait(|waiter| serve.poll_serve(waiter)));
	assert!(
		futures_util::poll!(serving.as_mut()).is_pending(),
		"waiting for another frame"
	);
	assert!(log.resets().is_empty());

	// Every byte so far, or all but the last.
	let written = log.writes.lock().unwrap().len() as u64;
	log.ack(written - u64::from(!all_acked));

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(
		crate::Timestamp::from_millis(1000).unwrap(),
		b"edge".as_slice(),
	))
	.unwrap();
	// Like a snapshot rollover: the next group lands before the previous one finishes, so the
	// FIN goes out on an already expired group.
	old.finish().unwrap();

	if all_acked {
		assert!(
			futures_util::poll!(serving.as_mut()).is_pending(),
			"the FIN is unacknowledged"
		);
		assert!(log.resets().is_empty(), "only the FIN is outstanding");
		return;
	}
	assert!(matches!(
		futures_util::poll!(serving.as_mut()),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
	let old = Version::Draft18.encode_stream_code(&StreamError::Old);
	assert_eq!(log.resets(), vec![old]);
}

/// A stream parked on its FIN acknowledgement still follows each priority update.
#[kio::test]
async fn unacknowledged_fin_follows_priority_updates() {
	let session = SinkSession::new(Default::default()).with_unacked_fin();
	let log = session.log.clone();
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"done".as_slice()))
		.unwrap();
	let consumer = group.consume();
	group.finish().unwrap();

	// Another subscription's group at 22 sits in the same queue, so each update
	// moves this stream across it.
	let queue = PriorityQueue::default();
	let _other = queue.insert(Priority::new(22, 1, 0));
	let priority = kio::Producer::new(72);
	let mut serve = GroupServe::new(
		crate::driver::Transport::new(session.clone()),
		ietf::GroupHeader {
			track_alias: 0,
			group_id: 0,
			sub_group_id: 0,
			publisher_priority: 0,
			flags: Default::default(),
		},
		rank_in(&queue, &priority, 0),
		consumer,
		Version::Draft18,
		GroupSlice::default(),
	);
	let mut serving = std::pin::pin!(kio::wait(|waiter| serve.poll_serve(waiter)));
	assert!(
		futures_util::poll!(serving.as_mut()).is_pending(),
		"the FIN is unacknowledged"
	);
	assert_eq!(log.priorities(), vec![255]);

	*priority.write().ok().unwrap() = -28;
	assert!(futures_util::poll!(serving.as_mut()).is_pending());
	assert_eq!(log.priorities(), vec![255, 254]);

	*priority.write().ok().unwrap() = 47;
	assert!(futures_util::poll!(serving.as_mut()).is_pending());
	assert_eq!(log.priorities(), vec![255, 254, 255]);
}

/// The final payload remains guarded after its frame has advanced the group cursor.
#[kio::test]
async fn blocked_final_transport_chunk_expires_with_the_group() {
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_uni(gate.consume());
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut subscriber = track.subscribe(None);
	let old = track.append_next().unwrap();
	let mut frame = old
		.create_frame(frame::Info {
			timestamp: crate::Timestamp::ZERO,
			size: 2,
		})
		.unwrap();
	frame.write(b"a".as_slice()).unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");
	let mut serve = GroupServe::new(
		crate::driver::Transport::new(session.clone()),
		ietf::GroupHeader {
			track_alias: 0,
			group_id: 0,
			sub_group_id: 0,
			publisher_priority: 0,
			flags: Default::default(),
		},
		Rank::solo(kio::Producer::new(0).consume()),
		group,
		Version::Draft18,
		GroupSlice::default(),
	);
	let mut serving = std::pin::pin!(kio::wait(|waiter| serve.poll_serve(waiter)));
	// Let it run until it blocks on the rest of the frame.
	assert!(futures_util::poll!(serving.as_mut()).is_pending());

	{
		let Ok(mut open) = gate.write() else {
			panic!("transport gate closed");
		};
		*open = false;
	}
	frame.write(b"b".as_slice()).unwrap();
	frame.finish().unwrap().finish().unwrap();
	assert!(
		futures_util::poll!(serving.as_mut()).is_pending(),
		"the final byte is transport-blocked"
	);

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(
		crate::Timestamp::from_millis(1000).unwrap(),
		b"edge".as_slice(),
	))
	.unwrap();
	edge.finish().unwrap();

	assert!(matches!(serving.await, Err(Error::Stream(StreamError::Old))));
}

/// Cancelling a subgroup stream after its FIN takes back bytes the peer lacks, but never the FIN
/// alone, which is a clean end.
#[kio::test]
async fn cancelling_a_group_after_its_fin_spares_what_was_acknowledged() {
	for all_acked in [true, false] {
		let log = crate::lite::test_transport::Log::default();
		log.ack(0);
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"hello".as_slice()))
			.unwrap();
		group.finish().unwrap();
		let mut serve = GroupServe::new(
			crate::driver::Transport::new(SinkSession::new(log.clone()).with_unacked_fin()),
			ietf::GroupHeader {
				track_alias: 0,
				group_id: 0,
				sub_group_id: 0,
				publisher_priority: 0,
				flags: Default::default(),
			},
			Rank::solo(kio::Producer::new(0).consume()),
			subscriber.recv_group().await.unwrap().expect("the group"),
			Version::Draft22,
			GroupSlice::default(),
		);
		assert!(serve.poll_serve(&kio::Waiter::noop()).is_pending());
		cancelled_after_fin(&log, all_acked, move || drop(serve));
	}
}

/// Cancel what sent `log`'s only stream, its FIN unacknowledged and either `all_acked` of its
/// bytes or all but the last.
fn cancelled_after_fin(log: &crate::lite::test_transport::Log, all_acked: bool, cancel: impl FnOnce()) {
	use crate::lite::test_transport::Sent;
	assert_eq!(log.trail().last(), Some(&(0, Sent::Finish)), "waiting on its FIN");
	let written = log.writes.lock().unwrap().len() as u64;
	log.ack(written - u64::from(!all_acked));
	cancel();
	let expected = match all_acked {
		true => vec![],
		false => vec![Version::Draft22.encode_stream_code(&StreamError::Cancel)],
	};
	assert_eq!(log.resets(), expected, "all_acked: {all_acked}");
}

/// The same for a FETCH response and a subscription's fill. Reset or not, a ranked stream gives
/// its rank back.
#[kio::test]
async fn cancelling_a_fetch_after_its_fin_spares_what_was_acknowledged() {
	const START: Location = Location { group: 0, object: 0 };
	for all_acked in [true, false] {
		for filling in [false, true] {
			let log = crate::lite::test_transport::Log::default();
			log.ack(0);
			let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let publisher = Publisher::new(PublisherConfig::test(
				crate::driver::Transport::new(SinkSession::new(log.clone()).with_unacked_fin()),
				origin.consume(),
				Version::Draft22,
			));
			let broadcast = crate::broadcast::Info::new().produce();
			let track = broadcast.create_track("video", crate::track::Info::timed()).unwrap();
			let mut group = track.append_next().unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"hello".as_slice()))
				.unwrap();
			let served = group.consume();
			group.finish().unwrap();
			let consumer = broadcast.consume().track("video").unwrap();

			let queue = PriorityQueue::default();
			let ranking = Ranking {
				queue: queue.clone(),
				group: None,
				request_id: RequestId(0),
				priority: kio::Producer::new(0).consume(),
				publisher: 0,
				order: Order::Descending,
			};
			let mut rival = queue.insert(Priority::new(-1, 1, 0));
			let mut serving: Box<dyn FnMut(&kio::Waiter) -> bool> = match filling {
				true => {
					let fill = FillServe::Range {
						start: START,
						last: 0,
						until: None,
					};
					let mut fill = Fill {
						run: RunFill::new(fill, consumer, RequestId(0)),
						ranking,
						opened: Default::default(),
					};
					Box::new(move |waiter| fill.poll(waiter, &publisher).is_ready())
				}
				false => {
					let path = crate::Path::from_static("room");
					let gate = crate::auth::Gate::new(publisher.auth.clone(), path, crate::auth::Direction::Publish);
					let admitted = Admitted::new(gate, None, ranking);
					let head = FetchGroupWrite::new(served, 0, GroupSlice::default(), Version::Draft22, 0).unwrap();
					let range = FetchRange {
						start: START,
						end: START,
					};
					let write = FetchRangeWrite::new(&consumer, range, None, Some(head), None, Version::Draft22, 0);
					let mut respond = FetchRespond::new(&publisher, &admitted, START, RequestId(0), write);
					Box::new(move |waiter| respond.poll(waiter).is_ready())
				}
			};
			for _ in 0..8 {
				assert!(
					!kio::wait(|waiter| Poll::Ready(serving(waiter))).await,
					"the FIN is unacknowledged"
				);
				kio::clock::sleep(Duration::from_millis(1)).await;
			}
			assert_eq!(rival.current(), 1, "ranked until acknowledged");
			cancelled_after_fin(&log, all_acked, move || drop(serving));
			assert_eq!(rival.current(), 0, "and its rank is free again");
		}
	}
}
