//! A verdict or a Group Stream names each group once per subscription, so naming it again
//! changes nothing and costs nothing, while the first one always counts.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const BUDGET: Duration = Duration::from_millis(500);
const REPEATS: usize = 64;

#[derive(Default)]
struct Wakes(AtomicUsize);

impl std::task::Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::Relaxed);
	}
}

impl Wakes {
	fn take(&self) -> usize {
		self.0.swap(0, Ordering::Relaxed)
	}
}

#[derive(Clone, Copy, Debug)]
enum Kind {
	Skip,
	Drop,
	Old,
}

fn verdict(kind: Kind, groups: std::ops::Range<u64>) -> lite::SubscribeResponse {
	match kind {
		Kind::Skip => lite::SubscribeResponse::Skip(lite::SubscribeSkip { groups }),
		Kind::Drop => lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups }),
		Kind::Old => lite::SubscribeResponse::Old(lite::SubscribeOld {
			groups,
			max_age: BUDGET,
		}),
	}
}

fn cache(track: &track::Producer, key: u64) {
	let mut group = track.create_empty(group::Info { start: key }).unwrap();
	group.write_frame(Frame::new(group.key_time(), &b"x"[..])).unwrap();
	group.finish().unwrap();
}

/// Readers parked on a track, counting their wakes.
struct Readers {
	wakes: Arc<Wakes>,
	waiter: kio::Waiter,
	readers: Vec<track::Ordered>,
}

impl Readers {
	async fn new(track: &track::Producer, count: usize) -> Self {
		let wakes = Arc::new(Wakes::default());
		let every = crate::track::Subscription::default().with_range(..).with_max(None);
		let mut this = Self {
			waiter: kio::Waiter::new(std::task::Waker::from(wakes.clone())),
			wakes,
			readers: (0..count).map(|_| track.subscribe(every.clone()).ordered()).collect(),
		};
		this.park().await;
		this
	}

	/// Read all there is, leaving every reader waiting for more.
	async fn park(&mut self) {
		let mut read = 0;
		for reader in &mut self.readers {
			while let Poll::Ready(group) = reader.poll_next_group(&self.waiter) {
				assert!(group.unwrap().is_some(), "the track goes on");
				read += 1;
				if read % 32 == 0 {
					kio::clock::sim::yield_now().await;
				}
			}
			kio::clock::sim::yield_now().await;
		}
		self.wakes.take();
	}
}

const VERDICTS: [(Version, Kind); 6] = [
	(Version::Lite07, Kind::Skip),
	(Version::Lite07, Kind::Drop),
	(Version::Lite07, Kind::Old),
	(Version::Lite06, Kind::Drop),
	(Version::Lite05, Kind::Drop),
	(Version::Lite04, Kind::Drop),
];

/// Repeating a verdict, or part of it, wakes no reader and walks no cached group, however many
/// there are, and the next group it names is still news to every reader.
#[kio::test]
async fn a_repeated_verdict_wakes_no_reader_and_walks_no_group() {
	for (version, kind) in VERDICTS {
		for (readers, cached) in [(1, 8), (1, 128), (16, 8), (16, 128)] {
			let at = format!("{version:?} {kind:?} readers={readers} cached={cached}");
			let (serve, mut serving, _tail, _broadcast) = serving_at(version, BUDGET).await;
			let track = serving.serving.clone();
			let end = 2 * cached;
			for key in 0..cached {
				cache(&track, 2 * key);
			}
			let mut parked = Readers::new(&track, readers).await;
			serving.apply_response(&serve, verdict(kind, 0..end)).unwrap();
			assert!(parked.wakes.take() > 0, "{at}: the first verdict is news");
			parked.park().await;
			track::Producer::take_walked();

			for repeat in 0..REPEATS {
				let from = repeat as u64 % end;
				serving.apply_response(&serve, verdict(kind, 0..end)).unwrap();
				serving.apply_response(&serve, verdict(kind, from..from + 1)).unwrap();
			}
			assert_eq!(parked.wakes.take(), 0, "{at}");
			assert_eq!(track::Producer::take_walked(), 0, "{at}");

			serving.apply_response(&serve, verdict(kind, 0..end + 2)).unwrap();
			assert!(parked.wakes.take() > 0, "{at}: groups named for the first time");
			assert_eq!(track::Producer::take_walked(), 0, "{at}: only they are looked up");
		}
	}
}

/// Verdicts of different kinds on the same groups never make each other news again.
#[kio::test]
async fn alternating_verdicts_are_each_repeated_once_said() {
	let (serve, mut serving, _tail, _broadcast) = lite07_serving(BUDGET).await;
	let track = serving.serving.clone();
	for key in 0..64 {
		cache(&track, 2 * key);
	}
	let mut parked = Readers::new(&track, 4).await;
	let kinds = [Kind::Drop, Kind::Old, Kind::Skip];
	for kind in kinds {
		serving.apply_response(&serve, verdict(kind, 0..128)).unwrap();
	}
	parked.park().await;
	track::Producer::take_walked();
	for (at, kind) in kinds.into_iter().cycle().take(REPEATS).enumerate() {
		serving.apply_response(&serve, verdict(kind, 0..128)).unwrap();
		// Nor does another max age: the first verdict was final.
		let old = lite::SubscribeOld {
			groups: 0..128,
			max_age: Duration::from_secs(at as u64),
		};
		serving
			.apply_response(&serve, lite::SubscribeResponse::Old(old))
			.unwrap();
	}
	assert_eq!((parked.wakes.take(), track::Producer::take_walked()), (0, 0));
}

/// The track alone settles a repeat too, as when another subscription says it: no reader wakes.
#[kio::test]
async fn a_verdict_the_track_already_carries_wakes_no_reader() {
	let (_serve, serving, _tail, _broadcast) = lite07_serving(BUDGET).await;
	let track = serving.serving.clone();
	for key in 0..64 {
		cache(&track, 2 * key);
	}
	let mut parked = Readers::new(&track, 4).await;
	let say = || {
		track.drop_received(0..128, Vec::new());
		track.give_up(128..192, track::Hole::stale(BUDGET));
		track.skip_received(0..128)
	};
	let kept = say();
	parked.park().await;
	assert_eq!(say(), kept, "the finished groups are still reported kept");
	assert_eq!(parked.wakes.take(), 0);
}

/// However many separate runs came before it, the first verdict on a group counts, and so does
/// one below them all: nothing is folded together.
#[kio::test]
async fn a_first_verdict_counts_after_any_number_of_runs() {
	for kind in [Kind::Skip, Kind::Drop, Kind::Old] {
		let (serve, mut serving, tail, _broadcast) = lite07_serving(BUDGET).await;
		if let Ok(mut tail) = tail.write() {
			*tail = Tail::proven();
		}
		let runs = 3 * tail::MAX_NAMED as u64;
		let first = 10;
		for run in 0..runs {
			let key = first + 3 * run;
			serving.apply_response(&serve, verdict(kind, key..key + 1)).unwrap();
		}
		for key in [first + 1, first + 3 * runs - 2, 0] {
			assert!(
				!tail.read().covers(key..key + 1),
				"{kind:?}: group {key} was never named"
			);
			let track = serving.serving.clone();
			let mut parked = Readers::new(&track, 1).await;
			serving.apply_response(&serve, verdict(kind, key..key + 1)).unwrap();
			assert!(tail.read().covers(key..key + 1), "{kind:?}: group {key}");
			assert!(parked.wakes.take() > 0, "{kind:?}: group {key} is news to a reader");
			parked.park().await;
		}
	}
}

/// Whatever runs came before it, wherever they lie, a verdict is remembered once given: lower
/// groups named after as many runs above them as are remembered repeat for nothing too.
#[kio::test]
async fn a_repeat_below_every_remembered_run_wakes_no_reader() {
	for kind in [Kind::Skip, Kind::Drop, Kind::Old] {
		let (serve, mut serving, _tail, _broadcast) = lite07_serving(BUDGET).await;
		let track = serving.serving.clone();
		for key in 0..64 {
			cache(&track, 2 * key);
		}
		let mut parked = Readers::new(&track, 4).await;
		for run in 0..tail::MAX_NAMED as u64 + 1 {
			let key = 1000 + 2 * run;
			serving.apply_response(&serve, verdict(kind, key..key + 1)).unwrap();
			if run % 16 == 0 {
				parked.park().await;
			}
		}
		let lower = [0..64, 65..128];
		for groups in lower.clone() {
			serving.apply_response(&serve, verdict(kind, groups)).unwrap();
		}
		parked.park().await;
		track::Producer::take_walked();
		for groups in lower.into_iter().cycle().take(REPEATS) {
			serving.apply_response(&serve, verdict(kind, groups)).unwrap();
		}
		assert_eq!(
			(parked.wakes.take(), track::Producer::take_walked()),
			(0, 0),
			"{kind:?}"
		);
	}
}

/// A new subscription's verdicts are its own: what the last one said silences none of them.
#[kio::test]
async fn a_new_subscription_says_its_own_verdicts() {
	for kind in [Kind::Drop, Kind::Old] {
		let (serve, mut serving, _tail, _broadcast) = lite07_serving(BUDGET).await;
		let track = serving.serving.clone();
		let mut parked = Readers::new(&track, 1).await;
		serving.apply_response(&serve, verdict(kind, 0..4)).unwrap();
		parked.park().await;

		// Another route takes over: the copy judges its groups afresh.
		track.supersede_stale();
		let Sub::Active(active) = &mut serving.sub else {
			unreachable!("an active subscription");
		};
		active.tail = kio::Producer::new(Tail::proven());
		let tail = active.tail.clone();
		parked.park().await;
		serving.apply_response(&serve, verdict(kind, 0..4)).unwrap();
		assert!(parked.wakes.take() > 0, "{kind:?}");
		assert!(tail.read().covers(0..4), "{kind:?}");
	}
}

/// A group whose stream arrived after its verdict takes the verdict back, so the publisher
/// giving it up again is news.
#[kio::test]
async fn a_verdict_after_the_group_arrived_counts_again() {
	let (serve, mut serving, tail, _broadcast) = lite07_serving(BUDGET).await;
	let track = serving.serving.clone();
	serving.apply_response(&serve, verdict(Kind::Old, 0..3)).unwrap();
	assert!(matches!(track.refusal(1), Some(Error::Stream(crate::StreamError::Old))));

	let reading = Reading::open(&tail, Some(1), serve.subscriber.runtime.now());
	let group = track.create_empty(group::Info { start: 1 }).unwrap();
	assert!(track.refusal(1).is_none());
	group.abort();
	drop(reading);
	serving.apply_response(&serve, verdict(Kind::Old, 0..3)).unwrap();
	assert!(matches!(track.refusal(1), Some(Error::Stream(crate::StreamError::Old))));
}

/// A Group Stream for group 3 on subscription `subscribe`, its one frame `payload`.
async fn stream(serve: &TrackServe, subscribe: u64, payload: &[u8]) -> GroupRecv {
	use crate::transport::poll::Session as _;
	let version = serve.subscriber.version;
	let mut script = Vec::new();
	let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
	lite::Group {
		subscribe,
		key: 3,
		frame_start: 0,
	}
	.encode(&mut encoder, version)
	.unwrap();
	// Frame 0 carries no delta, sitting at the group's start.
	encoder.bytes(payload).unwrap();
	let session = crate::lite::test_transport::ScriptedSession::eof(script);
	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	GroupRecv::new(
		serve.subscriber.clone(),
		Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	)
}

fn framing() -> lite::Framing {
	lite::Framing {
		timescale: Some(Timescale::MILLI),
		ietf: None,
		compressed: false,
		length_first: false,
	}
}

/// A second stream for a group its subscription still carries is refused at once, whether the
/// first is being read, waits on another copy, or beat its TRACK_INFO.
#[kio::test]
async fn a_second_stream_for_a_carried_group_is_refused() {
	let waiter = kio::Waiter::noop();
	for before_info in [false, true] {
		let (serve, serving, _, _broadcast) = lite07_serving(BUDGET).await;
		let track = serving.serving.clone();
		// Another subscription's copy, still arriving, which the first stream waits on.
		let _arriving = track.create_group_at(group::Info { start: 3 }, 0, 0..0).unwrap();
		let tail = kio::Producer::new(Tail::proven());
		let entry = match before_info {
			true => TrackEntry::new(None, tail.clone()),
			false => TrackEntry::accepted(track.clone(), framing(), tail.clone()),
		};
		serve.subscriber.subscribes.lock().insert(7, entry);

		let mut first = stream(&serve, 7, b"first").await;
		assert!(first.poll_serve(&waiter).is_pending());
		for _ in 0..REPEATS {
			let mut again = stream(&serve, 7, b"again").await;
			let res = again.poll_serve(&waiter);
			assert!(
				matches!(res, Poll::Ready(Err(Error::Duplicate))),
				"{before_info}: {res:?}"
			);
			assert!(again.unspanned.is_none(), "it answers for no span");
		}
		assert_eq!(track.waiting_on(3), if before_info { 0 } else { 1 });
		assert_eq!(
			tail.read().streams(),
			1 + REPEATS as u64,
			"each still counts toward the end"
		);

		// The first keeps its claim until it ends, and then lets go of the group.
		assert!(tail.read().carries(3));
		if !before_info {
			drop(first);
			assert!(!tail.read().carries(3));
		}
	}
}

/// Before lite-05 a publisher may reset a group's stream and serve the group again. The new
/// stream can land before the reset does, so it waits for the first and takes over.
#[kio::test]
async fn a_group_served_again_on_lite_04_takes_over() {
	let waiter = kio::Waiter::noop();
	let (serve, _serving, _tail, broadcast) = serving_at(Version::Lite04, BUDGET).await;
	let track = broadcast
		.create_track("untimed", crate::track::Info::default())
		.unwrap();
	let tail = kio::Producer::new(Tail::proven());
	let framing = lite::Framing {
		timescale: None,
		..framing()
	};
	let entry = TrackEntry::accepted(track.clone(), framing, tail.clone());
	serve.subscriber.subscribes.lock().insert(7, entry);
	let reading = Reading::open(&tail, Some(3), serve.subscriber.runtime.now());
	let Ok(track::Received::Group(first)) = track.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the first copy opens");
	};

	let mut again = stream(&serve, 7, b"again").await;
	assert!(again.poll_serve(&waiter).is_pending());
	assert_eq!(again.state.name(), "Hold");
	drop(reading);
	first.abort();
	let every = crate::track::Subscription::default().with_range(..).with_max(None);
	let mut reader = track.subscribe(every);
	let _ = again.poll_serve(&waiter);
	let Poll::Ready(Ok(Some(mut group))) = reader.poll_recv_group(&waiter) else {
		panic!("the second stream carries the group");
	};
	let frame = group.read_frame().await.unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"again");
}

/// The same group on other subscriptions, as after a route switch or for a recovery, still
/// waits on the copy arriving and takes it over once that fails. However many wait, the copy
/// is held once.
#[kio::test]
async fn a_group_on_another_subscription_takes_over() {
	let (serve, serving, _, _broadcast) = lite07_serving(BUDGET).await;
	let track = serving.serving.clone();
	let waiter = kio::Waiter::noop();
	let Ok(track::Received::Group(arriving)) = track.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the first copy opens");
	};
	let mut waiting = Vec::new();
	for id in 0..REPEATS as u64 {
		let entry = TrackEntry::accepted(track.clone(), framing(), kio::Producer::new(Tail::proven()));
		serve.subscriber.subscribes.lock().insert(id, entry);
		let mut group = stream(&serve, id, b"again").await;
		assert!(group.poll_serve(&waiter).is_pending());
		assert_eq!(group.state.name(), "Hold");
		waiting.push(group);
	}
	assert_eq!(track.waiting_on(3), 1, "one copy, however many wait on it");
	drop(waiting.split_off(2));
	assert_eq!(track.waiting_on(3), 1, "two still wait");

	arriving.abort();
	let every = crate::track::Subscription::default().with_range(..).with_max(None);
	let mut reader = track.subscribe(every);
	let _ = waiting[0].poll_serve(&waiter);
	let Poll::Ready(Ok(Some(mut group))) = reader.poll_recv_group(&waiter) else {
		panic!("the next subscription's stream carries the group");
	};
	assert_eq!(group.start, 3);
	let frame = group.read_frame().await.unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"again");
}
