use super::*;
use crate::{Producer, Shared, Watch};

#[test]
fn first_watch_poll_cannot_match_a_closed_version() {
	let producer = Producer::new(());
	// The last even version before a close can publish u64::MAX.
	producer.state.version.store(u64::MAX - 3, Ordering::Relaxed);
	let mut watch = Watch::new(producer.consume());
	drop(producer);
	assert!(matches!(
		watch.poll(&Waiter::noop(), |_| Poll::<()>::Pending),
		Poll::Ready(Err(_))
	));
}

#[test]
fn repeated_close_cannot_reopen_shared_state() {
	let shared = Shared::new(());
	for _ in 0..2 {
		shared.lock().close();
		assert!(shared.read().is_closed());
	}
}

use test_env::schedule::{Scenario, Signal};

// Cut at the two lock boundaries. A version was already read under the value
// lock. The writer can still be between publication and draining the lists.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Registration {
	Prime,
	Park,
	Publish(bool),
	Drain,
	Repoll,
}

impl Scenario for Registration {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Registration::*;
		let channel = Channel::new(());
		let (signal, waker) = Signal::new();
		let waiter = Waiter::new(waker);
		let mut published = None;
		let seen = channel.version();
		for step in trace {
			match *step {
				Prime | Park => channel.park_value(&waiter, seen),
				Publish(close) => {
					let _guard = channel.read();
					channel.publish(close);
					published = Some(close);
				}
				Drain => channel.wake(published.unwrap()),
				Repoll => {
					assert!(signal.take());
					assert!(!channel.repoll(&waiter, Some(seen)));
				}
			}
		}
		if trace.is_empty() {
			enabled.push(Prime);
		}
		if published.is_none() {
			enabled.extend([Publish(false), Publish(true)]);
		} else if !trace.contains(&Drain) {
			enabled.push(Drain);
		}
		if !trace.contains(&Park) {
			enabled.push(Park);
		} else if !trace.contains(&Repoll) && signal.take() {
			enabled.push(Repoll);
		}
		trace.contains(&Repoll) && trace.contains(&Drain)
	}
}

#[test]
fn registering_across_a_publish_always_repolls() {
	use Registration::*;
	Registration::check(
		&[Publish(false), Drain, Park, Repoll],
		&[
			&[Park, Publish(true), Drain, Repoll],
			&[Prime, Park, Publish(false), Drain, Repoll],
			&[Publish(true), Park, Repoll],
		],
	);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Lifetime {
	Upgrade,
	DropProducer,
	DropUpgrade,
	DropConsumer,
	Close,
}

#[test]
fn producer_upgrade_and_last_handle_drops() {
	use Lifetime::*;
	Lifetime::check(
		&[Upgrade, DropProducer, DropConsumer, DropUpgrade],
		&[
			&[DropProducer, Upgrade, DropConsumer],
			&[DropConsumer, Close, Upgrade, DropProducer],
		],
	);
}

impl Scenario for Lifetime {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Lifetime::*;
		let producer = Producer::new(());
		let passive = producer.passive();
		let weak = producer.downgrade();
		let mut consumer = Some(producer.consume());
		let mut producer = Some(producer);
		let mut upgraded = None;
		let [(closed, a), (wanted, b), (held, c), (value, d)] = std::array::from_fn(|_| {
			let (signal, waker) = Signal::new();
			(signal, Waiter::new(waker))
		});
		assert!(passive.poll_closed(&a).is_pending());
		assert!(passive.poll_wanted_changed(&b, true).is_pending());
		assert!(passive.poll_held_changed(&c, true).is_pending());
		assert!(passive.consume_passive().poll(&d, |_| Poll::<()>::Pending).is_pending());
		let mut ended = false;
		for step in trace {
			match step {
				Upgrade => {
					upgraded = weak.upgrade();
					assert_eq!(upgraded.is_none(), ended);
				}
				DropProducer => drop(producer.take()),
				DropUpgrade => drop(upgraded.take()),
				DropConsumer => drop(consumer.take()),
				Close => producer.as_ref().unwrap().close().unwrap(),
			}
			ended |= *step == Close || (producer.is_none() && upgraded.is_none());
			assert_eq!(passive.is_closed(), ended);
			assert_eq!(passive.wanted(), consumer.is_some());
			if let Some(writer) = &producer {
				assert_eq!(writer.write().is_err(), ended);
				assert_eq!(writer.join().is_some(), consumer.is_some());
			}
		}
		if producer.is_some() {
			enabled.push(DropProducer);
			if !ended {
				enabled.push(Close);
			}
		}
		if !trace.contains(&Upgrade) {
			enabled.push(Upgrade);
		}
		if upgraded.is_some() {
			enabled.push(DropUpgrade);
		}
		if consumer.is_some() {
			enabled.push(DropConsumer);
		}
		assert_eq!(closed.take(), ended);
		assert_eq!(value.take(), ended);
		assert_eq!(wanted.take(), ended || consumer.is_none());
		// Closure can wake a held watcher spuriously. The count still has to be rechecked.
		if consumer.is_none() {
			assert!(held.take());
			assert_eq!(passive.poll_held_changed(&c, true), Poll::Ready(false));
		}
		ended && consumer.is_none()
	}
}
