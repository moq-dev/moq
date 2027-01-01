//! What a publisher and its readers here see of a track.

use moq_host::{End, Finish, Got, Order, Origin, Prev, Read, Since, Track, Wake, Want, Wrote};

const NOW: u64 = 1;
const LIVE: Want = Want {
	start: Since::Live { max_delay: None },
	end: End::None,
	priority: 0,
	order: Order::Ascending,
	max_delay: None,
};

struct Room {
	origin: Origin,
	track: Track,
}

impl Room {
	fn new() -> Self {
		let mut origin = Origin::new(1, NOW).expect("a node");
		origin.publish("room", "cam").expect("a broadcast");
		let number = origin.number("room", "cam", "video").expect("a track");
		let mut track = Track::new(&mut origin, number, 1 << 20, 4096, 64).expect("a track");
		assert!(track.publish(&mut origin, 0, 1000, None, false, NOW));
		Room { origin, track }
	}

	/// Closes the track, which gives everything back.
	fn close(mut self) {
		assert!(self.track.close(&mut self.origin, NOW));
		assert_eq!(self.origin.waiting(), 0);
	}

	fn write(&mut self, key: u64, frames: &[&[u8]]) {
		assert!(self.track.open(key, Prev::Unknown, NOW));
		for (index, bytes) in frames.iter().enumerate() {
			assert_eq!(
				self.track.append(key, key + index as u64, bytes, None, NOW),
				Wrote::Kept
			);
		}
		self.track.end(key, Finish::Whole { end_ts: None }, NOW);
	}

	/// The next thing that isn't [`Got::Again`].
	fn poll(&mut self, reader: usize) -> Got {
		loop {
			match self.track.poll(reader, NOW) {
				Got::Again => {}
				got => return got,
			}
		}
	}

	fn read(&mut self, reader: usize, key: u64) -> (Read, Vec<u8>) {
		let mut bytes = Vec::new();
		(self.track.read(reader, key, NOW, &mut bytes), bytes)
	}

	fn woken(&mut self) -> Vec<Wake> {
		std::iter::from_fn(|| self.track.woken()).collect()
	}
}

#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_reader_gets_each_group_and_its_frames() {
	let mut room = Room::new();
	let reader = room.track.subscribe(&mut room.origin, LIVE, NOW).expect("a reader");
	assert_eq!(room.poll(reader), Got::Pending);
	room.write(0, &[b"one", b"two"]);
	assert_eq!(room.poll(reader), Got::Group { key: 0, frame: 0 });
	assert_eq!(
		room.read(reader, 0),
		(
			Read::Frame {
				index: 0,
				ts: 0,
				inflated_size: None
			},
			b"one".to_vec()
		)
	);
	assert_eq!(
		room.read(reader, 0),
		(
			Read::Frame {
				index: 1,
				ts: 1,
				inflated_size: None
			},
			b"two".to_vec()
		)
	);
	assert_eq!(
		room.read(reader, 0),
		(
			Read::End {
				is_complete: true,
				end_ts: None
			},
			Vec::new()
		)
	);
	assert_eq!(room.read(reader, 0), (Read::Lost, Vec::new()));
	assert_eq!(room.poll(reader), Got::Pending);
	room.close();
}

#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn only_those_that_wait_are_woken_and_once() {
	let mut room = Room::new();
	let idle = room.track.subscribe(&mut room.origin, LIVE, NOW).expect("a reader");
	let waits = room.track.subscribe(&mut room.origin, LIVE, NOW).expect("a reader");
	assert_eq!(room.poll(waits), Got::Pending);
	assert_eq!(room.woken(), []);
	room.write(0, &[b"one"]);
	assert_eq!(room.woken(), [Wake::Reader(waits)]);
	assert_eq!(room.poll(idle), Got::Group { key: 0, frame: 0 });
	room.close();
}

#[test]
fn a_reader_that_left_gives_its_place_to_the_next() {
	let mut room = Room::new();
	let first = room.track.subscribe(&mut room.origin, LIVE, NOW).expect("a reader");
	assert_eq!(room.poll(first), Got::Pending);
	room.track.leave_here(&mut room.origin, first, NOW);
	assert_eq!(room.track.poll(first, NOW), Got::Failed);
	assert_eq!(room.track.subscribe(&mut room.origin, LIVE, NOW), Some(first));
	room.write(0, &[b"one"]);
	assert_eq!(room.woken(), []);
	assert_eq!(room.poll(first), Got::Group { key: 0, frame: 0 });
	room.close();
}

#[test]
fn closing_gives_every_byte_and_waiter_back() {
	let mut room = Room::new();
	let reader = room.track.subscribe(&mut room.origin, LIVE, NOW).expect("a reader");
	assert_eq!(room.poll(reader), Got::Pending);
	for key in 0..100 {
		room.write(key, &[&[7; 1000]]);
	}
	assert!(room.track.close(&mut room.origin, NOW));
	assert_eq!(room.origin.waiting(), 0);
	assert!(!room.track.open(100, Prev::Unknown, NOW));
	assert_eq!(room.track.poll(reader, NOW), Got::Failed);
}

#[test]
fn a_late_reader_gets_what_is_there() {
	let mut room = Room::new();
	for key in 0..3 {
		room.write(key * 10, &[&[key as u8; 5000], b"two"]);
	}
	let reader = room
		.track
		.subscribe(
			&mut room.origin,
			Want {
				start: Since::Oldest,
				..LIVE
			},
			NOW,
		)
		.expect("a reader");
	for key in 0..3 {
		assert_eq!(
			room.poll(reader),
			Got::Group {
				key: key * 10,
				frame: 0
			}
		);
		// It takes more than one piece.
		assert_eq!(room.read(reader, key * 10).1, [key as u8; 5000]);
	}
	assert_eq!(room.poll(reader), Got::Pending);
	// It may still read any of them.
	assert_eq!(room.read(reader, 0).1, b"two");
	room.track.leave_group(reader, 10);
	assert_eq!(room.read(reader, 10).0, Read::Lost);
	assert!(room.track.close(&mut room.origin, NOW));
}

#[test]
fn a_group_that_goes_on_wakes_whoever_reads_it() {
	let mut room = Room::new();
	let reader = room.track.subscribe(&mut room.origin, LIVE, NOW).expect("a reader");
	assert!(room.track.open(0, Prev::First, NOW));
	assert_eq!(room.poll(reader), Got::Group { key: 0, frame: 0 });
	assert_eq!(room.read(reader, 0).0, Read::Pending);
	assert_eq!(room.track.append(0, 0, b"one", None, NOW), Wrote::Kept);
	assert_eq!(room.woken(), [Wake::Reader(reader)]);
	assert_eq!(room.read(reader, 0).1, b"one");
	room.close();
}

#[test]
fn a_group_that_nobody_wants_any_more_wakes_whoever_reads_it() {
	let mut room = Room::new();
	let want = Want {
		max_delay: Some(500),
		..LIVE
	};
	let reader = room.track.subscribe(&mut room.origin, want, NOW).expect("a reader");
	assert!(room.track.open(0, Prev::First, NOW));
	assert_eq!(room.poll(reader), Got::Group { key: 0, frame: 0 });
	assert_eq!(room.read(reader, 0).0, Read::Pending);
	assert_eq!(room.track.deadline(), None);
	// The next one begins, so this one is wanted for a while more.
	assert!(room.track.open(10, Prev::Group(0), 100));
	assert_eq!(room.woken(), [Wake::Reader(reader)]);
	let mut bytes = Vec::new();
	assert_eq!(room.track.read(reader, 0, 100, &mut bytes), Read::Pending);
	let due = room.track.deadline().expect("a deadline");
	assert!((600..=601).contains(&due), "{due}");
	room.track.clock(due - 1);
	assert_eq!(room.woken(), []);
	room.track.clock(due);
	assert_eq!(room.woken(), [Wake::Reader(reader)]);
	assert_eq!(room.track.deadline(), None);
	assert_eq!(room.track.read(reader, 0, due, &mut bytes), Read::Lost);
	room.close();
}

#[test]
fn a_group_that_lost_a_frame_is_never_whole() {
	let mut room = Room::new();
	let reader = room.track.subscribe(&mut room.origin, LIVE, NOW).expect("a reader");
	assert!(room.track.open(0, Prev::First, NOW));
	assert_eq!(room.track.append(0, 0, b"one", None, NOW), Wrote::Kept);
	// More than all of the slabs have.
	assert_eq!(room.track.append(0, 1, &[7; 65 * 4096], None, NOW), Wrote::Cut);
	assert_eq!(room.track.append(0, 2, b"three", None, NOW), Wrote::Unwanted);
	room.track.end(0, Finish::Whole { end_ts: None }, NOW);
	assert_eq!(room.poll(reader), Got::Group { key: 0, frame: 0 });
	assert_eq!(room.read(reader, 0).1, b"one");
	assert_eq!(
		room.read(reader, 0).0,
		Read::End {
			is_complete: false,
			end_ts: None
		}
	);
	room.close();
}
