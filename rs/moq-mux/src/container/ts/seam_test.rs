//! Tests for [`Sent`](super::seam::Sent).

use super::fixture::{ACCESS, Flags, MS, Mux};
use super::seam::{Sent, Source};
use kodecs_mpegts::packet::pcr;

fn source(number: u64, identity: Option<&moq_net::Identity>) -> Source {
	Source {
		number,
		identity: identity.cloned(),
	}
}

/// Each marker's PID, counter and PCR, checking its shape.
fn read(markers: Option<bytes::Bytes>) -> Vec<(u16, u8, Option<u64>)> {
	let markers = markers.unwrap_or_default();
	let (packets, rest) = markers.as_chunks::<188>();
	assert!(rest.is_empty());
	let read = |packet: &[u8; 188]| {
		assert_eq!((packet[0], packet[3] & 0xf0, packet[4]), (0x47, 0x20, 183));
		assert_eq!(packet[5] & !0x10, 0x80, "the break is all it flags");
		(
			u16::from_be_bytes([packet[1], packet[2]]),
			packet[3] & 0x0f,
			pcr(packet),
		)
	};
	packets.iter().map(read).collect()
}

#[test]
fn only_another_publisher_breaks_the_output() {
	let (a, b) = (moq_net::Identity::random(), moq_net::Identity::random());
	let mut sent = Sent::default();
	assert!(!sent.breaks(&source(0, Some(&a))), "nothing has gone out");
	sent.note(source(0, Some(&a)), &[]);
	assert!(!sent.breaks(&source(0, Some(&a))));
	assert!(sent.breaks(&source(1, Some(&b))));
	assert!(
		!sent.breaks(&source(2, Some(&a))),
		"it came back before the one between sent anything"
	);
	assert!(sent.breaks(&source(1, None)));
	sent.note(source(1, None), &[]);
	assert!(!sent.breaks(&source(1, None)));
	assert!(
		sent.breaks(&source(2, None)),
		"two without an identity are not known alike"
	);
}

/// One marker per PID both sides carry, the clock's first, each under the counter its first
/// buffered packet continues, whether or not that one has a payload.
#[test]
fn markers_continue_into_the_first_buffered_packets() {
	let mut before = Mux::default();
	before
		.packet(0x1ff, Flags::pcr(5_000 * MS))
		.fill(0x100, 1)
		.fill(0x101, 1)
		.fill(0x1fff, 1)
		.fill(0x300, 1);
	let mut sent = Sent::default();
	sent.note(source(0, None), &before.bytes());

	let mut warm = Mux::default();
	warm.fill(0x100, 7).fill(0x101, 3);
	let skip = warm.out.len();
	// The media opens the group ahead of the clock; 0x400 never went out, and 0x300 is not here.
	warm.packet(0x100, ACCESS)
		.stuffing(0x101)
		.fill(0x101, 1)
		.fill(0x1fff, 1)
		.fill(0x400, 1)
		.packet(0x1ff, Flags::pcr(9_000 * MS))
		.packet(0x1ff, Flags::pcr(9_040 * MS));
	let markers = sent.markers(Some(0x1ff), warm.out[skip..].chunks(2 * 188), false);
	assert_eq!(
		read(markers),
		[
			(0x1ff, 15, Some(9_000 * MS)),
			(0x100, 6, None),
			// Its first packet has no payload, so repeats the counter.
			(0x101, 2, None),
		]
	);
}

/// A packet flagged with a transport error, or a PCR in a malformed field, is not read, since no
/// receiver reads it.
#[test]
fn a_corrupt_packet_is_no_first() {
	let mut before = Mux::default();
	before.packet(0x1ff, Flags::pcr(0));
	let mut sent = Sent::default();
	sent.note(source(0, None), &before.bytes());

	let mut after = Mux::default();
	for i in 1..=3 {
		after.packet(0x1ff, Flags::pcr(i * 40 * MS));
	}
	after.out[1] |= 0x80;
	after.out[188 + 4] = 200;
	let markers = sent.markers(Some(0x1ff), [&after.out[..]].into_iter(), false);
	assert_eq!(read(markers), [(0x1ff, 0, Some(3 * 40 * MS))]);
}

/// Every PID that carried a PCR is a clock: without its next one on hand it takes no marker, which
/// would leave that PCR undeclared, unless what is on hand shows it carries none any more.
#[test]
fn a_clock_is_declared_only_with_its_pcr() {
	let mut before = Mux::default();
	before
		.packet(0x100, Flags::pcr(0))
		.packet(0x200, Flags::pcr(7_000 * MS));
	let mut sent = Sent::default();
	sent.note(source(0, None), &before.bytes());

	let mut after = Mux::default();
	after.packet(0x100, Flags::pcr(40 * MS)).fill(0x200, 1);
	let markers = |after: &Mux, settled| read(sent.markers(Some(0x100), [&after.out[..]].into_iter(), settled));
	assert_eq!(markers(&after, false), [(0x100, 15, Some(40 * MS))]);
	assert_eq!(markers(&after, true), [(0x100, 15, Some(40 * MS)), (0x200, 15, None)]);
	after.packet(0x200, Flags::pcr(9_000 * MS));
	assert_eq!(
		markers(&after, false),
		[(0x100, 15, Some(40 * MS)), (0x200, 15, Some(9_000 * MS))]
	);
}
