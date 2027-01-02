//! What a message costs each reader of a track, on one worker and on several.
//!
//! A worker owns its copy of a track, so its readers share no lock and no atomic with those of another. So the cost of a reader
//! should be the same however many there are, and however many workers.
//!
//! - `read`: a frame lies there, and each reader takes it.
//! - `frames`: a frame comes and wakes all readers. Each takes it, finds no more, and waits again. The group never ends, so each
//!   frame also lets the oldest one go.
//! - `groups`: the same, but each frame is a group of its own, as for audio.
//! - `datagrams`: the same, of datagrams.
//! - `workers`: `frames` on several threads at once, with 1,024 readers each. Its time is that of the slowest, for one message.
//!
//! Run it with `nix run .#swole -- sim -- --manifest-path $PWD/rattle/live_cases/Cargo.toml`, or `bench` for times.

use std::{
	sync::Barrier,
	thread,
	time::{Duration, Instant},
};

use live_cases::{Cursor, End, Feed, Heard, Id, Listener, Next, Prev, Read, Reader, Seat, Tail};
use swole::{Iterations, bench};

const READERS: [usize; 4] = [1, 16, 256, 4096];
const BYTES: [u8; 1100] = [7; 1100];
const SLAB: u32 = 256 * 1024;

/// A worker's copy of a track, with readers that wait.
struct Room {
	tail: Tail,
	readers: Vec<(Seat, Reader, Cursor)>,
	next: u64,
}

fn id(key: u64) -> Id {
	Id::new(key, Prev::Unknown).expect("a small key")
}

/// Whose group already lets go of a frame for each that comes.
fn room(readers: usize) -> Room {
	let mut tail = Tail::new(false, 32, SLAB, SLAB, 64).expect("a track");
	tail.open(id(0), 0, 0).expect("a group");
	let frames = u64::from(SLAB) / BYTES.len() as u64;
	for _ in 0..frames {
		tail.append(0, 0, &BYTES, None, None).expect("room");
	}
	let readers = (0..readers)
		.map(|task| {
			let seat = tail.sit();
			let epoch = tail.epoch();
			assert!(tail.park(&seat, epoch, task as u64));
			let mut reader = Tail::reader(0, None);
			assert!(matches!(tail.next_group(&mut reader, 0), Next::Group(_)));
			(seat, reader, Cursor::new(0, frames))
		})
		.collect();
	Room {
		tail,
		readers,
		next: 1,
	}
}

fn append(room: &mut Room) {
	room.tail.append(0, 0, &BYTES, None, None).expect("room");
}

#[bench(args = READERS, setup = room, before = append, items = |readers| readers)]
fn read(room: &mut Room) -> usize {
	let mut bytes = 0;
	for (_, _, cursor) in &mut room.readers {
		if let (Read::Frame { .. }, Some(found)) = room.tail.next_frame(cursor, 0, None) {
			bytes += found.len();
		}
	}
	assert_eq!(bytes, BYTES.len() * room.readers.len());
	bytes
}

#[bench(args = READERS, setup = room, items = |readers| readers)]
fn frames(room: &mut Room) -> usize {
	append(room);
	let mut bytes = 0;
	while let Some(task) = room.tail.woken() {
		let (seat, _, cursor) = &mut room.readers[task as usize];
		let epoch = room.tail.epoch();
		while let (Read::Frame { .. }, Some(found)) = room.tail.next_frame(cursor, 0, None) {
			bytes += found.len();
		}
		assert!(room.tail.park(seat, epoch, task));
	}
	assert_eq!(bytes, BYTES.len() * room.readers.len());
	bytes
}

#[bench(args = READERS, setup = room, items = |readers| readers)]
fn groups(room: &mut Room) -> usize {
	let key = room.next;
	room.next += 1;
	room.tail.open(id(key), 0, 0).expect("a later group");
	append_whole(&mut room.tail, key);
	let mut bytes = 0;
	// Each call above woke all, and a reader that was woken twice looks once.
	for task in 0..room.readers.len() {
		assert!(room.tail.woken().is_some());
		let (seat, reader, _) = &mut room.readers[task];
		let epoch = room.tail.epoch();
		while let Next::Group(id) = room.tail.next_group(reader, 0) {
			let mut cursor = Cursor::new(id.key(), 0);
			while let (Read::Frame { .. }, Some(found)) = room.tail.next_frame(&mut cursor, 0, None) {
				bytes += found.len();
			}
		}
		assert!(room.tail.park(seat, epoch, task as u64));
	}
	assert_eq!(bytes, BYTES.len() * room.readers.len());
	bytes
}

fn append_whole(tail: &mut Tail, key: u64) {
	tail.append(key, 0, &BYTES, None, None).expect("room");
	tail.end(key, End::Complete { end_ts: None }).expect("an open group");
}

struct Datagrams {
	feed: Feed,
	listeners: Vec<(Seat, Listener)>,
}

fn datagram_room(readers: usize) -> Datagrams {
	let mut feed = Feed::new(256, SLAB, 64).expect("a track");
	for _ in 0..256 {
		feed.publish(0, &BYTES, 0).expect("room");
	}
	let listeners = (0..readers)
		.map(|task| {
			let seat = feed.sit();
			let epoch = feed.epoch();
			assert!(feed.park(&seat, epoch, task as u64));
			(seat, feed.listen(None))
		})
		.collect();
	Datagrams { feed, listeners }
}

#[bench(args = READERS, setup = datagram_room, items = |readers| readers)]
fn datagrams(room: &mut Datagrams) -> usize {
	room.feed.publish(0, &BYTES, 0).expect("room");
	let mut bytes = 0;
	while let Some(task) = room.feed.woken() {
		let (seat, listener) = &mut room.listeners[task as usize];
		let epoch = room.feed.epoch();
		while let (Heard::Datagram { .. }, Some(found)) = room.feed.poll(listener, 0) {
			bytes += found.len();
		}
		assert!(room.feed.park(seat, epoch, task));
	}
	assert_eq!(bytes, BYTES.len() * room.listeners.len());
	bytes
}

#[bench(self_timed, args = [1, 4, 16], items = |workers| workers * 1024)]
fn workers(workers: usize, iterations: Iterations) -> Duration {
	let count = iterations.remaining();
	let mut iterations = Some(iterations);
	let start = Barrier::new(workers);
	thread::scope(|scope| {
		let threads: Vec<_> = (0..workers)
			.map(|_| {
				let owned = iterations.take();
				let start = &start;
				scope.spawn(move || {
					let mut room = room(1024);
					start.wait();
					let begun = Instant::now();
					if let Some(iterations) = owned {
						for _ in iterations {
							frames(&mut room);
						}
					} else {
						for _ in 0..count {
							frames(&mut room);
						}
					}
					begun.elapsed()
				})
			})
			.collect();
		threads.into_iter().map(|it| it.join().expect("a worker")).max().expect("a worker")
	})
}

fn main() {
	swole::main();
}
