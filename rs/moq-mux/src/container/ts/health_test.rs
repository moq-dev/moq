//! The TR 101 290 counts an import and a multiplex report.

use std::collections::HashMap;

use kodecs_mpegts::mux_rate::PCR_WRAP;

use super::{Import, Programs, psi, stats::Snapshot};

const PMT_PID: u16 = 0x0100;
/// MPEG-2 video, read for its clock only. It carries the PCR, on adaptation-only packets
/// that repeat its counter.
const VIDEO: u16 = 0x0101;
/// A second MPEG-2 video PID, so a fault on one can be shown to stay there.
const PEER: u16 = 0x0102;
/// PCR ticks per millisecond.
const MS: u64 = 27_000;

/// One part of the feed, for a test to leave out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
	Pat,
	Pmt,
	Pcr,
	Pes(u16),
}

/// A single-program feed built packet by packet, so a test can leave a part out without
/// breaking a continuity counter, or break one on purpose.
#[derive(Default)]
struct Feed {
	cc: HashMap<u16, u8>,
	out: Vec<u8>,
	/// Packets in each 10 ms slot of [`run`](Self::run), padded with stuffing as a
	/// constant-rate multiplexer pads whatever it leaves out. Zero pads nothing.
	slot: usize,
}

impl Feed {
	fn header(&mut self, pid: u16, pusi: bool, adaptation: bool, payload: bool) -> Vec<u8> {
		let counter = self.cc.entry(pid).or_default();
		// Only a payload packet advances the counter; one without repeats the last.
		let cc = if payload {
			let cc = *counter;
			*counter = (cc + 1) & 0x0f;
			cc
		} else {
			counter.wrapping_sub(1) & 0x0f
		};
		let afc = (u8::from(adaptation) << 1) | u8::from(payload);
		vec![
			0x47,
			(u8::from(pusi) << 6) | (pid >> 8) as u8,
			pid as u8,
			(afc << 4) | cc,
		]
	}

	fn push(&mut self, mut pkt: Vec<u8>) {
		pkt.resize(188, 0xff);
		self.out.extend(pkt);
	}

	fn psi(&mut self, pid: u16, section: &[u8]) {
		let mut pkt = self.header(pid, true, false, true);
		pkt.push(0);
		pkt.extend_from_slice(section);
		self.push(pkt);
	}

	fn pat(&mut self) {
		let entry = [0x00, 0x01, 0xe0 | (PMT_PID >> 8) as u8, PMT_PID as u8];
		self.psi(0, &psi::section(0x00, 1, 0, 0, 0, &entry));
	}

	/// A PMT listing `pids` as MPEG-2 video, with the clock on [`VIDEO`].
	fn pmt(&mut self, version: u8, pids: &[u16]) {
		let mut body = vec![0xe0 | (VIDEO >> 8) as u8, VIDEO as u8, 0xf0, 0x00];
		for &pid in pids {
			body.extend_from_slice(&[0x02, 0xe0 | (pid >> 8) as u8, pid as u8, 0xf0, 0x00]);
		}
		self.psi(PMT_PID, &psi::section(0x02, 1, version, 0, 0, &body));
	}

	/// An adaptation-only clock packet; `flag` sets `discontinuity_indicator`.
	fn pcr(&mut self, ticks: u64, flag: bool) {
		let (base, ext) = (ticks / 300, ticks % 300);
		let mut pkt = self.header(VIDEO, false, true, false);
		pkt.extend_from_slice(&[
			183,
			0x10 | if flag { 0x80 } else { 0 },
			(base >> 25) as u8,
			(base >> 17) as u8,
			(base >> 9) as u8,
			(base >> 1) as u8,
			((base as u8 & 1) << 7) | 0x7e | (ext >> 8) as u8,
			ext as u8,
		]);
		self.push(pkt);
	}

	/// A PES start with `pts` (90 kHz); `flag` gives it an adaptation field that sets
	/// `discontinuity_indicator`.
	fn pes(&mut self, pid: u16, pts: u64, flag: bool) {
		let pts = pts & ((1 << 33) - 1);
		let mut pkt = self.header(pid, true, flag, true);
		if flag {
			pkt.extend_from_slice(&[1, 0x80]);
		}
		pkt.extend_from_slice(&[
			0x00,
			0x00,
			0x01,
			0xe0,
			0x00,
			0x00,
			0x80,
			0x80,
			0x05,
			0x21 | ((pts >> 29) as u8 & 0x0e),
			(pts >> 22) as u8,
			((pts >> 14) as u8 & 0xfe) | 1,
			(pts >> 7) as u8,
			((pts << 1) as u8 & 0xfe) | 1,
		]);
		self.push(pkt);
	}

	fn null(&mut self) {
		self.push(vec![0x47, 0x1f, 0xff, 0x10]);
	}

	/// The feed from `from` to `to` ms on a clock reading `clock(t)` PCR ticks at `t` ms: the
	/// PAT and PMT every 100 ms, a PCR every 10 ms, a PES on each video PID every 40 ms
	/// stamped on the same clock, and a null packet closing each 10 ms. `keep` drops parts.
	fn run(&mut self, from: u64, to: u64, clock: impl Fn(u64, Part) -> u64, keep: impl Fn(u64, Part) -> bool) {
		for t in (from..to).step_by(10) {
			let start = self.out.len();
			if t % 100 == 0 {
				if keep(t, Part::Pat) {
					self.pat();
				}
				if keep(t, Part::Pmt) {
					self.pmt(0, &[VIDEO, PEER]);
				}
			}
			// On a constant-rate feed the PCR must occupy the same packet position
			// in every slot, even when the tables aren't due.
			while (self.out.len() - start) / 188 < self.slot.min(2) {
				self.null();
			}
			if keep(t, Part::Pcr) {
				self.pcr(clock(t, Part::Pcr) % PCR_WRAP, false);
			}
			if t % 40 == 0 {
				for pid in [VIDEO, PEER] {
					if keep(t, Part::Pes(pid)) {
						self.pes(pid, clock(t, Part::Pes(pid)) / 300, false);
					}
				}
			}
			self.null();
			while (self.out.len() - start) / 188 < self.slot {
				self.null();
			}
		}
	}

	fn clean(&mut self, from: u64, to: u64) {
		self.run(from, to, |t, _| t * MS, |_, _| true);
	}

	/// Where each null packet starts.
	fn nulls(&self) -> Vec<usize> {
		(0..self.out.len())
			.step_by(188)
			.filter(|&at| self.out[at + 1] & 0x1f == 0x1f && self.out[at + 2] == 0xff)
			.collect()
	}

	fn last_packet(&mut self) -> &mut [u8] {
		let len = self.out.len();
		&mut self.out[len - 188..]
	}

	/// Import the feed in `chunk`-byte pieces.
	fn import(&self, chunk: usize) -> Snapshot {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let mut import = Import::new(broadcast, catalog.reserve());
		for piece in self.out.chunks(chunk) {
			import.decode_at(piece, None).unwrap();
		}
		import.stats()
	}

	/// The counts, the same whether the feed arrives in whole packets or in pieces that
	/// split them.
	fn stats(&self) -> Snapshot {
		let stats = self.import(188 * 7);
		assert_eq!(stats, self.import(100), "the counts depend on how the input was split");
		stats
	}
}

fn all(_: u64, _: Part) -> bool {
	true
}

/// Advance the paused clock by `ms`.
async fn wait(ms: u64) {
	tokio::time::advance(std::time::Duration::from_millis(ms)).await;
}

/// Before any rate is measured, a PCR that stops or freezes while chunks keep arriving is
/// counted once on arrival, with the tables and PTS that stop with it.
#[tokio::test(start_paused = true)]
async fn a_stalled_pcr_does_not_freeze_timing_checks() {
	for continuing in [false, true] {
		for repeated in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let mut import = Import::new(broadcast, catalog.reserve());
			let mut feed = Feed::default();
			feed.clean(0, 100);
			import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
			for t in (100..=1_000).step_by(100) {
				wait(100).await;
				if continuing {
					feed.pat();
					feed.pmt(0, &[VIDEO, PEER]);
					feed.pes(VIDEO, t * 90, false);
					feed.pes(PEER, t * 90, false);
				}
				if repeated {
					feed.pcr(90 * MS, false);
				}
				feed.null();
				import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
			}
			let stats = import.stats();
			assert_eq!(stats.pcr_repetition_error, 1, "{continuing} {repeated}: {stats:?}");
			assert_eq!(stats.pat_error, 2 * u64::from(!continuing), "{stats:?}");
			assert_eq!(stats.pmt_error, 2 * u64::from(!continuing), "{stats:?}");
			assert_eq!(stats.pts_error, 2 * u64::from(!continuing), "{stats:?}");
		}
	}
}

/// Once the PCR has measured a constant rate, a PCR that stops or freezes is timed by the
/// packets the multiplex carries on with, so the counts speak for the encoder's insertion
/// whether the input is read offline, in any pieces, without any time passing.
#[tokio::test(start_paused = true)]
async fn a_measured_multiplex_times_a_stalled_pcr_by_its_packets() {
	let stalled = |t: u64| (3_000..4_000).contains(&t);
	for continuing in [false, true] {
		for frozen in [false, true] {
			let mut feed = Feed {
				slot: 6,
				..Default::default()
			};
			feed.clean(0, 3_000);
			feed.run(
				3_000,
				5_000,
				|t, part| {
					if part == Part::Pcr && stalled(t) {
						2_990 * MS
					} else {
						t * MS
					}
				},
				|t, part| {
					!stalled(t)
						|| match part {
							Part::Pcr => frozen,
							_ => continuing,
						}
				},
			);
			let stats = feed.stats();
			assert_eq!(stats.pcr_repetition_error, 1, "{continuing} {frozen}: {stats:?}");
			let late = 2 * u64::from(!continuing);
			assert_eq!(
				(stats.pat_error, stats.pmt_error, stats.pts_error),
				(late, late, late),
				"{continuing} {frozen}: {stats:?}"
			);
		}
	}
}

/// Batched or delayed delivery of a clean feed is no insertion fault: a measured multiplex
/// ignores arrival, and an unmeasured one lets each chunk's own PCR answer for its delay.
#[tokio::test(start_paused = true)]
async fn batched_delivery_of_a_clean_feed_counts_nothing() {
	for measured in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = Import::new(broadcast, catalog.reserve());
		let mut feed = Feed {
			slot: 6,
			..Default::default()
		};
		if measured {
			// Long enough to measure the rate, then a packet at a time, with a long wait in
			// front of packets that carry no PCR.
			feed.clean(0, 3_000);
			import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
			feed.clean(3_000, 5_000);
			for (i, packet) in feed.out.chunks(188).enumerate() {
				if i % 40 == 1 {
					wait(400).await;
				}
				import.decode_at(packet, None).unwrap();
			}
		} else {
			// Too short to measure: chunks of 20 packets, each carrying a PCR, 400 ms apart.
			feed.clean(0, 1_500);
			for chunk in feed.out.chunks(188 * 20) {
				wait(400).await;
				import.decode_at(chunk, None).unwrap();
			}
		}
		assert_eq!(import.stats().health(), [0; 9], "measured {measured}");
	}
}

/// A real constant-rate capture, its delivery paused partway as a sink joining a report
/// pauses it, then resumed a packet at a time: the rate its PCR measured times the rest, so
/// the pause counts nothing.
#[tokio::test(start_paused = true)]
async fn a_paused_cbr_capture_counts_nothing() {
	const CLIP: &[u8] = include_bytes!("test_data/bbb5s_cbr.ts");
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	let half = CLIP.len() / 2 / 188 * 188;
	import.decode_at(&CLIP[..half], None).unwrap();
	wait(1_000).await;
	for packet in CLIP[half..].chunks(188) {
		import.decode_at(packet, None).unwrap();
	}
	let import = import.finish().unwrap();
	assert_eq!(import.stats().health(), [0; 9]);
}

/// A flagged break without a PCR still voids the measured rate: a stall after the
/// multiplex changed rate is timed at the rate measured since, never the one before.
#[tokio::test(start_paused = true)]
async fn a_flagged_break_without_a_pcr_remeasures_the_rate() {
	let stalled = |t: u64| (5_200..6_200).contains(&t);
	let mut feed = Feed {
		slot: 6,
		..Default::default()
	};
	feed.clean(0, 3_000);
	let mut flag = feed.header(VIDEO, false, true, false);
	flag.extend_from_slice(&[183, 0x80]);
	feed.push(flag);
	// Twice the rate from the break on: the window spanning it would keep the old one.
	feed.slot = 12;
	feed.run(3_000, 7_000, |t, _| t * MS, |t, _| !stalled(t));
	let stats = feed.stats();
	assert_eq!(
		(
			stats.pat_error,
			stats.pmt_error,
			stats.pts_error,
			stats.pcr_repetition_error
		),
		(2, 2, 2, 1),
		"{stats:?}"
	);
}

#[tokio::test(start_paused = true)]
async fn a_declared_pcr_that_never_arrives_is_missing() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	let mut feed = Feed::default();
	feed.run(0, 100, |t, _| t * MS, |_, part| part != Part::Pcr);
	import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
	wait(100).await;
	feed.null();
	import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
	assert_eq!(import.stats().pcr_repetition_error, 0, "exactly 100 ms is on time");
	wait(1).await;
	feed.null();
	import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
	assert_eq!(import.stats().pcr_repetition_error, 1);
}

/// A stopped input advances nothing until it resumes, and neither EOF nor a timer adds
/// time: what resumes it says whether the encoder stopped too. A PCR that resumes on time
/// was only delayed in delivery. One that steps by the outage counts it, with the PTS the
/// step leaves late. One still missing leaves arrival to time its own outage, while the
/// tables and PTS that resume with it answer for their delay.
#[tokio::test(start_paused = true)]
async fn a_stopped_input_is_judged_by_what_resumes_it() {
	#[derive(Clone, Copy, Debug)]
	enum Resume {
		Eof,
		Delayed,
		Stepped,
		Stalled,
	}
	for resume in [Resume::Eof, Resume::Delayed, Resume::Stepped, Resume::Stalled] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = Import::new(broadcast, catalog.reserve());
		let mut feed = Feed::default();
		feed.clean(0, 100);
		import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
		wait(1_000).await;
		assert_eq!(import.stats().health(), [0; 9], "no timer");
		match resume {
			Resume::Eof => {}
			Resume::Delayed => feed.clean(100, 200),
			Resume::Stepped => feed.clean(1_000, 1_100),
			Resume::Stalled => feed.run(100, 200, |t, _| t * MS, |_, part| part != Part::Pcr),
		}
		import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
		let import = import.finish().unwrap();
		let stats = import.stats();
		let (pat, pts, pcr) = match resume {
			Resume::Eof | Resume::Delayed => (0, 0, 0),
			Resume::Stepped => (0, 2, 1),
			Resume::Stalled => (0, 0, 1),
		};
		assert_eq!(
			(
				stats.pat_error,
				stats.pmt_error,
				stats.pts_error,
				stats.pcr_repetition_error
			),
			(pat, pat, pts, pcr),
			"{resume:?}: {stats:?}"
		);
	}
}

/// Input held behind a suspected clock step keeps the arrival it came with and is graded
/// at it once routed: neither the later input that releases it nor EOF re-times it.
#[tokio::test(start_paused = true)]
async fn held_input_is_graded_at_its_own_arrival() {
	for eof in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = Import::new(broadcast, catalog.reserve());
		let mut feed = Feed::default();
		feed.clean(0, 200);
		import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
		wait(50).await;
		// The PCR alone steps back: held until a stream says whether the source stepped.
		feed.pcr((190 * MS + PCR_WRAP - 5_000 * MS) % PCR_WRAP, false);
		import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
		assert!(import.held() >= 188, "the step is held");
		wait(200).await;
		if eof {
			import.finish_in_place().unwrap();
		} else {
			// The streams carry on 200 ms later without a PCR, clearing the step: the PCR
			// is missing from when the held one arrived.
			feed.pes(VIDEO, 200 * 90, false);
			feed.pes(PEER, 200 * 90, false);
			import.decode_at(&std::mem::take(&mut feed.out), None).unwrap();
			assert!(import.held() < 188, "the step cleared");
		}
		let stats = import.stats();
		assert_eq!(stats.pcr_repetition_error, u64::from(!eof), "eof {eof}: {stats:?}");
		assert_eq!(stats.pat_error, 0, "eof {eof}: {stats:?}");
	}
}

/// `part` is missing for `len` ms after 1 s.
fn gap(part: Part, len: u64) -> impl Fn(u64, Part) -> bool {
	move |t, p| p != part || !(t > 1_000 && t < 1_000 + len)
}

#[tokio::test(start_paused = true)]
async fn a_clean_feed_counts_nothing() {
	let mut feed = Feed::default();
	feed.clean(0, 3_000);
	let stats = feed.stats();
	assert_eq!(stats.health(), [0; 9], "{stats:?}");
	assert_eq!(stats.crc_error, 0);
	for pid in [VIDEO, PEER] {
		assert_eq!(stats.streams[&pid].units, 75, "every PES on {pid:#x} was read");
	}
}

/// The PCR is graded on its values: a gap over 100 ms counts under both checks, a shorter
/// one under neither, the wrap is no gap, and a step back is a discontinuity only. The clock
/// steps back alone: the media stepping with it would restart the import instead.
#[tokio::test(start_paused = true)]
async fn pcr_gaps_are_graded_on_their_values() {
	let stats = |clock: &dyn Fn(u64, Part) -> u64, keep: &dyn Fn(u64, Part) -> bool| {
		let mut feed = Feed::default();
		feed.run(0, 2_000, clock, keep);
		feed.stats()
	};
	let pcr = |clock: &dyn Fn(u64, Part) -> u64, keep: &dyn Fn(u64, Part) -> bool| {
		let stats = stats(clock, keep);
		let health = stats.health();
		assert_eq!(
			(&health[..6], health[8]),
			(&[0; 6][..], 0),
			"only the PCR checks move: {stats:?}"
		);
		(stats.pcr_repetition_error, stats.pcr_discontinuity_indicator_error)
	};
	let steady = |t: u64, _: Part| t * MS;
	assert_eq!(pcr(&steady, &gap(Part::Pcr, 150)), (1, 1), "a 150 ms gap");
	assert_eq!(pcr(&steady, &gap(Part::Pcr, 80)), (0, 0), "an 80 ms gap");
	assert_eq!(pcr(&steady, &gap(Part::Pcr, 100)), (0, 0), "a gap of exactly 100 ms");
	assert_eq!(pcr(&|t, _| PCR_WRAP - 1_000 * MS + t * MS, &all), (0, 0), "the wrap");
	assert_eq!(
		pcr(
			&|t, part| if t < 1_000 || part != Part::Pcr {
				t * MS
			} else {
				(t - 500) * MS
			},
			&all
		),
		(0, 1),
		"an unsignalled step back"
	);

	// An unsignalled 500 ms jump also stretches the program clock by 510 ms, which makes
	// the PAT and the PMT each just late. The 40 ms PES cadence absorbs it.
	let jump = stats(&|t, _| if t < 1_000 { t * MS } else { (t + 500) * MS }, &all);
	assert_eq!(
		(jump.pcr_repetition_error, jump.pcr_discontinuity_indicator_error),
		(1, 1),
		"an unsignalled 500 ms jump"
	);
	assert_eq!((jump.pat_error, jump.pmt_error), (1, 1), "{jump:?}");
	assert_eq!(jump.health().iter().sum::<u64>(), 4, "{jump:?}");
}

/// The same 500 ms jump, signalled on the PCR PID, is a new time base and grades nothing.
#[tokio::test(start_paused = true)]
async fn a_signalled_jump_is_not_graded() {
	let mut feed = Feed::default();
	feed.clean(0, 1_000);
	feed.pcr(1_500 * MS, true);
	feed.run(1_000, 2_000, |t, _| (t + 500) * MS, all);
	let stats = feed.stats();
	assert_eq!(stats.health(), [0; 9], "{stats:?}");
}

/// A missing PAT counts once for each half second of program clock it is missing, and
/// a PAT exactly 0.5 s late is on time.
#[tokio::test(start_paused = true)]
async fn a_late_pat_counts_once_per_half_second() {
	for (len, count) in [(400, 0), (500, 0), (800, 1), (1_200, 2)] {
		let mut feed = Feed::default();
		feed.run(0, 3_000, |t, _| t * MS, gap(Part::Pat, len));
		let stats = feed.stats();
		assert_eq!(stats.pat_error, count, "PAT missing for {len} ms");
		assert_eq!(stats.pmt_error, 0, "PAT missing for {len} ms");
	}
}

/// PID 0 carries only PATs, in the clear.
#[tokio::test(start_paused = true)]
async fn pid_zero_carries_only_clear_pats() {
	let mut feed = Feed::default();
	feed.clean(0, 500);
	feed.psi(0, &psi::section(0x02, 1, 0, 0, 0, &[0xe1, 0x01, 0xf0, 0x00]));
	feed.pat();
	feed.last_packet()[3] |= 0x80;
	feed.clean(500, 1_000);
	let stats = feed.stats();
	assert_eq!(stats.pat_error, 2, "{stats:?}");
}

#[tokio::test(start_paused = true)]
async fn a_late_pmt_counts_on_its_own_check() {
	let mut feed = Feed::default();
	feed.run(0, 3_000, |t, _| t * MS, gap(Part::Pmt, 800));
	let stats = feed.stats();
	assert_eq!((stats.pmt_error, stats.pat_error), (1, 0), "{stats:?}");
}

/// A 1 s gap in one stream's PTS counts once, on that stream.
#[tokio::test(start_paused = true)]
async fn a_pts_gap_counts_on_its_own_pid() {
	let mut feed = Feed::default();
	feed.run(0, 3_000, |t, _| t * MS, gap(Part::Pes(PEER), 1_000));
	let stats = feed.stats();
	assert_eq!(stats.pts_error, 1, "{stats:?}");
	assert_eq!(stats.streams[&PEER].pts_error, 1);
	assert_eq!(stats.streams[&VIDEO].pts_error, 0);
}

/// A stream a PMT revision drops has no PTS cadence left to grade.
#[tokio::test(start_paused = true)]
async fn a_stream_the_pmt_drops_has_no_pts_cadence() {
	let mut feed = Feed::default();
	feed.clean(0, 1_000);
	for t in (1_000..3_000).step_by(100) {
		feed.pmt(1, &[VIDEO]);
		feed.run(
			t,
			t + 100,
			|t, _| t * MS,
			|_, part| part != Part::Pmt && part != Part::Pes(PEER),
		);
	}
	let stats = feed.stats();
	assert_eq!(stats.health(), [0; 9], "{stats:?}");
}

/// The continuity counts after a feed with `fault` applied at 500 ms on [`PEER`]: stream
/// wide, on `PEER`'s row, and the transport errors.
fn continuity(fault: impl Fn(&mut Feed)) -> (u64, u64, u64) {
	let mut feed = Feed::default();
	feed.clean(0, 500);
	fault(&mut feed);
	feed.clean(500, 1_000);
	let stats = feed.stats();
	(
		stats.continuity_count_error,
		stats.streams[&PEER].continuity_count_error,
		stats.transport_error,
	)
}

#[tokio::test(start_paused = true)]
async fn continuity_errors_follow_iso_13818_1() {
	assert_eq!(continuity(|_| {}), (0, 0, 0), "the control");
	let lost = |feed: &mut Feed| {
		feed.pes(PEER, 500 * 90, false);
		feed.out.truncate(feed.out.len() - 188);
	};
	assert_eq!(continuity(lost), (1, 1, 0), "a lost packet");
	let copies = |n: usize| {
		move |feed: &mut Feed| {
			feed.pes(PEER, 500 * 90, false);
			let packet = feed.last_packet().to_vec();
			for _ in 0..n {
				feed.out.extend_from_slice(&packet);
			}
		}
	};
	assert_eq!(
		continuity(copies(1)),
		(0, 0, 0),
		"the one duplicate ISO 13818-1 permits"
	);
	assert_eq!(continuity(copies(2)), (1, 1, 0), "a third copy");
	let jump = |flag: bool| {
		move |feed: &mut Feed| {
			feed.cc.insert(PEER, 9);
			feed.pes(PEER, 500 * 90, flag);
		}
	};
	assert_eq!(continuity(jump(false)), (1, 1, 0), "a counter jump");
	assert_eq!(
		continuity(jump(true)),
		(0, 0, 0),
		"a jump declared by discontinuity_indicator"
	);
}

/// A packet flagged corrupt counts `Transport_error` and nothing else, even when its
/// counter jumps too.
#[tokio::test(start_paused = true)]
async fn a_corrupt_packet_counts_only_a_transport_error() {
	let tei = |feed: &mut Feed| {
		feed.cc.insert(PEER, 9);
		feed.pes(PEER, 500 * 90, false);
		feed.last_packet()[1] |= 0x80;
	};
	assert_eq!(continuity(tei), (0, 0, 1));

	let mut feed = Feed::default();
	feed.clean(0, 500);
	tei(&mut feed);
	feed.clean(500, 1_000);
	let stats = feed.stats();
	assert_eq!(stats.streams[&PEER].transport_error, 1);
	assert_eq!(stats.health().iter().sum::<u64>(), 1, "{stats:?}");

	// Nor does a corrupt clock packet 300 ms out, or a corrupt packet on PID 0 that starts
	// some other table.
	let mut feed = Feed::default();
	feed.clean(0, 500);
	feed.pcr(800 * MS, false);
	feed.last_packet()[1] |= 0x80;
	feed.psi(0, &psi::section(0x02, 1, 0, 0, 0, &[0xe1, 0x01, 0xf0, 0x00]));
	feed.last_packet()[1] |= 0x80;
	feed.clean(500, 1_000);
	let stats = feed.stats();
	assert_eq!(stats.transport_error, 2, "{stats:?}");
	assert_eq!(stats.health().iter().sum::<u64>(), 2, "{stats:?}");
}

#[tokio::test(start_paused = true)]
async fn the_last_partial_packet_is_graded_at_eof() {
	let mut feed = Feed::default();
	feed.clean(0, 500);
	feed.out.extend_from_slice(&[0; 100]);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	import.decode_at(&feed.out, None).unwrap();
	assert_eq!(import.stats().sync_byte_error, 0);
	assert_eq!(import.finish().unwrap().stats().sync_byte_error, 1);
}

/// One corrupt sync byte is an error without losing sync; two in a row lose it, and five
/// good ones acquire it again, so the next corrupt byte counts once more.
#[tokio::test(start_paused = true)]
async fn sync_is_lost_after_two_corrupt_sync_bytes() {
	let mut feed = Feed::default();
	feed.clean(0, 2_000);
	let nulls = feed.nulls();
	// A null packet: no counter to break.
	feed.out[nulls[50]] = 0x00;
	let stats = feed.stats();
	assert_eq!(
		(stats.sync_byte_error, stats.ts_sync_loss),
		(1, 0),
		"one corrupt sync byte"
	);
	assert_eq!(stats.health().iter().sum::<u64>(), 1, "{stats:?}");

	// At 1.01 s the null is followed by an adaptation-only PCR packet, whose loss breaks
	// no counter either.
	feed.out[nulls[101]] = 0x00;
	feed.out[nulls[101] + 188] = 0x00;
	feed.out[nulls[150]] = 0x00;
	let stats = feed.stats();
	assert_eq!((stats.sync_byte_error, stats.ts_sync_loss), (4, 1), "{stats:?}");
	assert_eq!(stats.health().iter().sum::<u64>(), 5, "{stats:?}");
}

/// Bytes inserted into the stream move the packet grid: the old grid finds no sync byte
/// twice running, so sync is lost once, and acquired again on the new one.
#[tokio::test(start_paused = true)]
async fn a_shifted_grid_loses_sync_once() {
	let mut feed = Feed::default();
	feed.clean(0, 1_000);
	feed.out.extend_from_slice(&[0x00; 10]);
	feed.clean(1_000, 2_000);
	let stats = feed.stats();
	assert_eq!((stats.sync_byte_error, stats.ts_sync_loss), (2, 1), "{stats:?}");
	assert_eq!(stats.health().iter().sum::<u64>(), 3, "{stats:?}");
}

/// Every program's importer grades every packet of the multiplex, so a fault counts once.
#[tokio::test(start_paused = true)]
async fn a_multiplex_counts_each_fault_once() {
	let origin = crate::source::produce_origin();
	let mut programs = Programs::new(
		origin,
		moq_net::Path::from_static("event.hang"),
		crate::catalog::Config::default(),
	);
	let mut data = super::import::test::two_programs();
	let mut corrupt = vec![0x47, 0x9f, 0xff, 0x10];
	corrupt.resize(188, 0xff);
	data.extend_from_slice(&corrupt);
	let mut null = vec![0x47, 0x1f, 0xff, 0x10];
	null.resize(188, 0xff);
	data.extend_from_slice(&null);
	programs.decode_at(&data, None).unwrap();
	assert_eq!(programs.stats().transport_error, 1);
}
