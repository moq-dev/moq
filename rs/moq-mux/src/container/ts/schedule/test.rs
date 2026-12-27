use proptest::prelude::*;

use super::tests::{audio, set_psi};
use super::*;

/// The PES header [`audio`] writes.
const HEADER: usize = 14;

/// An audio track: the slots each PES has to go out in, a frame's bytes and milliseconds, the
/// frames each PES carries over and over, and when the first decodes.
#[derive(Clone, Debug)]
struct Audio {
	slots: u128,
	frame: usize,
	ms: u128,
	frames: Vec<u128>,
	phase: u128,
}

fn tracks() -> impl Strategy<Value = Audio> {
	(
		1..5_u128,
		100..1_200_usize,
		prop_oneof![Just(24), Just(32), Just(36)],
		proptest::collection::vec(1..6_u128, 1..5),
		0..160_u128,
	)
		.prop_map(|(slots, frame, ms, frames, phase)| Audio {
			slots,
			frame,
			ms,
			frames,
			phase,
		})
}

/// Lay four seconds of `tracks` out at `rate`, failing on a missed decode time.
fn lay(rate: u64, tracks: &[Audio]) -> Result<()> {
	let mut schedule = Schedule::new(Duration::from_secs(1));
	schedule.set_rate(Some(rate));
	let mut units = Vec::new();
	for (pid, track) in (1..).zip(tracks) {
		let buffer = Buffer {
			rate: 2_000_000,
			leak: None,
			size: Some(1_000_000),
			transport: 512,
			reach: PCR_INTERVAL * (track.slots - 1) as u32,
		};
		schedule.set_buffer(pid, buffer);
		let mut at = 2_000 + track.phase;
		for &frames in track.frames.iter().cycle() {
			if at > 6_000 {
				break;
			}
			units.push((at, pid, frames as usize * track.frame, buffer));
			at += frames * track.ms;
		}
	}
	units.sort_by_key(|&(at, ..)| at);
	schedule.set_tables(100);
	set_psi(&mut schedule);
	let mut led = None;
	for (at, pid, bytes, buffer) in units {
		let decode = at * 1_000_000;
		// The media leads the tables with the first unit of each half second.
		if led.replace(at / 500) != Some(at / 500) {
			schedule.lead(Tables {
				rate: Some(rate),
				added: Vec::new(),
			});
		}
		let by = decode - buffer.drain().as_nanos();
		let mut packets = audio(bytes);
		for packet in packets.as_chunks_mut::<{ TsPacket::SIZE }>().0 {
			packet[2] = pid as u8;
		}
		schedule.push(pid, Timing { by, decode }, packets, true)?;
	}
	while schedule.queued() {
		schedule.next(Some(u128::MAX))?;
	}
	Ok(())
}

fn fits(rate: u64, tracks: &[Audio]) -> bool {
	let mut schedule = Schedule::new(Duration::from_secs(1));
	set_psi(&mut schedule);
	let clocked = tracks.len() == 1;
	let demands: Vec<_> = tracks
		.iter()
		.map(|track| {
			let pcrs = if clocked { 8 * track.slots as usize } else { 0 };
			let packets = |frames: u128| (HEADER + frames as usize * track.frame + pcrs).div_ceil(PAYLOAD) as u128;
			Demand {
				slots: track.slots,
				cycle: (track.frames.iter())
					.map(|&frames| (packets(frames), frames * track.ms * 1_000_000))
					.collect(),
			}
		})
		.collect();
	schedule.fits(rate, &demands, clocked)
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(256))]

	/// At the lowest rate that fits, which leaves the least to spare, every PES the schedule lays
	/// is out by its decode time.
	#[test]
	fn a_rate_that_fits_misses_no_deadline(tracks in proptest::collection::vec(tracks(), 1..3)) {
		let rate = (2..50).map(|packets| packets * PACKET / 2).find(|&rate| fits(rate, &tracks));
		if let Some(rate) = rate {
			let laid = lay(rate, &tracks);
			prop_assert!(laid.is_ok(), "{rate} b/s: {laid:?}");
		}
	}
}

/// One PES in two slots takes the room of both, less what the tables may.
#[test]
fn a_rate_fits_by_what_the_slots_of_a_pes_hold() {
	let track = |bytes| {
		[Audio {
			slots: 2,
			frame: bytes,
			ms: 160,
			frames: vec![1],
			phase: 0,
		}]
	};
	// Ten positions: two copies of two table packets, and the end of one before them, leave five
	// for the PES and its PCRs.
	assert!(fits(5 * PACKET, &track(5 * PAYLOAD - HEADER - 16)));
	assert!(!fits(5 * PACKET, &track(5 * PAYLOAD - HEADER - 15)));
}

/// Announcing a program without streams leaves the rate that tables already queued bring.
#[test]
fn announcing_no_streams_keeps_a_queued_rate() {
	const RATE: u64 = 40 * PACKET;
	for queued in [Some(2 * RATE), None] {
		let mut schedule = Schedule::new(Duration::ZERO);
		schedule.set_tables(100);
		schedule.set_rate(Some(RATE));
		let push = |schedule: &mut Schedule, ms: u128| {
			let at = ms * 1_000_000;
			schedule
				.push(1, Timing { by: at, decode: at }, audio(100), true)
				.unwrap();
		};
		push(&mut schedule, 1_000);
		while schedule.next(None).unwrap().is_some() {}
		set_psi(&mut schedule);
		schedule.lead(Tables {
			rate: queued,
			added: Vec::new(),
		});
		push(&mut schedule, 1_200);
		schedule.clock_only().unwrap();
		assert_eq!(schedule.rate(), Some(RATE), "the queued tables have not gone out");
		let mut tables = 0;
		while let Some(slot) = schedule.next(None).unwrap() {
			tables += slot.tables;
		}
		assert_eq!(tables, 2);
		assert_eq!(schedule.rate(), queued);
	}
}

/// A second, in nanoseconds.
const SECOND: u128 = 1_000_000_000;
/// How far ahead of its placement the PTS of a PES can read: half of the 33-bit wrap.
const FAR: u128 = 47_721 * SECOND;

/// `count` packets on `pid`, the first starting a PES or section.
fn on(pid: u8, count: usize) -> Vec<u8> {
	let mut packets = audio(count * PAYLOAD - HEADER);
	for packet in packets.as_chunks_mut::<{ TsPacket::SIZE }>().0 {
		packet[2] = pid;
	}
	packets
}

/// Every slot laid until nothing is left: its index, whether it flags a jump, and the PIDs in it.
fn drain(schedule: &mut Schedule) -> Vec<(u128, bool, Vec<u16>)> {
	let mut slots = Vec::new();
	while let Some(slot) = schedule.next(None).unwrap() {
		let packets = slot.packets.as_chunks::<{ TsPacket::SIZE }>().0;
		slots.push((
			slot.index,
			slot.discontinuity,
			packets.iter().map(|packet| pid(packet)).collect(),
		));
		assert!(
			slots.len() < 5_000,
			"the clock runs on through what the publisher declared"
		);
	}
	slots
}

/// However far off a publisher places a decode time, the clock skips to it rather than lay every
/// slot before it, and flags the jump: with nothing left to send, and with a unit waiting behind
/// it on its PID, behind the tables that lead it, or for its decoder buffer to empty.
#[test]
fn a_decode_time_hours_off_is_skipped_to() {
	const RATE: u64 = 40 * PACKET;
	let near = 5 * SECOND;
	type Push = fn(&mut Schedule, u128);
	let nothing: Push = |schedule, near| {
		let times = (near, near + FAR);
		schedule.push_placed(7, times, 0, on(7, 2), false, Vec::new()).unwrap();
	};
	let its_pid: Push = |schedule, near| {
		for place in [near + FAR, near + SECOND] {
			let times = (place, place);
			schedule.push_placed(7, times, 0, on(7, 2), false, Vec::new()).unwrap();
		}
	};
	let tables: Push = |schedule, near| {
		schedule.lead(Tables {
			rate: schedule.rate(),
			added: vec![8],
		});
		for (pid, place) in [(7, near + FAR), (8, near + SECOND)] {
			let times = (place, place);
			schedule
				.push_placed(pid.into(), times, 0, on(pid, 2), false, Vec::new())
				.unwrap();
		}
	};
	let buffer: Push = |schedule, near| {
		for place in [near, near + SECOND] {
			let times = (place, place + FAR);
			schedule.push_placed(9, times, 0, on(9, 20), false, Vec::new()).unwrap();
		}
	};
	for (name, push, packets) in [
		("nothing", nothing, 2),
		("its PID", its_pid, 4),
		("tables", tables, 4),
		("its decoder buffer", buffer, 40),
	] {
		for rate in [None, Some(RATE)] {
			let mut schedule = Schedule::new(Duration::from_secs(1));
			schedule.set_rate(rate);
			schedule.set_tables(100);
			set_psi(&mut schedule);
			schedule.set_clock(1);
			schedule.set_buffer(
				9,
				Buffer {
					rate: 2_000_000,
					leak: None,
					size: Some(5_696),
					transport: 512,
					reach: Duration::from_millis(23),
				},
			);
			// The clock starts on a unit of its own.
			let start = Timing { by: near, decode: near };
			schedule.push(1, start, on(1, 1), true).unwrap();
			push(&mut schedule, near);
			let slots = drain(&mut schedule);
			let sent = slots.iter().flat_map(|(.., pids)| pids);
			assert_eq!(
				sent.filter(|pid| [7, 8, 9].contains(*pid)).count(),
				packets,
				"{name} at {rate:?}: every packet goes out"
			);
			assert!(slots.last().unwrap().0 >= slot(near + FAR), "{name} at {rate:?}");
			for pair in slots.windows(2) {
				assert_eq!(
					pair[1].1,
					pair[1].0 != pair[0].0 + 1,
					"{name} at {rate:?}: a jump is flagged"
				);
			}
		}
	}
}

/// A receiver may hold AVC and HEVC up to ten seconds before they decode, so a clock running to a
/// decode time that far off skips nothing.
#[test]
fn a_ten_second_decoder_delay_skips_nothing() {
	for rate in [None, Some(40 * PACKET)] {
		let mut schedule = Schedule::new(Duration::ZERO);
		schedule.set_rate(rate);
		let times = (SECOND, SECOND + DECODER_DELAY.as_nanos());
		schedule.push_placed(7, times, 0, on(7, 2), false, Vec::new()).unwrap();
		let slots = drain(&mut schedule);
		assert_eq!(slots.last().unwrap().0, slot(times.1));
		assert!(slots.windows(2).all(|pair| pair[1].0 == pair[0].0 + 1), "{rate:?}");
	}
}

/// Units forced out in one unpadded slot take along the tables that hold them back, however many
/// tables lead them, and the grid's copy of SI on a PID they carry goes whole ahead of them.
#[test]
fn a_burst_forced_out_takes_its_tables_along() {
	const UNITS: usize = 20_000;
	const SI: u8 = 0x12;
	let mut schedule = Schedule::new(Duration::ZERO);
	schedule.set_tables(100);
	set_psi(&mut schedule);
	schedule.set_clock(1);
	schedule.set_buffer(SI.into(), Buffer::SYSTEM);
	let si = Si {
		packets: on(SI, 20),
		period: Duration::from_millis(50),
	};
	schedule.set_si((SI.into(), 0x42), si);
	let at = |ms: u128| Timing {
		by: ms * 1_000_000,
		decode: ms * 1_000_000,
	};
	// A copy of the SI puts it in force, and a silence past its period leaves the next to the grid.
	schedule
		.push(1, at(1_000), [on(SI, 20), on(1, 1)].concat(), true)
		.unwrap();
	schedule.push(1, at(1_500), on(1, 1), true).unwrap();
	drain(&mut schedule);
	for _ in 0..UNITS {
		schedule.lead(Tables {
			rate: None,
			added: Vec::new(),
		});
		schedule.push(1, at(1_600), on(1, 1), false).unwrap();
	}
	schedule
		.push(1, at(1_600), [on(SI, 20), on(1, 1)].concat(), false)
		.unwrap();
	let mut laid = Vec::new();
	let mut tables = 0;
	while let Some(slot) = schedule.next(None).unwrap() {
		tables += slot.tables;
		laid.extend(
			slot.packets
				.as_chunks::<{ TsPacket::SIZE }>()
				.0
				.iter()
				.map(|packet| pid(packet)),
		);
	}
	assert_eq!(tables, UNITS, "every copy finishes");
	assert_eq!(laid.iter().filter(|&&pid| pid == 1).count(), UNITS + 1);
	assert_eq!(
		laid.iter().filter(|&&pid| pid == u16::from(SI)).count() % 20,
		0,
		"whole sections"
	);
	let first = |pid: u16| laid.iter().position(|&laid| laid == pid).unwrap();
	assert!(first(100) < first(1), "the tables lead the media they hold back");
}
