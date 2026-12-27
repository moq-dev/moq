use super::*;
use crate::frame::Frame;

#[test]
fn a_subscription_is_registered_before_its_request_is_visible() {
	struct Serve {
		dynamic: std::sync::Mutex<Requests>,
		request: std::sync::Mutex<Option<track::Request>>,
		subscription: std::sync::Mutex<Option<Option<track::Subscription>>>,
	}
	impl std::task::Wake for Serve {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			let Poll::Ready(Ok(request)) = self.dynamic.lock().unwrap().poll_requested_track(&kio::Waiter::noop())
			else {
				return;
			};
			*self.subscription.lock().unwrap() = Some(request.subscription());
			*self.request.lock().unwrap() = Some(request);
		}
	}

	let producer = Info::new().produce();
	let serve = Arc::new(Serve {
		dynamic: std::sync::Mutex::new(producer.requests()),
		request: Default::default(),
		subscription: Default::default(),
	});
	let consumer = producer.consume().track("catalog").unwrap();
	let waiter = kio::Waiter::new(std::task::Waker::from(serve.clone()));
	assert!(serve.dynamic.lock().unwrap().poll_requested_track(&waiter).is_pending());
	let expected = track::Subscription::default().prioritized(3);
	let _pending = consumer.subscribe(expected.clone());
	assert_eq!(*serve.subscription.lock().unwrap(), Some(Some(expected)));
}

#[test]
fn a_subscription_is_registered_before_its_demand_is_visible() {
	struct Inspect {
		track: track::Producer,
		seen: std::sync::Mutex<Option<Option<track::Subscription>>>,
	}
	impl std::task::Wake for Inspect {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			*self.seen.lock().unwrap() = Some(self.track.subscription());
		}
	}

	for lookup in [false, true] {
		let producer = Info::new().produce();
		let inspect = Arc::new(Inspect {
			track: producer.create_track("catalog", None).unwrap(),
			seen: Default::default(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(inspect.clone()));
		assert_eq!(inspect.track.demand().poll_state(&waiter), track::DemandState::Idle);
		let consumer = if lookup {
			producer.consume().track("catalog").unwrap()
		} else {
			inspect.track.consume()
		};
		let expected = track::Subscription::default().prioritized(3);
		let _pending = consumer.subscribe(expected.clone());
		assert_eq!(*inspect.seen.lock().unwrap(), Some(Some(expected)), "lookup: {lookup}");
	}
}

#[test]
fn a_subscription_wakes_its_observers_outside_the_broadcast_lock() {
	struct Reenter {
		broadcast: Consumer,
		woken: std::sync::atomic::AtomicBool,
	}
	impl std::task::Wake for Reenter {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			// Deadlocks if the subscribe that woke us still holds the broadcast lock.
			let _ = self.broadcast.track("other");
			self.woken.store(true, std::sync::atomic::Ordering::Relaxed);
		}
	}

	let producer = Info::new().produce();
	let mut track = producer.create_track("catalog", None).unwrap();
	let reenter = Arc::new(Reenter {
		broadcast: producer.consume(),
		woken: Default::default(),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(reenter.clone()));
	assert!(track.poll_subscription_changed(&waiter).is_pending());
	let consumer = producer.consume().track("catalog").unwrap();
	let _pending = consumer.subscribe(track::Subscription::default().prioritized(3));
	assert!(reenter.woken.load(std::sync::atomic::Ordering::Relaxed));
}

#[test]
fn unique_names_are_never_reused() {
	let producer = Info::new().produce();
	let name = producer.unique_name(".opus");
	assert_eq!(name, "0.opus");
	let track = producer
		.create_track(name.clone(), crate::track::Info::timed())
		.unwrap();
	assert_eq!(producer.unique_name(".opus"), "1.opus");
	drop(track);
}

#[test]
fn unique_names_survive_closed_track_pruning() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.unique_track(".opus", crate::track::Info::timed());
	assert_eq!(track.name(), "0.opus");
	drop(track);
	assert!(matches!(
		consumer.track("0.opus"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	assert_eq!(producer.unique_name(".opus"), "1.opus");
}

/// A live track holds its name against every creator, a minted name skips it, and the
/// name frees once the track ends.
#[test]
fn a_live_name_is_taken_until_its_track_ends() {
	let producer = Info::new().produce();
	let track = producer.create_track("0.opus", crate::track::Info::timed()).unwrap();
	assert!(producer.create_track("0.opus", None).is_none());
	assert!(producer.reserve_track("0.opus").is_none());
	assert!(producer.reserve_unlisted_track("0.opus").is_none());
	assert_eq!(producer.unique_track(".opus", None).name(), "1.opus");

	drop(track);
	assert!(producer.create_track("0.opus", None).is_some());
}

/// A track handle reads what an open broadcast serves now, so a track that went away
/// reads empty rather than its stale cache.
#[test]
fn a_handle_forgets_a_track_its_open_broadcast_dropped() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("a", crate::track::Info::timed()).unwrap();
	let _open = track.append_next().unwrap();
	let handle = consumer.track("a").unwrap();
	assert_eq!(handle.latest_key(), Some(0));
	drop(track);
	assert_eq!(handle.latest_key(), None);
}

/// A handle's largest reads the identity its open broadcast serves now, without asking
/// for it, and ends once nothing is served under the name.
#[test]
fn a_handle_follows_the_largest_its_broadcast_serves() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("a", crate::track::Info::default()).unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"a"[..]))
		.unwrap();
	let mut handle = consumer.track("a").unwrap();
	let waiter = kio::Waiter::noop();
	assert_eq!(
		handle.poll_largest(&waiter),
		std::task::Poll::Ready(Some(crate::track::Position { group: 0, frame: 0 }))
	);
	assert!(handle.poll_largest(&waiter).is_pending(), "nothing newer yet");
	drop(group);
	drop(track);
	assert_eq!(handle.poll_largest(&waiter), std::task::Poll::Ready(None));
}

/// Once the broadcast ends, a handle keeps reading the track it saw when it was made.
#[test]
fn a_handle_keeps_its_track_once_the_broadcast_ends() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("a", crate::track::Info::timed()).unwrap();
	let _open = track.append_next().unwrap();
	let handle = consumer.track("a").unwrap();
	producer.close();
	drop(track);
	assert_eq!(handle.latest_key(), Some(0));
}

#[test]
fn unique_name_skips_a_live_collision() {
	let producer = Info::new().produce();
	let track = producer.create_track("0.opus", crate::track::Info::timed()).unwrap();
	assert_eq!(producer.unique_name(".opus"), "1.opus");
	drop(track);
	assert_eq!(producer.unique_name(".opus"), "2.opus");
}

#[test]
fn unique_names_share_a_counter() {
	let producer = Info::new().produce();
	assert_eq!(producer.unique_name("-video"), "0-video");
	assert_eq!(producer.clone().unique_name("-audio"), "1-audio");
	assert_eq!(producer.unique_name("-video"), "2-video");
}

#[test]
fn unique_names_separate_numeric_suffixes() {
	let producer = Info::new().produce();
	assert_eq!(producer.unique_name(""), "0");
	let name = producer.unique_name("2");
	assert_eq!(name, "1-2");
	for _ in 2..12 {
		producer.unique_name("");
	}
	assert_eq!(producer.unique_name(""), "12");
}

/// Records whether it was woken.
#[derive(Default)]
struct Flag(std::sync::atomic::AtomicBool);

impl std::task::Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

impl Flag {
	fn waiter(self: &Arc<Self>) -> kio::Waiter {
		kio::Waiter::new(self.clone().into())
	}

	fn take(&self) -> bool {
		self.0.swap(false, Ordering::Relaxed)
	}
}

/// Poll `demand` for a change with `waiter`, without waiting.
fn wanted_changed(demand: &mut Demand, waiter: &kio::Waiter) -> Option<bool> {
	match demand.poll_wanted_changed(waiter) {
		Poll::Ready(res) => Some(res.unwrap()),
		Poll::Pending => None,
	}
}

/// Looking up a track the broadcast holds live, whether a bare handle, a read through it,
/// or a subscription, only reads the table, so it wakes no [`Demand`] watcher.
#[test]
fn a_live_lookup_wakes_no_demand() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let video = producer.create_track("video", None).unwrap();
	let _reader = video.subscribe(None);
	let mut demand = producer.demand();
	let flag = Arc::new(Flag::default());
	let waiter = flag.waiter();
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(true));
	assert_eq!(wanted_changed(&mut demand, &waiter), None);

	let track = consumer.track("video").unwrap();
	assert!(track.declared_end().is_none());
	let _subscriber = track.subscribe(None);
	assert!(!flag.take(), "a live lookup woke a demand watcher");
	assert_eq!(wanted_changed(&mut demand, &waiter), None);
}

/// Any track's demand is the broadcast's, whether the track existed before the handle or
/// came after it, and a reader arriving straight through a track producer, which never
/// touches the broadcast's state, still wakes it. It stays wanted until the last wanted
/// track goes.
#[test]
fn demand_follows_every_track() {
	let producer = Info::new().produce();
	let video = producer.create_track("video", None).unwrap();
	let mut demand = producer.demand();
	let audio = producer.create_track("audio", None).unwrap();
	let flag = Arc::new(Flag::default());
	let waiter = flag.waiter();
	assert_eq!(
		wanted_changed(&mut demand, &waiter),
		Some(false),
		"the first call reports"
	);

	let _bare = producer.consume().track("audio").unwrap();
	assert_eq!(
		wanted_changed(&mut demand, &waiter),
		None,
		"a bare handle is not demand"
	);

	flag.take();
	let reading_audio = audio.subscribe(None);
	assert!(flag.take(), "a reader wakes the parked poll");
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(true));
	assert!(demand.wanted());

	let reading_video = video.subscribe(None);
	assert_eq!(wanted_changed(&mut demand, &waiter), None, "already wanted");
	drop(reading_audio);
	assert_eq!(wanted_changed(&mut demand, &waiter), None, "video is still read");
	flag.take();
	drop(reading_video);
	assert!(flag.take(), "the last reader leaving wakes the parked poll");
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));
	assert!(!demand.wanted());

	// A clone reports the current value first, whatever the original last returned.
	let _reading = video.subscribe(None);
	assert_eq!(wanted_changed(&mut demand.clone(), &waiter), Some(true));
}

/// A request waiting for a handler is demand, and handing it out moves that demand onto
/// the track it became without a gap, until its subscriber leaves.
#[test]
fn a_pending_request_is_demand_until_its_reader_leaves() {
	let producer = Info::new().produce();
	let mut requests = producer.requests();
	let mut demand = producer.demand();
	let waiter = kio::Waiter::noop();
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));

	let subscribing = producer.consume().track("video").unwrap().subscribe(None);
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(true), "queued");

	let Poll::Ready(Ok(request)) = requests.poll_requested_track(&waiter) else {
		panic!("the request was not queued");
	};
	assert_eq!(wanted_changed(&mut demand, &waiter), None, "handed out, still read");
	let _track = request.accept(None);
	assert_eq!(wanted_changed(&mut demand, &waiter), None, "accepted, still read");

	drop(subscribing);
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));
}

/// A filtered handle counts only the tracks its filter names, cached before the handle or
/// after it, while an unfiltered one still counts them all. Its clones keep the filter.
#[test]
fn filtered_demand_skips_excluded_tracks() {
	let producer = Info::new().produce();
	let status = producer.create_track(".status", None).unwrap();
	let mut filtered = producer.demand_where(|name| !name.starts_with('.'));
	let mut all = producer.demand();
	let health = producer.create_track(".health", None).unwrap();
	let video = producer.create_track("video", None).unwrap();
	let flag = Arc::new(Flag::default());
	let waiter = flag.waiter();
	let noop = kio::Waiter::noop();
	assert_eq!(wanted_changed(&mut filtered, &waiter), Some(false));
	assert_eq!(wanted_changed(&mut all, &noop), Some(false));

	flag.take();
	let _reading_status = status.subscribe(None);
	let _reading_health = health.subscribe(None);
	assert!(!flag.take(), "an excluded track's reader woke the handle");
	assert_eq!(wanted_changed(&mut filtered, &waiter), None);
	assert!(!filtered.wanted());
	assert_eq!(wanted_changed(&mut filtered.clone(), &noop), Some(false));
	assert_eq!(wanted_changed(&mut all, &noop), Some(true));
	assert!(all.wanted());

	let reading_video = video.subscribe(None);
	assert!(flag.take(), "a counted track's reader wakes the handle");
	assert_eq!(wanted_changed(&mut filtered, &waiter), Some(true));
	assert!(filtered.wanted());

	drop(reading_video);
	assert_eq!(wanted_changed(&mut filtered, &waiter), Some(false));
	assert!(!filtered.wanted());
	assert_eq!(wanted_changed(&mut all, &noop), None, "still read");
}

/// The filter judges a request while it waits for a handler and the track it becomes alike.
#[test]
fn filtered_demand_skips_excluded_requests() {
	let producer = Info::new().produce();
	producer.serve_meta();
	let mut requests = producer.requests();
	let mut demand = producer.demand_where(|name| !name.starts_with('.'));
	let waiter = kio::Waiter::noop();
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));

	let consumer = producer.consume();
	let _status = consumer.track(".status").unwrap().subscribe(None);
	assert_eq!(wanted_changed(&mut demand, &waiter), None, "queued");
	assert!(!demand.wanted());
	assert!(producer.demand().wanted(), "unfiltered, the queued request counts");

	let video = consumer.track("video").unwrap().subscribe(None);
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(true), "queued beside it");
	assert!(demand.wanted());

	let mut tracks = Vec::new();
	while let Poll::Ready(Ok(request)) = requests.poll_requested_track(&waiter) {
		tracks.push(request.accept(None));
		assert_eq!(wanted_changed(&mut demand, &waiter), None);
	}
	assert_eq!(tracks.len(), 2);

	drop(video);
	assert_eq!(
		wanted_changed(&mut demand, &waiter),
		Some(false),
		"only .status is read"
	);
	assert!(!demand.wanted());
}

/// The filter runs with no lock held, so it may read the broadcast it filters.
#[test]
fn a_demand_filter_may_read_the_broadcast() {
	let producer = Info::new().produce();
	let _requests = producer.requests();
	let video = producer.create_track("video", None).unwrap();
	let _reading = video.subscribe(None);
	let _pending = producer.consume().track("audio").unwrap().subscribe(None);
	let inner = producer.clone();
	let mut demand = producer.demand_where(move |name| {
		assert!(inner.create_track("video", None).is_none());
		name == "audio"
	});
	assert!(demand.wanted());
	assert_eq!(wanted_changed(&mut demand, &kio::Waiter::noop()), Some(true));
}

/// A closed track is never demand, even while a reader lingers to drain it.
#[test]
fn a_closed_track_is_not_demand() {
	let producer = Info::new().produce();
	let video = producer.create_track("video", None).unwrap();
	let mut demand = producer.demand();
	let _reading = video.subscribe(None);
	let waiter = kio::Waiter::noop();
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(true));

	video.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));
	assert!(!demand.wanted());
}

/// The handle reports the broadcast closing, wanted or not.
#[test]
fn demand_errors_once_closed() {
	let producer = Info::new().produce();
	let video = producer.create_track("video", None).unwrap();
	let _reading = video.subscribe(None);
	let mut demand = producer.demand();
	producer.close();
	assert!(!demand.wanted());
	assert!(matches!(
		demand.poll_wanted_changed(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Dropped))
	));
}

/// A reader of a frame keeps its group wanted, the group its track, and the track the
/// broadcast, after every handle above it is gone.
#[test]
fn a_frame_read_keeps_the_broadcast_wanted() {
	let producer = Info::new().produce();
	let video = producer.create_track("video", track::Info::timed()).unwrap();
	let mut demand = producer.demand();
	let waiter = kio::Waiter::noop();
	let mut subscriber = video.subscribe(None);
	let mut writing = video.append_next().unwrap();
	writing
		.write_frame(Frame::new(crate::Timestamp::ZERO, &b"key"[..]))
		.unwrap();
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(true));

	let mut group = subscriber.assert_group();
	drop(subscriber);
	assert_eq!(wanted_changed(&mut demand, &waiter), None, "the group is read");
	assert!(video.demand().wanted());

	let Poll::Ready(Ok(Some(frame))) = group.poll_next_frame(&waiter) else {
		panic!("the frame was written");
	};
	drop(group);
	assert!(writing.demand().wanted(), "the frame's reader reads the group");
	assert_eq!(wanted_changed(&mut demand, &waiter), None, "the frame is read");

	drop(frame);
	assert!(!writing.demand().wanted());
	assert_eq!(video.demand().wanted_start(), None);
	assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));
}

/// Subscribe and assert the result hasn't resolved yet (it stays pending until
/// a publisher accepts). Returns the pending subscription to resolve after accepting.
macro_rules! subscribe_pending {
	($consumer:expr, $name:expr) => {{
		let pending = $consumer.track($name).unwrap().subscribe(None);
		assert!(
			pending.poll_ok(&kio::Waiter::noop()).is_pending(),
			"subscribe should stay pending until the request is accepted"
		);
		pending
	}};
}

#[kio::test]
#[cfg(feature = "async")]
async fn insert() {
	let mut producer = Info::new().produce();

	// Create the track before any consumer exists.
	let track1 = producer.assert_create_track("track1", crate::track::Info::timed());
	track1.append_next().unwrap().finish().unwrap();

	let consumer = producer.consume();

	// The track already exists, so subscribe resolves immediately.
	let mut track1_sub = consumer.track("track1").unwrap().subscribe(None).await.unwrap();
	track1_sub.assert_group();

	let track2 = producer.assert_create_track("track2", crate::track::Info::timed());

	let consumer2 = producer.consume();
	let mut track2_consumer = consumer2.track("track2").unwrap().subscribe(None).await.unwrap();
	track2_consumer.assert_no_group();

	track2.append_next().unwrap().finish().unwrap();

	track2_consumer.assert_group();
}

#[kio::test]
#[cfg(feature = "async")]
async fn closed() {
	let mut producer = Info::new().produce();
	let dynamic = producer.requests();

	let consumer = producer.consume();
	consumer.assert_not_closed();

	// Create a new track and insert it into the broadcast (resolves immediately).
	let track1 = producer.assert_create_track("track1", crate::track::Info::timed());
	let mut track1c = consumer.track("track1").unwrap().subscribe(None).await.unwrap();

	// A track nobody publishes stays pending until accepted.
	let track2_fut = subscribe_pending!(consumer, "track2");

	// Dropping the last dynamic handler rejects pending requests, but must NOT
	// cascade to externally-owned tracks.
	drop(dynamic);

	// track2 was a pending dynamic request, so its subscribe surfaces the rejection.
	assert!(track2_fut.await.is_err());

	// track1's producer is held outside the broadcast, so it survives.
	assert!(!track1.is_closed());
	track1c.assert_not_closed();
}

/// `close()` ends the broadcast for every clone at once, and a second close is a no-op.
#[kio::test]
#[cfg(feature = "async")]
async fn close_ends_every_clone() {
	let producer = Info::new().produce();
	let clone = producer.clone();
	let consumer = producer.consume();

	producer.close();
	consumer.closed().await;
	assert!(matches!(
		consumer.track("video"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(matches!(
		clone.consume().track("video"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	clone.close();
	producer.close();
}

/// Dropping the last producer ends the broadcast exactly like `close()`.
#[kio::test]
#[cfg(feature = "async")]
async fn drop_ends_like_close() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	drop(producer);
	consumer.closed().await;
	assert!(matches!(
		consumer.track("video"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

#[kio::test]
#[cfg(feature = "async")]
async fn requests() {
	let mut producer = Info::new().produce().requests();

	let consumer = producer.consume();
	let consumer2 = consumer.clone();

	// Two subscribers to the same name coalesce into one request.
	let track1_fut = subscribe_pending!(consumer, "track1");
	let track2_fut = subscribe_pending!(consumer2, "track1");

	// There should be exactly one request to serve.
	let request = producer.assert_request();
	producer.assert_no_request();
	assert_eq!(request.name(), "track1");

	// Accept it, which resolves both waiting subscribers.
	let track3 = request.accept(crate::track::Info::timed());
	let mut track1 = track1_fut.await.unwrap();
	let mut track2 = track2_fut.await.unwrap();

	track1.assert_not_closed();
	track1.assert_is_clone(&track2);
	track3.subscribe(None).assert_is_clone(&track1);

	// Append a group and make sure they all get it.
	track3.append_next().unwrap().finish().unwrap();
	track1.assert_group();
	track2.assert_group();

	// A pending request is cancelled when the dynamic producer is dropped.
	let track4_fut = subscribe_pending!(consumer, "track2");
	drop(producer);
	assert!(track4_fut.await.is_err());

	// With no dynamic producer left, requesting the handle fails outright.
	let track5 = consumer2.track("track3");
	assert!(track5.is_err(), "should have errored");
}

#[kio::test]
#[cfg(feature = "async")]
async fn stale_producer() {
	let mut broadcast = Info::new().produce().requests();
	let consumer = broadcast.consume();

	// Subscribe to a track and serve it.
	let track1_fut = subscribe_pending!(consumer, "track1");
	let producer1 = broadcast.assert_request().accept(crate::track::Info::timed());
	let mut track1 = track1_fut.await.unwrap();

	// Close the producer (simulating publisher disconnect).
	producer1.append_next().unwrap().finish().unwrap();
	let producer1 = producer1.finish().unwrap();
	drop(producer1);

	// The consumer should see the track as closed.
	track1.assert_closed();

	// Subscribe again to the same track: should get a NEW producer, not the stale one.
	let track2_fut = subscribe_pending!(consumer, "track1");
	let producer2 = broadcast.assert_request().accept(crate::track::Info::timed());
	let mut track2 = track2_fut.await.unwrap();
	track2.assert_not_closed();
	track2.assert_not_clone(&track1);

	// The new consumer should receive the new group, which continues past the first's.
	producer2
		.create_empty(crate::group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	track2.assert_group();
}

/// A broadcast keeps nothing of a name once its track is gone: a replacement numbers and
/// times its groups from scratch, and the application owns keeping them past its
/// predecessor's.
#[test]
fn replacement_starts_over() {
	let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();

	let track = consumer.track("media").unwrap().subscribe(None);
	let first = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut group = first.create_empty(crate::group::Info { start: 8 }).unwrap();
	group.write_frame(Frame::new(at(1000), b"a".as_slice())).unwrap();
	group.finish().unwrap();
	let first = first.finish().unwrap();
	drop((first, track));

	let track = consumer.track("media").unwrap().subscribe(None);
	let second = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut group = second.append_next().unwrap();
	assert_eq!(group.start, 0);
	group.write_frame(Frame::new(at(500), b"b".as_slice())).unwrap();
	// Nobody reads it when it goes, so nothing asks for it again.
	drop((track, group, second));

	let mut third = producer.create_track("media", crate::track::Info::timed()).unwrap();
	third.finish_at(crate::track::Position::group(0)).unwrap();
}

/// Names that are gone leave nothing behind once they hold no group, served or not, so
/// churning distinct names keeps the broadcast bounded by its live tracks and what its pool
/// holds.
#[test]
fn gone_names_are_forgotten() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	for i in 0..1000 {
		let track = consumer.track(&format!("requested/{i}")).unwrap().subscribe(None);
		let served = dynamic.assert_request().accept(crate::track::Info::timed());
		let _open = served.append_next().unwrap();
		drop((served, track));

		let track = consumer.track(&format!("refused/{i}")).unwrap().subscribe(None);
		drop((dynamic.assert_request(), track));

		let created = producer
			.create_track(format!("created/{i}"), crate::track::Info::timed())
			.unwrap();
		drop(created.finish().unwrap());
	}
	let state = producer.state.lock();
	assert!(state.tracks.len() < 16, "{} names retained", state.tracks.len());
}

/// A track gone while holding a group is kept for later reads of it, until the pool's idle
/// expiry lets the group go.
#[test]
fn a_kept_track_is_forgotten_once_its_groups_expire() {
	let mut info = Info::new();
	info.pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
	let pool = info.pool.clone();
	let producer = info.produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", crate::track::Info::default()).unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"a"[..]))
		.unwrap();
	group.finish().unwrap();
	drop(track);
	assert!(consumer.track("video").is_ok(), "kept while it holds a group");

	// The first pass dates the group's last access, and one past the window expires it.
	pool.sweep();
	pool.step(std::time::Duration::from_secs(2));
	pool.sweep();
	assert!(matches!(
		consumer.track("video"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
}

#[kio::test]
#[cfg(feature = "async")]
async fn requested_unused() {
	let mut broadcast = Info::new().produce().requests();
	let bc = broadcast.consume();

	// Subscribe to a track that doesn't exist yet, then serve it.
	let c1_fut = subscribe_pending!(bc, "unknown_track");
	let producer1 = broadcast.assert_request().accept(crate::track::Info::timed());
	let consumer1 = c1_fut.await.unwrap();

	// The producer should NOT be unused yet because there's a consumer.
	assert!(producer1.demand().wanted(), "track producer should be used");

	// A second subscriber reuses the live producer (fast path / dedup).
	let consumer2 = bc.track("unknown_track").unwrap().subscribe(None).await.unwrap();
	consumer2.assert_is_clone(&consumer1);

	drop(consumer1);
	assert!(producer1.demand().wanted(), "track producer should be used");

	drop(consumer2);
	assert!(
		!producer1.demand().wanted(),
		"track producer should be unused after all consumers are dropped"
	);

	// While the producer is still alive, re-subscribing to the same name reuses
	// it (no new request). This is what lets the relay linger upstream
	// subscriptions across transient consumer churn.
	let consumer3 = bc.track("unknown_track").unwrap().subscribe(None).await.unwrap();
	consumer3.assert_is_clone(&producer1.subscribe(None));
	broadcast.assert_no_request();
	drop(consumer3);

	// Aborting the producer closes its lookup entry; the next subscribe sees the
	// stale weak, evicts it, and creates a fresh request.
	producer1.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();

	let c4_fut = subscribe_pending!(bc, "unknown_track");
	let producer2 = broadcast.assert_request().accept(crate::track::Info::timed());
	let consumer4 = c4_fut.await.unwrap();
	drop(consumer4);
	assert!(
		!producer2.demand().wanted(),
		"new track producer should be unused after its consumer is dropped"
	);
}

/// Creating a track a consumer already requested fulfills that request: the
/// waiting subscriber resolves against the created producer, and no handler
/// ever sees the (now-taken) name. Without this the requester is stranded:
/// the name exists the moment the track does, so the queue entry could
/// never be served under it.
#[kio::test]
#[cfg(feature = "async")]
async fn create_track_fulfills_queued_request() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let bc = dynamic.consume();

	// Queue a request for a track that doesn't exist yet.
	let subscribing = subscribe_pending!(bc, "video");

	// The producer creates the track before any handler drains the queue.
	let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
	let mut sub = subscribing.await.expect("fulfilled by create_track");

	// The fulfilled subscription is live against this very producer.
	track.append_next().unwrap().finish().unwrap();
	sub.recv_group().await.expect("recv").expect("group");

	// The handler never sees the request; a fresh subscribe reuses the track.
	dynamic.assert_no_request();
	let again = bc.track("video").unwrap().subscribe(None).await.unwrap();
	again.assert_is_clone(&track.subscribe(None));
}

// Cloning a `Requests` and dropping the clone must not flip the handler
// count to zero. The relay's lite subscriber clones the
// dynamic per spawned subscribe; if Clone skipped the increment, the
// first finished subscribe would tear down the broadcast and any
// follow-up `track` would return `NotFound`.
#[test]
fn dynamic_clone_keeps_alive() {
	let broadcast = Info::new().produce().requests();
	let consumer = broadcast.consume();

	let clone = broadcast.clone();
	drop(clone);

	// Original handle is still live, so the request registers (stays pending)
	// instead of failing with NotFound.
	let _fut = subscribe_pending!(consumer, "track1");
}

/// Closing an unheld broadcast yields to a consumer handle, and to a track a reader
/// asked for before letting go, which no handler has taken yet. A handle minted from a
/// weak once it closes sees it closed, so it never holds a broadcast that is ending.
#[test]
fn close_unheld_yields_to_holders() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let weak = consumer.weak();
	assert!(producer.is_held());
	assert!(!producer.close_unheld(), "closed under a holder");

	let track = consumer.track("video").unwrap();
	drop(consumer);
	assert!(producer.is_held(), "a track handle holds its broadcast");
	let subscribing = track.subscribe(None);
	drop(track);
	drop(subscribing);
	assert!(!producer.is_held());
	assert!(!producer.close_unheld(), "closed under a track on its way");

	let request = dynamic.assert_request();
	drop(request);
	assert!(producer.close_unheld());
	assert!(weak.consume().is_closed());
	assert!(producer.close_unheld(), "closing twice is a no-op");
}

/// A reserved name nobody accepts is the parking case a publisher has to be able to
/// end. Ending the broadcast is where it does: `Consumer::track` answers
/// `Unroutable` for a name asked about after this point, so whoever asked earlier gets
/// the same answer instead of waiting on info that can never arrive.
#[kio::test]
#[cfg(feature = "async")]
async fn close_resolves_a_reserved_name() {
	let producer = Info::new().produce();
	let consumer = producer.consume();

	let _request = producer.reserve_track("track1").unwrap();
	let pending = subscribe_pending!(consumer, "track1");

	producer.close();
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// A request still queued for a handler is the same parking case reached from the
/// consumer side, so it ends the same way.
#[kio::test]
#[cfg(feature = "async")]
async fn close_resolves_a_queued_request() {
	let producer = Info::new().produce();
	let dynamic = producer.requests();
	let consumer = dynamic.consume();

	let pending = subscribe_pending!(consumer, "track1");

	producer.close();
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	drop(dynamic);
}

/// A queued request answers the same when the broadcast ends by its last handle
/// dropping, even when that handle is the `Requests` that would have served it.
#[kio::test]
#[cfg(feature = "async")]
async fn dropping_the_last_handle_resolves_a_queued_request() {
	let dynamic = Info::new().produce().requests();
	let consumer = dynamic.consume();

	let pending = subscribe_pending!(consumer, "track1");

	drop(dynamic);
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// A source that no longer names the identity that minted it takes no new track, even
/// from a handler that checks nothing: its request stream ends and every later request
/// answers `Unroutable`, while the track it accepted earlier runs on.
#[kio::test]
#[cfg(feature = "async")]
async fn a_lapsed_source_refuses_new_tracks() {
	let route = kio::Producer::new(());
	let producer = Info::new()
		.produce()
		.with_validity(RequestValidity::Route(route.consume()));
	let mut dynamic = producer.requests();
	let consumer = producer.consume();

	let pending = subscribe_pending!(consumer, "accepted");
	let served = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut accepted = pending.await.unwrap();
	let queued = subscribe_pending!(consumer, "queued");

	drop(route);
	assert!(matches!(dynamic.requested_track().await, Err(Error::Closed)));
	assert!(matches!(
		queued.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(matches!(
		consumer.track("later"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	served.append_next().unwrap().finish().unwrap();
	accepted.assert_group();
}

/// With a producer still alive, losing the last handler is not the broadcast ending:
/// the queued request fails as `Dropped`.
#[kio::test]
#[cfg(feature = "async")]
async fn dropping_the_last_handler_resolves_a_queued_request_dropped() {
	let producer = Info::new().produce();
	let dynamic = producer.requests();
	let consumer = dynamic.consume();

	let pending = subscribe_pending!(consumer, "track1");

	drop(dynamic);
	assert!(matches!(pending.await, Err(Error::Dropped)));
	producer.close();
}

/// A request a handler already took is the handler's to answer: it may be in flight
/// to a peer, and a retraction does not disturb subscriptions already in flight.
/// Whatever the handler decides still reaches the consumer.
#[kio::test]
#[cfg(feature = "async")]
async fn close_leaves_a_claimed_request_to_its_handler() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = dynamic.consume();

	let accepted = subscribe_pending!(consumer, "track1");
	let request = dynamic.requested_track().await.unwrap();
	let dropped = subscribe_pending!(consumer, "track2");
	let abandoned = dynamic.requested_track().await.unwrap();

	producer.close();
	assert!(
		accepted.poll_ok(&kio::Waiter::noop()).is_pending(),
		"close rejected a claimed request"
	);
	assert!(
		dropped.poll_ok(&kio::Waiter::noop()).is_pending(),
		"close rejected a claimed request"
	);

	let _track = request.accept(crate::track::Info::timed());
	assert!(accepted.await.is_ok(), "the handler's accept reaches the consumer");
	drop(abandoned);
	assert!(dropped.await.is_err(), "the handler dropping it rejects the consumer");
	drop(dynamic);
}

/// A reverse fetch can install the track metadata before the live request is
/// accepted, but it does not create a live publisher. Closing the broadcast
/// must still reject that name so an arrival-order subscriber does not park on
/// backfill that is deliberately absent from its queue.
#[kio::test]
#[cfg(feature = "async")]
async fn close_resolves_an_unaccepted_track_with_fetched_info() {
	let producer = Info::new().produce();
	let consumer = producer.consume();

	let request = producer.reserve_track("track1").unwrap();
	let dynamic = request.requests();
	let track = consumer.track("track1").unwrap();
	let pending_fetch = track.fetch_group(0, None);
	let fetch = dynamic.requested_fill_group().await.unwrap();
	let group = fetch
		.accept(crate::track::Info::timed())
		.unwrap()
		.expect("a fresh group");
	group.finish().unwrap();
	pending_fetch.await.unwrap();

	let mut subscriber = track.subscribe(None).await.unwrap();
	producer.close();
	assert!(matches!(
		subscriber.recv_group().await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	let stale = request.accept(crate::track::Info::timed());
	assert!(stale.append_next().is_err());
}

/// A staged track resolves no subscriber until it commits, and then with what was
/// written meanwhile.
#[kio::test]
#[cfg(feature = "async")]
async fn a_staged_track_resolves_subscribers_at_commit() {
	let producer = Info::new().produce();
	let request = producer.reserve_track("track1").unwrap();
	let track = producer.consume().track("track1").unwrap();
	let mut subscribing = std::pin::pin!(track.subscribe(None));
	assert!(futures_util::poll!(subscribing.as_mut()).is_pending());

	let mut staged = request.stage(crate::track::Info::timed());
	staged
		.write_frame(Frame::new(crate::Timestamp::ZERO, b"x".as_slice()))
		.unwrap();
	kio::clock::sim::yield_now().await;
	assert!(futures_util::poll!(subscribing.as_mut()).is_pending(), "still staged");

	let _track = staged.commit();
	let mut subscriber = subscribing.await.unwrap();
	assert_eq!(subscriber.recv_group().await.unwrap().unwrap().start, 0);
}

/// Dropping a staged track uncommitted rejects the request, so its subscribers fail
/// rather than wait on a track nobody will publish.
#[kio::test]
#[cfg(feature = "async")]
async fn dropping_a_staged_track_rejects_the_request() {
	let producer = Info::new().produce();
	let request = producer.reserve_track("track1").unwrap();
	let track = producer.consume().track("track1").unwrap();
	let subscribing = track.subscribe(None);

	let mut staged = request.stage(crate::track::Info::timed());
	staged
		.write_frame(Frame::new(crate::Timestamp::ZERO, b"x".as_slice()))
		.unwrap();
	drop(staged);
	assert!(matches!(subscribing.await, Err(Error::Dropped)));
}

/// Dropping a staged track uncommitted aborts a group still being written through it, so
/// its writer fails rather than fill a track nobody will read.
#[kio::test]
#[cfg(feature = "async")]
async fn dropping_a_staged_track_aborts_its_open_groups() {
	let producer = Info::new().produce();
	let request = producer.reserve_track("track1").unwrap();
	let staged = request.stage(crate::track::Info::timed());
	let mut group = staged.append_next().unwrap();
	drop(staged);
	let write = group.write_frame(Frame::new(crate::Timestamp::ZERO, b"x".as_slice()));
	assert!(matches!(write, Err(Error::Dropped)), "{write:?}");
}

/// Ending the broadcast doesn't cascade into a track someone is publishing: it keeps
/// its cache and its publisher decides when it ends. Only a new lookup is refused.
#[kio::test]
#[cfg(feature = "async")]
async fn close_spares_a_served_track() {
	let producer = Info::new().produce();
	let consumer = producer.consume();

	let track = producer.create_track("track1", crate::track::Info::timed()).unwrap();
	let mut subscriber = consumer.track("track1").unwrap().subscribe(None).await.unwrap();

	producer.close();
	assert!(matches!(
		consumer.track("track1"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	track.append_next().unwrap().finish().unwrap();
	subscriber.assert_group();
	let _track = track.finish().unwrap();
}

/// The publisher may still be holding the `track::Request` for a name the broadcast
/// just gave up on. Accepting it afterwards must not resurrect the track, or a
/// subscriber that was told `Unroutable` could be contradicted by a later one.
#[kio::test]
#[cfg(feature = "async")]
async fn close_leaves_a_stale_reservation_inert() {
	let producer = Info::new().produce();
	let consumer = producer.consume();

	let request = producer.reserve_track("track1").unwrap();
	let pending = subscribe_pending!(consumer, "track1");

	producer.close();
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	let track = request.accept(crate::track::Info::timed());
	assert!(track.append_next().is_err());
	let mut subscriber = track.subscribe(None);
	assert!(matches!(
		subscriber.recv_group().await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(consumer.track("track1").is_err());
}

/// Dropping a `track::Request` is not a verdict about the name, so it resolves as
/// `Dropped` (a handler lost to a crashed publisher or a dead transport), never as
/// `NotFound`. Only an explicit rejection may claim the track is absent.
#[kio::test]
#[cfg(feature = "async")]
async fn dropping_a_reserved_request_resolves_dropped() {
	let producer = Info::new().produce();
	let consumer = producer.consume();

	let request = producer.reserve_track("track1").unwrap();
	let pending = subscribe_pending!(consumer, "track1");

	drop(request);
	assert!(matches!(pending.await, Err(Error::Dropped)));
	producer.close();
}

/// `track::Request::reject` carries its reason the same way, which is what lets a
/// subscriber tell "no such track" from "the publisher went away".
#[kio::test]
#[cfg(feature = "async")]
async fn rejecting_a_reserved_request_carries_the_reason() {
	let producer = Info::new().produce();
	let consumer = producer.consume();

	let request = producer.reserve_track("track1").unwrap();
	let pending = subscribe_pending!(consumer, "track1");

	request.reject(Error::Stream(crate::StreamError::NotFound));
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	producer.close();
}

/// A request rejected with `NotFound` refuses as a name the broadcast has no track of: readers
/// fail with `NotFound`, and the refusal says so typed. Any other rejection is a failure.
#[test]
fn a_not_found_rejection_reads_as_absent() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let noop = kio::Waiter::noop();

	let absent = producer.reserve_track("absent").unwrap();
	let query = consumer.track("absent").unwrap().info();
	absent.reject(Error::Stream(crate::StreamError::NotFound));
	assert!(matches!(
		query.poll_ok(&noop),
		Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)))
	));
	assert!(query.refusal().is_some_and(|refusal| refusal.is_absent()));

	let rejected = producer.reserve_track("rejected").unwrap();
	let query = consumer.track("rejected").unwrap().info();
	rejected.reject(Error::Stream(crate::StreamError::NotSupported));
	assert!(matches!(
		query.poll_ok(&noop),
		Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)))
	));
	assert!(query.refusal().is_some_and(|refusal| !refusal.is_absent()));

	// Nothing serves a name with no handler, which a lookup knows at once.
	assert!(matches!(consumer.lookup("missing", false), Err(Unserved::Absent)));
	producer.close();
	assert!(matches!(consumer.lookup("missing", false), Err(Unserved::Ended)));
}

/// The interleave every unused-driven teardown has to survive: a wire subscriber
/// observes zero consumers, and a viewer looks the track up again before the
/// teardown commits. The returning viewer keeps the track alive, and once it
/// really does commit, the cancelled track is kept for the group it holds: a later viewer
/// drains it, then ends as the teardown left the track.
#[kio::test]
#[cfg(feature = "async")]
async fn an_idle_teardown_yields_to_a_returning_viewer() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", crate::track::Info::timed()).unwrap();

	// The unused wake a teardown acts on.
	assert!(!track.demand().wanted());

	// Demand returns in the gap before it commits.
	let viewer = consumer.track("video").unwrap().subscribe(None);
	let track = track
		.abort_unwanted(Error::Stream(crate::StreamError::Cancel))
		.expect_err("viewer keeps the track alive");

	// So the viewer holds a live track, not a cancelled one.
	assert!(!track.is_closed());
	let mut subscriber = viewer.await.unwrap();
	subscriber.assert_no_group();
	track.append_next().unwrap().finish().unwrap();
	assert!(subscriber.recv_group().await.unwrap().is_some());

	// Once the viewer really leaves, the same teardown commits. A fetch still reads the
	// group the track holds, and a live subscription drains it before ending cancelled.
	drop(subscriber);
	assert!(track.abort_unwanted(Error::Stream(crate::StreamError::Cancel)).is_ok());
	let kept = consumer.track("video").unwrap();
	assert_eq!(kept.fetch_group(0, None).await.unwrap().start, 0);
	let mut late = kept.subscribe(None).await.unwrap();
	assert_eq!(late.recv_group().await.unwrap().unwrap().start, 0);
	assert!(matches!(
		late.recv_group().await,
		Err(Error::Stream(crate::StreamError::Cancel))
	));

	producer.close();
}

/// A track whose producer left stays readable for what its cache holds while nothing could
/// serve its name anew: a late live reader drains it, then ends as the producer left it, cleanly
/// once finished and dropped otherwise, while a read reaching nothing it holds finds nothing.
#[kio::test]
#[cfg(feature = "async")]
async fn a_late_live_reader_drains_a_kept_track_to_its_end() {
	let producer = Info::new().produce();
	let consumer = producer.consume();

	let done = producer.create_track("done", crate::track::Info::timed()).unwrap();
	done.append_next().unwrap().finish().unwrap();
	drop(done.finish().unwrap());
	let mut late = consumer.track("done").unwrap().subscribe(None).await.unwrap();
	assert_eq!(late.recv_group().await.unwrap().unwrap().start, 0);
	assert!(late.recv_group().await.unwrap().is_none());

	let cut = producer.create_track("cut", crate::track::Info::timed()).unwrap();
	cut.append_next().unwrap().finish().unwrap();
	drop(cut);
	let mut late = consumer.track("cut").unwrap().subscribe(None).await.unwrap();
	assert_eq!(late.recv_group().await.unwrap().unwrap().start, 0);
	assert!(matches!(late.recv_group().await, Err(Error::Dropped)));

	// One reaching past every group held would only end on what was kept: it finds nothing, as a
	// relay resuming past the cut or a subscriber recovering skipped keys before lite-07 needs.
	let past =
		crate::track::Subscription::default().with_ranges([crate::track::Range::from(crate::track::Start::Time(1))]);
	assert!(matches!(
		consumer.track("cut").unwrap().subscribe(past).await,
		Err(Error::Stream(crate::StreamError::NotFound))
	));

	producer.close();
}

/// A kept track's newest finished group spans every time up to its end, as its `GROUP_END`
/// proves: a late read starting inside that span drains the group. One starting at the span's
/// end, as a relay resuming past the cut does, still finds nothing, and so does one placed at a
/// key inside it, as a subscriber recovering skipped keys before lite-07 asks, which reads from
/// that key on.
#[kio::test]
#[cfg(feature = "async")]
async fn a_late_time_start_inside_a_kept_group_s_span_drains_it() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("cut", kept_info()).unwrap();
	track.create_group(keyed(1000)).unwrap().finish_at(1400).unwrap();
	drop(track);

	let from = |time| {
		crate::track::Subscription::default().with_ranges([crate::track::Range::from(crate::track::Start::Time(time))])
	};
	let mut late = consumer.track("cut").unwrap().subscribe(from(1200)).await.unwrap();
	assert_eq!(late.recv_group().await.unwrap().unwrap().start, 1000);
	assert!(matches!(late.recv_group().await, Err(Error::Dropped)));

	let mut placed = from(1200);
	placed.placed.insert(0, 1200);
	for read in [from(1400), placed] {
		assert!(matches!(
			consumer.track("cut").unwrap().subscribe(read).await,
			Err(Error::Stream(crate::StreamError::NotFound))
		));
	}

	producer.close();
}

/// The race a safe drop closes: the publisher sees nobody wants the track, a reader looks
/// it up before the producer drops, and the drop hands that reader to a fresh request
/// rather than failing it. A lookup handle made before the drop reads the replacement on
/// its next request too.
#[kio::test]
#[cfg(feature = "async")]
async fn a_drop_hands_a_joining_reader_to_the_next_producer() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let handle = consumer.track("video").unwrap();

	let first = handle.subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut first = first.await.unwrap();
	track.append_next().unwrap().finish().unwrap();
	assert_eq!(first.recv_group().await.unwrap().unwrap().start, 0);
	drop(first);

	// The idle report the publisher acts on, then a reader joining before the drop.
	let mut demand = track.demand();
	assert!(!demand.wanted_changed().await.unwrap());
	let joined = consumer.track("video").unwrap().subscribe(None);
	drop((demand, track));

	let next = dynamic.assert_request().accept(crate::track::Info::timed());
	dynamic.assert_no_request();
	let mut joined = joined.await.unwrap();
	next.append_next().unwrap().finish().unwrap();
	let mut starts = Vec::new();
	while starts.last() != Some(&1) {
		starts.push(joined.recv_group().await.unwrap().unwrap().start);
	}

	let mut later = handle.subscribe(None).await.unwrap();
	next.append_next().unwrap().finish().unwrap();
	while later.recv_group().await.unwrap().unwrap().start != 2 {}
	dynamic.assert_no_request();
}

/// A renewal accepted with an info its reader doesn't hold aborts the track with `MalformedTrack`,
/// for the reader and the producer alike, and a later lookup asks for the track afresh.
#[kio::test]
#[cfg(feature = "async")]
async fn a_renewal_with_another_info_aborts_the_track() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	drop(first);
	let mut joined = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	drop(track);

	let compressed = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
	let next = dynamic.assert_request().accept(compressed.clone());
	assert!(matches!(next.append_next(), Err(Error::MalformedTrack)));
	assert!(matches!(joined.recv_group().await, Err(Error::MalformedTrack)));

	let later = consumer.track("video").unwrap().subscribe(None);
	let _fresh = dynamic.assert_request().accept(compressed.clone());
	assert_eq!(later.await.unwrap().info(), &compressed);
}

/// Creating a track whose renewal is still queued, with an info its reader doesn't hold,
/// replaces it: the reader ends as a conflicting accept ends it, and later ones read the new
/// track at once.
#[kio::test]
#[cfg(feature = "async")]
async fn creating_over_a_queued_renewal_with_another_info_replaces_it() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();

	let joined = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut joined = joined.await.unwrap();
	drop(track);

	let compressed = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
	let next = producer
		.create_track("video", compressed.clone())
		.expect("replaces the renewal");
	assert!(matches!(joined.recv_group().await, Err(Error::MalformedTrack)));
	dynamic.assert_no_request();

	let mut later = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(later.info(), &compressed);
	next.append_next().unwrap().finish().unwrap();
	assert_eq!(later.recv_group().await.unwrap().unwrap().start, 0);
}

/// A conflicting renewal also ends the unfinished groups its request filled before the
/// accept, so their readers read `MalformedTrack` instead of waiting on a writer nobody serves.
#[kio::test]
#[cfg(feature = "async")]
async fn a_conflicting_renewal_aborts_the_groups_its_request_filled() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	drop(first);
	let handle = consumer.track("video").unwrap();
	let _joined = handle.subscribe(None).await.unwrap();
	drop(track);

	let request = dynamic.assert_request();
	let fills = request.requests();
	let fetch = handle.fetch_group(5, None);
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	let mut group = fill.accept(5, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(crate::Timestamp::from_millis(5).unwrap(), b"a".as_slice()))
		.unwrap();
	let mut held = fetch.await.unwrap();
	assert!(held.read_frame().await.unwrap().is_some());

	let compressed = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
	let _next = request.accept(compressed);
	assert!(matches!(held.read_frame().await, Err(Error::MalformedTrack)));
	drop(group);
}

/// `create_track` with the info a queued renewal's reader holds fulfils it, so the reader
/// reads on.
#[kio::test]
#[cfg(feature = "async")]
async fn create_track_fulfils_a_renewal_with_the_same_info() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut reader = reader.await.unwrap();
	drop(track);

	let next = producer.create_track("video", crate::track::Info::timed()).unwrap();
	next.append_next().unwrap().finish().unwrap();
	assert_eq!(reader.recv_group().await.unwrap().unwrap().start, 0);
}

/// A renewal retires the outgoing producer's fill handler: its loop ends rather than taking a
/// fill meant for the next producer, and its writes no longer land. A fetch it never took
/// stays queued for the next producer's handler.
#[kio::test]
#[cfg(feature = "async")]
async fn a_renewal_retires_the_outgoing_fill_handler() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let _reader = reader.await.unwrap();
	track.append_next().unwrap().finish().unwrap();
	let old = track.requests();
	let fetching = consumer.track("video").unwrap();
	let early = kio::clock::sim::spawn(async move { fetching.fetch_group(7, None).await });
	// Queued, and taken by nobody before the producer drops.
	kio::clock::sim::yield_now().await;
	let waiting = old.requested_fill();
	drop(track);

	assert!(matches!(waiting.await, Ok(None)), "the old loop ends");
	// Taken before the accept, as a handler serving fetches does, so the queued one waits for it.
	let request = dynamic.assert_request();
	let fills = request.requests();
	let next = request.accept(crate::track::Info::timed());
	next.append_next().unwrap().finish().unwrap();
	next.append_next().unwrap().finish().unwrap();
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!(fill.start().group, 7, "the queued fetch carried over");
	fill.accept(7, None).unwrap().expect("a fresh group").finish().unwrap();
	drop(fill);
	assert_eq!(early.await.unwrap().unwrap().start, 7);

	assert!(
		matches!(old.requested_fill().await, Ok(None)),
		"the old handler takes none"
	);
	old.skip_groups(9..10);
	assert!(
		matches!(
			old.create_group(Frame::new(crate::Timestamp::from_millis(9).unwrap(), &b"x"[..])),
			Err(Error::Dropped)
		),
		"a retired handler writes nothing"
	);
	fills
		.create_group(Frame::new(crate::Timestamp::from_millis(9).unwrap(), &b"y"[..]))
		.expect("the retired handler's skip did not land")
		.finish()
		.unwrap();
}

/// A fill handler taken from a request ends with the request's rejection, rather than keeping
/// its track open and its loop waiting.
#[kio::test]
#[cfg(feature = "async")]
async fn a_rejected_request_ends_its_fill_handler() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let request = dynamic.assert_request();
	let fills = request.requests();
	let waiting = fills.requested_fill();
	request.reject(Error::Stream(crate::StreamError::NotFound));
	assert!(matches!(
		waiting.await,
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	assert!(reader.await.is_err());
}

/// A request dropped unanswered ends its waiting reader and the fill handler taken from it,
/// rather than leaving the track open for as long as the handler lives.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unanswered_request_ends_its_fill_handler() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let request = dynamic.assert_request();
	let fills = request.requests();
	let waiting = fills.requested_fill();
	drop(request);
	assert!(matches!(waiting.await, Ok(None)));
	assert!(reader.await.is_err());
}

/// A track `create_track` made to answer a queued renewal is still a created track: dropped
/// while read, it ends its readers as dropped rather than asking the handler again, even once
/// another reader refilled the renewal budget.
#[kio::test]
#[cfg(feature = "async")]
async fn a_created_track_answering_a_renewal_is_not_renewed() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut reader = reader.await.unwrap();
	drop(track);

	let created = producer.create_track("video", crate::track::Info::timed()).unwrap();
	created.append_next().unwrap().finish().unwrap();
	let mut joined = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	drop(created);
	dynamic.assert_no_request();
	for reader in [&mut reader, &mut joined] {
		loop {
			match reader.recv_group().await {
				Ok(Some(_)) => continue,
				result => break assert!(matches!(result, Err(Error::Dropped)), "{:?}", result.err()),
			}
		}
	}
}

/// `create_track` wakes a renewed track's reader once the broadcast unlocks, so an inline
/// executor can look the broadcast up again from the wake.
#[kio::test]
#[cfg(feature = "async")]
async fn create_track_wakes_a_renewed_reader_after_unlocking() {
	struct Reenter {
		consumer: Consumer,
		woken: std::sync::atomic::AtomicBool,
	}
	impl std::task::Wake for Reenter {
		fn wake(self: Arc<Self>) {
			let _ = self.consumer.track("other");
			self.woken.store(true, std::sync::atomic::Ordering::SeqCst);
		}
	}

	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut reader = reader.await.unwrap();
	drop(track);

	let reenter = Arc::new(Reenter {
		consumer: consumer.clone(),
		woken: false.into(),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(reenter.clone()));
	assert!(reader.poll_recv_group(&waiter).is_pending());
	let _next = producer.create_track("video", crate::track::Info::timed()).unwrap();
	assert!(reenter.woken.load(std::sync::atomic::Ordering::SeqCst));
}

/// `unique_track` minting a name a consumer already requested fulfils that request, and
/// wakes its subscriber only once the broadcast unlocks.
#[kio::test]
#[cfg(feature = "async")]
async fn unique_track_wakes_a_queued_subscriber_after_unlocking() {
	struct Reenter {
		consumer: Consumer,
		woken: std::sync::atomic::AtomicBool,
	}
	impl std::task::Wake for Reenter {
		fn wake(self: Arc<Self>) {
			let _ = self.consumer.track("other");
			self.woken.store(true, std::sync::atomic::Ordering::SeqCst);
		}
	}

	let producer = Info::new().produce();
	let _dynamic = producer.requests();
	let consumer = producer.consume();
	let pending = consumer.track("0.opus").unwrap().subscribe(None);

	let reenter = Arc::new(Reenter {
		consumer: consumer.clone(),
		woken: false.into(),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(reenter.clone()));
	assert!(pending.poll_ok(&waiter).is_pending());
	let track = producer.unique_track(".opus", crate::track::Info::timed());
	assert_eq!(track.name(), "0.opus");
	assert!(reenter.woken.load(std::sync::atomic::Ordering::SeqCst));
}

/// A reader that joined in the race and holds the group the producer left open reads that
/// group's end as superseded, as past a group gone old, then the next producer's group.
#[kio::test]
#[cfg(feature = "async")]
async fn a_joining_reader_moves_past_the_group_a_drop_left_open() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	drop(first);
	let mut open = track.append_next().unwrap();
	open.write_frame(Frame::new(crate::Timestamp::from_millis(0).unwrap(), b"a".as_slice()))
		.unwrap();

	let mut joined = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	let mut held = joined.recv_group().await.unwrap().unwrap();
	assert!(held.read_frame().await.unwrap().is_some());
	drop((track, open));

	assert!(matches!(
		held.read_frame().await,
		Err(Error::Stream(crate::StreamError::Old))
	));
	let next = dynamic.assert_request().accept(crate::track::Info::timed());
	next.append_next().unwrap().finish().unwrap();
	assert_eq!(joined.recv_group().await.unwrap().unwrap().start, 1);
}

/// A track nobody wants ends when its producer drops, and a later subscription asks for it
/// afresh. Kept for the group it holds, it ends dropped, so a reader joining it later never
/// takes the drop for a declared end; holding nothing, it ends cleanly, with no `Dropped` for
/// a handle still watching.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unwanted_drop_ends_dropped_only_while_kept() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();

	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	drop(reader.await.unwrap());
	track.append_next().unwrap().finish().unwrap();
	let open = track.append_next().unwrap();
	let demand = track.demand();
	drop(track);

	assert!(matches!(demand.closed().await, Err(Error::Dropped)));
	assert!(open.handle().is_aborted(), "nobody can finish the open group");
	dynamic.assert_no_request();
	let kept = consumer.track("video").unwrap();
	assert_eq!(kept.fetch_group(0, None).await.unwrap().start, 0);
	dynamic.assert_no_request();
	let _again = kept.subscribe(None);
	dynamic.assert_request();

	let reader = consumer.track("audio").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	drop(reader.await.unwrap());
	let open = track.append_next().unwrap();
	let demand = track.demand();
	drop(track);

	assert!(matches!(demand.closed().await, Ok(())));
	assert!(open.handle().is_aborted(), "nobody can finish the open group");
}

/// A group `key` holding one frame, on a track whose groups are named by their key.
#[cfg(feature = "async")]
fn keyed(key: u64) -> Frame {
	Frame::new(crate::Timestamp::unscaled(key), &b"a"[..])
}

/// A track dropped unfinished stays readable while its fill handler lives: a fetch below where
/// it was cut reads its cache or asks the handler, one past it finds nothing, and once the
/// handler leaves only what the cache holds is left to read.
#[kio::test]
#[cfg(feature = "async")]
async fn a_dropped_track_serves_history_below_its_edge() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", kept_info()).unwrap();
	let fills = track.requests();
	track.create_group(keyed(0)).unwrap().finish().unwrap();
	track.create_group(keyed(2)).unwrap().finish().unwrap();
	drop(track);

	let kept = consumer.track("video").unwrap();
	assert_eq!(kept.fetch_group(0, None).await.unwrap().start, 0);
	let missing = kept.fetch_group(1, None);
	let fill = fills.requested_fill().await.unwrap().expect("still serving history");
	let mut group = fill.accept(1, None).unwrap().expect("below the edge");
	group.write_frame(keyed(1)).unwrap();
	group.finish().unwrap();
	assert_eq!(missing.await.unwrap().start, 1);
	assert!(kept.fetch_group(3, None).await.is_err(), "past where it was cut");

	drop(fills);
	let kept = consumer.track("video").unwrap();
	assert_eq!(kept.fetch_group(2, None).await.unwrap().start, 2);
}

/// A released track's handler answers fills below the cut, but its other writes are refused.
/// Mirrored by the JS "a released track takes fills below its cut but no other writes from its handler".
#[kio::test]
#[cfg(feature = "async")]
async fn a_released_track_takes_fills_but_no_other_writes() {
	for finished in [false, true] {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_track("video", kept_info()).unwrap();
		let fills = track.requests();
		track.create_group(keyed(5)).unwrap().finish().unwrap();
		if finished {
			drop(track.finish().unwrap());
		} else {
			drop(track);
		}

		for key in [2, 5, 6] {
			assert!(matches!(fills.create_group(keyed(key)), Err(Error::Closed)));
			let info = crate::frame::Info {
				timestamp: crate::Timestamp::unscaled(key),
				size: 1,
			};
			assert!(matches!(fills.create_frame(info), Err(Error::Closed)));
		}

		// Nothing refused was cached, so the fetch still asks the handler, whose fill lands.
		let missing = consumer.track("video").unwrap().fetch_group(2, None);
		let fill = fills.requested_fill().await.unwrap().expect("still serving history");
		let mut group = fill.accept(2, None).unwrap().expect("below the cut");
		group.write_frame(keyed(2)).unwrap();
		group.finish().unwrap();
		assert_eq!(missing.await.unwrap().start, 2);
	}
}

/// A peer's read of a dropped track reaching far past where it was cut asks its handler only
/// for the history below the cut, so a store answering key by key never walks the rest, and
/// the read ends as the track did once that history is served.
#[kio::test]
#[cfg(feature = "async")]
async fn a_history_fill_stops_at_the_cut() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", kept_info()).unwrap();
	let fills = track.requests();
	track.create_group(keyed(2)).unwrap().finish().unwrap();
	drop(track);

	let mut read = crate::track::Subscription::default()
		.with_ranges([crate::track::Range::groups(0..=1_000_000).with_order(crate::track::Order::Ascending)]);
	read.placed.insert(0, 0);
	read.session = true;
	let mut reader = consumer.track("video").unwrap().subscribe(read).await.unwrap();
	assert_eq!(reader.recv_group().await.unwrap().unwrap().start, 2);
	assert!(reader.recv_group().now_or_never().is_none(), "waits on its history");
	let fill = fills.requested_fill().await.unwrap().expect("still serving history");
	assert_eq!((fill.start().group, fill.end()), (0, 2));
	fill.drop_groups(0..2);
	assert!(
		matches!(reader.recv_group().await, Err(Error::Dropped)),
		"asked past the cut instead of ending as the track did"
	);
	assert!(
		fills.requested_fill().now_or_never().is_none(),
		"nothing past the cut asked"
	);
}

/// A fill asked past the newest group while the track was live, as a store still recording
/// may answer, wants nothing at or past the edge its producer froze once it leaves.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fill_asked_live_stops_wanting_past_the_cut() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", kept_info()).unwrap();
	let fills = track.requests();
	track.create_group(keyed(2)).unwrap().finish().unwrap();

	let mut read = crate::track::Subscription::default()
		.with_ranges([crate::track::Range::groups(3..=1_000_000).with_order(crate::track::Order::Ascending)]);
	read.placed.insert(0, 3);
	read.session = true;
	let mut reader = consumer.track("video").unwrap().subscribe(read).await.unwrap();
	assert!(
		reader.recv_group().now_or_never().is_none(),
		"waits past the newest group"
	);
	let fill = fills.requested_fill().await.unwrap().expect("a fill");
	assert_eq!(fill.wanted(), Some(3));
	drop(track);
	assert_eq!(fill.wanted(), None, "wants nothing past the cut");
	// A handler stops serving the fill once it wants nothing.
	drop(fill);
	assert!(matches!(reader.recv_group().await, Err(Error::Dropped)));
}

/// A track whose superseded groups stay fresh, so its history stays readable.
#[cfg(feature = "async")]
fn kept_info() -> crate::track::Info {
	crate::track::Info::default().with_max_age(None)
}

/// A dropped track's fill handler stops serving its history once the broadcast closes.
#[kio::test]
#[cfg(feature = "async")]
async fn a_history_handler_exits_once_its_broadcast_closes() {
	let producer = Info::new().produce();
	let track = producer.create_track("video", kept_info()).unwrap();
	let fills = track.requests();
	track.create_group(keyed(0)).unwrap().finish().unwrap();
	drop(track);
	assert!(fills.requested_fill().now_or_never().is_none(), "still serving history");
	drop(producer);
	assert!(matches!(fills.requested_fill().await, Ok(None)));
}

/// A fetch of a dropped track's history, waiting on a fill its handler took, ends once the
/// broadcast closes, though the handler still holds the fill it can no longer write.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_on_a_taken_history_fill_ends_with_its_broadcast() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", kept_info()).unwrap();
	let fills = track.requests();
	track.create_group(keyed(2)).unwrap().finish().unwrap();
	drop(track);

	let fetching = consumer.track("video").unwrap();
	let missing = kio::clock::sim::spawn(async move { fetching.fetch_group(1, None).await });
	let fill = fills.requested_fill().await.unwrap().expect("still serving history");
	kio::clock::sim::yield_now().await;
	assert!(!missing.is_finished(), "waits on the fill");
	producer.close();
	let ended = kio::clock::timeout(std::time::Duration::from_secs(1), missing)
		.await
		.expect("still parked on a fill that can no longer land");
	assert!(matches!(ended.unwrap(), Err(Error::Dropped)));
	drop(fill);
}

/// Without a handler serving the broadcast, a live read of a track kept for its history reads
/// what it holds and then learns it was dropped, while a read bounded below where it was cut
/// ends cleanly.
#[kio::test]
#[cfg(feature = "async")]
async fn a_kept_track_ends_bounded_reads_cleanly_and_live_ones_dropped() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", kept_info()).unwrap();
	let _fills = track.requests();
	track.create_group(keyed(0)).unwrap().finish().unwrap();
	track.create_group(keyed(1)).unwrap().finish().unwrap();
	drop(track);

	let bounded = crate::track::Subscription::from(crate::track::Start::Oldest).with_end(2);
	let mut bounded = consumer.track("video").unwrap().subscribe(bounded).await.unwrap();
	let mut starts = Vec::new();
	while let Some(group) = bounded.recv_group().await.unwrap() {
		starts.push(group.start);
	}
	starts.sort();
	assert_eq!(starts, [0, 1], "every group below the edge, then a clean end");

	let mut live = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(live.recv_group().await.unwrap().unwrap().start, 1);
	assert!(matches!(live.recv_group().await, Err(Error::Dropped)));
}

/// With a handler serving the broadcast, a live read of a dropped track asks it for the track
/// anew, while a read bounded below where it was cut is still answered from what was kept.
#[kio::test]
#[cfg(feature = "async")]
async fn a_live_read_of_a_kept_track_asks_the_handler() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = producer.create_track("video", kept_info()).unwrap();
	let _fills = track.requests();
	track.create_group(keyed(0)).unwrap().finish().unwrap();
	drop(track);

	let bounded = crate::track::Subscription::from(crate::track::Start::Oldest).with_end(1);
	let mut bounded = consumer.track("video").unwrap().subscribe(bounded).await.unwrap();
	assert_eq!(bounded.recv_group().await.unwrap().unwrap().start, 0);
	assert!(bounded.recv_group().await.unwrap().is_none());
	dynamic.assert_no_request();

	let _live = consumer.track("video").unwrap().subscribe(None);
	dynamic.assert_request();
}

/// An exact bounded read naming every group it reads, as a lite-07 fetch does.
#[cfg(feature = "async")]
fn exact(start: u64, end: u64) -> crate::track::Subscription {
	let mut subscription = crate::track::Subscription::default().with_range(start..=end);
	subscription.placed.insert(0, start);
	subscription
}

/// A received copy kept for the groups it holds answers a read naming only groups it holds
/// whole, as a downstream relay's lite-07 fetch of them. It proves no gap, so a read reaching
/// a group it lacks, below where it was cut or past it, is upstream's, which the handler asks.
#[kio::test]
#[cfg(feature = "async")]
async fn a_received_copy_answers_only_reads_it_holds_whole() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let copy = dynamic.assert_request().accept(kept_info());
	copy.received();
	copy.create_group(keyed(0)).unwrap().finish().unwrap();
	copy.create_group(keyed(2)).unwrap().finish().unwrap();
	drop(reader.await.unwrap());
	drop(copy);

	let mut held = consumer.track("video").unwrap().subscribe(exact(2, 2)).await.unwrap();
	assert_eq!(held.recv_group().await.unwrap().unwrap().start, 2);
	assert!(held.recv_group().await.unwrap().is_none());
	assert_eq!(
		consumer
			.track("video")
			.unwrap()
			.fetch_group(0, None)
			.await
			.unwrap()
			.start,
		0
	);
	dynamic.assert_no_request();

	let _gap = consumer.track("video").unwrap().subscribe(exact(0, 2));
	dynamic.assert_request();
	let _past = consumer.track("video").unwrap().subscribe(exact(2, 3));
	dynamic.assert_request();
}

/// A lookup that found the track live joins it only while it stays so: one that closed in
/// between is looked up again, to be judged as a kept track for that read.
#[test]
#[cfg(feature = "async")]
fn a_join_racing_a_close_looks_the_track_up_again() {
	let producer = Info::new().produce();
	let track = producer.create_track("video", kept_info()).unwrap();
	track.create_group(keyed(0)).unwrap().finish().unwrap();
	let weak = track.weak();
	drop(track);
	assert!(weak.try_consume(None, false).is_none(), "found live, it closed since");
	assert!(weak.try_consume(None, true).is_some(), "found kept");
}

/// A track created under the name of one whose handler still serves its history replaces it,
/// and that history still ends with the broadcast.
#[kio::test]
#[cfg(feature = "async")]
async fn a_replaced_history_ends_with_its_broadcast() {
	let producer = Info::new().produce();
	let track = producer.create_track("video", kept_info()).unwrap();
	let fills = track.requests();
	track.create_group(keyed(0)).unwrap().finish().unwrap();
	drop(track);
	let replacement = producer.create_track("video", kept_info()).unwrap();
	assert!(fills.requested_fill().now_or_never().is_none(), "still serving history");
	producer.close();
	assert!(matches!(fills.requested_fill().await, Ok(None)));
	drop(replacement);
}

/// Creating a track under the name of one kept only for its history replaces it.
#[kio::test]
#[cfg(feature = "async")]
async fn creating_a_track_replaces_a_kept_one() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", kept_info()).unwrap();
	let _fills = track.requests();
	track.create_group(keyed(0)).unwrap().finish().unwrap();
	drop(track);

	let track = producer.create_track("video", kept_info()).unwrap();
	track.create_group(keyed(5)).unwrap().finish().unwrap();
	let mut live = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(live.recv_group().await.unwrap().unwrap().start, 5);
}

/// A track the producer created upfront is never asked for again, even with a handler alive:
/// a reader still holding it when it drops reads `Dropped`.
#[kio::test]
#[cfg(feature = "async")]
async fn a_created_track_dropped_while_read_is_not_requested_again() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
	let mut reader = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	drop(track);

	dynamic.assert_no_request();
	assert!(matches!(reader.recv_group().await, Err(Error::Dropped)));
}

/// A track created over a consumer's queued request fulfils it, yet is still upfront: dropping
/// it while read never asks the handler again.
#[kio::test]
#[cfg(feature = "async")]
async fn a_created_track_fulfilling_a_request_is_not_requested_again() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let subscribing = subscribe_pending!(consumer, "video");
	let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
	let mut reader = subscribing.await.unwrap();
	drop(track);

	dynamic.assert_no_request();
	assert!(matches!(reader.recv_group().await, Err(Error::Dropped)));
}

/// A track a handler served is asked for again when it drops while read, and the reader reads
/// on from the next producer.
#[kio::test]
#[cfg(feature = "async")]
async fn a_served_track_dropped_while_read_is_requested_again() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut reader = reader.await.unwrap();
	drop(track);

	let next = dynamic.assert_request().accept(crate::track::Info::timed());
	next.append_next().unwrap().finish().unwrap();
	assert_eq!(reader.recv_group().await.unwrap().unwrap().start, 0);
}

/// An unfinished track dropped after its broadcast closed sends a reader still holding it to
/// another route with `Unroutable`; one nobody reads closes cleanly.
#[kio::test]
#[cfg(feature = "async")]
async fn a_track_dropped_after_its_broadcast_closed_is_unroutable() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let wanted = producer.create_track("video", crate::track::Info::timed()).unwrap();
	let unwanted = producer.create_track("audio", crate::track::Info::timed()).unwrap();
	let idle = unwanted.demand();
	let mut reader = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	producer.close();
	drop((wanted, unwanted));

	assert!(matches!(
		reader.recv_group().await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(matches!(idle.closed().await, Ok(())));
}

/// The same holds for a datagram track: dropped after its broadcast closed, its reader reads
/// `Unroutable` rather than `Dropped`.
#[test]
fn a_datagram_track_dropped_after_its_broadcast_closed_is_unroutable() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_datagrams("video", datagram::Info::default()).unwrap();
	let mut reader = consumer.datagrams("video").unwrap();
	producer.close();
	drop(track);
	assert!(matches!(
		recv_datagram(&mut reader),
		Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)))
	));
}

/// Without a closed broadcast, a dropped datagram track ends its reader with `Dropped`.
#[test]
fn a_dropped_datagram_track_is_dropped() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_datagrams("video", datagram::Info::default()).unwrap();
	let mut reader = consumer.datagrams("video").unwrap();
	drop(track);
	assert!(matches!(recv_datagram(&mut reader), Poll::Ready(Err(Error::Dropped))));
}

/// With no handler to ask, a reader still holding a dropped track reads `Dropped`, as before,
/// and so does one holding only the group the producer left open.
#[kio::test]
#[cfg(feature = "async")]
async fn a_drop_nothing_can_request_again_fails_its_reader() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
	let mut reader = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	let mut open = track.append_next().unwrap();
	open.write_frame(Frame::new(crate::Timestamp::from_millis(0).unwrap(), b"a".as_slice()))
		.unwrap();
	let mut held = reader.recv_group().await.unwrap().unwrap();
	assert!(held.read_frame().await.unwrap().is_some());
	drop((track, open));
	assert!(matches!(held.read_frame().await, Err(Error::Dropped)));
	assert!(matches!(reader.recv_group().await, Err(Error::Dropped)));
}

/// A drop nothing can request again keeps the position its teardown found, so a replacement
/// route continues the group the producer left open rather than skip past it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refused_renewal_resumes_where_the_producer_stopped() {
	let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
	let handle = track.consume();
	let _reader = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	let mut open = track.append_next().unwrap();
	open.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
	open.write_frame(Frame::new(at(1), b"b".as_slice())).unwrap();
	drop((track, open));
	assert_eq!(
		handle.resume_position(),
		Some(crate::track::Position { group: 0, frame: 2 })
	);
}

/// A renewal queued for a handler that then refuses it still resumes where the producer
/// stopped, though the group it stopped in is gone.
#[kio::test]
#[cfg(feature = "async")]
async fn a_queued_renewal_refused_later_resumes_where_the_producer_stopped() {
	let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let handle = track.consume();
	let _reader = reader.await.unwrap();
	let mut open = track.append_next().unwrap();
	open.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
	open.write_frame(Frame::new(at(1), b"b".as_slice())).unwrap();
	drop((track, open));

	dynamic
		.assert_request()
		.reject(Error::Stream(crate::StreamError::Unroutable));
	assert_eq!(
		handle.resume_position(),
		Some(crate::track::Position { group: 0, frame: 2 })
	);
}

/// A renewal spends the budget its readers' joins refilled, however much its producer then
/// writes: dropping that producer while the same reader still reads ends it with `Dropped`
/// instead of asking again, so a handler failing each time cannot loop. Another reader joining
/// refills the budget for one more renewal.
#[kio::test]
#[cfg(feature = "async")]
async fn a_renewal_is_asked_for_again_only_after_a_reader_joins() {
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut reader = reader.await.unwrap();
	track.append_next().unwrap().finish().unwrap();
	drop(track);

	let next = dynamic.assert_request().accept(crate::track::Info::timed());
	next.append_next().unwrap().finish().unwrap();
	let mut joined = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	drop(next);

	let last = dynamic.assert_request().accept(crate::track::Info::timed());
	last.append_next().unwrap().finish().unwrap();
	drop(last);
	dynamic.assert_no_request();
	for reader in [&mut reader, &mut joined] {
		loop {
			match reader.recv_group().await {
				Ok(Some(_)) => continue,
				result => break assert!(matches!(result, Err(Error::Dropped)), "{:?}", result.err()),
			}
		}
	}

	// A lookup after that asks for the track afresh.
	let subscribing = subscribe_pending!(consumer, "video");
	let fresh = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut reader = subscribing.await.unwrap();
	fresh.append_next().unwrap().finish().unwrap();
	assert_eq!(reader.recv_group().await.unwrap().unwrap().start, 0);
}

/// A renewal's producer replaying fewer frames of the group its predecessor left open does
/// not move the resume back, before or after it drops.
#[kio::test]
#[cfg(feature = "async")]
async fn a_renewal_replaying_fewer_frames_keeps_the_resume() {
	let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
	let producer = Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(crate::track::Info::timed());
	let handle = track.consume();
	let _reader = reader.await.unwrap();
	let mut open = track.append_next().unwrap();
	open.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
	open.write_frame(Frame::new(at(1), b"b".as_slice())).unwrap();
	drop((track, open));

	let next = dynamic.assert_request().accept(crate::track::Info::timed());
	let mut again = next.create_empty(crate::group::Info { start: 0 }).unwrap();
	again.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
	let stopped = Some(crate::track::Position { group: 0, frame: 2 });
	assert_eq!(handle.resume_position(), stopped);
	drop((next, again));
	assert_eq!(handle.resume_position(), stopped);
}

#[test]
fn abort_unwanted_accepts_an_already_closed_track_with_consumers() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
	let _viewer = consumer.track("video").unwrap().subscribe(None);
	assert!(track.demand().is_wanted());
	track.clone().abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	assert!(!track.demand().is_wanted());
	assert!(track.abort_unwanted(Error::Stream(crate::StreamError::Cancel)).is_ok());
	producer.close();
}

fn recv_datagram(consumer: &mut datagram::Consumer) -> Poll<Result<Option<crate::datagram::Datagram>, Error>> {
	consumer.poll_recv(&kio::Waiter::noop())
}

fn received(consumer: &mut datagram::Consumer) -> u64 {
	match recv_datagram(consumer) {
		Poll::Ready(Ok(Some(datagram))) => datagram.timestamp.value(),
		other => panic!("expected a datagram, got {other:?}"),
	}
}

/// A datagram track shares no name with a stream track, and holds its own while live.
#[test]
fn datagram_tracks_are_a_namespace_apart() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	let _track = producer.create_track("audio", crate::track::Info::timed()).unwrap();
	let mut datagrams = producer.create_datagrams("audio", datagram::Info::default()).unwrap();
	assert!(producer.create_datagrams("audio", datagram::Info::default()).is_none());

	let mut reader = consumer.datagrams("audio").unwrap();
	datagrams
		.write(crate::datagram::Datagram::new(crate::Timestamp::unscaled(0), "x"))
		.unwrap();
	assert_eq!(received(&mut reader), 0);

	// Once it ends, the name is free again, and a reader no longer joins it.
	datagrams.finish();
	assert!(matches!(recv_datagram(&mut reader), Poll::Ready(Ok(None))));
	assert!(matches!(
		consumer.datagrams("audio"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	let _ = producer.create_datagrams("audio", datagram::Info::default()).unwrap();
}

/// A datagram track nothing publishes is asked of a handler, once however many readers
/// want it, and the handler's answer reaches them all.
#[test]
fn a_datagram_request_resolves_with_its_answer() {
	let producer = Info::new().produce();
	let consumer = producer.consume();
	assert!(matches!(
		consumer.datagrams("audio"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));

	let mut handler = producer.requests().datagrams();
	let requested = |handler: &mut DatagramRequests| handler.poll_requested(&kio::Waiter::noop());
	let mut first = consumer.datagrams("audio").unwrap();
	let mut second = consumer.datagrams("audio").unwrap();
	assert!(first.poll_info(&kio::Waiter::noop()).is_pending());
	let Poll::Ready(Ok(request)) = requested(&mut handler) else {
		panic!("expected a request");
	};
	assert!(requested(&mut handler).is_pending(), "the readers share one request");
	assert_eq!(request.name(), "audio");

	let info = datagram::Info::default().with_priority(2);
	let mut served = request.accept(info);
	assert!(matches!(second.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(got)) if got == info));
	served
		.write(crate::datagram::Datagram::new(crate::Timestamp::unscaled(0), "x"))
		.unwrap();
	assert_eq!(received(&mut first), 0);
	assert_eq!(received(&mut second), 0);

	let mut refused = consumer.datagrams("video").unwrap();
	let Poll::Ready(Ok(request)) = requested(&mut handler) else {
		panic!("expected a request");
	};
	request.reject(Error::Stream(crate::StreamError::NotFound));
	assert!(matches!(
		recv_datagram(&mut refused),
		Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)))
	));
}

#[test]
fn create_datagrams_fulfills_a_queued_request() {
	let producer = Info::new().produce();
	let mut handler = producer.requests().datagrams();
	let mut reader = producer.consume().datagrams("audio").unwrap();

	let info = datagram::Info::default().with_priority(2);
	let mut datagrams = producer.create_datagrams("audio", info).unwrap();
	assert!(matches!(reader.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(got)) if got == info));
	datagrams
		.write(crate::datagram::Datagram::new(crate::Timestamp::unscaled(0), "x"))
		.unwrap();
	assert_eq!(received(&mut reader), 0);
	assert!(handler.poll_requested(&kio::Waiter::noop()).is_pending());
}

/// Closing the broadcast refuses its queued datagram requests and every later one, and
/// ends its handlers.
#[test]
fn close_refuses_datagram_requests() {
	let producer = Info::new().produce();
	let mut handler = producer.requests().datagrams();
	let consumer = producer.consume();
	let mut queued = consumer.datagrams("audio").unwrap();

	producer.close();
	assert!(matches!(
		recv_datagram(&mut queued),
		Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)))
	));
	assert!(matches!(
		consumer.datagrams("audio"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(matches!(
		handler.poll_requested(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Closed))
	));
}

/// A request whose readers all left is withdrawn, so a handler that never polls holds
/// only the requests someone still waits for.
#[test]
fn a_datagram_request_nobody_waits_for_is_withdrawn() {
	let producer = Info::new().produce();
	let _handler = producer.requests().datagrams();
	let consumer = producer.consume();
	for name in ["a", "b", "c", "d"] {
		let left = consumer.datagrams(name).unwrap();
		drop(left);
	}
	let mut waiting = consumer.datagrams("e").unwrap();
	assert_eq!(producer.state.lock().datagram_requests.len(), 1);
	assert!(recv_datagram(&mut waiting).is_pending());
	// A withdrawn name is asked for afresh.
	let _again = consumer.datagrams("a").unwrap();
	assert_eq!(producer.state.lock().datagram_requests.len(), 2);
}

/// Losing the last datagram handler drops the requests it never took, and readers find
/// nothing to ask after.
#[test]
fn dropping_the_datagram_handler_drops_its_queue() {
	let producer = Info::new().produce();
	let handler = producer.requests().datagrams();
	let consumer = producer.consume();
	let mut queued = consumer.datagrams("audio").unwrap();

	drop(handler.clone());
	assert!(recv_datagram(&mut queued).is_pending(), "a clone still handles it");
	drop(handler);
	assert!(matches!(recv_datagram(&mut queued), Poll::Ready(Err(Error::Dropped))));
	assert!(matches!(
		consumer.datagrams("audio"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
}

#[cfg(debug_assertions)]
#[test]
fn reuse_reports_conflicts_without_rejecting_writes() {
	let frame = |key, bytes: &'static str| Frame::new(crate::Timestamp::unscaled(key), bytes);
	let broadcast = Info::new().produce();
	let events = crate::test_tracing::capture(tracing::Level::ERROR, || {
		let track = broadcast.create_track("audio", None).unwrap();
		track.append_group(frame(7, "a")).unwrap().finish().unwrap();
		drop(track);

		let replay = broadcast.reserve_track("audio").unwrap().accept(None);
		replay
			.requests()
			.create_group(frame(1, "old"))
			.unwrap()
			.finish()
			.unwrap();
		replay.append_group(frame(7, "a")).unwrap().finish().unwrap();
		replay.append_group(frame(8, "b")).unwrap().finish().unwrap();
		drop(replay.finish().unwrap());

		let restart = broadcast.create_track("audio", None).unwrap();
		restart.append_group(frame(7, "a")).unwrap().finish().unwrap();
		restart.append_group(frame(8, "changed")).unwrap().finish().unwrap();
		restart
			.requests()
			.create_group(frame(9, "past"))
			.unwrap()
			.finish()
			.unwrap();
		restart.append_group(frame(10, "later")).unwrap().finish().unwrap();
		drop(restart);

		let mut requests = broadcast.requests();
		let _reader = broadcast.consume().track("audio").unwrap().subscribe(None);
		let _changed = requests.assert_request().accept(track::Info::timed());
	});
	assert_eq!(events.len(), 4, "{events:?}");
	assert!(events[0].contains("before the last group"));
	assert!(events[1].contains("first frame changed"));
	assert!(events[2].contains("declared end"));
	assert!(events[3].contains("track info changed"));
}

#[cfg(debug_assertions)]
#[test]
fn reuse_is_local_and_evicts_the_least_recent_name() {
	let events = crate::test_tracing::capture(tracing::Level::ERROR, || {
		let broadcast = Info::new().produce();
		for i in 0..256 {
			drop(broadcast.create_track(i.to_string(), None).unwrap());
		}
		drop(broadcast.create_track("0", None).unwrap());
		drop(broadcast.create_track("new", None).unwrap());
		drop(broadcast.create_track("1", track::Info::timed()).unwrap());
		drop(broadcast.create_track("0", track::Info::timed()).unwrap());

		let source = SourceGuard::new(Info::new().produce(), true);
		drop(source.create_track("remote", None).unwrap());
		drop(source.create_track("remote", track::Info::timed()).unwrap());
	});
	assert_eq!(events.len(), 1, "{events:?}");
	assert!(events[0].contains("track=0 "));
}

#[cfg(debug_assertions)]
#[test]
fn reuse_checks_only_committed_streamed_first_frames() {
	let broadcast = Info::new().produce();
	let publish = || broadcast.create_track("video", None).unwrap();
	// Cross a storage segment so a whole replay hashes the same as a chain.
	let prefix = vec![0; if cfg!(miri) { 1 } else { crate::frame::SEGMENT }];
	let stream = |track: &track::Producer, key| {
		track
			.append_frame(crate::frame::Info {
				timestamp: crate::Timestamp::unscaled(key),
				size: prefix.len() as u64 + 1,
			})
			.unwrap()
	};
	let events = crate::test_tracing::capture(tracing::Level::ERROR, || {
		let track = publish();
		let mut first = stream(&track, 7);
		first.write(&prefix).unwrap();
		first.write("b").unwrap();
		first.finish().unwrap().finish().unwrap();
		stream(&track, 9).abort();
		assert!(stream(&track, 10).finish().is_err());
		drop(track);

		let mut bytes = prefix.clone();
		bytes.push(b'c');
		publish()
			.append_group(Frame::new(crate::Timestamp::unscaled(7), bytes))
			.unwrap()
			.finish()
			.unwrap();
	});
	assert_eq!(events.len(), 1, "{events:?}");
	assert!(events[0].contains("first frame changed"));

	let events = crate::test_tracing::capture(tracing::Level::ERROR, || {
		let mut bytes = prefix.clone();
		bytes.push(b'b');
		publish()
			.append_group(Frame::new(crate::Timestamp::unscaled(7), bytes))
			.unwrap()
			.finish()
			.unwrap();
		let track = publish();
		stream(&track, 5).abort();
		let mut changed = stream(&track, 7);
		changed.write(&prefix).unwrap();
		changed.write("d").unwrap();
		changed.finish().unwrap().finish().unwrap();
	});
	assert_eq!(events.len(), 1, "{events:?}");
	assert!(events[0].contains("first frame changed"));
}

#[cfg(debug_assertions)]
#[test]
fn reuse_reports_one_rewind_per_publication() {
	let broadcast = Info::new().produce();
	let events = crate::test_tracing::capture(tracing::Level::ERROR, || {
		for keys in [&[7][..], &[1, 2, 3], &[4, 5]] {
			let track = broadcast.create_track("audio", None).unwrap();
			for &key in keys {
				track
					.append_group(Frame::new(crate::Timestamp::unscaled(key), "a"))
					.unwrap()
					.finish()
					.unwrap();
			}
		}
	});
	assert_eq!(events.len(), 2, "{events:?}");
	assert!(events.iter().all(|event| event.contains("before the last group")));
}

#[kio::test]
async fn viewer_lag_excludes_metadata_sharing_a_payload_cache() {
	let registry = stats::Registry::new(Default::default());
	let session = registry
		.tier(Default::default())
		.session(stats::SessionInfo::new(crate::Path::empty()))
		.with_peer_acks(true);
	let broadcast = Info::new().produce();
	let video = broadcast.create_track("video", track::Info::timed()).unwrap();
	let mut consumer = broadcast.consume();
	consumer.stats = session.egress(crate::Path::from_static("live"));
	let _meta = consumer.track_meta("video").unwrap().subscribe(None).await.unwrap();
	let _payload = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	let _group = video
		.append_group(Frame::new(crate::Timestamp::ZERO, vec![0; 10]))
		.unwrap();
	let mut report = stats::Report::default();
	registry.report(&mut report, kio::clock::now());
	let traffic = report.traffic[0].publisher;
	assert_eq!((traffic.active_broadcasts(), traffic.active_subscriptions()), (1, 2));
	assert_eq!(traffic.lag.total(), 10);
}

/// A broadcast whose handler serves metadata copies apart, with its handler.
#[cfg(feature = "async")]
fn separate() -> (Producer, Requests) {
	let broadcast = Info::new().produce();
	broadcast.serve_meta();
	let requests = broadcast.requests();
	(broadcast, requests)
}

/// A timed track whose superseded groups stay fresh.
#[cfg(feature = "async")]
fn timed() -> track::Info {
	kept_info().with_timescale(crate::Timescale::MILLI)
}

/// Write a group at `at` of one frame as large as `at`, so a header names its group.
#[cfg(feature = "async")]
fn write_at(track: &track::Producer, at: u64) {
	track
		.append_group(Frame::new(
			crate::Timestamp::from_millis(at).unwrap(),
			vec![0; at as usize],
		))
		.unwrap()
		.finish()
		.unwrap();
}

#[cfg(feature = "async")]
fn at(ms: u64) -> crate::frame::Info {
	crate::frame::Info {
		timestamp: crate::Timestamp::from_millis(ms).unwrap(),
		size: ms,
	}
}

/// The start of the next group and its first frame's size, as a metadata reader reads them.
#[cfg(feature = "async")]
async fn header(reader: &mut crate::meta::Subscriber) -> (u64, u64) {
	let mut group = reader.recv_group().await.unwrap().unwrap();
	let frame = group.next_header().await.unwrap().unwrap();
	(group.start, frame.size)
}

/// The history from `start` through `end`.
#[cfg(feature = "async")]
fn between(start: u64, end: u64) -> track::Subscription {
	track::Subscription::default().with_ranges([track::Range::from(track::Start::Time(start)).with_end(end)])
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_created_track_shares_its_payload_with_metadata_readers() {
	let (broadcast, mut requests) = separate();
	let unique = broadcast.unique_track(".video", timed());
	let created = broadcast.create_track("video", timed()).unwrap();
	for track in [created, unique] {
		write_at(&track, 10);
		let consumer = broadcast.consume();
		let mut reader = consumer.meta(track.name()).unwrap().subscribe(None).await.unwrap();
		assert_eq!(header(&mut reader).await, (10, 10));
		let mut lazy = consumer.track_meta(track.name()).unwrap();
		assert_eq!(lazy.info().await.unwrap(), timed());
		assert_eq!(lazy.fetch_group(10, None).await.unwrap().start, 10);
		assert_eq!(lazy.largest().await.unwrap().group, 10);
	}
	requests.assert_no_request();
}

/// A metadata reader in key order learns how far the track reaches before reading up to there.
#[kio::test]
#[cfg(feature = "async")]
async fn an_ordered_metadata_reader_reports_the_largest_location() {
	let broadcast = Info::new().produce();
	let track = broadcast.create_track("video", timed()).unwrap();
	write_at(&track, 10);
	write_at(&track, 20);
	let meta = broadcast.consume().meta("video").unwrap();
	let mut reader = meta.subscribe(between(0, 100)).await.unwrap().ordered();
	assert_eq!(reader.largest().await.unwrap().group, 20);
	for start in [10, 20] {
		assert_eq!(reader.next_group().await.unwrap().unwrap().start, start);
	}
	write_at(&track, 30);
	assert_eq!(reader.largest().await.unwrap().group, 30);
	let _ended = track.finish().unwrap();
	assert_eq!(reader.largest().await, None);
}

/// Without a handler, a created track still answers metadata readers and any other name is absent.
#[kio::test]
#[cfg(feature = "async")]
async fn a_created_track_serves_metadata_without_a_handler() {
	let broadcast = Info::new().produce();
	broadcast.serve_meta();
	let track = broadcast.create_track("video", timed()).unwrap();
	write_at(&track, 10);
	let consumer = broadcast.consume();
	let mut reader = consumer.meta("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(header(&mut reader).await, (10, 10));
	assert!(matches!(consumer.lookup("audio", true), Err(Unserved::Absent)));

	// Dropped unfinished, it keeps what it holds for them too.
	drop(reader);
	drop(track);
	let mut late = consumer.meta("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(header(&mut late).await, (10, 10));
	let kept = consumer.track_meta("video").unwrap();
	assert_eq!(kept.fetch_group(10, None).await.unwrap().start, 10);
	assert!(matches!(
		kept.fetch_group(11, None).await,
		Err(Error::Stream(crate::StreamError::NotFound))
	));
}

#[kio::test]
#[cfg(feature = "async")]
async fn metadata_readers_wait_for_a_reservation() {
	for listed in [true, false] {
		let (broadcast, mut requests) = separate();
		let reserved = match listed {
			true => broadcast.reserve_track("video"),
			false => broadcast.reserve_unlisted_track("video"),
		}
		.unwrap();
		let mut pending = broadcast.consume().meta("video").unwrap().subscribe(None);
		assert!(kio::Task::poll(&mut *pending, &kio::Waiter::noop()).is_pending());
		requests.assert_no_request();
		let track = reserved.accept(timed());
		write_at(&track, 10);
		assert_eq!(header(&mut pending.await.unwrap()).await, (10, 10));
		requests.assert_no_request();
	}
}

/// A handle picks its copy on each use, so one from before the track exists shares it, and one from
/// while it lived asks the handler once it is gone.
#[kio::test]
#[cfg(feature = "async")]
async fn a_lazy_metadata_handle_follows_the_track() {
	let (broadcast, mut requests) = separate();
	let lazy = broadcast.consume().meta("video").unwrap();
	let track = broadcast.create_track("video", timed()).unwrap();
	write_at(&track, 10);
	assert_eq!(header(&mut lazy.subscribe(None).await.unwrap()).await, (10, 10));
	requests.assert_no_request();
	drop(track);
	let _live = lazy.subscribe(None);
	assert!(requests.assert_request().meta());
}

/// Creating a track serves every metadata reader whose request no handler took, whether or not a
/// payload reader waits beside them.
#[kio::test]
#[cfg(feature = "async")]
async fn creating_a_track_takes_over_queued_metadata_requests() {
	for beside in [false, true] {
		let (broadcast, mut requests) = separate();
		let consumer = broadcast.consume();
		let lazy = consumer.track_meta("video").unwrap();
		let mut sub = consumer.meta("video").unwrap().subscribe(None);
		let info = lazy.info();
		// Made from the request itself, before anything answered it.
		let mut instance = info.track();
		let fetch = lazy.fetch_group(10, None);
		let gone = lazy.subscribe(None);
		let payload = beside.then(|| consumer.track("video").unwrap().subscribe(None));
		assert!(kio::Task::poll(&mut *sub, &kio::Waiter::noop()).is_pending());
		drop(gone);

		let track = broadcast.create_track("video", timed()).unwrap();
		write_at(&track, 10);
		assert_eq!(info.await.unwrap(), timed());
		assert_eq!(fetch.await.unwrap().start, 10);
		// Changed after the track took it over, before the reader saw it.
		sub.update(track::Subscription::default().prioritized(7)).unwrap();
		assert_eq!(track.subscription().unwrap().ranges[0].priority, 7);
		let mut sub = sub.await.unwrap();
		assert_eq!(header(&mut sub).await, (10, 10));
		assert_eq!(instance.largest().await.unwrap().group, 10);
		if let Some(payload) = payload {
			let mut group = payload.await.unwrap().recv_group().await.unwrap().unwrap();
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload.len(), 10);
		}
		write_at(&track, 20);
		assert_eq!(header(&mut sub).await, (20, 20));

		// Its readers are the track's demand, and leave with it.
		assert!(track.demand().wanted());
		drop((sub, lazy, instance));
		assert!(!track.demand().wanted());
		requests.assert_no_request();
	}
}

/// A reader woken by the hand-over reads the track, rather than an error.
#[kio::test]
#[cfg(feature = "async")]
async fn a_parked_metadata_reader_wakes_on_the_created_track() {
	let (broadcast, _requests) = separate();
	let consumer = broadcast.consume();
	let _payload = consumer.track("video").unwrap().subscribe(None);
	let lazy = consumer.track_meta("video").unwrap();
	let (sub, info, fetch) = (lazy.subscribe(None), lazy.info(), lazy.fetch_group(10, None));
	let create = async {
		kio::clock::sleep(std::time::Duration::from_secs(1)).await;
		let track = broadcast.create_track("video", timed()).unwrap();
		write_at(&track, 10);
		track
	};
	let (sub, info, fetch, _track) = futures_util::future::join4(sub, info, fetch, create).await;
	assert_eq!(sub.unwrap().recv_group().await.unwrap().unwrap().start, 10);
	assert_eq!(info.unwrap(), timed());
	assert_eq!(fetch.unwrap().start, 10);
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_live_payload_track_leaves_metadata_to_its_handler() {
	let (broadcast, mut requests) = separate();
	let consumer = broadcast.consume();
	let _payload = consumer.track("video").unwrap().subscribe(None);
	let request = requests.assert_request();
	assert!(!request.meta());
	let _track = request.accept(timed());
	let pending = consumer.meta("video").unwrap().subscribe(None);
	assert!(broadcast.create_track("video", timed()).is_none());
	let request = requests.assert_request();
	assert!(request.meta());
	let copy = request.accept(timed());
	copy.append_header(at(30)).unwrap().finish().unwrap();
	assert_eq!(header(&mut pending.await.unwrap()).await, (30, 30));
}

/// A name served on request keeps its copies apart, also once its producers are renewed.
#[kio::test]
#[cfg(feature = "async")]
async fn a_requested_track_keeps_its_metadata_apart() {
	let (broadcast, mut requests) = separate();
	let _created = broadcast.create_track("audio", timed()).unwrap();
	let consumer = broadcast.consume();
	let payload = consumer.track("video").unwrap().subscribe(None);
	let meta = consumer.meta("video").unwrap().subscribe(None);
	let mut serve = |at_ms: u64| {
		let (first, second) = (requests.assert_request(), requests.assert_request());
		requests.assert_no_request();
		let (request, metadata) = match first.meta() {
			false => (first, second),
			true => (second, first),
		};
		assert!(!request.meta() && metadata.meta());
		let (track, copy) = (request.accept(timed()), metadata.accept(timed()));
		write_at(&track, at_ms);
		copy.append_header(at(at_ms + 1)).unwrap().finish().unwrap();
		(track, copy)
	};
	let served = serve(10);
	let (mut payload, mut meta) = (payload.await.unwrap(), meta.await.unwrap());
	assert_eq!(payload.recv_group().await.unwrap().unwrap().start, 10);
	assert_eq!(header(&mut meta).await, (11, 11));
	// Dropped while read, each copy is asked for again as what it was.
	drop(served);
	let _renewed = serve(20);
	assert_eq!(payload.recv_group().await.unwrap().unwrap().start, 20);
	assert_eq!(header(&mut meta).await, (21, 21));
}

/// A track created over a queued payload renewal is a created one, though its entry was the handler's.
#[kio::test]
#[cfg(feature = "async")]
async fn a_track_created_over_a_renewal_shares_its_payload() {
	let (broadcast, mut requests) = separate();
	let consumer = broadcast.consume();
	let payload = consumer.track("video").unwrap().subscribe(None);
	let served = requests.assert_request().accept(timed());
	let mut payload = payload.await.unwrap();
	drop(served);

	let track = broadcast.create_track("video", timed()).unwrap();
	write_at(&track, 10);
	let mut meta = consumer.meta("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(header(&mut meta).await, (10, 10));
	assert_eq!(payload.recv_group().await.unwrap().unwrap().start, 10);
	requests.assert_no_request();
}

/// A metadata copy waiting for renewal holds groups of headers alone, so its readers end rather
/// than read the created track's payload into them, and ask again.
#[kio::test]
#[cfg(feature = "async")]
async fn creating_a_track_ends_a_queued_metadata_renewal() {
	for beside in [false, true] {
		let (broadcast, mut requests) = separate();
		let consumer = broadcast.consume();
		let pending = consumer.meta("video").unwrap().subscribe(None);
		let copy = requests.assert_request().accept(timed());
		copy.append_header(at(5)).unwrap().finish().unwrap();
		let mut reader = pending.await.unwrap();
		assert_eq!(header(&mut reader).await, (5, 5));
		let _payload = beside.then(|| consumer.track("video").unwrap().subscribe(None));
		drop(copy);

		let track = broadcast.create_track("video", timed()).unwrap();
		write_at(&track, 10);
		assert!(matches!(reader.recv_group().await, Err(Error::Dropped)));
		let mut again = consumer.meta("video").unwrap().subscribe(None).await.unwrap();
		assert_eq!(header(&mut again).await, (10, 10));
		requests.assert_no_request();
	}
}

/// A finished track still held serves every metadata read, and a dropped one those it answers
/// payload readers, leaving the rest to the handler.
#[kio::test]
#[cfg(feature = "async")]
async fn a_dropped_created_track_answers_metadata_as_payload() {
	for finished in [true, false] {
		let (broadcast, mut requests) = separate();
		let mut track = broadcast.create_track("video", timed()).unwrap();
		write_at(&track, 10);
		write_at(&track, 20);
		let lazy = broadcast.consume().track_meta("video").unwrap();
		if finished {
			track.finish_at(track::Position::group(21)).unwrap();
			let mut live = lazy.subscribe(None).await.unwrap();
			assert_eq!(live.recv_group().await.unwrap().unwrap().start, 20);
			assert!(live.recv_group().await.unwrap().is_none());
			assert_eq!(lazy.fetch_group(10, None).await.unwrap().start, 10);
			requests.assert_no_request();
		}
		drop(track);

		assert_eq!(lazy.fetch_group(10, None).await.unwrap().start, 10);
		let mut history = lazy.subscribe(between(10, 19)).await.unwrap();
		assert_eq!(history.recv_group().await.unwrap().unwrap().start, 10);
		requests.assert_no_request();

		// A live join and the groups past the cut are the handler's.
		let _live = lazy.subscribe(None);
		assert!(requests.assert_request().meta());
		if !finished {
			let _past = lazy.fetch_group(21, None);
			assert!(requests.assert_request().meta());
		}
	}
}

/// The payload readers left before the track was created: the metadata reader still waiting is its
/// demand at once, and learns that an empty track dropped unfinished.
#[kio::test]
#[cfg(feature = "async")]
async fn a_metadata_reader_outlives_the_payload_request_beside_it() {
	let (broadcast, _requests) = separate();
	let consumer = broadcast.consume();
	// A handle kept on the payload request still reads the track that answered it.
	let kept = consumer.track("video").unwrap().info().track();
	let meta = consumer.meta("video").unwrap().subscribe(None);
	let track = broadcast.create_track("video", timed()).unwrap();
	assert!(track.subscription().is_some());
	drop(kept.subscribe(None).await.unwrap());
	drop(track);
	assert!(matches!(
		meta.await.unwrap().recv_group().await,
		Err(crate::Error::Dropped)
	));
}
