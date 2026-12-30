//! One-shot SCTE-35 fixture generator: inject splice sections into an MPEG-TS.
//!
//! Reads an input TS (e.g. an ffmpeg/GStreamer clip), re-declares its program with a
//! SCTE-35 PID (program-level CUEI + stream_type 0x86), and splices five
//! `splice_info_section`s at 5/25/50/70/85% of the packet span, spread far enough apart
//! to land on distinct video frames in these clips.
//! Writes the result. Used to build the checked-in SCTE-35 test fixtures.
//!
//!   cargo run -p moq-mux --example scte35_inject -- input.ts output.ts <set>
//!
//! `<set>` picks the cue set (one per fixture family, see [`SETS`]).

use std::collections::HashSet;

use anyhow::Context;
use base64::Engine;
use kodecs_mpegts::descriptor::Descriptor;
use kodecs_mpegts::health::Continuation;
use kodecs_mpegts::packet::{PatReader, Pid, SectionReassembler, StreamType, VersionNumber};
use kodecs_mpegts::psi::{self, Es, PatUpdate, Pmt};
use kodecs_mpegts::write;

// First PID we try for the injected SCTE-35 stream. We walk upward from here to dodge any
// PID the input program already uses.
const SCTE_PID_START: u16 = 0x0021;

// One cue set per fixture: 4 real splice_info_sections from the threefive project
// (MIT, github.com/futzu/threefive) plus 1 custom built for these fixtures and
// validated with the threefive decoder. The 15 sections are all distinct.
const SETS: [(&str, [&str; 5]); 3] = [
	// splice_insert family: canonical w/ break_duration + avail descriptor; OUT w/o
	// duration; IN w/ duration; w/ DTMF descriptor; custom (event 0xED150001, 30 s break).
	(
		"gst480i",
		[
			"/DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowo=",
			"/DAqAAAAAAAA///wDwUAAAASf0/+dihKegABEv8ACgAIQ1VFSQAAABIe1kvb",
			"/DAvAAAAAAAA///wFAVAAAT2f+/+eMpEWX4A9zFAAAEL/wAKAAhDVUVJAAAACwRZmfY=",
			"/DAsAAAAAAAAAP/wDwUAAABef0/+zPACTQAAAAAADAEKQ1VFSbGfMTIxIxGolm0=",
			"/DAlAAAAAAAAAP/wFAXtFQABf+/+AKupUP4AKTLg7RUBAQAAHeTNOw==",
		],
	),
	// time_signal/segmentation family: placement opportunity; URN-UUID UPID; three
	// segmentation descriptors; multi-UPID w/ pts_time > 2^32; custom (avail "EDIS",
	// pts_time > 2^32).
	(
		"bbb5s",
		[
			"/DAvAAAAAAAA///wBQb+dGKQoAAZAhdDVUVJSAAAjn+fCAgAAAAALKChijUCAKnMZ1g=",
			"/DBZAAAAAAAA///wBQb+AAAAAABDAkFDVUVJAAAACn//AAApMuAPLXVybjp1dWlkOmFhODViYmI2LTVjNDMtNGI2YS1iZWJiLWVlM2IxM2ViNzk5ORAAAFz7UQA=",
			"/DBhAAAAAAAA///wBQb+qM1E7QBLAhdDVUVJSAAArX+fCAgAAAAALLLXnTUCAAIXQ1VFSUgAACZ/nwgIAAAAACyy150RAAACF0NVRUlIAAAnf58ICAAAAAAsstezEAAAihiGnw==",
			"/DCSAAAAAAAAAP/wBQb/RgeVUgB8AhdDVUVJbs6+VX+/CAgAAAAABy0IxzELGQIXQ1VFSW7MmIh/vwgIAAABGDayFhE3AQECHENVRUluzw0If/8AABvLoAgIAAAAAActVhIwDBkCKkNVRUluzw02f78MG1JUTE4xSAEAAAAAMTM3NjkyMDI1NDQ5NUgxAAEAAGnbuXg=",
			"/DAgAAAAAAAAAP/wBQb/I0VniQAKAAhDVUVJRURJU2sX/aw=",
		],
	),
	// misc: bare splice_null; bare time_signal; time_signal w/ private descriptor;
	// time_signal w/ avail descriptor; custom (splice_null + DTMF "159#").
	(
		"ffmpeg",
		[
			"/DARAAAAAAAAAP/wAAAAAHpPv/8=",
			"/DAWAAAAAAAAAP/wBQb+e2KfxwAAN6nTrw==",
			"/DAvAAAAAAAAAP/wBQb+Bp9rxgAZLxdmdWZ1dGhyZWVmaXZlIGtpY2tzIGFzc1m+EsU=",
			"/DAgAAAAAAAAAP/wBQb+Qjo1vQAKAAhDVUVJAAAE0iVuWvA=",
			"/DAdAAAAAAAAAP/wAAAADAEKQ1VFSVCfMTU5I+Fj87s=",
		],
	),
];

fn main() -> anyhow::Result<()> {
	let args: Vec<String> = std::env::args().collect();
	let usage = "usage: scte35_inject input.ts output.ts <set>";
	let input_path = args.get(1).context(usage)?;
	let out_path = args.get(2).context(usage)?;
	let set = args.get(3).context(usage)?;
	let input = std::fs::read(input_path).context("reading input TS")?;
	let cues_b64 = &SETS
		.iter()
		.find(|(name, _)| name == set)
		.with_context(|| format!("unknown set '{set}'; available: gst480i, bbb5s, ffmpeg"))?
		.1;

	// Learn the PMT PID and the original program tables.
	let packets = input.as_chunks::<188>().0;
	let mut pat = PatReader::default();
	let mut program = None;
	let mut sections = SectionReassembler::default();
	let mut orig = None;
	for packet in packets {
		if Pid::of(packet) == Pid::PAT {
			if let Some(PatUpdate::Changed(pat)) = pat.push(packet, Continuation::Contiguous, &mut 0) {
				program = pat.programs.into_iter().find(|program| program.program_number != 0);
			}
		} else if program.is_some_and(|program| program.pmt_pid == Pid::of(packet)) {
			let mut whole = Vec::new();
			sections.push(packet, Continuation::Contiguous, &mut whole);
			orig = whole.iter().find_map(|section| Pmt::parse(section));
			if orig.is_some() {
				break;
			}
		}
	}
	let pmt_pid = program.context("input has no PAT listing a program")?.pmt_pid;
	let mut pmt = orig.context("input has no PMT")?;

	// Augmented PMT: keep every original ES (so the reader keeps routing video/audio) and
	// add the SCTE-35 PID plus the program-level CUEI registration descriptor.
	// Pick a SCTE-35 PID that doesn't collide with an ES (or the PMT) the input already uses.
	let used: HashSet<Pid> = (pmt.streams.iter().map(|es| es.pid)).chain([pmt_pid]).collect();
	let scte_pid = (SCTE_PID_START..Pid::NULL.as_u16())
		.filter_map(|pid| Pid::new(pid).ok())
		.find(|pid| !used.contains(pid))
		.context("no free PID for SCTE-35")?;

	pmt.streams.push(Es {
		stream_type: StreamType::Scte35 as u8,
		pid: scte_pid,
		descriptors: vec![],
	});
	pmt.program_info.push(Descriptor {
		tag: 0x05,
		data: bytes::Bytes::from_static(b"CUEI"),
	});
	let section = psi::encode_pmt(&pmt, VersionNumber::default()).context("encoding augmented PMT")?;
	let mut aug_pmt = Vec::new();
	write::section_packets(&mut aug_pmt, pmt_pid, &section, false).context("writing augmented PMT")?;
	anyhow::ensure!(aug_pmt.len() == 188, "augmented PMT too large for a single TS packet");

	// Decode the cue sections and wrap each in a TS packet.
	let cues: Vec<Vec<u8>> = cues_b64
		.iter()
		.enumerate()
		.map(|(i, b64)| {
			let section = base64::engine::general_purpose::STANDARD
				.decode(b64)
				.context("decoding base64 cue")?;
			cue_packet(i as u8, scte_pid, &section)
		})
		.collect::<anyhow::Result<_>>()?;

	// Pass the input packets through; insert the augmented PMT right after the first PMT and
	// rewrite every later one to match, since a PMT that stops listing the SCTE-35 PID retires
	// its track. Splice the cues in at evenly spread positions so each lands on a later PTS.
	anyhow::ensure!(
		input.len() % 188 == 0,
		"input TS length {} is not a multiple of 188",
		input.len()
	);
	let pmt_idx = packets
		.iter()
		.position(|p| Pid::of(p) == pmt_pid)
		.context("input has no PMT packet")?;
	let span = packets.len() - pmt_idx;
	let mut cue_at: Vec<usize> = [5, 25, 50, 70, 85]
		.iter()
		.map(|pct| pmt_idx + pct * span / 100)
		.collect();
	// Force strictly increasing positions so two cues never collapse onto one packet; the
	// per-packet `position()` lookup below would otherwise emit only the first and drop the
	// rest. Don't clamp: a collision at the tail must error rather than silently drop a cue.
	for i in 1..cue_at.len() {
		cue_at[i] = cue_at[i].max(cue_at[i - 1] + 1);
	}
	anyhow::ensure!(
		cue_at.last().is_none_or(|&pos| pos < packets.len()),
		"input too short to place {} cues after the PMT without collisions",
		cue_at.len()
	);

	let first = &packets[pmt_idx];
	let mut out = Vec::new();
	for (i, p) in packets.iter().enumerate() {
		if i > pmt_idx && Pid::of(p) == pmt_pid {
			// Only a repeat of the first PMT has its augmented form: a revised PMT, another
			// program's section, or a PMT spanning packets would each need its own.
			anyhow::ensure!(
				p[..3] == first[..3] && p[3] & 0xf0 == first[3] & 0xf0 && p[4..] == first[4..],
				"packet {i} on the PMT PID is not a repeat of the first PMT, which this generator cannot rewrite"
			);
			// The input's own continuity counter, so the rewrite adds no counter error.
			out.extend_from_slice(&[p[0], p[1], p[2], (aug_pmt[3] & 0xf0) | (p[3] & 0x0f)]);
			out.extend_from_slice(&aug_pmt[4..]);
		} else {
			out.extend_from_slice(p);
		}
		if i == pmt_idx {
			out.extend_from_slice(&aug_pmt);
		}
		if let Some(c) = cue_at.iter().position(|&pos| pos == i) {
			out.extend_from_slice(&cues[c]);
		}
	}
	std::fs::write(out_path, &out).context("writing output TS")?;
	eprintln!(
		"wrote {out_path}: {} packets, {} cues from set '{set}' (pmt_pid={:#06x}, scte_pid={:#06x})",
		out.len() / 188,
		cues.len(),
		pmt_pid.as_u16(),
		scte_pid.as_u16()
	);
	Ok(())
}

fn cue_packet(cc: u8, scte_pid: Pid, section: &[u8]) -> anyhow::Result<Vec<u8>> {
	let [high, low] = scte_pid.as_u16().to_be_bytes();
	let mut p = vec![
		0x47,
		0x40 | high,
		low,
		0x10 | (cc & 0x0f),
		0x00, // pointer_field
	];
	p.extend_from_slice(section);
	anyhow::ensure!(p.len() <= 188, "section too large for a single TS packet");
	p.resize(188, 0xff);
	Ok(p)
}
