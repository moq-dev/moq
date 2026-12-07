//! Tests for [`Packetizer`](super::rtp::Packetizer).
//!
//! Each feeds a synthetic constant-rate multiplex, its PCRs placed exactly at the rate with a
//! chosen phase and jitter and every other packet stamped with its place in the stream, to legs
//! that join, lose or restart apart, and compares the datagrams they send by sequence number.

use std::collections::BTreeMap;
use std::ops::Range;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::{Instant, Wall};

use super::fixture::WRAP;
use super::rtp::{Datagram, PACKETS, Packetizer};

const PCR_PID: u16 = 0x100;
const SSRC: u32 = 0x2022_0007;

/// 27 MHz ticks per second.
const HZ: u128 = 27_000_000;

/// One packet's time in ticks, scaled by the rate.
const PACKET: u128 = 188 * 8 * HZ;

/// PCR wraps since 1970 at the streams' start, so the wall clock reads 2028.
const WRAPS: u128 = 22_000;

/// A constant-rate multiplex: a PCR on [`PCR_PID`] every `every` packets, the rest on 0x101.
#[derive(Clone, Copy)]
struct Cbr {
	rate: u64,
	every: u64,
	/// The unwrapped PCR time of packet 0, in ticks.
	start: u128,
	/// Where in its packet's time each PCR sits, in ticks scaled by the rate.
	phase: u128,
	/// How far off its place PCR `n` is, in ticks.
	jitter: fn(u64) -> i64,
	/// The packet the clock jumps at, and by how many ticks, flagged as a discontinuity.
	jump: Option<(u64, i128)>,
	/// A PCR packet flagged corrupt, its PCR half a packet off.
	corrupt: Option<u64>,
	/// A PCR packet whose adaptation field runs a byte past the packet, its PCR half a packet off.
	malformed: Option<u64>,
}

impl Cbr {
	fn new(rate: u64) -> Self {
		Self {
			rate,
			every: 500,
			start: WRAPS * u128::from(WRAP) + 1_000 * HZ,
			phase: PACKET / 3,
			jitter: |_| 0,
			jump: None,
			corrupt: None,
			malformed: None,
		}
	}

	/// Packet `i`'s PCR time, unwrapped, in ticks.
	fn ticks(&self, i: u64) -> u128 {
		let jump = self.jump.filter(|(at, _)| i >= *at).map_or(0, |(_, by)| by);
		let exact = (self.start * u128::from(self.rate) + u128::from(i) * PACKET + self.phase) / u128::from(self.rate);
		(exact as i128 + i128::from((self.jitter)(i / self.every)) + jump) as u128
	}

	/// When a leg whose clock is `skew` ahead reads packet `i`.
	fn wall(&self, i: u64, skew: Duration) -> Wall {
		Wall::UNIX_EPOCH + Duration::from_nanos((self.ticks(i) * 1_000 / 27) as u64) + skew
	}

	fn packet(&self, i: u64) -> [u8; 188] {
		let mut packet = [0xff; 188];
		if i.is_multiple_of(self.every) {
			let corrupt = self.corrupt == Some(i);
			let malformed = self.malformed == Some(i);
			let off = if corrupt || malformed {
				PACKET / 2 / u128::from(self.rate)
			} else {
				0
			};
			let pcr = ((self.ticks(i) + off) % u128::from(WRAP)) as u64;
			let (base, ext) = (pcr / 300, pcr % 300);
			let flags = match self.jump {
				Some((at, _)) if at == i => 0x90,
				_ => 0x10,
			};
			let tei = if corrupt { 0x80 } else { 0 };
			let length = if malformed { 184 } else { 183 };
			packet[..6].copy_from_slice(&[0x47, tei | (PCR_PID >> 8) as u8, PCR_PID as u8, 0x20, length, flags]);
			packet[6..12].copy_from_slice(&[
				(base >> 25) as u8,
				(base >> 17) as u8,
				(base >> 9) as u8,
				(base >> 1) as u8,
				((base & 1) << 7) as u8 | 0x7e | (ext >> 8) as u8,
				ext as u8,
			]);
		} else {
			packet[..4].copy_from_slice(&[0x47, 0x01, 0x01, 0x10 | (i % 16) as u8]);
			packet[4..12].copy_from_slice(&i.to_be_bytes());
		}
		packet
	}
}

/// A leg reading `packets` of `cbr`, `run` at a time, its wall clock `skew` ahead.
struct Leg {
	cbr: Cbr,
	packetizer: Packetizer,
	skew: Duration,
	sent: BTreeMap<u16, Datagram>,
}

impl Leg {
	fn new(cbr: Cbr, rate: u64, skew: Duration) -> Self {
		Self {
			cbr,
			packetizer: Packetizer::new(rate, SSRC).unwrap(),
			skew,
			sent: BTreeMap::new(),
		}
	}

	fn read(&mut self, packets: Range<u64>, run: usize) -> crate::Result<()> {
		let at = Instant::now();
		let packets: Vec<u64> = packets.collect();
		for run in packets.chunks(run) {
			let bytes: Vec<u8> = run.iter().flat_map(|&i| self.cbr.packet(i)).collect();
			self.packetizer
				.push(&bytes, PCR_PID, at, self.cbr.wall(run[0], self.skew))?;
			while let Some(datagram) = self.packetizer.pop() {
				let sequence = u16::from_be_bytes([datagram.payload[2], datagram.payload[3]]);
				assert!(
					self.sent.insert(sequence, datagram).is_none(),
					"sequence {sequence} sent twice"
				);
			}
		}
		Ok(())
	}

	fn payloads(&self) -> BTreeMap<u16, Bytes> {
		self.sent
			.iter()
			.map(|(sequence, datagram)| (*sequence, datagram.payload.clone()))
			.collect()
	}
}

/// The stream packets datagram `payload` carries, those stamped with their place.
fn stamps(payload: &[u8]) -> Vec<Option<u64>> {
	payload[12..]
		.chunks(188)
		.map(|packet| (packet[2] == 0x01).then(|| u64::from_be_bytes(packet[4..12].try_into().unwrap())))
		.collect()
}

/// Every datagram `b` sent, `a` sent byte for byte, and `b` sent at least `least` of them.
fn assert_agree(a: &Leg, b: &Leg, least: usize) {
	let (a, b) = (a.payloads(), b.payloads());
	assert!(b.len() >= least, "the leg sent {} datagrams, not {least}", b.len());
	for (sequence, payload) in &b {
		let partner = a
			.get(sequence)
			.unwrap_or_else(|| panic!("sequence {sequence} only on one leg"));
		assert_eq!(payload, partner, "sequence {sequence} differs");
	}
}

/// Packets 7k to 7k + 6 of the stream, up to a constant, ride datagram k, whose timestamp is
/// its first packet's time at 90 kHz, under the SSRC given: what a 2022-7 receiver keys on.
#[kio::test]
async fn each_datagram_carries_seven_packets_at_their_place() {
	let cbr = Cbr::new(26_000_000);
	let mut leg = Leg::new(cbr, cbr.rate, Duration::ZERO);
	leg.read(0..20_000, 61).unwrap();
	let mut place = None;
	let mut last: Option<(u16, u32)> = None;
	for (sequence, datagram) in &leg.sent {
		let payload = &datagram.payload;
		assert_eq!(payload.len(), 12 + PACKETS * 188);
		assert_eq!(&payload[..2], &[0x80, 33], "version 2, payload type 33, no marker");
		assert_eq!(u32::from_be_bytes(payload[8..12].try_into().unwrap()), SSRC);
		let stamps = stamps(payload);
		let first = stamps
			.iter()
			.enumerate()
			.find_map(|(at, stamp)| stamp.map(|i| i - at as u64))
			.unwrap();
		for (at, stamp) in stamps.iter().enumerate() {
			assert!(
				stamp.is_none_or(|i| i == first + at as u64),
				"packets out of place in {sequence}"
			);
		}
		// Datagram k starts at stream packet 7k + c, for one c.
		let at = (first % 7, (first / 7 + 65_536 - u64::from(*sequence)) % 65_536);
		assert_eq!(
			*place.get_or_insert(at),
			at,
			"sequence {sequence} not its packets' place"
		);
		let timestamp = u32::from_be_bytes(payload[4..8].try_into().unwrap());
		if let Some((previous, then)) = last
			&& previous + 1 == *sequence
		{
			// 7 × 1,504 bits at 26 Mb/s is 36.44 ticks of 90 kHz.
			assert!(matches!(timestamp.wrapping_sub(then), 36 | 37), "{sequence}");
		}
		last = Some((*sequence, timestamp));
	}
	// Everything from the first PCR to the last, which confirms what came before it.
	assert_eq!(leg.sent.len(), 19_500 / 7, "{}", leg.sent.len());
	assert_eq!(leg.packetizer.anchors(), 1);
}

/// Two legs joining at different packets, cutting their reads apart and with wall clocks
/// 300 ms apart, send every datagram both carry identically, on PCRs with ±500 ns of jitter.
#[kio::test]
async fn legs_joining_apart_send_the_same_datagrams() {
	let mut cbr = Cbr::new(26_000_000);
	cbr.jitter = |n| (n * 7_919 % 27) as i64 - 13;
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..30_000, 61).unwrap();
	let mut b = Leg::new(cbr, cbr.rate, Duration::from_millis(300));
	b.read(7_777..30_000, 7 * 19).unwrap();
	assert_agree(&a, &b, 2_500);
	// From its anchoring on, the late leg sends every datagram its partner does.
	let first = *b.sent.keys().next().unwrap();
	let last = *b.sent.keys().last().unwrap();
	assert!(
		a.sent
			.range(first..=last)
			.all(|(sequence, _)| b.sent.contains_key(sequence))
	);
}

/// PCRs whose phase sits within the PCR's 500 ns accuracy of half a packet could put two legs
/// a packet apart however steady they are, so the packetizer refuses them rather than split
/// the pair: jitter-free, with ±500 ns of jitter, and with a constant error either way, as
/// two importers could each read.
#[kio::test]
async fn a_half_packet_phase_is_refused() {
	let jitters: [fn(u64) -> i64; 4] = [|_| 0, |n| (n * 7_919 % 27) as i64 - 13, |_| 13, |_| -13];
	for jitter in jitters {
		// 1,500 ticks a packet, so the half is exact.
		let mut cbr = Cbr::new(27_072_000);
		cbr.phase = PACKET / 2;
		cbr.start = WRAPS * u128::from(WRAP) / 1_500 * 1_500;
		cbr.jitter = jitter;
		let mut leg = Leg::new(cbr, cbr.rate, Duration::ZERO);
		let err = leg.read(0..40_000, 61).unwrap_err();
		assert!(err.to_string().contains("boundary between two packets"), "{err}");
		assert!(leg.sent.is_empty());
	}
}

/// A jitter-free phase just clear of that band anchors every leg alike and once: the anchored
/// phase, not the packet grid, is what each PCR is checked against.
#[kio::test]
async fn a_phase_clear_of_the_half_packet_anchors_alike_and_once() {
	let mut cbr = Cbr::new(27_072_000);
	cbr.phase = PACKET / 2 + 20 * u128::from(cbr.rate);
	cbr.start = WRAPS * u128::from(WRAP) / 1_500 * 1_500;
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..40_000, 61).unwrap();
	for join in [1, 3_001, 9_999] {
		let mut b = Leg::new(cbr, cbr.rate, Duration::from_millis(200));
		b.read(join..40_000, 50).unwrap();
		assert_agree(&a, &b, 4_000);
		assert_eq!(b.packetizer.anchors(), 1);
	}
	assert_eq!(a.packetizer.anchors(), 1);
}

/// A PCR phase that steps across a packet boundary, by less than the quarter packet a PCR may
/// stray, re-anchors the leg that anchored before it, so it numbers the stream as a leg
/// anchoring after it does rather than a packet apart.
#[kio::test]
async fn a_phase_crossing_a_packet_boundary_re_anchors_alike() {
	let mut cbr = Cbr::new(27_072_000);
	cbr.phase = PACKET / 2;
	cbr.start = WRAPS * u128::from(WRAP) / 1_500 * 1_500;
	cbr.jitter = |n| if n < 40 { -100 } else { 100 };
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..60_000, 61).unwrap();
	let mut b = Leg::new(cbr, cbr.rate, Duration::ZERO);
	b.read(25_000..60_000, 61).unwrap();
	assert_agree(&a, &b, 4_000);
	assert_eq!((a.packetizer.anchors(), b.packetizer.anchors()), (2, 1));
}

/// A leg started before the 33-bit PCR wraps and one started after it count the wraps from
/// the wall clock, so they number every datagram alike: a pacer counting the wraps it saw
/// would leave them 40,813 sequence numbers apart at 26 Mb/s.
#[kio::test]
async fn legs_on_either_side_of_a_pcr_wrap_agree() {
	let mut cbr = Cbr::new(26_000_000);
	cbr.start = (WRAPS + 1) * u128::from(WRAP) - HZ;
	// A second of packets at 26 Mb/s is 17,287.
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..60_000, 61).unwrap();
	let mut b = Leg::new(cbr, cbr.rate, Duration::from_millis(400));
	b.read(30_000..60_000, 61).unwrap();
	assert_agree(&a, &b, 4_000);
	// So does a leg that restarts across it.
	let mut c = Leg::new(cbr, cbr.rate, Duration::ZERO);
	c.read(0..10_000, 61).unwrap();
	let mut c = Leg {
		packetizer: Packetizer::new(cbr.rate, SSRC).unwrap(),
		..c
	};
	c.read(25_000..60_000, 61).unwrap();
	assert_agree(&a, &c, 4_000);
}

/// A leg losing four packets withholds every datagram it can no longer place, from the PCR
/// before the loss until it anchors again, and sends the rest byte for byte as its partner.
#[kio::test]
async fn a_loss_on_one_leg_is_withheld_and_the_rest_matches() {
	let cbr = Cbr::new(26_000_000);
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..40_000, 61).unwrap();
	let mut b = Leg::new(cbr, cbr.rate, Duration::ZERO);
	b.read(0..15_003, 61).unwrap();
	b.read(15_007..40_000, 61).unwrap();
	assert_agree(&a, &b, 4_000);
	for (sequence, datagram) in &b.sent {
		assert!(
			stamps(&datagram.payload)
				.iter()
				.flatten()
				.all(|i| !(15_003..15_007).contains(i)),
			"{sequence}"
		);
	}
	let missing = a.sent.keys().filter(|sequence| !b.sent.contains_key(sequence)).count();
	// The datagrams from the PCR before the loss to the next: those that anchor again are sent.
	assert!((70..=73).contains(&missing), "{missing} withheld");
	assert!(b.packetizer.withheld() > 0);
	assert_eq!(b.packetizer.anchors(), 2);
}

/// A flagged clock break re-anchors each leg on the new clock, and a leg joining after it
/// numbers it alike.
#[kio::test]
async fn a_flagged_clock_break_re_anchors_alike() {
	let mut cbr = Cbr::new(26_000_000);
	cbr.jump = Some((20_000, 12_345_678));
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..50_000, 61).unwrap();
	assert_eq!(a.packetizer.anchors(), 2);
	let mut b = Leg::new(cbr, cbr.rate, Duration::from_millis(100));
	b.read(25_000..50_000, 61).unwrap();
	assert_agree(&a, &b, 3_000);
}

/// A clock break that sets the PCR back would number the stream behind what was sent, reusing
/// its sequence numbers and timestamps, which a 2022-7 receiver drops as late: the export fails
/// so that the legs restart under another SSRC.
#[kio::test]
async fn a_clock_stepping_back_fails() {
	let mut cbr = Cbr::new(26_000_000);
	cbr.jump = Some((20_000, -2 * HZ as i128));
	let mut leg = Leg::new(cbr, cbr.rate, Duration::ZERO);
	let err = leg.read(0..50_000, 61).unwrap_err();
	assert!(err.to_string().contains("stepped back"), "{err}");
}

/// A clock break inside a run sends what the PCRs before it confirmed, as a leg whose run ends
/// before the break does.
#[kio::test]
async fn a_clock_break_inside_a_run_sends_what_was_confirmed() {
	let mut cbr = Cbr::new(26_000_000);
	cbr.jump = Some((20_000, 12_345_678));
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..50_000, 61).unwrap();
	let mut b = Leg::new(cbr, cbr.rate, Duration::ZERO);
	b.read(0..50_000, 3_000).unwrap();
	assert_agree(&a, &b, 3_000);
	assert_eq!(a.sent.keys().collect::<Vec<_>>(), b.sent.keys().collect::<Vec<_>>());
}

/// A PCR in a packet the demodulator flagged corrupt is not read: half a packet off, it would
/// otherwise fail the export as a multiplex off its rate.
#[kio::test]
async fn a_corrupt_pcr_is_not_read() {
	let mut cbr = Cbr::new(26_000_000);
	cbr.corrupt = Some(20_000);
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..40_000, 61).unwrap();
	assert_eq!(a.packetizer.anchors(), 1);
	let b_cbr = Cbr { corrupt: None, ..cbr };
	let mut b = Leg::new(b_cbr, cbr.rate, Duration::ZERO);
	b.read(0..40_000, 61).unwrap();
	assert_eq!(a.payloads().len(), b.payloads().len());
}

/// A PCR in a malformed adaptation field is not read, as passthrough and the release do not:
/// half a packet off, it would otherwise fail the export as a multiplex off its rate.
#[kio::test]
async fn a_pcr_in_a_malformed_adaptation_field_is_not_read() {
	let mut cbr = Cbr::new(26_000_000);
	cbr.malformed = Some(20_000);
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..40_000, 61).unwrap();
	assert_eq!(a.packetizer.anchors(), 1);
	let b_cbr = Cbr { malformed: None, ..cbr };
	let mut b = Leg::new(b_cbr, cbr.rate, Duration::ZERO);
	b.read(0..40_000, 61).unwrap();
	assert_eq!(a.payloads().len(), b.payloads().len());
}

/// A PCR off the rate fails the run that holds it, but what the PCRs before it confirmed in that
/// run is still sent.
#[kio::test]
async fn a_rate_failure_sends_what_was_confirmed() {
	let mut cbr = Cbr::new(26_000_000);
	// The ninth PCR, at packet 4,000, half a packet off: the eighth has anchored the export.
	cbr.jitter = |n| if n == 8 { (PACKET / 2 / 26_000_000) as i64 } else { 0 };
	let mut packetizer = Packetizer::new(cbr.rate, SSRC).unwrap();
	let bytes: Vec<u8> = (0..5_000).flat_map(|i| cbr.packet(i)).collect();
	let err = packetizer
		.push(&bytes, PCR_PID, Instant::now(), cbr.wall(0, Duration::ZERO))
		.unwrap_err();
	assert!(err.to_string().contains("does not run at --rtp-rate"), "{err}");
	assert_eq!(packetizer.anchors(), 1);
	assert!(std::iter::from_fn(|| packetizer.pop()).count() >= 490);
}

/// Datagrams withheld past their send time are not sent, so a clock that later steps back
/// over their numbers reuses none.
#[kio::test]
async fn a_step_back_over_withheld_datagrams_reuses_nothing() {
	let mut cbr = Cbr::new(26_000_000);
	// Back about 1,024 packets, behind the 500 the anchoring confirmed and withheld.
	cbr.jump = Some((4_000, -1_600_000));
	let mut leg = Leg::new(cbr, cbr.rate, Duration::ZERO);
	leg.read(0..3_500, 61).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	leg.read(3_500..20_000, 61).unwrap();
	assert!(leg.packetizer.withheld() >= 3_500, "{}", leg.packetizer.withheld());
	assert_eq!(leg.packetizer.anchors(), 2);
	assert!(leg.sent.len() > 1_500, "{}", leg.sent.len());
}

/// A multiplex 4 ppm off the rate given fails once its PCRs drift a quarter packet off their
/// places, or sooner, across a packet boundary, where they could not anchor again; 0.01 % off
/// while anchoring; and 0.4 % off, every PCR packets off the last, once eight in a row have
/// moved.
#[kio::test]
async fn a_multiplex_off_the_rate_given_fails() {
	let cbr = Cbr::new(26_000_000);
	for (rate, packets, anchored) in [
		(25_999_900, 200_000, true),
		(26_000_100, 200_000, true),
		(26_002_600, 10_000, false),
		(26_100_000, 10_000, false),
	] {
		let mut leg = Leg::new(cbr, rate, Duration::ZERO);
		let err = leg.read(0..packets, 61).unwrap_err();
		assert!(err.to_string().contains("does not run at --rtp-rate"), "{rate}: {err}");
		assert_eq!(leg.packetizer.anchors() == 1, anchored, "{rate}");
	}
}

/// A leg on the right rate that loses packets again and again before it anchors is not taken
/// for one off the rate: a PCR that agrees between two losses shows the rate holds.
#[kio::test]
async fn losses_while_anchoring_are_not_a_rate_off() {
	let cbr = Cbr::new(26_000_000);
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..40_000, 61).unwrap();
	let mut b = Leg::new(cbr, cbr.rate, Duration::ZERO);
	// Two packets lost after every third PCR, ten times over: no anchoring reaches eight.
	let mut from = 0;
	for loss in 1..=10 {
		let at = loss * 1_500 + 3;
		b.read(from..at, 61).unwrap();
		from = at + 2;
	}
	b.read(from..40_000, 61).unwrap();
	assert_agree(&a, &b, 2_000);
	assert_eq!(b.packetizer.anchors(), 1);
}

/// A leg losing a different number of packets in each of twelve PCR intervals in a row, as
/// congestion does, moves every PCR off the last by whole packets, not by the drift a wrong rate
/// shows: it anchors again once the losses stop.
#[kio::test]
async fn a_loss_burst_while_anchoring_is_not_a_rate_off() {
	let cbr = Cbr::new(26_000_000);
	let mut a = Leg::new(cbr, cbr.rate, Duration::ZERO);
	a.read(0..40_000, 61).unwrap();
	let mut b = Leg::new(cbr, cbr.rate, Duration::ZERO);
	let mut from = 0;
	for (interval, lost) in [3, 1, 4, 1, 5, 9, 2, 6, 5, 3, 5, 8].into_iter().enumerate() {
		let at = 10_000 + interval as u64 * 500 + 250;
		b.read(from..at, 61).unwrap();
		from = at + lost;
	}
	b.read(from..40_000, 61).unwrap();
	assert_agree(&a, &b, 2_000);
	assert_eq!(b.packetizer.anchors(), 2);
}

/// A datagram is due [`HOLD`](super::rtp::HOLD) after the release of its last packet, so it keeps
/// the release's pacing; packets it never confirms it holds no longer than a second of them.
#[kio::test]
async fn a_datagram_is_stamped_with_its_last_packets_release() {
	let cbr = Cbr::new(26_000_000);
	let mut packetizer = Packetizer::new(cbr.rate, SSRC).unwrap();
	let start = Instant::now();
	for i in 0..10_000u64 {
		let at = start.saturating_add(Duration::from_micros(i * 58));
		packetizer
			.push(&cbr.packet(i), PCR_PID, at, cbr.wall(i, Duration::ZERO))
			.unwrap();
	}
	let mut count = 0;
	while let Some(datagram) = packetizer.pop() {
		let stamps = stamps(&datagram.payload);
		let last = stamps.iter().rev().flatten().next().unwrap();
		let at = start.saturating_add(Duration::from_micros(last * 58));
		assert!(
			datagram.released.duration_since(at) < Duration::from_micros(58 * 7),
			"{last}"
		);
		count += 1;
	}
	assert!(count > 800);
	assert!(Packetizer::new(1_000, SSRC).is_err(), "less than a datagram a second");
}

/// The packets an anchoring waited on were released longer than [`HOLD`](super::rtp::HOLD) ago,
/// so they are withheld rather than sent at once: no datagram leaves the packetizer past due.
#[kio::test]
async fn a_datagram_past_its_send_time_is_withheld() {
	let cbr = Cbr::new(26_000_000);
	let mut packetizer = Packetizer::new(cbr.rate, SSRC).unwrap();
	let start = Instant::now();
	let mut count = 0;
	for i in 0..10_000u64 {
		let at = start.saturating_add(Duration::from_micros(i * 58));
		packetizer
			.push(&cbr.packet(i), PCR_PID, at, cbr.wall(i, Duration::ZERO))
			.unwrap();
		while let Some(datagram) = packetizer.pop() {
			assert!(datagram.released.saturating_add(super::rtp::HOLD) >= at, "{i}");
			count += 1;
		}
	}
	assert!(count > 800);
	assert!(packetizer.withheld() > 1_500, "{}", packetizer.withheld());
}
