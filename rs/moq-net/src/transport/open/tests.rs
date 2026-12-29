use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// A peer's stream credit, granted a stream at a time.
#[derive(Default)]
struct Credit {
	available: usize,
	waiters: kio::WaiterList,
}

impl Credit {
	fn grant(&mut self, streams: usize) {
		self.available += streams;
		self.waiters.wake();
	}
}

/// One open, ranked by an ungrouped send priority.
struct Opener {
	open: Open,
	priority: i64,
	wakes: Arc<Wakes>,
	waiter: kio::Waiter,
}

#[derive(Default)]
struct Wakes(AtomicUsize);

impl std::task::Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}

impl Opener {
	fn new(priority: i64) -> Self {
		let wakes = Arc::new(Wakes::default());
		Self {
			open: Open::default(),
			priority,
			waiter: kio::Waiter::new(wakes.clone().into()),
			wakes,
		}
	}

	/// Whether it opened, taking a stream from `credit`.
	fn poll(&mut self, lines: &Arc<Lines>, credit: &Mutex<Credit>) -> bool {
		let options = SendOptions {
			group: None,
			priority: self.priority,
		};
		let poll = self.open.poll(lines, Dir::Uni, &self.waiter, &options, |waiter| {
			let mut credit = credit.lock().unwrap();
			if credit.available == 0 {
				waiter.register(&mut credit.waiters);
				return Poll::Pending;
			}
			credit.available -= 1;
			Poll::Ready(Ok::<(), ()>(()))
		});
		poll.is_ready()
	}

	fn woken(&self) -> bool {
		self.wakes.0.swap(0, Ordering::SeqCst) > 0
	}
}

/// More opens than credit each get a stream as it returns, the highest priority first,
/// whichever order they are polled in.
#[test]
fn credit_goes_to_the_highest_priority_first() {
	let lines = Arc::new(Lines::default());
	let credit = Mutex::new(Credit::default());
	let mut opens: Vec<Opener> = [1, 3, 2, 3].into_iter().map(Opener::new).collect();
	for open in &mut opens {
		assert!(!open.poll(&lines, &credit));
	}

	let mut order = Vec::new();
	while order.len() < opens.len() {
		credit.lock().unwrap().grant(1);
		for (index, open) in opens.iter_mut().enumerate() {
			if !order.contains(&index) && open.poll(&lines, &credit) {
				order.push(index);
			}
		}
	}
	// Equal priorities keep their arrival order.
	assert_eq!(order, vec![1, 3, 2, 0]);
}

/// An open that arrives while others wait queues behind any that outrank it, even with
/// credit free, rather than taking credit the first in line is owed.
#[test]
fn a_late_open_waits_its_turn() {
	let lines = Arc::new(Lines::default());
	let credit = Mutex::new(Credit::default());
	let mut high = Opener::new(5);
	assert!(!high.poll(&lines, &credit));
	credit.lock().unwrap().grant(1);

	let mut low = Opener::new(1);
	assert!(!low.poll(&lines, &credit), "the waiting open is owed the credit");
	assert!(high.poll(&lines, &credit));
	assert!(low.woken(), "the next in line asks for what is left");
	assert!(!low.poll(&lines, &credit));
	credit.lock().unwrap().grant(1);
	assert!(low.poll(&lines, &credit));
}

/// A rank that moves while waiting moves the open's place in line.
#[test]
fn a_moved_rank_moves_the_place() {
	let lines = Arc::new(Lines::default());
	let credit = Mutex::new(Credit::default());
	let mut first = Opener::new(2);
	let mut second = Opener::new(1);
	assert!(!first.poll(&lines, &credit));
	assert!(!second.poll(&lines, &credit));

	first.priority = 0;
	assert!(!first.poll(&lines, &credit));
	assert!(second.woken(), "the new head asks for credit");
	credit.lock().unwrap().grant(1);
	assert!(!first.poll(&lines, &credit));
	assert!(second.poll(&lines, &credit));
}

/// An open given up leaves the line, and the next one asks for credit in its place.
#[test]
fn dropping_the_head_wakes_the_next() {
	let lines = Arc::new(Lines::default());
	let credit = Mutex::new(Credit::default());
	let mut head = Opener::new(2);
	let mut next = Opener::new(1);
	assert!(!head.poll(&lines, &credit));
	assert!(!next.poll(&lines, &credit));
	assert!(!next.woken());

	drop(head);
	assert!(next.woken());
	credit.lock().unwrap().grant(1);
	assert!(next.poll(&lines, &credit));
	assert!(lines.line(Dir::Uni).state.line.waiting.is_empty());
}

/// Out of credit, each waiting open resets the lowest stream below it, one reset in flight
/// per waiting open, and opens once the peer returns the credit.
#[test]
fn a_waiting_open_resets_the_lowest_stream() {
	use super::super::{Error as _, memory, poll::RecvStream as _, poll::SendStream as _, poll::Session as _};

	let (a, b) = memory::pair({
		let mut config = memory::Config::default();
		config.max_concurrent_uni_streams = Some(2);
		config
	});
	let session = boxed::Session::new(a);
	let waiter = kio::Waiter::noop();
	let options = |priority| SendOptions { group: None, priority };
	let open = |open: &mut Open, priority| session.poll_open_group(open, &waiter, options(priority), 7);
	let ranks =
		|session: &boxed::Session| -> Vec<Rank> { session.open_streams().into_iter().map(|(rank, _)| rank).collect() };

	let mut streams: Vec<_> = [2, 1]
		.into_iter()
		.map(|priority| {
			let Poll::Ready(Ok(mut stream)) = open(&mut Open::default(), priority) else {
				panic!("credit is free");
			};
			assert!(stream.poll_write(&waiter, b"group").is_ready());
			stream
		})
		.collect();
	let mut lowest = streams.pop().unwrap();

	let mut below = Open::default();
	assert!(open(&mut below, 0).is_pending());
	assert_eq!(ranks(&session).len(), 2, "nothing ranks below the waiting open");
	drop(below);

	let mut high = Open::default();
	assert!(open(&mut high, 5).is_pending());
	assert_eq!(ranks(&session), [Rank::Ungrouped { stream: 2 }]);
	let Poll::Ready(Err(err)) = lowest.poll_write(&waiter, b"more") else {
		panic!("the reset stream fails its writer");
	};
	assert_eq!(err.stream_error(), Some(7));
	assert!(open(&mut high, 5).is_pending());
	assert_eq!(ranks(&session).len(), 1, "one reset in flight per waiting open");

	let mut next = Open::default();
	assert!(open(&mut next, 4).is_pending());
	assert!(ranks(&session).is_empty(), "the next waiting open resets another");

	// The peer is done with both reset streams, returning their credit.
	for _ in 0..2 {
		let Poll::Ready(Ok(mut recv)) = b.poll_accept_uni(&waiter) else {
			panic!("the peer accepts the stream");
		};
		while let Poll::Ready(Ok(Some(_))) = recv.poll_read_chunk(&waiter, 16) {}
	}
	drop((lowest, streams));
	assert!(matches!(open(&mut high, 5), Poll::Ready(Ok(_))));
	assert!(matches!(open(&mut next, 4), Poll::Ready(Ok(_))));
}

/// A stream lowered below an open already waiting for credit wakes the open, which resets the
/// stream and then takes the credit the reset returns.
#[kio::test]
async fn lowering_a_stream_makes_room_for_a_waiting_open() {
	use super::super::{Error as _, memory, poll::RecvStream as _, poll::SendStream as _, poll::Session as _};

	let (a, b) = memory::pair({
		let mut config = memory::Config::default();
		config.max_concurrent_uni_streams = Some(2);
		config
	});
	let session = boxed::Session::new(a);
	let noop = kio::Waiter::noop();
	let open = |open: &mut Open, waiter: &kio::Waiter, priority| {
		session.poll_open_group(open, waiter, SendOptions { group: None, priority }, 7)
	};
	let [mut low, mut kept] = [(); 2].map(|()| {
		let Poll::Ready(Ok(stream)) = open(&mut Open::default(), &noop, 255) else {
			panic!("credit is free");
		};
		stream
	});
	let wakes = Arc::new(Wakes::default());
	let writer = kio::Waiter::new(wakes.clone().into());
	while low.poll_write(&writer, &[0; 1024]).is_ready() {}
	assert!(kept.poll_write(&noop, b"group").is_ready());

	let mut urgent = Open::default();
	let mut opened = std::pin::pin!(kio::wait(|waiter| open(&mut urgent, waiter, 255)));
	assert!(
		kio::clock::timeout(Duration::from_secs(1), &mut opened).await.is_err(),
		"nothing ranks below the open"
	);
	assert!(!low.preempted());

	low.set_priority(254);
	assert!(kio::clock::timeout(Duration::from_secs(1), &mut opened).await.is_err());
	assert!(low.preempted());
	assert!(
		wakes.0.load(Ordering::SeqCst) > 0,
		"the parked writer learns of the reset"
	);
	let Poll::Ready(Err(err)) = low.poll_write(&noop, b"more") else {
		panic!("the reset stream fails its writer");
	};
	assert_eq!(err.stream_error(), Some(7));
	kept.set_priority(253);
	assert!(kio::clock::timeout(Duration::from_secs(1), &mut opened).await.is_err());
	assert!(!kept.preempted(), "one reset in flight per waiting open");

	let Poll::Ready(Ok(mut recv)) = b.poll_accept_uni(&noop) else {
		panic!("the peer accepts the stream");
	};
	while let Poll::Ready(Ok(Some(_))) = recv.poll_read_chunk(&noop, 1024) {}
	drop((low, recv));
	kio::clock::timeout(Duration::from_secs(1), opened)
		.await
		.expect("the reset returned the credit")
		.unwrap();
}

/// A reset's credit taken by a later, higher open leaves the open that reset still owed
/// one, so the next open to arrive can make room again.
#[test]
fn credit_taken_by_another_open_is_owed_again() {
	use super::super::{memory, poll::RecvStream as _, poll::Session as _};

	let (a, b) = memory::pair({
		let mut config = memory::Config::default();
		config.max_concurrent_uni_streams = Some(1);
		config
	});
	let session = boxed::Session::new(a);
	let waiter = kio::Waiter::noop();
	let open =
		|open: &mut Open, priority| session.poll_open_group(open, &waiter, SendOptions { group: None, priority }, 7);
	let drain = || {
		let Poll::Ready(Ok(mut recv)) = b.poll_accept_uni(&waiter) else {
			panic!("the peer accepts the stream");
		};
		while let Poll::Ready(Ok(Some(_))) = recv.poll_read_chunk(&waiter, 16) {}
	};

	let Poll::Ready(Ok(low)) = open(&mut Open::default(), 1) else {
		panic!("credit is free");
	};
	let mut first = Open::default();
	assert!(open(&mut first, 5).is_pending());
	assert!(session.open_streams().is_empty());
	drop(low);
	drain();

	let Poll::Ready(Ok(_taken)) = open(&mut Open::default(), 6) else {
		panic!("the higher open takes the returned credit");
	};
	let mut last = Open::default();
	assert!(open(&mut last, 7).is_pending());
	assert!(
		session.open_streams().is_empty(),
		"the open that reset is owed credit again"
	);
	drop(first);
}

/// Ranked as the transport sends: outside every group before any group, then by priority.
#[test]
fn ungrouped_streams_outrank_every_group() {
	let ungrouped = Rank::Ungrouped { stream: i64::MIN };
	let grouped = Rank::new(Some((i64::MAX, 0)), i64::MAX);
	assert!(ungrouped > grouped);
	assert!(Rank::new(Some((2, 9)), 0) > Rank::new(Some((1, 0)), i64::MAX));
	assert!(Rank::new(Some((1, 1)), 0) > Rank::new(Some((1, 2)), i64::MAX));
}

/// Groups of one priority take turns at credit, whatever their streams' priorities, so a
/// subscription whose groups are numbered higher, say from a clock, never starves another.
#[test]
fn tied_groups_take_turns() {
	use super::super::poll::Session as _;

	let session = boxed::Session::new(crate::lite::test_transport::SinkSession::default().with_groups());
	let lines = &session.opens;
	let credit = Mutex::new(Credit::default());
	// Live subscriptions in their own groups, numbering their groups far apart.
	let groups = [("early", 10), ("late", 1_000_000)]
		.map(|(name, key)| (name, key, session.send_group(0).expect("the sink opens groups")));
	let waiter = kio::Waiter::noop();
	let mut order = Vec::new();
	for round in 0..4 {
		// Each round's group replaces the one still waiting, as a zero delay budget gives
		// up a group once its successor exists.
		let mut opens: Vec<_> = groups
			.iter()
			.map(|(name, key, group)| {
				let options = SendOptions {
					group: Some(group),
					priority: key + round,
				};
				(*name, options, Open::default())
			})
			.collect();
		let poll = |open: &mut Open, options: &SendOptions<'_, boxed::Group>| {
			open.poll(lines, Dir::Uni, &waiter, options, |waiter| {
				let mut credit = credit.lock().unwrap();
				if credit.available == 0 {
					waiter.register(&mut credit.waiters);
					return Poll::Pending;
				}
				credit.available -= 1;
				Poll::Ready(Ok::<(), ()>(()))
			})
			.is_ready()
		};
		for (_, options, open) in &mut opens {
			assert!(!poll(open, options));
		}
		credit.lock().unwrap().grant(1);
		// Polled highest stream priority first, so only the line's order can pick `early`.
		for (name, options, open) in opens.iter_mut().rev() {
			if poll(open, options) {
				order.push(*name);
			}
		}
	}
	assert_eq!(order, ["early", "late", "early", "late"]);
}

/// Out of credit, a waiting open resets a stream only of a lower group priority or of its
/// own group, never a tied group's, so tied subscriptions take turns instead of resetting
/// each other's streams.
#[test]
fn tied_groups_never_reset_each_other() {
	use super::super::poll::Session as _;

	let credit = kio::Producer::new(true);
	let session =
		boxed::Session::new(crate::lite::test_transport::SinkSession::gated_open_uni(credit.consume()).with_groups());
	let waiter = kio::Waiter::noop();
	let [served, tied, high] = [0, 0, 1].map(|priority| session.send_group(priority).expect("the sink opens groups"));
	let grant = |open: bool| {
		let Ok(mut credit) = credit.write() else {
			panic!("the gate stays open");
		};
		*credit = open;
	};
	let open = |open: &mut Open, group: &boxed::Group, stream| {
		let options = SendOptions {
			group: Some(group),
			priority: stream,
		};
		session.poll_open_group(open, &waiter, options, 7)
	};
	let Poll::Ready(Ok(_older)) = open(&mut Open::default(), &served, 1) else {
		panic!("credit is free");
	};
	grant(false);

	let mut waiting = Open::default();
	assert!(open(&mut waiting, &tied, 1).is_pending());
	assert_eq!(session.open_streams().len(), 1, "a tied group waits its turn");

	let mut newer = Open::default();
	assert!(open(&mut newer, &served, 2).is_pending());
	assert!(
		session.open_streams().is_empty(),
		"a group's newer stream resets its older one"
	);
	drop((waiting, newer));

	grant(true);
	let Poll::Ready(Ok(_other)) = open(&mut Open::default(), &tied, 0) else {
		panic!("credit is free");
	};
	grant(false);
	let mut higher = Open::default();
	assert!(open(&mut higher, &high, 0).is_pending());
	assert!(
		session.open_streams().is_empty(),
		"a higher group priority resets a lower"
	);
	drop(higher);
}

/// A session on a transport with send groups, out of stream credit once `credit` turns false.
struct Grouped {
	session: boxed::Session,
	credit: kio::Producer<bool>,
}

impl Grouped {
	fn new() -> Self {
		let credit = kio::Producer::new(true);
		let sink = crate::lite::test_transport::SinkSession::gated_open_uni(credit.consume()).with_groups();
		Self {
			session: boxed::Session::new(sink),
			credit,
		}
	}

	fn group(&self, priority: i64) -> boxed::Group {
		super::super::poll::Session::send_group(&self.session, priority).expect("the sink opens groups")
	}

	/// Open a stream at each `(group, stream priority)`, then run out of credit.
	fn fill(&self, streams: &[(&boxed::Group, i64)]) -> Vec<boxed::SendStream> {
		let opened = streams
			.iter()
			.map(|(group, priority)| {
				let mut open = GroupOpener::new(group, *priority);
				let Poll::Ready(Ok(stream)) = open.poll(&self.session) else {
					panic!("credit is free");
				};
				stream
			})
			.collect();
		*self.credit.write().ok().expect("the gate stays open") = false;
		opened
	}
}

/// One open in a send group, polled again only once woken, as a task would be.
struct GroupOpener {
	open: Open,
	group: boxed::Group,
	priority: i64,
	wakes: Arc<Wakes>,
	waiter: kio::Waiter,
}

impl GroupOpener {
	fn new(group: &boxed::Group, priority: i64) -> Self {
		let wakes = Arc::new(Wakes::default());
		Self {
			open: Open::default(),
			group: group.clone(),
			priority,
			waiter: kio::Waiter::new(wakes.clone().into()),
			wakes,
		}
	}

	/// An open left waiting for credit.
	fn waiting(session: &boxed::Session, group: &boxed::Group, priority: i64) -> Self {
		let mut open = Self::new(group, priority);
		assert!(open.poll(session).is_pending());
		open
	}

	fn poll(&mut self, session: &boxed::Session) -> Poll<Result<boxed::SendStream, boxed::Error>> {
		let options = SendOptions {
			group: Some(&self.group),
			priority: self.priority,
		};
		session.poll_open_group(&mut self.open, &self.waiter, options, 7)
	}

	/// Run the task if it was woken, returning how often it was.
	fn run(&mut self, session: &boxed::Session) -> usize {
		let wakes = self.wakes.0.swap(0, Ordering::SeqCst);
		if wakes > 0 {
			assert!(self.poll(session).is_pending());
		}
		wakes
	}
}

fn preempted(streams: &[boxed::SendStream]) -> Vec<bool> {
	streams.iter().map(|stream| stream.preempted()).collect()
}

/// Lowering a send group has an open already waiting above it reset one of its streams.
/// Raising it wakes nothing, and lowering it only to a tie resets nothing.
#[test]
fn lowering_a_group_makes_room_for_a_waiting_open() {
	use super::super::poll::SendGroup as _;

	let grouped = Grouped::new();
	let session = &grouped.session;
	let [mut served, urgent] = [5, 5].map(|priority| grouped.group(priority));
	let streams = grouped.fill(&[(&served, 1), (&served, 2), (&served, 3)]);
	let mut waiting = GroupOpener::waiting(session, &urgent, 0);

	served.set_priority(9);
	assert_eq!(waiting.run(session), 0, "raising a group makes no room");
	served.set_priority(5);
	waiting.run(session);
	assert_eq!(preempted(&streams), [false; 3], "a tied group waits its turn");

	// Any clone moves the group.
	served.clone().set_priority(1);
	assert_eq!(waiting.run(session), 1);
	assert_eq!(preempted(&streams), [true, false, false], "one reset per waiting open");
	served.set_priority(0);
	waiting.run(session);
	assert_eq!(preempted(&streams), [true, false, false], "the open is owed credit");

	let _next = GroupOpener::waiting(session, &urgent, 0);
	assert_eq!(preempted(&streams), [true, true, false], "another open resets another");
}

/// An open waiting in the group that falls falls with it, so it never resets a stream of its
/// own group that outranks it.
#[test]
fn lowering_a_group_spares_the_streams_above_its_own_waiting_open() {
	use super::super::poll::SendGroup as _;

	let grouped = Grouped::new();
	let mut group = grouped.group(5);
	let streams = grouped.fill(&[(&group, 2)]);
	let mut waiting = GroupOpener::waiting(&grouped.session, &group, 1);
	group.set_priority(1);
	assert_eq!(waiting.run(&grouped.session), 1);
	assert_eq!(preempted(&streams), [false]);
}

/// Streams moved to a lower send group one at a time wake a waiting open once, which resets the
/// lowest of them wherever it came in the move.
#[test]
fn moving_streams_to_a_lower_group_makes_room_for_a_waiting_open() {
	use super::super::poll::SendStream as _;

	let grouped = Grouped::new();
	let session = &grouped.session;
	let [served, urgent, lower] = [5, 5, 1].map(|priority| grouped.group(priority));
	let mut streams = grouped.fill(&[(&served, 3), (&served, 2), (&served, 1)]);
	let mut waiting = GroupOpener::waiting(session, &urgent, 0);

	streams[0].set_group(&served);
	assert_eq!(waiting.run(session), 0, "the stream has not moved");
	for stream in &mut streams {
		stream.set_group(&lower);
	}
	assert_eq!(waiting.run(session), 1, "one pass for the whole move");
	assert_eq!(preempted(&streams), [false, false, true]);
}

/// Moving a stream to a tied send group has a newer open already waiting in that group reset
/// it, though its group priority never fell.
#[test]
fn moving_a_stream_beside_a_newer_waiting_open_makes_room() {
	use super::super::poll::SendStream as _;

	let grouped = Grouped::new();
	let session = &grouped.session;
	let [served, tied] = [5, 5].map(|priority| grouped.group(priority));
	let mut streams = grouped.fill(&[(&served, 1), (&served, 3)]);
	let mut waiting = GroupOpener::waiting(session, &tied, 2);

	streams[1].set_group(&tied);
	waiting.run(session);
	assert_eq!(preempted(&streams), [false, false], "a newer stream outranks the open");
	streams[0].set_group(&tied);
	waiting.run(session);
	assert_eq!(preempted(&streams), [true, false]);
}

/// A group outliving its session neither keeps the session's opens alive nor needs them.
#[test]
fn lowering_a_group_after_its_session_is_gone_does_nothing() {
	use super::super::poll::SendGroup as _;

	let grouped = Grouped::new();
	let mut group = grouped.group(5);
	let Grouped { session, .. } = grouped;
	let lines = Arc::downgrade(&session.opens);
	drop(session);
	assert!(lines.upgrade().is_none());
	group.set_priority(1);
	assert_eq!(group.rank().0, 1);
}

/// A wake may poll inline. By then the new stream must be visible to preemption
/// and the direction lock available to the next open, even on a failed open or drop.
#[test]
fn handoff_publishes_before_waking_outside_the_lock() {
	#[derive(Default)]
	struct Observer {
		lines: Arc<Lines>,
		seen: Mutex<Vec<(u64, usize)>>,
	}

	impl std::task::Wake for Observer {
		fn wake(self: Arc<Self>) {
			let listed = self.lines.open_streams().len();
			let line = self.lines.uni.try_lock().expect("inline poll must not deadlock");
			self.seen.lock().unwrap().push((line.state.admitted, listed));
		}
	}

	let session = boxed::Session::new(crate::lite::test_transport::SinkSession::default());
	let lines = &session.opens;
	let seen = Arc::new(Observer {
		lines: lines.clone(),
		..Default::default()
	});
	let waiter = kio::Waiter::new(seen.clone().into());
	let options = |priority| SendOptions { group: None, priority };
	let mut next = Open::default();
	let mut first = Open::default();
	let noop = kio::Waiter::noop();
	let mut queue = |first: &mut Open| {
		assert!(
			first
				.poll(lines, Dir::Uni, &noop, &options(2), |_| Poll::<Result<(), ()>>::Pending)
				.is_pending()
		);
		assert!(
			next.poll::<(), ()>(lines, Dir::Uni, &waiter, &options(1), |_| panic!("only the head polls"))
				.is_pending()
		);
	};
	queue(&mut first);
	assert!(matches!(
		first.poll(lines, Dir::Uni, &noop, &options(2), |_| Poll::Ready(Err::<(), _>(()))),
		Poll::Ready(Err(()))
	));
	queue(&mut first);
	drop(first);
	let mut first = Open::default();
	queue(&mut first);
	let Poll::Ready(Ok(_stream)) = session.poll_open_group(&mut first, &noop, options(2), 7) else {
		panic!("transport grants credit");
	};
	assert_eq!(*seen.seen.lock().unwrap(), [(0, 0), (0, 0), (1, 1)]);
}

/// A stale listing lost the race with finish. Retry the same open against the next
/// victim, and charge it only once the stream confirms the reset.
#[test]
fn failed_reset_does_not_spend_the_opens_claim() {
	let mut line = Line::default();
	line.join(Rank::Ungrouped { stream: 3 });
	let mut open = BTreeMap::from([1, 2].map(|stream| ((Rank::Ungrouped { stream }, 0), ())));
	let mut room = line.room();
	let (stale, _) = room.next(&open).unwrap();
	open.remove(&stale);
	let (second, _) = room.next(&open).unwrap();
	assert_eq!(second.0, Rank::Ungrouped { stream: 2 });
	room.confirmed();
	assert_eq!(line.resets, 1);
}

/// An executor can drop a task after catching a transport panic. Even a newly joined
/// head must still give up its place and let the displaced open ask for credit.
#[test]
fn unwinding_a_transport_poll_releases_the_head() {
	let lines = Arc::new(Lines::default());
	let credit = Mutex::new(Credit::default());
	let mut next = Opener::new(1);
	assert!(!next.poll(&lines, &credit));
	let mut head = Open::default();
	let options = SendOptions {
		group: None,
		priority: 2,
	};
	let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		head.poll::<(), ()>(&lines, Dir::Uni, &kio::Waiter::noop(), &options, |_| {
			panic!("transport")
		})
	}));
	assert!(result.is_err());
	drop(head);
	assert!(next.woken());
	credit.lock().unwrap().grant(1);
	assert!(next.poll(&lines, &credit));
}

/// An open behind the head gives up on the same deadline whether or not something polls it
/// while another open is admitted, since nothing wakes it for that admission.
#[kio::test]
async fn a_stall_ignores_polls_nothing_woke() {
	let lines = Arc::new(Lines::default());
	let credit = Mutex::new(Credit::default());
	let clock = crate::clock::sim();
	let mut head = Opener::new(3);
	let mut polled = Opener::new(1);
	let mut unpolled = Opener::new(1);
	let mut stalls = [Stall::default(), Stall::default()];
	for open in [&mut head, &mut polled, &mut unpolled] {
		assert!(!open.poll(&lines, &credit));
	}
	for (stall, open) in stalls.iter_mut().zip([&polled, &unpolled]) {
		assert!(stall.poll(&open.open, &clock, &open.waiter).is_pending());
	}

	kio::clock::sim::advance(STALL / 2).await;
	credit.lock().unwrap().grant(1);
	assert!(head.poll(&lines, &credit));
	assert!(!unpolled.woken(), "the admission wakes only the new head");
	assert!(stalls[0].poll(&polled.open, &clock, &polled.waiter).is_pending());

	// Each stall's first deadline sees the admission and re-arms; its second gives up.
	let mut gave_up = Vec::new();
	for _ in 0..4 {
		kio::clock::sim::advance(STALL / 2).await;
		for (stall, open) in stalls.iter_mut().zip([&polled, &unpolled]) {
			gave_up.push(stall.poll(&open.open, &clock, &open.waiter).is_ready());
		}
	}
	assert_eq!(
		gave_up,
		[false, false, false, false, true, true, true, true],
		"both give up two STALLs after arming"
	);
}
