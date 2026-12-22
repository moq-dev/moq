use std::sync::atomic::{AtomicUsize, Ordering};

use super::walk::Walk;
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
	assert!(lines.line(Dir::Uni).state.line.is_empty());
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

/// An open keeps its place while its group moves away and back, and may then reset a stream of
/// the group that fell below it meanwhile, whichever open's poll looks for one.
#[test]
fn a_group_moved_back_rejoins_its_waiting_open() {
	use super::super::poll::{SendGroup as _, SendStream as _, Session as _};

	let credit = kio::Producer::new(true);
	let session =
		boxed::Session::new(crate::lite::test_transport::SinkSession::gated_open_uni(credit.consume()).with_groups());
	let waiter = kio::Waiter::noop();
	let [ahead, mut served] = [0, 0].map(|priority| session.send_group(priority).expect("the sink opens groups"));
	let open = |open: &mut Open, group: &boxed::Group, priority| {
		let options = SendOptions {
			group: Some(group),
			priority,
		};
		session.poll_open_group(open, &waiter, options, 7)
	};
	let Poll::Ready(Ok(mut stream)) = open(&mut Open::default(), &served, 5) else {
		panic!("credit is free");
	};
	*credit.write().ok().expect("the gate stays open") = false;

	let [mut first, mut second] = [Open::default(), Open::default()];
	assert!(open(&mut first, &ahead, 0).is_pending());
	assert!(open(&mut second, &served, 3).is_pending());
	served.set_priority(1);
	stream.set_priority(2);
	served.set_priority(0);
	assert!(!stream.preempted());

	assert!(open(&mut first, &ahead, 0).is_pending());
	assert!(stream.preempted(), "the second open outranks its group's stream");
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
	let open = line.join(Rank::Ungrouped { stream: 3 });
	let [stale, second] = [1, 2].map(|stream| (Rank::Ungrouped { stream }, 0));
	line.list(stale);
	line.list(second);
	assert_eq!(line.victim(None), Some((open, stale)));
	line.unlist(stale);
	assert_eq!(line.victim(None), Some((open, second)));
	assert!(line.owed.is_empty());
	line.reset(second);
	assert_eq!(line.owed.len(), 1);
	assert_eq!(line.victim(Some(open)), None);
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

/// Over random sessions, the line opens, orders and resets exactly the streams that walking
/// every waiting open and every open stream picks.
#[test]
fn resets_match_a_walk_over_every_stream() {
	use super::super::poll::{SendGroup as _, SendStream as _, Session as _};
	use rand::{RngExt, SeedableRng};

	/// An open waiting in line.
	struct Waiting {
		open: Open,
		key: Key,
		group: Option<usize>,
		priority: i64,
	}

	/// A stream a session opened, and what it ranks by.
	struct Opened {
		stream: boxed::SendStream,
		group: Option<usize>,
		priority: i64,
		/// Reset or finished, though the session may still list it.
		ended: bool,
	}

	/// How often each case the line tells apart came up, so none passes for want of trying.
	#[derive(Debug, Default)]
	struct Seen {
		opened: usize,
		reset: usize,
		/// Resets by an open while one ahead of it had nothing to reset.
		behind: usize,
		/// Passes that met a stream already ended.
		ended: usize,
	}

	let waiter = kio::Waiter::noop();
	let mut seen = Seen::default();
	for seed in 0..if cfg!(miri) { 2 } else { 1000 } {
		let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
		let credit = kio::Producer::new(false);
		let session = boxed::Session::new(
			crate::lite::test_transport::SinkSession::gated_open_uni(credit.consume()).with_groups(),
		);
		let grant = |open: bool| *credit.write().ok().expect("the gate stays open") = open;
		let mut groups: Vec<_> = (0..3)
			.map(|i| session.send_group(i / 2).expect("the sink opens groups"))
			.collect();
		let mut walk = Walk::default();
		let mut arrivals = 0;
		let mut waiting: Vec<Waiting> = Vec::new();
		let mut streams: Vec<Opened> = Vec::new();

		for step in 0..120 {
			let context = format!("seed {seed} step {step}");
			let group = rng.random_range(0..4usize).checked_sub(1);
			let priority = rng.random_range(0..6);
			let live: Vec<_> = (0..streams.len()).filter(|&i| !streams[i].ended).collect();
			let pick = |rng: &mut rand::rngs::StdRng, len: usize| (len > 0).then(|| rng.random_range(0..len));
			let stream = pick(&mut rng, live.len()).map(|i| live[i]);
			let place = pick(&mut rng, waiting.len());
			let polled = match rng.random_range(0..12) {
				// A new open.
				0..=2 => Some((Open::default(), None, group, priority)),
				// A waiting one polls again, at a new priority or its own.
				3..=5 => place.map(|i| {
					let Waiting {
						open,
						key,
						group,
						priority: own,
					} = waiting.swap_remove(i);
					let priority = if rng.random() { priority } else { own };
					(open, Some(key), group, priority)
				}),
				// Or gives up.
				6 => {
					if let Some(i) = place {
						walk.leave(Some(waiting.swap_remove(i).key), false);
					}
					None
				}
				7 => {
					if let Some(i) = stream {
						streams[i].ended = true;
						match rng.random_range(0..3) {
							0 => streams[i].stream.finish().unwrap(),
							1 => streams[i].stream.reset(1),
							// It ends, and the pass runs before it leaves the list.
							_ => {
								let listed = session.opens.line(Dir::Uni).streams[&(i as u64)].stream.upgrade();
								assert!(listed.unwrap().preempt());
							}
						}
					}
					None
				}
				8 => {
					if let Some(i) = stream {
						streams[i].stream.set_priority(priority);
						streams[i].priority = priority;
					}
					None
				}
				9 => {
					if let (Some(i), Some(group)) = (stream, group) {
						streams[i].stream.set_group(&groups[group]);
						streams[i].group = Some(group);
					}
					None
				}
				10 => {
					if let Some(group) = group {
						groups[group].set_priority(rng.random_range(0..3));
					}
					None
				}
				// A two-way open takes its group's turn too.
				_ => {
					let options = SendOptions {
						group: group.map(|group| &groups[group]),
						priority,
					};
					let opened = Open::default().poll(&session.opens, Dir::Bi, &waiter, &options, |_| {
						Poll::Ready(Ok::<_, ()>(()))
					});
					assert!(opened.is_ready());
					None
				}
			};

			if let Some((mut open, place, group, priority)) = polled {
				let credited = rng.random_range(0..3) == 0;
				grant(credited);
				let options = SendOptions {
					group: group.map(|group| &groups[group]),
					priority,
				};
				let rank = Rank::of(&options);
				let key = Key {
					rank: Reverse(rank),
					arrival: place.map_or(arrivals, |key| key.arrival),
				};
				// With nobody waiting, an open asks for credit before it takes a place.
				let alone = place.is_none() && walk.waiting.is_empty();
				if let Some(place) = place {
					walk.waiting.remove(&place);
				}
				if !alone {
					walk.waiting.insert(key);
				}
				let first = walk.waiting.first().is_none_or(|head| *head == key);
				let listed = session.opens.line(Dir::Uni).streams.len();
				let polled = session.poll_open_group(&mut open, &waiter, options, 7);
				grant(false);
				assert_eq!(polled.is_ready(), first && credited, "{context}");
				if place.is_none() && !(alone && credited) {
					arrivals += 1;
				}
				match polled {
					Poll::Ready(stream) => {
						walk.leave((!alone).then_some(key), true);
						seen.opened += 1;
						streams.push(Opened {
							stream: stream.unwrap(),
							group,
							priority,
							ended: false,
						});
					}
					Poll::Pending => {
						walk.waiting.insert(key);
						waiting.push(Waiting {
							open,
							key,
							group,
							priority,
						});
						let front = walk.waiting.iter().nth(walk.resets).copied();
						let resets = walk.make_room(&ranked(&streams, &groups).into_iter().collect(), |key| {
							streams[key as usize].ended
						});
						seen.reset += resets.len();
						seen.behind += usize::from(resets.first().is_some_and(|(key, _)| Some(*key) != front));
						let left = listed - session.opens.line(Dir::Uni).streams.len();
						seen.ended += usize::from(left > resets.len());
						for (_, (_, key)) in resets {
							assert!(streams[key as usize].stream.preempted(), "{context}: {key} is reset");
							streams[key as usize].ended = true;
						}
					}
				}
			}

			let driver = session.opens.line(Dir::Uni);
			let line = &driver.state.line;
			let expected: Vec<_> = walk.waiting.iter().copied().collect();
			let places: Vec<_> = line.owed.iter().chain(&line.waiting).copied().collect();
			assert_eq!(places, expected, "{context}");
			assert_eq!(line.owed.len(), walk.resets, "{context}");
			let listed: Vec<_> = line
				.streams()
				.filter(|(_, key)| !streams[*key as usize].ended)
				.collect();
			assert_eq!(
				listed,
				ranked(&streams, &groups)
					.into_iter()
					.filter(|(_, key)| !streams[*key as usize].ended)
					.collect::<Vec<_>>(),
				"{context}"
			);
			drop(driver);
			for (key, opened) in streams.iter().enumerate() {
				assert!(
					opened.ended || !opened.stream.preempted(),
					"{context}: {key} is not reset"
				);
			}
		}
	}
	if !cfg!(miri) {
		assert!(
			seen.opened > 100 && seen.reset > 100 && seen.behind > 100 && seen.ended > 100,
			"{seen:?}"
		);
	}

	/// Every stream opened, the lowest ranked first, each keyed by when it opened.
	fn ranked(streams: &[Opened], groups: &[boxed::Group]) -> Vec<Stream> {
		let rank = |opened: &Opened| Rank::new(opened.group.map(|group| groups[group].rank()), opened.priority);
		let mut ranked: Vec<_> = (0..).zip(streams).map(|(key, opened)| (rank(opened), key)).collect();
		ranked.sort();
		ranked
	}
}
