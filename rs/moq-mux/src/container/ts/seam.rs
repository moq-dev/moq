//! Declares the seam where a stitched release switches source, as ISO 13818-1 2.4.3.5 has a
//! splice declared: one adaptation-only packet flagging the break per PID, all of them ahead of
//! the replacement's first packet, so no source packet is edited and none is moved after the
//! replacement's first PCR.

use std::collections::BTreeMap;

use bytes::Bytes;

use super::export;
use kodecs_mpegts::packet::{adaptation_valid, pcr};

const NULL_PID: u16 = 0x1fff;

/// The publisher a run was read from.
#[derive(Clone)]
pub(super) struct Source {
	/// Counts the publishers read, telling apart those without an identity.
	pub number: u64,
	pub identity: Option<moq_net::Identity>,
}

impl Source {
	fn is(&self, other: &Self) -> bool {
		self.number == other.number || (self.identity.is_some() && self.identity == other.identity)
	}
}

/// What has gone out, which the next switch of source breaks.
#[derive(Default)]
pub(super) struct Sent {
	/// The publisher of the last run, `None` before the first.
	source: Option<Source>,
	pids: Pids,
	/// The PIDs that carried a PCR.
	clocks: Pids,
}

impl Sent {
	/// Whether a run from `source` follows another publisher's.
	pub(super) fn breaks(&self, source: &Source) -> bool {
		self.source.as_ref().is_some_and(|last| !last.is(source))
	}

	/// Note a run from `source` going out.
	pub(super) fn note(&mut self, source: Source, run: &[u8]) {
		self.source = Some(source);
		for packet in intact(run) {
			let pid = packet_pid(packet);
			self.pids.insert(pid);
			if clock(packet).is_some() {
				self.clocks.insert(pid);
			}
		}
	}

	/// The markers to send ahead of a replacement of which `buffered` is on hand, in order: one
	/// for each PID that has gone out and is in it, `pcr_pid`'s first. `None` if there are none.
	///
	/// Each takes the counter its PID's first buffered packet continues and carries its PID's
	/// first buffered PCR. A PID that was a clock gets no marker without one, which would leave
	/// its next PCR undeclared, unless `settled`: `buffered` outlasts a PCR interval, so the PID
	/// is no clock any more.
	pub(super) fn markers<'a>(
		&self,
		pcr_pid: Option<u16>,
		buffered: impl Iterator<Item = &'a [u8]>,
		settled: bool,
	) -> Option<Bytes> {
		let mut found: BTreeMap<u16, (u8, Option<u64>)> = BTreeMap::new();
		for packet in buffered.flat_map(intact) {
			let pid = packet_pid(packet);
			if pid == NULL_PID || !self.pids.contains(pid) {
				continue;
			}
			// Only a packet with a payload advances the counter.
			let counter = (packet[3] & 0x0f).wrapping_sub(packet[3] >> 4 & 1) & 0x0f;
			let (_, first) = found.entry(pid).or_insert((counter, None));
			*first = first.or_else(|| clock(packet));
		}
		found.retain(|pid, (_, pcr)| pcr.is_some() || settled || !self.clocks.contains(*pid));

		let first = pcr_pid.and_then(|pid| found.remove_entry(&pid));
		let markers: Vec<u8> = (first.into_iter().chain(found))
			.flat_map(|(pid, (counter, pcr))| {
				let mut marker = export::adaptation_packet(pid, pcr);
				marker[3] |= counter;
				marker[5] |= 0x80;
				marker
			})
			.collect();
		(!markers.is_empty()).then(|| markers.into())
	}
}

/// A set of PIDs.
struct Pids([u64; 128]);

impl Default for Pids {
	fn default() -> Self {
		Self([0; 128])
	}
}

impl Pids {
	fn insert(&mut self, pid: u16) {
		self.0[usize::from(pid / 64)] |= 1 << (pid % 64);
	}

	fn contains(&self, pid: u16) -> bool {
		self.0[usize::from(pid / 64)] & 1 << (pid % 64) != 0
	}
}

/// The packets of `run` not flagged with a transport error, of which no header is to be trusted.
fn intact(run: &[u8]) -> impl Iterator<Item = &[u8; kodecs_mpegts::packet::PACKET_SIZE]> {
	let (packets, _) = run.as_chunks::<{ kodecs_mpegts::packet::PACKET_SIZE }>();
	packets.iter().filter(|packet| packet[1] & 0x80 == 0)
}

/// The PCR a receiver reads from `packet`.
fn clock(packet: &[u8; kodecs_mpegts::packet::PACKET_SIZE]) -> Option<u64> {
	pcr(packet).filter(|_| adaptation_valid(packet))
}

fn packet_pid(packet: &[u8; kodecs_mpegts::packet::PACKET_SIZE]) -> u16 {
	u16::from_be_bytes([packet[1] & 0x1f, packet[2]])
}
