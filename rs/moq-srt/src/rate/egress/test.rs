use std::time::Duration;

use moq_net::bandwidth::{Cap, Rate};

use super::*;

const VIDEO: u16 = 0x1001;
const AUDIO: u16 = 0x1002;
const PMT: u16 = 0x1000;
/// What the first packet of a unit carries behind its adaptation field and 14-byte PES header.
const FIRST: u64 = 184 - 2 - 14;

/// An egress capped to `bytes` a second, with a second of burst.
fn egress(bytes: u64) -> (Egress, Limit) {
	let limit = Limit::new(Cap::new(Rate::from_bps(bytes * 8)));
	let credit = Credit::default();
	credit.cap(limit.clone(), Instant::ZERO);
	(Egress::new(credit, false), limit)
}

fn at(ms: u64) -> Instant {
	Instant::ZERO.saturating_add(Duration::from_millis(ms))
}

/// One TS packet of `pid`, its payload filled up from `head`.
fn packet(pid: u16, counter: u8, start: bool, access: bool, head: &[u8]) -> [u8; PACKET] {
	let mut packet = [0xab; PACKET];
	packet[..4].copy_from_slice(&[
		0x47,
		u8::from(start) << 6 | (pid >> 8) as u8,
		pid as u8,
		if access { 0x30 } else { 0x10 } | counter & 0x0f,
	]);
	let from = if access {
		packet[4..6].copy_from_slice(&[1, 0x40]);
		6
	} else {
		4
	};
	packet[from..from + head.len()].copy_from_slice(head);
	packet
}

/// A PES of `packets` on `pid`, numbered on from `counter`, opening a group when `access`.
fn unit(pid: u16, counter: &mut u8, packets: usize, access: bool) -> Bytes {
	let stream = if pid == VIDEO { 0xe0 } else { 0xc0 };
	let header = [0, 0, 1, stream, 0, 0, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1];
	let mut unit = Vec::new();
	for i in 0..packets {
		let head: &[u8] = if i == 0 { &header } else { &[] };
		unit.extend_from_slice(&packet(pid, *counter, i == 0, access && i == 0, head));
		*counter = (*counter + 1) & 0x0f;
	}
	unit.into()
}

fn drain(egress: &mut Egress) -> Vec<(Instant, Bytes)> {
	std::iter::from_fn(|| egress.ready()).collect()
}

/// The counters on `pid` in `sent`.
fn counters(sent: &[(Instant, Bytes)], pid: u16) -> Vec<u8> {
	sent.iter()
		.flat_map(|(_, payload)| payload.as_chunks::<PACKET>().0)
		.filter(|bytes| Packet::new(bytes).pid == pid)
		.map(|bytes| bytes[3] & 0x0f)
		.collect()
}

/// A group without credit for its first packet is skipped to its end, whatever credit returns
/// meanwhile, and the next one is numbered on from the last sent.
#[test]
fn a_skipped_group_stays_skipped_and_leaves_no_gap() {
	let (mut egress, _) = egress(1_900);
	let mut counter = 0;
	let group = unit(VIDEO, &mut counter, 10, true);
	egress.push(at(0), group.slice(..7 * PACKET), false, at(0));
	egress.push(at(0), group.slice(7 * PACKET..), false, at(0));
	assert_eq!(counters(&drain(&mut egress), VIDEO), Vec::from_iter(0..10));
	// The burst less 168 and nine times 184 leaves 76, too little for a group's 168.
	egress.push(at(1), unit(VIDEO, &mut counter, 2, true), false, at(1));
	assert!(egress.is_empty());
	egress.push(at(900), unit(VIDEO, &mut counter, 2, false), false, at(900));
	assert!(egress.is_empty(), "a group resumed from its middle");
	egress.push(at(940), unit(VIDEO, &mut counter, 2, true), false, at(950));
	let sent = drain(&mut egress);
	assert_eq!(counters(&sent, VIDEO), [10, 11]);
	assert_eq!(sent[0].0, at(940), "nothing waited, so its stamp stays");
}

/// An admitted group goes out to its end, each payload when the credit covers it and stamped that
/// much later, and the group that starts meanwhile is skipped.
#[test]
fn an_admitted_group_is_paced_to_its_end() {
	let (mut egress, _) = egress(2_000);
	let mut counter = 0;
	let group = unit(VIDEO, &mut counter, 21, true);
	let payloads = [0, 7, 14].map(|from| group.slice(from * PACKET..(from + 7) * PACKET));
	for payload in &payloads {
		egress.push(at(0), payload.clone(), false, at(0));
	}
	assert_eq!(drain(&mut egress), [(at(0), payloads[0].clone())]);
	egress.push(at(10), unit(VIDEO, &mut counter, 1, true), false, at(10));
	// 1272 bytes, then 1288 in each payload after, against 2000 and 2 more a millisecond.
	for (due, payload) in [(280, 1), (924, 2)] {
		assert_eq!(egress.due, Some(at(due)));
		egress.settle(at(due));
		assert_eq!(drain(&mut egress), [(at(due), payloads[payload].clone())]);
	}
	assert!(egress.is_empty(), "the group that started behind it was not skipped");
}

/// Audio waits behind the video group being paced, no more than a burst of it, but audio alone
/// past the cap is skipped like video.
#[test]
fn audio_rides_behind_paced_video_only() {
	let (mut egress, _) = egress(2_000);
	let (mut video, mut audio) = (0, 0);
	let group = unit(VIDEO, &mut video, 14, true);
	egress.push(at(0), group.slice(..7 * PACKET), false, at(0));
	egress.push(at(0), group.slice(7 * PACKET..), false, at(0));
	for _ in 0..20 {
		egress.push(at(0), unit(AUDIO, &mut audio, 1, true), false, at(0));
	}
	let mut sent = drain(&mut egress);
	assert_eq!(sent.len(), 1);
	while let Some(due) = egress.due {
		egress.settle(due);
		sent.extend(drain(&mut egress));
	}
	assert_eq!(sent[1].1, group.slice(7 * PACKET..), "audio overtook the video");
	assert_eq!(counters(&sent, AUDIO), Vec::from_iter(0..(2_000 / FIRST) as u8));

	let (mut egress, _) = self::egress(2_000);
	for _ in 0..20 {
		egress.push(at(0), unit(AUDIO, &mut audio, 1, true), false, at(0));
	}
	assert_eq!(drain(&mut egress).len() as u64, 2_000 / FIRST);
	assert!(egress.is_empty(), "audio past its cap piled up");

	// A group that starts inside a unit isn't marked, so no unit may count on it.
	let later = at(5_000);
	egress.push(later, unit(AUDIO, &mut audio, 1, false), false, later);
	assert_eq!(drain(&mut egress).len(), 1, "audio stayed out for want of a mark");
	for _ in 0..20 {
		egress.push(later, unit(AUDIO, &mut audio, 1, false), false, later);
	}
	assert_eq!(drain(&mut egress).len() as u64, 2_000 / 170 - 1);
	assert!(egress.is_empty(), "unmarked audio ran past its cap");
}

/// A skipped packet still sends the clock and break its adaptation field holds, without media,
/// the counter standing still.
#[test]
fn a_skipped_group_keeps_the_clock() {
	let (mut egress, _) = egress(1_900);
	let mut counter = 0;
	let spent = unit(VIDEO, &mut counter, 10, true);
	egress.push(at(0), spent.slice(..7 * PACKET), false, at(0));
	egress.push(at(0), spent.slice(7 * PACKET..), false, at(0));
	assert_eq!(drain(&mut egress).len(), 2);
	let clock = [0x12, 0x34, 0x56, 0x78, 0xfe, 0x01];
	let mut group = unit(VIDEO, &mut counter, 3, true).to_vec();
	group[4..12].copy_from_slice(&[7, 0x50, 0x12, 0x34, 0x56, 0x78, 0xfe, 0x01]);
	group[12..26].copy_from_slice(&[0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1]);
	group[2 * PACKET + 3] |= 0x20;
	group[2 * PACKET + 4..][..2].copy_from_slice(&[1, 0x80]);
	egress.push(at(1), group.into(), false, at(1));
	let expected = |flags: u8, clock: &[u8]| {
		let mut packet = [0xff; PACKET];
		packet[..6].copy_from_slice(&[0x47, 0x10, 0x01, 0x29, 183, flags]);
		packet[6..6 + clock.len()].copy_from_slice(clock);
		packet
	};
	let sent = drain(&mut egress);
	assert_eq!(sent.len(), 1);
	assert_eq!(sent[0].1, [expected(0x10, &clock), expected(0x80, &[])].concat());
	egress.push(at(5_000), unit(VIDEO, &mut counter, 1, true), false, at(5_000));
	assert_eq!(counters(&drain(&mut egress), VIDEO), [10]);
}

/// A stream carried verbatim marks no groups: MPEG-2 video starts one at a sequence header, and
/// anything else, other video included, at every unit.
#[test]
fn verbatim_streams_start_groups_of_their_own() {
	let (mut egress, _) = egress(1_500);
	let picture = |head: &[u8]| -> Bytes {
		let mut unit = vec![0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1];
		unit.extend_from_slice(head);
		packet(VIDEO, 0, true, false, &unit).to_vec().into()
	};
	// All but 42 bytes.
	let mut counter = 0;
	let spent = unit(AUDIO, &mut counter, 8, false);
	egress.push(at(0), spent.slice(..4 * PACKET), false, at(0));
	egress.push(at(0), spent.slice(4 * PACKET..), false, at(0));
	assert_eq!(drain(&mut egress).len(), 2);
	let sequence = picture(&SEQUENCE_HEADER);
	egress.push(at(0), sequence.clone(), false, at(0));
	assert!(egress.is_empty(), "a sequence without credit was sent");
	let later = at(5_000);
	egress.push(later, picture(&[0, 0, 1, 0]), false, later);
	assert!(egress.is_empty(), "a picture without its sequence was sent");
	egress.push(later, sequence, false, later);
	assert_eq!(drain(&mut egress).len(), 1);

	// Video of a codec with no sequence header.
	let other = |counter| -> Bytes {
		let head = [0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1, 0, 0, 1, 0xb6];
		packet(0x1004, counter, true, false, &head).to_vec().into()
	};
	let later = at(10_000);
	for counter in 0..20 {
		egress.push(later, other(counter), false, later);
	}
	assert_eq!(drain(&mut egress).len(), 1_500 / 170, "it ran past its cap");
	let later = at(20_000);
	egress.push(later, other(20), false, later);
	assert_eq!(drain(&mut egress).len(), 1, "it never came back");

	// A section on a media PID, then a PMT on its own.
	let section = |pid, table| -> Bytes { packet(pid, 0, true, false, &[0, table, 0xb0, 13]).to_vec().into() };
	let before = egress.credit.shared(later).meter.0.as_mut().unwrap().1.available(later);
	egress.push(later, section(PMT, PMT_TABLE_ID), false, later);
	egress.push(later, section(0x1003, 0xfc), false, later);
	assert_eq!(drain(&mut egress).len(), 2);
	let after = egress.credit.shared(later).meter.0.as_mut().unwrap().1.available(later);
	assert_eq!(before - after, 184, "only the section is media");
}

/// A zero cap holds the group in progress and skips the rest while tables still flow once it is
/// idle, and lifting it lets the group end.
#[tokio::test(start_paused = true)]
async fn a_zero_cap_pauses_the_media() {
	let start = Instant::now();
	let limit = Limit::new(Cap::new(Rate::from_mbps(1)));
	let credit = Credit::default();
	credit.cap(limit.clone(), start);
	let mut egress = Egress::new(credit, false);
	let mut counter = 0;
	let table: Bytes = packet(0, 0, true, false, &[0, 0, 0xb0, 13]).to_vec().into();
	let group = unit(VIDEO, &mut counter, 7, true);
	egress.push(start, group.slice(..PACKET), false, start);
	limit.set(Cap::new(Rate::ZERO));
	egress.wait().await;
	egress.push(start, table.clone(), false, start);
	assert_eq!(drain(&mut egress).len(), 2, "tables cost nothing");

	egress.push(start, group.slice(PACKET..), false, start);
	for _ in 0..1_000 {
		egress.push(start, table.clone(), false, start);
		egress.push(start, unit(VIDEO, &mut counter, 1, true), false, start);
	}
	assert_eq!(egress.waiting_bytes, 6 * PACKET, "a pause piled up");
	let waited = Duration::from_secs(60);
	assert!(clock::timeout(waited, egress.wait()).await.is_err(), "nothing is due");
	limit.set(None);
	egress.wait().await;
	assert_eq!(
		drain(&mut egress),
		[(start.saturating_add(waited), group.slice(PACKET..))]
	);
}

/// A repair spends only what the payload waiting to go out leaves, so loss reports can't hold a
/// paced group back.
#[test]
fn repairs_leave_the_waiting_payload_its_credit() {
	let (mut egress, _) = egress(2_000);
	let mut counter = 0;
	let group = unit(VIDEO, &mut counter, 14, true);
	egress.push(at(0), group.slice(..7 * PACKET), false, at(0));
	egress.credit.repair(at(0), |_| 700);
	egress.push(at(0), group.slice(7 * PACKET..), false, at(0));
	let due = egress.due.expect("the second payload waits");
	for ms in 0..due.saturating_duration_since(at(0)).as_millis() as u64 {
		egress.credit.repair(at(ms), |budget| {
			assert_eq!(budget, 0, "a repair could take the credit at {ms} ms");
			0
		});
	}
	egress.settle(due);
	assert_eq!(drain(&mut egress).len(), 2);
	egress
		.credit
		.repair(due.saturating_add(Duration::from_millis(50)), |budget| {
			assert!(budget >= 100, "only {budget} bytes to spare");
			100
		});
}

/// A passthrough group is skipped as a whole, but a unit in progress on another PID ends whole
/// first, and one that began in the skipped group stays out. Nothing is renumbered.
#[test]
fn a_skipped_passthrough_group_cuts_no_unit() {
	let limit = Limit::new(Cap::new(Rate::from_bps(8 * 6 * PACKET as u64)).with_burst(Duration::from_secs(2)));
	let credit = Credit::default();
	credit.cap(limit, Instant::ZERO);
	let mut egress = Egress::new(credit, true);
	let (mut video, mut audio) = (0, 0);
	let units: Vec<Bytes> = (0..3).map(|_| unit(AUDIO, &mut audio, 4, false)).collect();
	let mut push = |ms, starts, packets: &[Bytes]| {
		egress.push(at(ms), packets.concat().into(), starts, at(ms));
		drain(&mut egress)
	};
	// Eleven of the twelve packets the burst covers.
	let first = [unit(VIDEO, &mut video, 5, true), units[0].slice(..2 * PACKET)];
	assert_eq!(push(0, true, &first).len(), 1);
	assert_eq!(push(0, false, &[unit(VIDEO, &mut video, 4, false)]).len(), 1);
	let skipped = [
		unit(VIDEO, &mut video, 1, true),
		units[0].slice(2 * PACKET..),
		units[1].slice(..2 * PACKET),
	];
	assert_eq!(push(1, true, &skipped), [], "its credit is still to come");
	// Another publisher taking over declares the break in a run of its own.
	let mut seam = packet(AUDIO, 0, false, false, &[183, 0x80]);
	seam[3] = 0x20;
	let seam = Bytes::copy_from_slice(&seam);
	let sent = push(1_000, false, std::slice::from_ref(&seam));
	let ended = units[0].slice(2 * PACKET..);
	assert_eq!(sent, [(at(1_000), ended), (at(1_000), seam)]);
	let next = unit(VIDEO, &mut video, 1, true);
	let resumed = [next.clone(), units[1].slice(2 * PACKET..), units[2].clone()];
	let sent = push(3_000, true, &resumed);
	let expected = [&next[..], &units[2]].concat();
	assert_eq!(
		sent.iter()
			.flat_map(|(_, payload)| payload.to_vec())
			.collect::<Vec<_>>(),
		expected
	);
}

/// A passthrough multiplex is whatever its publisher sent, so no bytes may panic.
#[test]
fn arbitrary_packets_are_harmless() {
	use rand::{Rng, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(1);
	for passthrough in [true, false] {
		let credit = Credit::default();
		credit.cap(Limit::new(Cap::new(Rate::from_kbps(100))), Instant::ZERO);
		let mut egress = Egress::new(credit, passthrough);
		for ms in 0..20_000 {
			let mut payload = vec![0; 1 + rng.next_u32() as usize % (7 * PACKET)];
			rng.fill_bytes(&mut payload);
			// A few PIDs, so each sees every kind of packet.
			for bytes in payload.as_chunks_mut::<PACKET>().0 {
				bytes[1] &= 0xe0;
				bytes[2] &= 0x23;
				bytes[4] %= 200;
			}
			egress.push(at(ms), payload.into(), ms % 7 == 0, at(ms));
			egress.settle(at(ms));
			drain(&mut egress);
		}
	}
}
