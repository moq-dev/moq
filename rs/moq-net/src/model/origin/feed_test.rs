use super::*;
use proptest::prelude::*;

fn key(prefix: &str) -> FeedKey {
	FeedKey {
		prefix: Path::new(prefix).unwrap(),
		exclude: Hop::UNKNOWN,
		hidden: false,
	}
}

/// An origin whose updates are never held, so every change is due at once.
fn origin() -> Producer {
	Config {
		update_hold: Duration::ZERO,
		..Config::from(Hop::new(1).unwrap())
	}
	.produce()
}

fn drain(feed: &mut Feed) -> Vec<(RouteKind, String)> {
	std::iter::from_fn(|| feed.try_next())
		.map(|event| (event.kind, event.announce.prefix.to_string()))
		.collect()
}

fn cursors(origin: &Producer) -> usize {
	origin.consume().shared.lock().cursors.len()
}

#[test]
fn one_prefix_costs_one_cursor() {
	let origin = origin();
	let _a = origin.announce("a", RouteInfo::new()).unwrap();
	let feeds = Feeds::default();
	let consumer = origin.consume();
	let before = cursors(&origin);
	let mut watching: Vec<_> = (0..100).map(|_| feeds.open(key("room"), &consumer)).collect();
	let other = feeds.open(key("other"), &consumer);
	assert_eq!(cursors(&origin) - before, 2);
	for feed in &mut watching {
		assert_eq!(drain(feed), [(RouteKind::Start, "a".into())]);
	}

	// The last stream watching it lets the cursor go.
	watching.truncate(1);
	assert_eq!(cursors(&origin) - before, 2);
	drop(watching);
	assert_eq!((cursors(&origin) - before, feeds.len()), (1, 1));
	drop(other);
	assert_eq!((cursors(&origin) - before, feeds.len()), (0, 0));
}

/// Every reader hears a route leave that it was shown, and only those, and the log forgets the
/// route with the last of them.
#[test]
fn a_retraction_lasts_until_its_readers_hear_it() {
	let origin = origin();
	let route = origin.announce("a", RouteInfo::new()).unwrap();
	let feeds = Feeds::default();
	let consumer = origin.consume();
	let open = || feeds.open(key(""), &consumer);
	let (mut first, mut second, mut unread) = (open(), open(), open());
	for feed in [&mut first, &mut second] {
		assert_eq!(drain(feed), [(RouteKind::Start, "a".into())]);
	}
	drop(route);
	assert_eq!(drain(&mut first), [(RouteKind::End, "a".into())]);
	assert_eq!(drain(&mut unread), []);
	assert_eq!(drain(&mut open()), []);
	assert_eq!(first.shared.log.lock().unwrap().entries.len(), 1);
	// A reader leaving is owed nothing.
	drop(second);
	let log = first.shared.log.lock().unwrap();
	assert_eq!((log.entries.len(), log.changes.len()), (0, 0));
}

/// Names that come and go while a reader is stalled leave nothing behind for it.
#[test]
fn churn_past_a_stalled_reader_is_bounded() {
	let origin = origin();
	let feeds = Feeds::default();
	let consumer = origin.consume();
	let mut stalled = feeds.open(key(""), &consumer);
	let mut reading = feeds.open(key(""), &consumer);
	for name in 0..100 {
		let route = origin.announce(format!("r{name}"), RouteInfo::new()).unwrap();
		assert_eq!(drain(&mut reading).len(), 1);
		drop(route);
		assert_eq!(drain(&mut reading).len(), 1);
		assert_eq!(reading.shared.log.lock().unwrap().entries.len(), 0);
	}
	assert_eq!(drain(&mut stalled), []);
}

/// What a stream withheld is handed out again, and what it kept is not.
#[test]
fn a_replay_hands_out_only_what_was_withheld() {
	let origin = origin();
	let _routes = ["a", "b"].map(|name| origin.announce(name, RouteInfo::new()).unwrap());
	let mut feed = Feed::alone(&origin.consume());
	assert_eq!(drain(&mut feed).len(), 2);
	feed.replay([&Path::from_static("a")]);
	assert_eq!(drain(&mut feed), [(RouteKind::Start, "b".into())]);
	assert_eq!(drain(&mut feed), []);
}

/// A reader parked while another takes the change still wakes for it.
#[cfg(feature = "async")]
#[kio::test]
async fn every_parked_reader_wakes() {
	let origin = origin();
	let feeds = Feeds::default();
	let consumer = origin.consume();
	let readers: Vec<_> = (0..3)
		.map(|_| {
			let mut feed = feeds.open(key(""), &consumer);
			kio::clock::sim::spawn(async move {
				let started = kio::wait(|waiter| feed.poll_next(waiter)).await.unwrap().kind;
				(started, kio::wait(|waiter| feed.poll_next(waiter)).await.unwrap().kind)
			})
		})
		.collect();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	let route = origin.announce("a", RouteInfo::new()).unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	drop(route);
	for reader in readers {
		assert_eq!(reader.await.unwrap(), (RouteKind::Start, RouteKind::End));
	}
}

#[derive(Clone, Copy, Debug)]
enum Step {
	/// Announce this name afresh, replacing any route there.
	Announce(usize, u64),
	Withdraw(usize),
	/// Read up to this many changes.
	Read(usize, usize),
	/// Reopen this reader.
	Reopen(usize),
	/// Forget what this reader holds, as a stream whose grant grew does.
	Replay(usize),
}

const NAMES: [&str; 4] = ["a", "a/b", "c", "d"];
const READERS: usize = 3;

fn step() -> impl Strategy<Value = Step> {
	prop_oneof![
		(0..NAMES.len(), 0..3u64).prop_map(|(name, cost)| Step::Announce(name, cost)),
		(0..NAMES.len()).prop_map(Step::Withdraw),
		(0..READERS, 1..4usize).prop_map(|(reader, count)| Step::Read(reader, count)),
		(0..READERS).prop_map(Step::Reopen),
		(0..READERS).prop_map(Step::Replay),
	]
}

type View = BTreeMap<String, (Option<Identity>, Cost)>;

/// Apply `event` to what a stream holds, checking the event fits it.
fn apply(view: &mut View, event: RouteEvent) {
	let prefix = event.announce.prefix.to_string();
	let route = (event.announce.route.identity.clone(), event.announce.route.cost);
	match event.kind {
		RouteKind::Start => assert!(view.insert(prefix, route).is_none(), "started twice"),
		RouteKind::Update => {
			let held = view.insert(prefix, route.clone()).expect("updated before it started");
			assert_eq!(held.0, route.0, "an update changed the identity");
		}
		RouteKind::Restart => assert!(view.insert(prefix, route).is_some(), "restarted before it started"),
		RouteKind::End | RouteKind::Offline => assert!(view.remove(&prefix).is_some(), "ended before it started"),
	}
}

proptest! {
	/// However the readers of one feed interleave, each ends up holding exactly what a cursor
	/// of its own reports, through events that fit what it held.
	#[test]
	fn readers_agree_with_a_cursor_of_their_own(steps in proptest::collection::vec(step(), 0..60)) {
		let origin = origin();
		let consumer = origin.consume();
		let feeds = Feeds::default();
		let mut readers: Vec<_> = (0..READERS).map(|_| (feeds.open(key(""), &consumer), View::new())).collect();
		let mut routes: [Option<AnnounceProducer>; NAMES.len()] = Default::default();
		for step in steps {
			match step {
				Step::Announce(name, cost) => {
					routes[name] = None;
					routes[name] = Some(origin.announce(NAMES[name], RouteInfo::new().with_cost(cost)).unwrap());
				}
				Step::Withdraw(name) => routes[name] = None,
				Step::Read(reader, count) => {
					let (feed, view) = &mut readers[reader];
					for event in std::iter::from_fn(|| feed.try_next()).take(count) {
						apply(view, event);
					}
				}
				Step::Reopen(reader) => readers[reader] = (feeds.open(key(""), &consumer), View::new()),
				Step::Replay(reader) => {
					let (feed, view) = &mut readers[reader];
					feed.replay([]);
					// A route it withheld from the wire may end without ever starting there.
					let withheld = std::mem::take(view);
					for event in std::iter::from_fn(|| feed.try_next()) {
						if matches!(event.kind, RouteKind::End | RouteKind::Offline) {
							prop_assert!(withheld.contains_key(&event.announce.prefix.to_string()));
							view.remove(&event.announce.prefix.to_string());
						} else {
							apply(view, event);
						}
					}
				}
			}
		}
		let mut own = View::new();
		let mut cursor = consumer.routes();
		while let Some(event) = cursor.try_next() {
			apply(&mut own, event);
		}
		for (feed, view) in &mut readers {
			while let Some(event) = feed.try_next() {
				apply(view, event);
			}
			prop_assert_eq!(&*view, &own);
		}
		let log = readers[0].0.shared.log.lock().unwrap();
		prop_assert_eq!(log.entries.len(), own.len());
		prop_assert_eq!(log.changes.len(), own.len());
	}
}
