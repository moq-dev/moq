//! A stalled TRACKS reader, including loss of sync while a recovery
//! mark is still queued. Only reads are fair. A publisher can keep
//! changing either name forever without postponing a mark.

use super::*;
use klaw::{Disabled, Explore, Fair, Machine, Property};

#[derive(Clone, Copy, Debug)]
enum Event {
	Toggle(usize),
	Sync,
	Lose,
	Read,
}

// Replay the shortest history for each distinct queue. Both names always
// carry the same metadata and kind. The queue order, pending change per
// name and the names blocking sync determine all future reads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct State {
	live: [bool; 2],
	seen: [bool; 2],
	synced: bool,
	reported: bool,
	pending: Vec<(usize, Change)>,
	mark: Mark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Change {
	Add,
	Remove,
	Readd,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
enum Mark {
	#[default]
	Waiting,
	Owed([bool; 2]),
	Sent,
	Lost(Option<[bool; 2]>),
}

#[derive(Clone, Debug, Default)]
struct Listing {
	history: Vec<Event>,
	state: State,
}

impl PartialEq for Listing {
	fn eq(&self, other: &Self) -> bool {
		self.state == other.state
	}
}
impl Eq for Listing {}
impl std::hash::Hash for Listing {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		self.state.hash(state);
	}
}

const NAMES: [&str; 2] = ["a", "b"];
fn index(name: &str) -> usize {
	NAMES.iter().position(|n| *n == name).unwrap()
}

impl Machine for Listing {
	type Event = Event;
	type Output = ();

	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.history.push(event);
		let broadcast = Info::new().produce();
		let lister = broadcast.requests().lister().unwrap();
		let mut reader = broadcast.consume().tracks().unwrap();
		let mut state = State::default();
		for event in &self.history {
			match *event {
				Event::Toggle(i) => {
					if state.live[i] {
						lister.remove(Kind::Track, NAMES[i]).unwrap();
					} else {
						lister.add(NAMES[i], track::Info::default()).unwrap();
					}
					state.live[i] = !state.live[i];
				}
				Event::Sync => {
					lister.synced();
					state.synced = true;
				}
				Event::Lose => {
					lister.unsync();
					state.synced = false;
				}
				Event::Read => match reader.poll_next_update(&kio::Waiter::noop()) {
					Poll::Ready(Ok(Some(TracksUpdate::Event(TracksEvent::Added { name, .. })))) => {
						assert!(!std::mem::replace(&mut state.seen[index(&name)], true));
					}
					Poll::Ready(Ok(Some(TracksUpdate::Event(TracksEvent::Removed { name, .. })))) => {
						assert!(std::mem::take(&mut state.seen[index(&name)]));
					}
					Poll::Ready(Ok(Some(TracksUpdate::Event(TracksEvent::Synced)))) => {
						assert!(state.synced && !state.reported);
						state.reported = true;
					}
					Poll::Ready(Ok(Some(TracksUpdate::Incomplete))) => assert!(std::mem::take(&mut state.reported)),
					other => panic!("unexpected update {other:?}"),
				},
			}
		}
		{
			let queue = reader.queue.read();
			state.pending = queue
				.pending
				.iter()
				.map(|((_, name), change)| {
					(
						index(name),
						match change {
							Pending::Add(_) => Change::Add,
							Pending::Remove { .. } => Change::Remove,
							Pending::Readd { .. } => Change::Readd,
						},
					)
				})
				.collect();
			let owed = |keys: &HashSet<Key>| NAMES.map(|name| keys.contains(&(Kind::Track, Arc::from(name))));
			state.mark = match &queue.sync {
				SyncPhase::Waiting => Mark::Waiting,
				SyncPhase::Sent => Mark::Sent,
				SyncPhase::Owed(keys) => Mark::Owed(owed(keys)),
				SyncPhase::Incomplete(keys) => Mark::Lost(keys.as_ref().map(owed)),
			};
		}
		drop(reader);
		assert!(lister.poll_unwanted(&kio::Waiter::noop()).is_ready());
		self.state = state;
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let s = &self.state;
		if s.pending.len() > NAMES.len() {
			return Err("BoundedQueue");
		}
		if s.pending.is_empty() && s.live != s.seen {
			return Err("Inventory");
		}
		Ok(())
	}
}

impl Explore for Listing {
	fn events(&self, out: &mut Vec<Event>) {
		out.extend([Event::Toggle(0), Event::Toggle(1)]);
		out.push(if self.state.synced { Event::Lose } else { Event::Sync });
		if !self.state.pending.is_empty() || matches!(self.state.mark, Mark::Lost(_) | Mark::Owed(_)) {
			out.push(Event::Read);
		}
	}
}

impl Fair for Listing {
	type Class = ();
	fn fairness(&self, event: &Event) -> Option<()> {
		matches!(event, Event::Read).then_some(())
	}
	fn strong(_: &()) -> bool {
		false
	}
}

#[test]
fn churn_cannot_starve_a_synced_mark() {
	let search = || klaw::checker(Listing::default());
	search()
		.live(&[
			Property::leads_to(
				"Sync",
				|m: &Listing| m.state.synced,
				|m| !m.state.synced || m.state.reported,
			),
			Property::leads_to(
				"Loss",
				|m: &Listing| matches!(m.state.mark, Mark::Lost(_)),
				|m| !m.state.reported,
			),
		])
		.unwrap();
	assert!(
		search()
			.find(|m, _| matches!(m.state.mark, Mark::Lost(Some(_))) && m.state.pending.len() == 2)
			.unwrap()
			.is_some()
	);
}
