//! Test support, enabled by the `_fuzz` feature: the fuzz target body for what an SRT caller sends
//! the gateway, plus its seeds.
//!
//! The body lives here rather than in the root `fuzz/` package's shim so the tests below replay it on
//! stable, which is what turns a crash the fuzzer found into a regression `just check` runs.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the workflow.

use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use kodecs_srt::access::ConnectionMode;
use moq_net::clock::Instant;
use moq_net::origin;

use crate::ts::{ImportMode, Program, Publisher};

/// One fuzz target body: it returns whether the input was accepted, which is what [`seeds`] is
/// checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-srt/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("srt", srt)];

/// The path every fuzzed ingest publishes on.
const PATH: &str = "live/cam0";

/// An SRT caller publishing: the stream id it names its resource with, before anything
/// authenticates it, then its payloads.
///
/// The leading byte picks the ingest: its remainder modulo 4 publishes the multiplex verbatim,
/// one program (refusing a multiplex), the program its top five bits number, or every program,
/// and its bit 2 gives the listener a default resource. Then a length byte and that many bytes of
/// stream id. Then each payload: a byte whose low seven bits are the milliseconds since the last
/// and whose top bit drops its send time, a little-endian `u16` length, and that many bytes.
///
/// A stream id names a non-empty resource or none. Each broadcast the ingest announces, while
/// publishing or as finishing flushes it, has its catalog out, so a viewer it reaches can read it. The heap it allocates stays within
/// `moq_mux::fuzz::run`'s bound, which counts once the binary registers `moq_mux::fuzz::Counting`, as
/// the shim and these tests do.
pub fn srt(data: &[u8]) -> bool {
	moq_mux::fuzz::run(publish, data)
}

/// The body of [`srt`].
fn publish(data: &[u8]) -> bool {
	let Some((&selector, data)) = data.split_first() else {
		return false;
	};
	let Some((&len, data)) = data.split_first() else {
		return false;
	};
	let (id, mut data) = data.split_at(usize::from(len).min(data.len()));
	if let Ok(id) = std::str::from_utf8(id) {
		let default = (selector & 4 != 0).then_some(("live", ConnectionMode::Publish));
		if let Some((resource, _)) = crate::server::parse_stream_id(Some(id), default) {
			assert!(!resource.is_empty(), "{id:?} names an empty resource");
		}
	}

	let clock = kio::clock::Deadlines::with_wall(Instant::ZERO, kio::clock::Manual::WALL_START);
	let _entered = clock.enter();
	let (origin, mut driver) = origin::Producer::new(origin::Config::default());
	let consumer = origin.consume();
	let mut announced = consumer.announced();
	let selection = match selector % 4 {
		0 => ImportMode::Passthrough,
		1 => ImportMode::Semantic(None),
		2 => ImportMode::Semantic(Some(Program::One(u16::from(selector >> 3)))),
		_ => ImportMode::Semantic(Some(Program::All)),
	};
	let Ok(mut publisher) = Publisher::new(&origin, PATH, Default::default(), selection) else {
		return false;
	};

	let mut now = Instant::ZERO;
	while let Some((&[timing, low, high], rest)) = data.split_first_chunk::<3>() {
		let (payload, rest) = rest.split_at(usize::from(u16::from_le_bytes([low, high])).min(rest.len()));
		data = rest;
		now = now.saturating_add(Duration::from_millis(u64::from(timing & 0x7f)));
		clock.advance(now);
		let sent = (timing & 0x80 == 0).then(kio::clock::wall);
		// The connection ends on the first payload the ingest refuses.
		if publisher.feed(Bytes::copy_from_slice(payload), sent).is_err() {
			return false;
		}
		drain(&consumer, &mut announced, &mut driver, now);
	}
	// Finishing flushes the last group, which can announce a passthrough broadcast, so check what
	// it announces while the linger keeps it up.
	let Ok(_linger) = publisher.finish(Duration::ZERO) else {
		return false;
	};
	drain(&consumer, &mut announced, &mut driver, now);
	true
}

/// Run the origin, then check each broadcast announced since the last call.
fn drain(
	consumer: &origin::Consumer,
	announced: &mut moq_net::announce::Consumer,
	driver: &mut origin::Driver,
	now: Instant,
) {
	let _ = driver.poll(now, &kio::Waiter::noop());
	while let Some(event) = announced.try_next() {
		let moq_net::announce::Event::Present(announce) = event else {
			continue;
		};
		cataloged(consumer, &announce, driver, now);
	}
}

/// Assert the broadcast `announce` names has its catalog out.
fn cataloged(
	consumer: &origin::Consumer,
	announce: &moq_net::announce::Announce,
	driver: &mut origin::Driver,
	now: Instant,
) {
	let path = &announce.prefix;
	let Ok(mut following) = consumer.follow(path.clone(), announce.route.identity().clone()) else {
		return;
	};
	// A broadcast replaced or ended since it was announced has nothing to check.
	let Some(Ok(Some(broadcast))) = settle(driver, now, |waiter| following.poll_available(waiter)) else {
		return;
	};
	let mut catalog = broadcast
		.track(hang::Catalog::DEFAULT_NAME)
		.expect("an open broadcast hands out a track handle");
	// A lazy handle reads only a track it has asked for.
	let resolving = catalog.info();
	match settle(driver, now, |waiter| resolving.poll_ok(waiter)) {
		Some(Ok(_)) => {}
		Some(Err(err)) => panic!("{path} was announced without a catalog track: {err}"),
		None => return,
	}
	assert!(
		matches!(catalog.poll_largest(&kio::Waiter::noop()), Poll::Ready(Some(_))),
		"{path} was announced before its catalog"
	);
}

/// Poll until ready, running the origin's work between tries: a lookup through the origin
/// settles on the driver's next pass. `None` if it is still waiting after a few.
fn settle<T>(driver: &mut origin::Driver, now: Instant, mut poll: impl FnMut(&kio::Waiter) -> Poll<T>) -> Option<T> {
	let waiter = kio::Waiter::noop();
	for _ in 0..4 {
		if let Poll::Ready(value) = poll(&waiter) {
			return Some(value);
		}
		let _ = driver.poll(now, &waiter);
	}
	None
}

/// One payload-only TS packet carrying a complete PSI section (PUSI + pointer_field
/// 0), padded to 188 with stuffing.
fn psi_packet(pid: u16, section: &[u8]) -> Vec<u8> {
	let mut p = vec![0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0x00];
	p.extend_from_slice(section);
	p.resize(188, 0xff);
	p
}

/// Append the CRC-32/MPEG-2 the PSI parser checks (poly 0x04c11db7, init all-ones,
/// unreflected, no final xor) over everything written so far.
fn seal(mut section: Vec<u8>) -> Vec<u8> {
	let mut crc = 0xffff_ffffu32;
	for byte in &section {
		crc ^= u32::from(*byte) << 24;
		for _ in 0..8 {
			crc = if crc & 0x8000_0000 != 0 {
				(crc << 1) ^ 0x04c1_1db7
			} else {
				crc << 1
			};
		}
	}
	section.extend_from_slice(&crc.to_be_bytes());
	section
}

/// A PAT listing each `(program_number, pmt_pid)`.
fn pat(programs: &[(u16, u16)]) -> Vec<u8> {
	let len = 9 + 4 * programs.len();
	let mut s = vec![0x00, 0xb0, len as u8, 0x00, 0x01, 0xc1, 0x00, 0x00];
	for &(program, pmt_pid) in programs {
		s.extend_from_slice(&program.to_be_bytes());
		s.extend_from_slice(&[0xe0 | (pmt_pid >> 8) as u8, pmt_pid as u8]);
	}
	seal(s)
}

/// A PMT for `program` declaring a single elementary stream of `stream_type` on `es_pid`.
fn pmt(program: u16, stream_type: u8, es_pid: u16) -> Vec<u8> {
	let mut s = vec![0x02, 0xb0, 0x12];
	s.extend_from_slice(&program.to_be_bytes());
	s.extend_from_slice(&[0xc1, 0x00, 0x00]);
	s.extend_from_slice(&[0xe0 | (es_pid >> 8) as u8, es_pid as u8]);
	s.extend_from_slice(&[0xf0, 0x00]);
	s.extend_from_slice(&[stream_type, 0xe0 | (es_pid >> 8) as u8, es_pid as u8, 0xf0, 0x00]);
	seal(s)
}

/// One TS packet carrying a whole private PES with a PTS, stuffed in its adaptation field
/// so the PES ends exactly at its declared length.
fn pes_packet(pid: u16, pts: u64) -> Vec<u8> {
	let mut pes = vec![0x00, 0x00, 0x01, 0xbd, 0x00, 10, 0x80, 0x80, 0x05];
	pes.extend_from_slice(&[
		0x21 | (((pts >> 30) & 0x07) << 1) as u8,
		(pts >> 22) as u8,
		0x01 | (((pts >> 15) & 0x7f) << 1) as u8,
		(pts >> 7) as u8,
		0x01 | ((pts & 0x7f) << 1) as u8,
	]);
	pes.extend_from_slice(&[0xde, 0xad]);
	let stuffing = 188 - 4 - pes.len();
	let mut p = vec![
		0x47,
		0x40 | (pid >> 8) as u8,
		pid as u8,
		0x30,
		(stuffing - 1) as u8,
		0x00,
	];
	p.resize(4 + stuffing, 0xff);
	p.extend_from_slice(&pes);
	p
}

/// A two-program multiplex, each program carrying one private PES stream (carried
/// verbatim) and its first PES plus a PCR window on each program's clock:
/// program 1's on PID 0x101, program 2's on 0x201.
pub(crate) fn two_programs() -> Bytes {
	let mut ts = psi_packet(0x0000, &pat(&[(1, 0x0100), (2, 0x0200)]));
	ts.extend_from_slice(&psi_packet(0x0100, &pmt(1, 0x06, 0x0101)));
	ts.extend_from_slice(&psi_packet(0x0200, &pmt(2, 0x06, 0x0201)));
	ts.extend_from_slice(&pes_packet(0x0101, 90_000));
	ts.extend_from_slice(&pes_packet(0x0201, 90_000));
	// A clock for each program.
	for index in 0..=8u64 {
		let base = index * 22_500;
		for pid in [0x0101u16, 0x0201] {
			let mut packet = vec![0x47, (pid >> 8) as u8, pid as u8, 0x20, 183, 0x10];
			packet.extend_from_slice(&[
				(base >> 25) as u8,
				(base >> 17) as u8,
				(base >> 9) as u8,
				(base >> 1) as u8,
				((base & 1) as u8) << 7 | 0x7e,
				0,
			]);
			packet.resize(188, 0xff);
			ts.extend_from_slice(&packet);
		}
	}
	ts.into()
}

/// Split `ts` into SRT payloads of seven packets, each sent `step` milliseconds after the last.
fn payloads(ts: &[u8], step: u8) -> Vec<u8> {
	let mut out = Vec::new();
	for payload in ts.chunks(7 * 188) {
		out.push(step);
		out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
		out.extend_from_slice(payload);
	}
	out
}

/// A caller's input: the selector byte, its stream id, then its payloads.
fn caller(selector: u8, stream_id: &str, payloads: Vec<u8>) -> Vec<u8> {
	[
		vec![selector, stream_id.len() as u8],
		stream_id.as_bytes().to_vec(),
		payloads,
	]
	.concat()
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input.
	pub data: Vec<u8>,
}

/// The starting corpus: real captures and a two-program multiplex, through every ingest, named by
/// plain and access-control stream ids.
///
/// Every seed is accepted, so the fuzzer starts from inputs that publish.
pub fn seeds() -> Vec<Seed> {
	let bbb = include_bytes!("../../moq-mux/src/container/ts/test_data/bbb.ts");
	let avc = include_bytes!("../../moq-mux/src/container/ts/test_data/poc-avc.ts");
	let two = two_programs();
	let inputs = [
		caller(1, "live/cam0", payloads(bbb, 10)),
		caller(1, "#!::r=live/cam0,m=publish", payloads(avc, 20)),
		caller(0, "#!::u=encoder,r=live/cam0", payloads(&two, 10)),
		caller(2 | 4 | (2 << 3), "#!::m=publish", payloads(&two, 0x80 | 10)),
		caller(3, "cam0", payloads(&two, 5)),
		// A caller hanging up before its first passthrough group fills, so finishing announces it.
		caller(0, "live/cam0", payloads(&bbb[..6 * 188], 10)),
	];
	inputs.into_iter().map(|data| Seed { target: "srt", data }).collect()
}

#[cfg(test)]
#[global_allocator]
static ALLOCATOR: moq_mux::fuzz::Counting = moq_mux::fuzz::Counting;

#[cfg(test)]
mod tests {
	use super::*;

	fn target(name: &str) -> Target {
		TARGETS
			.iter()
			.find(|(target, _)| *target == name)
			.unwrap_or_else(|| panic!("no such target: {name}"))
			.1
	}

	/// Every seed is accepted, and every target has one.
	///
	/// A corpus the parser refuses leaves the fuzzer mutating noise against an early `return`.
	#[test]
	fn seeds_are_accepted() {
		let seeds = seeds();
		for (name, _) in TARGETS {
			assert!(seeds.iter().any(|seed| seed.target == *name), "no seed for {name}");
		}
		for (index, seed) in seeds.iter().enumerate() {
			assert!(target(seed.target)(&seed.data), "{} seed {index} refused", seed.target);
		}
	}

	/// Replay the inputs committed under `fuzz/regressions/`, so a bug the fuzzer found stays
	/// fixed on the stable toolchain, in the suite CI already runs.
	#[test]
	fn regressions() {
		let root =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join("fuzz/regressions");

		for (name, target) in TARGETS {
			let dir = root.join(name);
			// Skip only a missing directory, so an unreadable one fails instead of passing empty.
			if !dir.try_exists().expect("could not check the regression directory") {
				continue;
			}
			for entry in std::fs::read_dir(&dir).expect("could not read the regression directory") {
				let path = entry.expect("could not read the regression directory").path();
				let data = std::fs::read(&path).expect("could not read a regression input");
				target(&data);
			}
		}
	}
}
