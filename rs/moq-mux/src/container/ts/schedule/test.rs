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
