use std::{
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Wake, Waker},
};

use super::*;

struct Count(AtomicUsize);

impl Wake for Count {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}

fn waiter() -> (Arc<Count>, kio::Waiter) {
	let count = Arc::new(Count(AtomicUsize::new(0)));
	(count.clone(), kio::Waiter::new(Waker::from(count)))
}

fn entry(next: Next<u64>) -> u64 {
	match next {
		Next::Entry(value) => value,
		Next::Closed => panic!("closed"),
		Next::Parked => panic!("parked"),
	}
}

/// However many readers a thread has, and however many appends land before one looks, the
/// writer wakes one of them once.
#[test]
fn one_wake_per_thread() {
	let mut writer = Writer::new();
	let mut readers: Vec<_> = (0..8).map(|_| (writer.reader(), waiter())).collect();
	for (reader, (_, waiter)) in &mut readers {
		assert!(matches!(reader.poll(waiter), Next::Parked));
	}
	let woken = |readers: &Vec<(Reader<u64>, (Arc<Count>, kio::Waiter))>| -> usize {
		readers.iter().map(|(_, (count, _))| count.0.load(Ordering::SeqCst)).sum()
	};
	for value in 0..100 {
		writer.push(value);
	}
	assert_eq!(woken(&readers), 1);
	readers[0].0.relay();
	assert_eq!(woken(&readers), 1 + 8);
	for (reader, (_, waiter)) in &mut readers {
		for value in 0..100 {
			assert_eq!(entry(reader.poll(waiter)), value);
		}
		assert!(matches!(reader.poll(waiter), Next::Parked));
	}
}

/// A leader that leaves with a wake in hand passes it on.
#[test]
fn a_leaving_leader_strands_nobody() {
	let mut writer = Writer::new();
	let (mut leader, (_, first)) = (writer.reader(), waiter());
	let (mut other, (count, second)) = (writer.reader(), waiter());
	assert!(matches!(leader.poll(&first), Next::Parked));
	assert!(matches!(other.poll(&second), Next::Parked));
	writer.push(1);
	assert_eq!(count.0.load(Ordering::SeqCst), 0);
	drop(leader);
	assert_eq!(count.0.load(Ordering::SeqCst), 1);
	assert_eq!(entry(other.poll(&second)), 1);
}

#[test]
fn a_close_follows_every_entry() {
	let mut writer = Writer::new();
	let (mut reader, (count, waiter)) = (writer.reader(), waiter());
	assert!(matches!(reader.poll(&waiter), Next::Parked));
	for value in 0..70 {
		writer.push(value);
	}
	drop(writer);
	assert_eq!(count.0.load(Ordering::SeqCst), 1);
	for value in 0..70 {
		assert_eq!(entry(reader.poll(&waiter)), value);
	}
	assert!(matches!(reader.poll(&waiter), Next::Closed));
}

/// A reader far behind drops its whole chain of segments without recursing.
#[test]
fn a_long_chain_drops() {
	let mut writer = Writer::new();
	let reader = writer.reader();
	for value in 0..1_000_000u64 {
		writer.push(value);
	}
	drop(writer);
	drop(reader);
}
