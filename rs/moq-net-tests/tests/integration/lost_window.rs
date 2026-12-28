//! A window reader whose newest group keeps losing its stream reads it again and carries on from the
//! frame it lost, rather than waiting for a publisher that may not open another group.

use crate::lossy::{ALWAYS, Relayed};
use moq_json::window::{self, Event, consumer::Config};
use moq_net::frame::Frame;
use moq_net::track::{Range, Start, Subscription};
use moq_net::{Timescale, Timestamp, track};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc, task::Poll, time::Duration};

/// A window event and the second its frame was written.
type Seen = (Event<Value>, u64);

fn at(second: u64) -> Timestamp {
	Timestamp::new(second, Timescale::SECOND).unwrap()
}

/// The first record outweighs every op written here, so a join never asks for a new group.
fn record(n: u64) -> Value {
	match n {
		1 => json!({ "n": n, "pad": "x".repeat(8_000) }),
		_ => json!({ "n": n }),
	}
}

/// What an edit yields: a record pushed, then once four are held, the oldest popped.
fn edit(n: u64) -> Vec<Seen> {
	let index = n - 1;
	let push = match n {
		1 => Event::Checkpoint {
			index,
			records: vec![record(n)],
		},
		_ => Event::Push {
			index,
			value: record(n),
		},
	};
	let pop = (n > 3).then(|| (Event::Pop(n - 4..n - 3), n));
	[(push, n)].into_iter().chain(pop).collect()
}

fn edits(n: u64) -> Vec<Seen> {
	(1..=n).flat_map(edit).collect()
}

/// A publisher whose window a reader follows through a relay.
struct Chain {
	producer: window::Producer<Value>,
	relayed: Relayed,
	reader: Rc<RefCell<window::Consumer<Value>>>,
	seen: Rc<RefCell<Vec<Seen>>>,
	/// How the read ended.
	ended: Rc<RefCell<Option<bool>>>,
	_reading: kio::clock::sim::JoinHandle<()>,
}

impl Chain {
	async fn new(info: track::Info, subscription: Subscription, direct: bool) -> Self {
		let relayed = Relayed::new(info, direct).await;
		let mut config = Config::default();
		config.subscription = subscription;
		let reader = window::Consumer::<Value>::new(relayed.remote.clone(), config);
		let reader = Rc::new(RefCell::new(reader));
		let seen = Rc::new(RefCell::new(Vec::new()));
		let ended = Rc::new(RefCell::new(None));
		let (polled, log, end) = (reader.clone(), seen.clone(), ended.clone());
		let reading = kio::clock::sim::spawn(async move {
			loop {
				match kio::wait(|waiter| polled.borrow_mut().poll_next(waiter)).await {
					Ok(Some(event)) => log.borrow_mut().push((event.value, event.at.value())),
					end_ => {
						*end.borrow_mut() = Some(end_.is_ok());
						return;
					}
				}
			}
		});
		relayed.subscribed().await;
		Self {
			producer: window::Producer::new(relayed.track.clone(), Default::default()),
			relayed,
			reader,
			seen,
			ended,
			_reading: reading,
		}
	}

	/// Write edit `n` at `n` seconds, then let a second pass.
	async fn edit(&mut self, n: u64) {
		self.producer.push(&record(n), at(n)).unwrap();
		if n > 3 {
			self.producer.pop(1, at(n)).unwrap();
		}
		assert!(self.producer.poll_refresh(&kio::Waiter::noop()).is_pending());
		kio::clock::sleep(Duration::from_secs(1)).await;
	}

	/// Lose the stream of every group `hop` has open.
	fn lose(&self, hop: usize) {
		self.relayed.links[hop].server_transport.lose_groups();
	}

	/// How many times the reader was served the group starting at `start`, once told to cut it.
	fn served(&self, start: u64) -> usize {
		ALWAYS - self.relayed.links[1].server_transport.cuts_left(start)
	}

	fn cut(&self, start: u64, times: usize) {
		self.relayed.links[1].server_transport.cut_group(start, times);
	}

	fn seen(&self) -> Vec<Seen> {
		self.seen.borrow().clone()
	}

	/// The reader has every edit through `n`, once and in order.
	#[track_caller]
	fn check(&self, n: u64, case: &str) {
		let brief = |seen: &[Seen]| {
			let brief = seen.iter().map(|(event, at)| match event {
				Event::Checkpoint { index, records } => format!("{index}..+{}@{at}", records.len()),
				Event::Push { index, .. } => format!("{index}@{at}"),
				event => format!("{event:?}@{at}"),
			});
			brief.collect::<Vec<_>>().join(" ")
		};
		let (seen, expected) = (self.seen(), edits(n));
		assert!(
			seen == expected,
			"{case}, edit {n}: {}, not {}",
			brief(&seen),
			brief(&expected)
		);
	}

	fn largest(&self) -> u64 {
		self.relayed.track.largest().unwrap().group
	}
}

fn oldest() -> Subscription {
	Start::Oldest.into()
}

/// A live join five seconds behind the edge.
fn delayed() -> Subscription {
	Subscription::from(Start::Live {
		min: None,
		max: Some(Duration::from_secs(5)),
	})
}

/// Each edit from the third loses the stream carrying it, on either side of the relay or on a
/// direct session. The reader has every push and pop within the second, once, and the publisher
/// opens no group for it.
#[kio::test]
async fn a_newest_group_lost_over_and_over_is_read_again() {
	for (hop, direct) in [(0, false), (1, false), (1, true)] {
		for compression in [track::Compression::None, track::Compression::Deflate] {
			let case = format!("hop {hop}, direct {direct}, {compression:?}");
			let info = track::Info::default().with_compression(compression);
			let mut chain = Chain::new(info, Default::default(), direct).await;
			for n in 1..=8 {
				if n > 2 {
					chain.lose(hop);
				}
				chain.edit(n).await;
				chain.check(n, &case);
			}
			let resets = chain.relayed.links[hop].server_transport.resets().len();
			assert!(resets >= 6, "{case}: {resets} resets");
			assert_eq!(chain.largest(), 1, "{case}: one group");
		}
	}
}

/// A group lost before its first frame leaves nothing to read, and is read again all the same.
#[kio::test]
async fn a_group_lost_before_its_first_frame_is_read_again() {
	for direct in [false, true] {
		let mut chain = Chain::new(Default::default(), Default::default(), direct).await;
		chain.cut(1, 5);
		chain.edit(1).await;
		chain.check(1, &format!("direct {direct}"));
		assert_eq!(chain.relayed.links[1].server_transport.cuts_left(1), 0);
		chain.edit(2).await;
		chain.check(2, &format!("direct {direct}"));
		assert_eq!(chain.largest(), 1, "direct {direct}: one group");
	}
}

/// A group reset every time it is served costs a bounded number of deliveries, then the reader
/// waits for the next group, whose checkpoint restates what it missed.
#[kio::test]
async fn a_newest_group_always_lost_is_given_up() {
	for direct in [false, true] {
		let mut chain = Chain::new(Default::default(), Default::default(), direct).await;
		chain.cut(1, ALWAYS);
		chain.edit(1).await;
		let given_up = chain.served(1);
		assert!((9..=27).contains(&given_up), "direct {direct}: {given_up} deliveries");
		for n in 2..=60 {
			chain.edit(n).await;
		}
		assert_eq!(
			chain.served(1),
			given_up,
			"direct {direct}: asked again after giving up"
		);
		assert!(chain.seen().is_empty());

		chain.producer.cut().unwrap();
		chain.producer.push(&record(61), at(61)).unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		// The first header read, so it says nothing of the records popped before it.
		let checkpoint = Event::Checkpoint {
			index: 57,
			records: (58..=61).map(record).collect(),
		};
		assert_eq!(chain.seen(), [(checkpoint, 61)], "direct {direct}");
	}
}

/// A group lost far more often than one allowance of joins keeps being read again as it grows.
#[kio::test]
async fn a_long_lived_group_is_still_read_again() {
	for direct in [false, true] {
		let mut chain = Chain::new(Default::default(), Default::default(), direct).await;
		for n in 1..=150 {
			if n % 3 != 0 {
				chain.lose(1);
			}
			chain.edit(n).await;
		}
		chain.check(150, &format!("direct {direct}"));
		let resets = chain.relayed.links[1].server_transport.resets().len();
		assert!(resets > 90, "direct {direct}: {resets} resets");
		assert_eq!(chain.largest(), 1, "direct {direct}");
	}
}

/// A reader that joined behind the live edge reads its newest group again without going back over
/// the groups before it.
#[kio::test]
async fn a_reader_with_history_never_goes_back() {
	let zero = Subscription::from(Start::Time(0));
	for (name, subscription) in [("delayed", delayed()), ("oldest", oldest()), ("zero", zero)] {
		let info = track::Info::default().with_max_age(None);
		let mut chain = Chain::new(info, subscription, false).await;
		for n in 1..=12 {
			if n <= 4 {
				chain.producer.cut().unwrap();
			} else {
				chain.lose(1);
			}
			chain.edit(n).await;
			chain.check(n, name);
			if n == 4 && name != "delayed" {
				// Counts what is served from here on.
				(1..=3).for_each(|start| chain.cut(start, ALWAYS));
			}
		}
		if name != "delayed" {
			for start in 1..=3 {
				assert_eq!(chain.served(start), 0, "{name}: group {start} served again");
			}
		}
		assert_eq!(chain.largest(), 4, "{name}");
	}
}

/// A range's end includes its group, so losing that group reads it again rather than dropping the
/// range, and the read then ends.
#[kio::test]
async fn a_bounded_range_still_reads_its_last_group() {
	let info = track::Info::default().with_max_age(None);
	let subscription = Range::from(Start::Oldest).with_end(3).into();
	let mut chain = Chain::new(info, subscription, false).await;
	for n in 1..=3 {
		chain.producer.cut().unwrap();
		chain.edit(n).await;
	}
	for n in 4..=6 {
		chain.lose(1);
		chain.edit(n).await;
		chain.check(n, "");
	}
	assert_eq!(*chain.ended.borrow(), None);
	chain.producer.cut().unwrap();
	chain.edit(7).await;
	chain.check(6, "group 7 is past the end");
	assert_eq!(*chain.ended.borrow(), Some(true));
}

/// What an update asks holds for the subscription open now and each one after a loss, and the
/// track's info comes from that same subscription.
#[kio::test]
async fn an_update_outlives_a_loss() {
	let mut chain = Chain::new(Default::default(), Default::default(), true).await;
	let priority = |chain: &Chain| chain.relayed.track.subscription().unwrap().ranges[0].priority;
	let info = kio::wait(|waiter| chain.reader.borrow_mut().poll_info(waiter))
		.await
		.unwrap();
	assert_eq!(info.timescale, Some(Timescale::SECOND));
	chain.edit(1).await;
	assert_eq!(priority(&chain), 0);
	let urgent = Range::default().with_priority(9);
	chain.reader.borrow_mut().update(urgent.into()).unwrap();
	for n in 2..=5 {
		chain.lose(1);
		chain.edit(n).await;
		chain.check(n, "");
		assert_eq!(priority(&chain), 9, "edit {n}");
	}
}

/// Changing the priority of a history reader that joined again asks for no history it read.
#[kio::test]
async fn an_update_after_a_loss_asks_for_no_history_again() {
	let info = track::Info::default().with_max_age(None);
	let mut chain = Chain::new(info, oldest(), false).await;
	for n in 1..=3 {
		chain.producer.cut().unwrap();
		chain.edit(n).await;
	}
	chain.lose(1);
	chain.edit(4).await;
	(1..=2).for_each(|start| chain.cut(start, ALWAYS));
	let urgent = Range::from(Start::Oldest).with_priority(9);
	chain.reader.borrow_mut().update(urgent.into()).unwrap();
	chain.edit(5).await;
	chain.check(5, "");
	assert_eq!((chain.served(1), chain.served(2)), (0, 0));
}

/// A frame that fails to decode would fail again, so its group is passed over and never asked for
/// again, whatever else is lost.
#[kio::test]
async fn a_refused_frame_is_never_read_again() {
	let mut chain = Chain::new(Default::default(), Default::default(), false).await;
	chain.edit(1).await;
	// The window's own group holds the corrupt frame, which its producer never wrote.
	let mut group = chain
		.relayed
		.track
		.append_group(Frame::new(at(2), br#"{"offset":0,"records":[]"#.as_slice()));
	kio::clock::sleep(Duration::from_secs(1)).await;
	chain.cut(2, ALWAYS);
	chain.lose(1);
	let group = group.as_mut().unwrap();
	group
		.write_frame(Frame::new(at(3), br#"{"pop":1}"#.as_slice()))
		.unwrap();
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert_eq!(chain.served(2), 0);
	chain.check(1, "");
	let next = json!({ "offset": 0, "records": [record(1), record(2)] });
	let next = Frame::new(at(4), serde_json::to_vec(&next).unwrap());
	let _next = chain.relayed.track.append_group(next).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	let push = Event::Push {
		index: 1,
		value: record(2),
	};
	assert_eq!(chain.seen()[1..], [(push, 4)]);
}

/// Groups in process: the first is the window's header, the rest its ops.
fn local() -> (moq_net::broadcast::Producer, track::Producer) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast.create_track("state", track::Info::default()).unwrap();
	(broadcast, track)
}

fn header(offset: u64, records: &[u64]) -> Vec<u8> {
	serde_json::to_vec(&json!({ "offset": offset, "records": records })).unwrap()
}

/// A track that ended has no group left to join it for, however its last one was lost.
#[test]
fn an_ended_track_is_not_joined_again() {
	let waiter = kio::Waiter::noop();
	for finish in [true, false] {
		let (_broadcast, track) = local();
		let mut reader = window::Consumer::<u64>::new(track.consume(), Default::default());
		let group = track
			.append_group(Frame::new(Timestamp::unscaled(0), header(0, &[1])))
			.unwrap();
		assert!(matches!(reader.poll_next(&waiter), Poll::Ready(Ok(Some(_)))));
		group.abort();
		if finish {
			let _finished = track.finish().unwrap();
			assert!(matches!(reader.poll_next(&waiter), Poll::Ready(Ok(None))));
		} else {
			drop(track);
			assert!(matches!(reader.poll_next(&waiter), Poll::Ready(Err(_))));
		}
	}
}

/// The broadcast ends while its track reads on, so nothing can join it: the reader keeps the
/// subscription it has.
#[test]
fn an_ended_broadcast_leaves_the_track_reading() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	// Made on request, so the reader's handle predates the track and looks its name up each time.
	let mut requests = broadcast.requests();
	let handle = broadcast.consume().track("state").unwrap();
	let mut reader = window::Consumer::<u64>::new(handle, Default::default());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(request)) = requests.poll_requested_track(&waiter) else {
		panic!("the reader asked for the track")
	};
	let track = request.accept(track::Info::default());
	let group = track
		.append_group(Frame::new(Timestamp::unscaled(0), header(0, &[1])))
		.unwrap();
	assert!(matches!(reader.poll_next(&waiter), Poll::Ready(Ok(Some(_)))));
	broadcast.close();
	group.abort();
	assert!(reader.poll_next(&waiter).is_pending());
	let _next = track
		.append_group(Frame::new(Timestamp::unscaled(1), header(0, &[1, 2])))
		.unwrap();
	let Poll::Ready(Ok(Some(event))) = reader.poll_next(&waiter) else {
		panic!("the open track reads on")
	};
	assert_eq!(event.value, Event::Push { index: 1, value: 2 });
}
