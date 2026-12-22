//! The packet layer of a TS import, run once however many programs read the input.

use std::collections::{HashMap, VecDeque};

use bytes::Bytes;
use mpeg2ts::ts::{Pid, TsPacket};

use super::catalog::SI_PIDS;
use super::health::{Continuation, Errors, Multiplex};
use super::import::{Framer, PatReader, SectionReassembler, adaptation_valid, pcr};
use super::passthrough::{PCR_OFFSET, Sample};
use super::psi;

const NULL_PID: u16 = 0x1fff;

/// Frames the input into packets and reads what every program shares: sync, each PID's
/// continuity, the latest PCR on each PID, the PAT, and the standalone SI sections.
#[derive(Default)]
pub(super) struct Demux {
	/// Whole-packet accumulator; a trailing partial packet waits for the next call.
	scratch: Vec<u8>,
	/// The first byte of `scratch` not yet framed.
	off: usize,
	framer: Framer,
	/// The input offset of the first byte in `scratch`.
	position: u64,
	/// Packets framed so far, every PID and null stuffing included.
	packets: u64,
	/// When each pushed input chunk not yet wholly framed arrived, and when the transport says it
	/// was sent, oldest first, with the input offset it ends at. A packet is stamped with the chunk
	/// that completed it, so input held back for a later call keeps its own arrival.
	arrivals: VecDeque<(u64, kio::clock::Instant, Option<kio::clock::Wall>)>,
	health: Multiplex,
	pat: PatReader,
	/// PAT sections dropped for a bad CRC.
	pat_crc_error: u64,
	/// The latest PCR on each PID, so a program whose PMT names its clock starts from the PCR
	/// already seen. The 13-bit PID namespace bounds it.
	pcrs: HashMap<u16, Pcr>,
	/// Reassemblers for the standalone SI PIDs, when anything reads them.
	si: Option<HashMap<u16, SectionReassembler>>,
	/// The SI sections the current packet completed.
	sections: Vec<Bytes>,
}

/// One packet, and what the shared layer read out of it.
pub(super) struct Packet<'a> {
	pub pkt: &'a [u8; TsPacket::SIZE],
	pub arrival: kio::clock::Instant,
	/// When the transport says the chunk that completed it was sent, as `arrival` is when that
	/// chunk arrived.
	pub sent: Option<kio::clock::Wall>,
	pub pid: u16,
	/// The packet's offset in the input.
	pub offset: u64,
	/// Packets framed through this one, every PID and null stuffing included.
	pub count: u64,
	/// What it means for the bytes already accumulated on its PID.
	pub continuation: Continuation,
	/// The whole PAT this packet completed, or that it repeated one.
	pub pat: Option<psi::PatUpdate>,
	/// The SI sections this packet completed.
	pub sections: &'a [Bytes],
	/// The latest PCR on each PID, through this packet.
	pub pcrs: &'a HashMap<u16, Pcr>,
}

/// A PID's latest PCR.
#[derive(Clone, Copy)]
pub(super) struct Pcr {
	pub sample: Sample,
	/// [`Packet::count`] of the packet carrying it.
	pub count: u64,
	/// The send time of the packet carrying it.
	pub sent: Option<kio::clock::Wall>,
}

impl Demux {
	/// A parser that reassembles the standalone SI PIDs when `si` is set.
	pub fn new(si: bool) -> Self {
		Self {
			si: si.then(HashMap::new),
			..Default::default()
		}
	}

	/// Append input, sent at `sent` when the transport says; [`next`](Self::next) frames it.
	pub fn push(&mut self, data: &[u8], sent: Option<kio::clock::Wall>) {
		self.scratch.extend_from_slice(data);
		if !data.is_empty() {
			let end = self.position + self.scratch.len() as u64;
			self.arrivals.push_back((end, kio::clock::Instant::now(), sent));
		}
	}

	/// The next whole packet pushed, or `None` once only a partial packet remains, at which
	/// point the caller [`drain`](Self::drain)s.
	pub fn next(&mut self) -> Option<Packet<'_>> {
		let at = self.framer.next(&self.scratch, &mut self.off)?;
		self.health.routed(&self.scratch, at);
		self.packets += 1;
		let offset = self.position + at as u64;
		let pkt: &[u8; TsPacket::SIZE] = self.scratch[at..at + TsPacket::SIZE].try_into().unwrap();
		let pid = (u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2]);
		let continuation = self.health.packet(pkt);

		// Chunks that ended before this packet did are framed already: forget them.
		let end = offset + TsPacket::SIZE as u64;
		while self.arrivals.len() > 1 && self.arrivals[0].0 < end {
			self.arrivals.pop_front();
		}
		let &(_, arrival, sent) = self.arrivals.front().expect("a packet was pushed");

		// A retransmission repeats a clock sample rather than taking a new one, and a packet the
		// demodulator flagged corrupt has an adaptation field as untrustworthy as its payload.
		if continuation != Continuation::Duplicate
			&& pid != NULL_PID
			&& pkt[1] & 0x80 == 0
			&& adaptation_valid(pkt)
			&& let Some(ticks) = pcr(pkt)
		{
			let sample = Sample {
				at: offset + PCR_OFFSET,
				ticks,
			};
			self.pcrs.insert(
				pid,
				Pcr {
					sample,
					count: self.packets,
					sent,
				},
			);
		}

		let mut pat = None;
		self.sections.clear();
		if pid == Pid::PAT {
			pat = self.pat.push(pkt, &mut self.pat_crc_error);
		} else if let Some(si) = &mut self.si
			&& SI_PIDS.contains(&pid)
		{
			let mut sections = Vec::new();
			si.entry(pid).or_default().push(pkt, &mut sections);
			self.sections.extend(sections.into_iter().map(Bytes::from));
		}

		Some(Packet {
			pkt,
			arrival,
			sent,
			pid,
			offset,
			count: self.packets,
			continuation,
			pat,
			sections: &self.sections,
			pcrs: &self.pcrs,
		})
	}

	/// Where [`next`](Self::next) frames from: the input offset of the first byte not yet framed,
	/// and the framer's state there, for [`peek`](Self::peek) to read ahead from.
	pub fn cursor(&self) -> (u64, Framer) {
		(self.position + self.off as u64, self.framer)
	}

	/// Frame the next whole packet at or after input offset `*at` without routing it, advancing
	/// `*at` and `framer` as [`next`](Self::next) would. `None` once only a partial packet
	/// remains, with both left where more input resumes.
	pub fn peek(&self, at: &mut u64, framer: &mut Framer) -> Option<(u64, &[u8; TsPacket::SIZE])> {
		let mut off = usize::try_from(*at - self.position).expect("an offset in the pushed input");
		let found = framer.next(&self.scratch, &mut off);
		*at = self.position + off as u64;
		let found = found?;
		let pkt = self.scratch[found..found + TsPacket::SIZE].try_into().unwrap();
		Some((self.position + found as u64, pkt))
	}

	/// Continue reading the PAT from the routing cursor without consuming input or copying the
	/// table collected.
	pub fn pat_reader(&self) -> PatReader {
		self.pat.clone()
	}

	/// The PAT last returned was refused, so nothing follows it: return it as a change, to be
	/// refused again, when it next comes round whole.
	pub fn refuse_pat(&mut self) {
		self.pat.forget();
	}

	/// The input pushed but not yet framed, what [`next`](Self::next) would read on, split where
	/// the chunks it was pushed in meet, each with when it was sent.
	pub fn remainder(&self) -> Vec<(Bytes, Option<kio::clock::Wall>)> {
		let mut at = self.off;
		let mut chunks = Vec::new();
		for &(end, _, sent) in &self.arrivals {
			let end = usize::try_from(end - self.position).expect("an offset in the pushed input");
			if end > at {
				chunks.push((Bytes::copy_from_slice(&self.scratch[at..end]), sent));
				at = end;
			}
		}
		chunks
	}

	/// Drop the framed input, keeping a trailing partial packet for the next push.
	pub fn drain(&mut self) {
		self.health.drained(&self.scratch, self.off);
		self.scratch.drain(..self.off);
		self.position += self.off as u64;
		self.off = 0;
		// Input a resync skipped frames no packet, so its chunks would otherwise linger.
		while self.arrivals.front().is_some_and(|&(end, ..)| end <= self.position) {
			self.arrivals.pop_front();
		}
	}

	/// No input follows: release the storage that held a partial packet for the next push.
	pub fn finish(&mut self) {
		// At EOF a partial packet is discarded. A whole packet still waiting to route
		// belongs to the replacement identity, which grades its own input.
		let (mut cursor, mut framer) = self.cursor();
		if self.peek(&mut cursor, &mut framer).is_none() {
			self.health.drained(&self.scratch, self.scratch.len());
		}
		self.scratch = Vec::new();
		self.arrivals = VecDeque::new();
	}

	/// `pid` changed route: its next packet starts a fresh chain.
	pub fn restart(&mut self, pid: u16) {
		self.health.restart(pid);
	}

	/// The TR 101 290 counts read off packets alone.
	pub fn errors(&self) -> &Errors {
		self.health.errors()
	}

	/// PAT sections dropped for a bad CRC.
	pub fn pat_crc_error(&self) -> u64 {
		self.pat_crc_error
	}

	/// Input held for the next push: at most a partial packet once drained.
	#[cfg(test)]
	pub fn held(&self) -> usize {
		self.scratch.len()
	}
}

#[cfg(test)]
mod test {
	/// Input that never frames a packet keeps no arrival record once drained.
	#[tokio::test(start_paused = true)]
	async fn junk_keeps_no_arrival_history() {
		let mut demux = super::Demux::default();
		for _ in 0..100 {
			demux.push(&[0; 1_000], None);
			while demux.next().is_some() {}
			demux.drain();
		}
		assert!(demux.held() < 188, "held {} bytes", demux.held());
		assert!(demux.arrivals.len() <= 1, "{} arrival records", demux.arrivals.len());
	}
}
