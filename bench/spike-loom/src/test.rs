use std::{
	sync::Arc as StdArc,
	task::{Wake, Waker},
};

use loom::{
	sync::{Arc, Condvar, Mutex},
	thread,
};

use crate::{
	ring::{Next, Reader, Writer},
	ring_sync::Waiter,
};

/// A worker thread's run queue: which of its tasks were woken.
struct Queue {
	woken: Mutex<Vec<usize>>,
	bell: Condvar,
}

struct Task {
	queue: Arc<Queue>,
	id: usize,
}

impl Wake for Task {
	fn wake(self: StdArc<Self>) {
		self.queue.woken.lock().unwrap().push(self.id);
		self.queue.bell.notify_one();
	}
}

/// Run `readers` as tasks of this thread, each polled only when woken, as a relay worker does,
/// until each read `expect` whole and in order, then the close. A reader named in `leaves` drops
/// after that many entries. A lost wake leaves the queue empty forever, which loom reports as a
/// deadlock. An `open` log never closes, and each reader stays once it has read them all.
fn worker(readers: Vec<Reader<u32>>, expect: u32, leaves: &[(usize, u32)], open: bool) {
	let queue = Arc::new(Queue {
		woken: Mutex::new((0..readers.len()).collect()),
		bell: Condvar::new(),
	});
	let mut tasks: Vec<_> = readers
		.into_iter()
		.enumerate()
		.map(|(id, reader)| {
			let waiter = Waiter(Waker::from(StdArc::new(Task {
				queue: queue.clone(),
				id,
			})));
			let leave = leaves.iter().find(|(task, _)| *task == id).map(|(_, after)| *after);
			Some((reader, waiter, 0, leave))
		})
		.collect();
	let mut finished = 0;
	while finished < tasks.len() {
		let id = {
			let mut woken = queue.woken.lock().unwrap();
			while woken.is_empty() {
				woken = queue.bell.wait(woken).unwrap();
			}
			woken.remove(0)
		};
		let Some((reader, waiter, read, leave)) = &mut tasks[id] else {
			continue;
		};
		reader.relay();
		let done = loop {
			if leave.is_some_and(|after| *read >= after) {
				break true;
			}
			match reader.poll(waiter) {
				Next::Entry(value) => {
					assert_eq!(value, *read, "an entry was skipped, repeated or torn");
					*read += 1;
					// Held, not dropped, or its leaving would wake the others.
					if open && *read == expect {
						finished += 1;
					}
				}
				Next::Parked => break false,
				Next::Closed => {
					assert_eq!(*read, expect, "the log closed over an unread entry");
					break true;
				}
			}
		};
		if done {
			tasks[id] = None;
			finished += 1;
		}
	}
}

fn check(entries: u32, readers: &'static [usize], leaves: &'static [(usize, u32)], preemptions: usize, open: bool) {
	let mut model = loom::model::Builder::new();
	model.preemption_bound = Some(preemptions);
	model.check(move || {
		let writer = Writer::new();
		let writer = Arc::new(Mutex::new(Some(writer)));
		let joined = Arc::new((Mutex::new(0), Condvar::new()));
		// Joined on the worker's own thread, as a session's subscription is, before the writer
		// starts, so what each must read is known.
		let expected = readers.len();
		let handles: Vec<_> = readers
			.iter()
			.map(|&readers| {
				let (writer, joined) = (writer.clone(), joined.clone());
				thread::spawn(move || {
					let readers = {
						let writer = writer.lock().unwrap();
						let writer = writer.as_ref().unwrap();
						(0..readers).map(|_| writer.reader()).collect()
					};
					*joined.0.lock().unwrap() += 1;
					joined.1.notify_one();
					worker(readers, entries, leaves, open);
				})
			})
			.collect();
		let mut count = joined.0.lock().unwrap();
		while *count < expected {
			count = joined.1.wait(count).unwrap();
		}
		drop(count);
		let mut writer = writer.lock().unwrap().take().unwrap();
		for value in 0..entries {
			writer.push(value);
		}
		let writer = open.then_some(writer);
		for handle in handles {
			handle.join().unwrap();
		}
		drop(writer);
	});
}

/// One worker with two readers, past a segment boundary: the reader the writer did not wake
/// still reads every entry.
#[test]
fn a_follower_reads_everything() {
	check(3, &[2], &[], 3, false);
}

/// Two workers, each woken on its own.
#[test]
fn every_worker_reads_everything() {
	check(2, &[1, 1], &[], 2, false);
}

/// The leader leaves mid-stream, maybe with the only wake.
#[test]
fn a_leaving_leader_strands_nobody() {
	check(2, &[2], &[(0, 1)], 3, false);
}

/// Nobody closes the log or leaves: the leader alone must wake the follower.
#[test]
fn a_follower_reads_an_open_log() {
	check(2, &[2], &[], 3, true);
}
