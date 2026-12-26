use super::*;
use crate::range_set::ArrayRangeSet;

const GENERATION: u64 = 7;

/// Packet `number`, of 100 bytes, sent that many milliseconds in
fn lost(number: u64, answered: bool) -> LostPacket {
	LostPacket {
		number,
		time_sent: Instant::ZERO.saturating_add(Duration::from_millis(number)),
		path_generation: GENERATION,
		size: 100,
		ecn: false,
		answered,
	}
}

/// The records of packets 0 to 9
fn ten() -> LostPackets {
	let mut packets = LostPackets::default();
	for pn in 0..10 {
		packets.insert(lost(pn, true));
	}
	packets
}

/// Make room in `window` bytes with nothing in flight
fn make_room(packets: &mut LostPackets, window: u64) {
	packets.make_room(Instant::ZERO, window, 0, |_| ());
}

fn numbers(packets: &LostPackets) -> Vec<u64> {
	packets
		.records
		.iter()
		.flat_map(|records| &records.packets)
		.map(|packet| packet.number)
		.collect()
}

/// The numbers taken once an ACK of `acked` arrives
fn acknowledge(packets: &mut LostPackets, acked: &[u64]) -> Vec<u64> {
	let mut ranges = ArrayRangeSet::new();
	for &pn in acked {
		ranges.insert_one(pn);
	}
	let mut buf = Vec::new();
	frame::Ack::encode(0, &ranges, None, false, &mut buf);
	let Some(Ok(frame::Frame::Ack(ack))) = frame::Iter::new(buf.into(), false).unwrap().next() else {
		panic!("an ACK decodes as one");
	};
	let mut taken = Vec::new();
	packets.take_acked(&ack, |packet| taken.push(packet.number));
	taken.sort_unstable();
	taken
}

/// The oldest records go first, and only as many as the window needs
#[test]
fn makes_room_from_the_oldest() {
	let mut packets = ten();
	make_room(&mut packets, 1000);
	assert_eq!(numbers(&packets), (0..10).collect::<Vec<_>>());
	// One taken no longer counts
	assert_eq!(acknowledge(&mut packets, &[5]), [5]);
	make_room(&mut packets, 900);
	assert_eq!(packets.len(), 9);
	make_room(&mut packets, 399);
	assert_eq!(numbers(&packets), [7, 8, 9]);
	make_room(&mut packets, 0);
	assert!(packets.is_empty());
}

#[test]
fn takes_what_an_ack_covers() {
	let mut packets = LostPackets::default();
	for pn in [1, 2, 5, 9, 12] {
		packets.insert(lost(pn, true));
	}
	assert_eq!(acknowledge(&mut packets, &[0, 3, 4, 10, 20]), [0; 0]);
	assert_eq!(acknowledge(&mut packets, &[2, 3, 4, 5, 11, 12, 13]), [2, 5, 12]);
	assert_eq!(numbers(&packets), [1, 9]);
	make_room(&mut packets, 200);
	assert_eq!(numbers(&packets), [1, 9]);
}

#[test]
fn expires_by_age() {
	let mut packets = ten();
	let now = Instant::ZERO.saturating_add(Duration::from_millis(12));
	packets.expire(now, Duration::from_millis(5));
	assert_eq!(numbers(&packets), [7, 8, 9]);
	make_room(&mut packets, 300);
	assert_eq!(numbers(&packets), [7, 8, 9]);
}

/// An answered loss forgotten to make room stays a loss for as long as its record would have
/// lasted, so late ACKs of the rest undo no answer, not even one that empties the records
#[test]
fn a_forgotten_loss_is_never_spurious() {
	let mut packets = ten();
	make_room(&mut packets, 200);
	assert_eq!(acknowledge(&mut packets, &[8, 9]), [8, 9]);
	assert!(packets.is_empty());
	assert!(!packets.all_spurious(GENERATION));

	// Packet 7 is the last one forgotten
	let age = Duration::from_millis(5);
	packets.expire(Instant::ZERO.saturating_add(Duration::from_millis(12)), age);
	packets.insert(lost(12, true));
	acknowledge(&mut packets, &[12]);
	assert!(!packets.all_spurious(GENERATION));
	packets.expire(Instant::ZERO.saturating_add(Duration::from_millis(13)), age);
	assert!(packets.records.is_none());
	assert!(packets.all_spurious(GENERATION));
}

/// The records of one flight stay together as later ACKs find more of it lost, however far the
/// window was cut in between, until its age passes
#[test]
fn a_flights_losses_outlive_a_cut_window() {
	let at = |ms| Instant::ZERO.saturating_add(Duration::from_millis(ms));
	let age = Duration::from_millis(20);
	let mut packets = LostPackets::default();
	packets.make_room(at(10), 1000, 1200, |_| ());
	for pn in 0..10 {
		packets.insert(lost(pn, true));
	}
	packets.expire(at(11), age);
	packets.make_room(at(11), 300, 200, |_| panic!("forgot a loss of the flight"));
	packets.insert(lost(10, true));
	acknowledge(&mut packets, &(0..11).collect::<Vec<_>>());
	assert!(packets.all_spurious(GENERATION));

	// A flight as old as the records it kept no longer does
	packets.make_room(at(11), 300, 1200, |_| ());
	for pn in 20..30 {
		packets.insert(lost(pn, true));
	}
	packets.expire(at(32), age);
	let mut forgotten = Vec::new();
	packets.make_room(at(32), 300, 200, |packet| forgotten.push(packet.number));
	assert_eq!(forgotten, (20..27).collect::<Vec<_>>());
	acknowledge(&mut packets, &[27, 28, 29]);
	assert!(!packets.all_spurious(GENERATION));
	assert!(packets.all_spurious(GENERATION + 1), "another path's loss");
}
