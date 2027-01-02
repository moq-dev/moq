//! Retention over split groups, against a store that deletes and refreshes objects in any order.
use std::time::Duration;

use kio::clock::{Installed, Manual, Wall};
use klaw::{Disabled, Machine};
use object_store::path::Path;

use super::{Index, Listing, Start, Stored};
use crate::Info;

const AGE: Duration = Duration::from_secs(10);

fn wall(secs: u64) -> Wall {
	Wall::UNIX_EPOCH.saturating_add(Duration::from_secs(secs))
}

fn listing(start: Start, secs: u64) -> Listing {
	(
		start,
		Stored {
			path: Path::from(format!("t/{}-{}", start.0, start.1)),
			modified: wall(secs),
		},
	)
}

fn index() -> Index {
	let mut index = Index::new(Path::from("t"), Path::from(".skips/t"), &Info::new(0, None).unwrap()).unwrap();
	index.retention = Some(AGE);
	index
}

/// Expire at `secs`, returning the starts still held.
fn expire(index: &mut Index, secs: u64) -> Vec<Start> {
	Installed::current().unwrap().step_wall(wall(secs));
	index.expire(|_| {});
	index.objects.keys().copied().collect()
}

/// Regression for https://github.com/moq-dev/moq/issues/13551.
#[tokio::test(start_paused = true)]
async fn a_split_group_expires_whole_after_losing_its_head() {
	Manual::new().install(&tokio::runtime::Handle::current());
	let mut index = index();
	index.add(&[listing((1, 0), 0), listing((1, 5), 0), listing((1, 9), 0)]);
	assert!(index.remove((1, 0)));
	index.add(&[listing((2, 0), 0)]);
	assert_eq!(expire(&mut index, 9), [(1, 5), (1, 9), (2, 0)]);
	assert_eq!(expire(&mut index, 10), [(2, 0)]);
}

#[tokio::test(start_paused = true)]
async fn a_refreshed_fallback_expires_by_its_new_timestamp() {
	Manual::new().install(&tokio::runtime::Handle::current());
	let mut index = index();
	index.add(&[listing((1, 0), 0), listing((2, 0), 0)]);
	assert!(index.remove((2, 0)));
	index.add(&[listing((1, 0), 5)]);
	index.add(&[listing((3, 0), 5)]);
	assert_eq!(expire(&mut index, 14), [(1, 0), (3, 0)]);
	assert_eq!(expire(&mut index, 15), [(3, 0)]);
}

/// The recorder keeps rewriting its last media object and the end-only continuation after it.
#[tokio::test(start_paused = true)]
async fn refreshed_media_before_an_end_outlives_its_groups_head() {
	Manual::new().install(&tokio::runtime::Handle::current());
	let mut index = index();
	index.add(&[listing((1, 0), 0), listing((1, 5), 0), listing((1, 9), 0)]);
	assert!(index.remove((1, 0)));
	index.add(&[listing((1, 5), 5), listing((1, 9), 5)]);
	index.add(&[listing((1, 5), 9), listing((1, 9), 9)]);
	assert_eq!(expire(&mut index, 18), [(1, 5), (1, 9)]);
}

/// The live cursor has passed the last continuation. Re-list the refreshed head as
/// well, without announcing those objects again when the next group arrives.
#[tokio::test(start_paused = true)]
async fn refresh_updates_the_head_of_a_three_object_group() {
	check_refresh(0).await;
}

#[tokio::test(start_paused = true)]
async fn refresh_updates_all_continuations_even_when_the_head_has_expired() {
	check_refresh(3).await;
}

async fn check_refresh(first: u64) {
	use object_store::{ObjectStoreExt, PutPayload};
	let clock = Manual::new().install(&tokio::runtime::Handle::current());
	let store = crate::mock::Mock::memory();
	let index = std::sync::Mutex::new(index());
	let path = |group, frame| Path::from(format!("t/{group:019}-{frame:019}"));
	clock.step_wall(wall(0));
	for frame in [first, 15, 29] {
		store.put(&path(1, frame), PutPayload::new()).await.unwrap();
	}
	assert_eq!(super::refresh(&store, &index, false).await.unwrap().objects.len(), 3);
	clock.step_wall(wall(5));
	for (group, frame) in [(1, first), (1, 15), (1, 29), (2, 0)] {
		store.put(&path(group, frame), PutPayload::new()).await.unwrap();
	}
	let listed = super::refresh(&store, &index, false).await.unwrap();
	assert_eq!(listed.objects.len(), 1);
	assert_eq!(listed.objects[0].0, (2, 0));
	let mut index = index.lock().unwrap();
	assert_eq!(expire(&mut index, 10), [(1, first), (1, 15), (1, 29), (2, 0)]);
	assert_eq!(expire(&mut index, 15), [(2, 0)]);
}

#[tokio::test(start_paused = true)]
async fn a_fallback_due_while_newest_expires_once_replaced() {
	Manual::new().install(&tokio::runtime::Handle::current());
	let mut index = index();
	index.add(&[listing((1, 0), 0), listing((2, 0), 0)]);
	assert!(index.remove((2, 0)));
	assert_eq!(expire(&mut index, 10), [(1, 0)]);
	index.add(&[listing((3, 0), 10)]);
	assert_eq!(expire(&mut index, 10), [(3, 0)]);
}

/// The objects a recorder writes, in order.
const OBJECTS: [Start; 6] = [(0, 0), (1, 0), (1, 5), (1, 9), (2, 0), (3, 0)];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Retention {
	index: Index,
	written: usize,
	/// In units of [`AGE`].
	now: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
	Put,
	/// Rewrite an object, moving its timestamp.
	Refresh(Start),
	Delete(Start),
	Tick,
	Expire,
}

impl Machine for Retention {
	type Event = Step;

	fn step(&self, step: Step, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let next = cx.mutate();
		let now = next.now * AGE.as_secs();
		match step {
			Step::Put => {
				next.index.add(&[listing(OBJECTS[next.written], now)]);
				next.written += 1;
			}
			Step::Refresh(start) => next.index.add(&[listing(start, now)]),
			Step::Delete(start) => assert!(next.index.remove(start)),
			Step::Tick => next.now += 1,
			Step::Expire => {
				expire(&mut next.index, now);
			}
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		// A stale entry would expire a refreshed object early.
		let current = self.index.deadlines.iter().all(|(at, start)| {
			let stored = self.index.objects.get(start);
			stored.is_some_and(|stored| stored.modified.checked_add(AGE) == Some(*at))
		});
		if current { Ok(()) } else { Err("DeadlineIsCurrent") }
	}

	fn events(&self, out: &mut Vec<Step>) {
		if self.written < OBJECTS.len() {
			out.push(Step::Put);
		}
		if self.now < 2 {
			out.push(Step::Tick);
		}
		out.push(Step::Expire);
		for &start in self.index.objects.keys() {
			out.push(Step::Delete(start));
			out.push(Step::Refresh(start));
		}
	}

	fn transition(&self, step: &Step, next: &Self) -> Result<(), &'static str> {
		if *step != Step::Expire {
			return Ok(());
		}
		let now = wall(self.now * AGE.as_secs());
		let protected = self.index.protected().unwrap_or_default();
		let newest = self.index.objects.last_key_value().map(|(start, _)| start.0);
		for (start, stored) in &self.index.objects {
			let due = *start < protected && stored.modified.saturating_add(AGE) <= now;
			let held = next.index.contains(*start);
			if !held && !due {
				return Err("ExpiredEarly");
			}
			// The newest group's remains, once its head is gone, wait for a newer group.
			if held && due && Some(start.0) != newest {
				return Err("KeptPastRetention");
			}
		}
		Ok(())
	}
}

#[tokio::test(start_paused = true)]
async fn retention_holds_in_any_order() {
	Manual::new().install(&tokio::runtime::Handle::current());
	klaw::checker(Retention {
		index: index(),
		written: 0,
		now: 0,
	})
	.check()
	.unwrap();
}
