//! Recover packet positions on the PCR clock independently of object and group boundaries.

use std::collections::VecDeque;

use kio::clock::Instant;
use mpeg2ts::ts::{Pid, TsPacket};

use super::error::unsupported;
use super::import::{PatReader, SectionReassembler, adaptation_valid, discontinuity_indicator, pcr};
use super::mux_rate::PCR_WRAP;
use super::passthrough::{GROUP_BYTES_MAX, GROUP_OBJECTS_MAX, PCR_OFFSET, Sample, TICKS_PER_MICRO, locate, splice};
use super::psi::{self, Pmt};
use crate::container::Frame;

#[derive(Default)]
pub(super) struct Clock {
	declared: Option<u16>,
	program: Option<u16>,
	pat: PatReader,
	pmt: SectionReassembler,
	association: Option<psi::Association>,
	pmt_pcr_pid: Option<u16>,
	// A group may start after its PAT and PMT. Keep its opening packets until the next PMT
	// names the PID, then use the PCRs already in those packets to recover their timing.
	probed: u64,
	probe_bytes: u64,
	probe_loss: bool,

	offset: u64,
	pending_break: bool,
	after_loss: bool,
	// The samples straddle the pending runs, except at a loss, a restart, or EOF.
	samples: VecDeque<Sample>,
	last: Option<(u16, u64, Sample)>,
	last_micros: Option<u64>,
	pending: VecDeque<(u64, Timed)>,
	ready: VecDeque<Timed>,
	pending_bytes: u64,
	input: VecDeque<Input>,
	pub restarts: u64,
}

pub(super) struct Timed {
	pub frame: Frame,
	pub arrived: Instant,
	pub read: Instant,
	pub restart: u64,
	pub after_loss: bool,
	/// What the upstream delivery said of the object this run opens, if it opens one.
	pub delivered: crate::jitter::Delivered,
	pub provisional: bool,
	/// The PID of the PCR that opens the run, or before any, the one the tables name.
	pub pcr_pid: Option<u16>,
}

struct Input {
	frame: Frame,
	arrived: Instant,
	read: Instant,
	from: usize,
	cursor: usize,
	after_loss: bool,
	delivered: crate::jitter::Delivered,
}

impl Clock {
	pub(super) fn is_empty(&self) -> bool {
		self.input.is_empty() && self.pending.is_empty() && self.ready.is_empty()
	}

	/// Every run on hand, in order, with the time of those the clock has placed.
	pub(super) fn held(&self) -> impl Iterator<Item = (Option<moq_net::Timestamp>, &[u8])> {
		let ready = (self.ready.iter()).map(|run| (Some(run.frame.timestamp), &run.frame.payload[..]));
		let pending = (self.pending.iter()).map(|(_, run)| (None, &run.frame.payload[..]));
		let input = (self.input.iter()).map(|input| (None, &input.frame.payload[input.from..]));
		ready.chain(pending).chain(input)
	}

	pub(super) fn declare(&mut self, pid: Option<u16>, program: Option<u16>) -> crate::Result<()> {
		if pid.is_some_and(|pid| pid == 0 || pid >= 0x1fff) {
			return Err(unsupported!("invalid MPEG-TS PCR PID").into());
		}
		if self.declared != pid || self.program != program {
			self.declared = pid;
			self.program = program;
			self.pat = PatReader::default();
			self.pmt = SectionReassembler::default();
			self.association = None;
			self.pmt_pcr_pid = None;
		}
		Ok(())
	}

	fn pid(&self) -> Option<u16> {
		self.declared.or(self.pmt_pcr_pid)
	}

	pub(super) fn push(
		&mut self,
		frame: Frame,
		arrived: Instant,
		after_loss: bool,
		delivered: crate::jitter::Delivered,
	) -> crate::Result<()> {
		let packets = frame.payload.as_chunks::<{ TsPacket::SIZE }>().0;
		if packets.iter().any(|packet| packet[0] != 0x47) {
			return Err(crate::Error::from(crate::container::ts::Error::InvalidObject));
		}
		if self.last.is_none() && self.pid().is_none() {
			for packet in packets {
				self.probed += TsPacket::SIZE as u64;
				self.tables(packet_pid(packet), packet, arrived);
				if self.pid().is_some() {
					break;
				}
			}
			self.probe_bytes += frame.payload.len() as u64;
			if self.pid().is_none() && (self.probe_bytes > GROUP_BYTES_MAX || self.input.len() >= GROUP_OBJECTS_MAX) {
				return Err(unknown_pcr_pid("a group's worth of packets passed"));
			}
		}
		let probe_loss = std::mem::take(&mut self.probe_loss);
		self.input.push_back(Input {
			frame,
			arrived,
			read: kio::clock::now(),
			from: 0,
			cursor: 0,
			after_loss: after_loss || probe_loss,
			delivered,
		});
		Ok(())
	}

	pub(super) fn loss(&mut self) -> crate::Result<()> {
		if self.last.is_none() && self.pid().is_none() {
			self.probe_loss = true;
			return Ok(());
		}
		self.gap()
	}

	fn gap(&mut self) -> crate::Result<()> {
		// The byte positions on the two sides of a loss do not share a rate.
		self.drain(false, false)?;
		self.samples.clear();
		self.after_loss = true;
		Ok(())
	}

	pub(super) fn next(&mut self, immediate: bool) -> crate::Result<Option<Timed>> {
		loop {
			if let Some(ready) = self.ready.pop_front() {
				return Ok(Some(ready));
			}
			if self.last.is_none() && self.pid().is_none() {
				return Ok(None);
			}
			let Some(mut input) = self.input.pop_front() else {
				return Ok(None);
			};
			if std::mem::take(&mut input.after_loss) {
				self.gap()?;
			}
			while input.cursor < input.frame.payload.len() {
				let to = input.cursor + TsPacket::SIZE;
				let packet: &[u8; TsPacket::SIZE] = input.frame.payload[input.cursor..to].try_into().unwrap();
				let pid = packet_pid(packet);
				let at = self.offset;
				if at >= self.probed {
					self.tables(pid, packet, input.arrived);
				}
				self.offset += TsPacket::SIZE as u64;
				if self.pid() == Some(pid) && packet[1] & 0x80 == 0 && adaptation_valid(packet) {
					self.pending_break |= discontinuity_indicator(packet);
					if let Some(raw) = pcr(packet) {
						self.enqueue(&mut input, at)?;
						self.sample(pid, raw, at + PCR_OFFSET)?;
						input.cursor = to;
						if !self.ready.is_empty() {
							break;
						}
						continue;
					}
				}
				input.cursor = to;
			}
			if input.cursor < input.frame.payload.len() {
				self.input.push_front(input);
			} else {
				self.enqueue(&mut input, self.offset)?;
				self.drain(true, immediate)?;
			}
		}
	}

	pub(super) fn finish(&mut self) -> crate::Result<()> {
		if self.pending.is_empty() && self.input.is_empty() {
			return Ok(());
		}
		// A PAT that moves the PMT forgets the PID, but a sampled clock still times the tail.
		if self.last.is_none() {
			if self.pid().is_none() {
				return Err(unknown_pcr_pid("the track ended"));
			}
			return Err(unsupported!("no PCR found in the MPEG-TS track").into());
		}
		self.drain(false, false)
	}

	/// Discard packets that cannot be paced after a publisher leaves before the first PCR.
	pub(super) fn discard_unclocked(&mut self) -> bool {
		if self.last.is_some() || self.is_empty() {
			return false;
		}
		self.input.clear();
		self.pending.clear();
		self.pending_bytes = 0;
		self.probed = self.offset;
		self.probe_bytes = 0;
		true
	}

	/// The opening packet run's provisional time if the next sample has yet to arrive.
	pub(super) fn estimate(&self) -> crate::Result<Option<(moq_net::Timestamp, &Timed)>> {
		// A sample from before missing packets says nothing about their successor's rate.
		if self.samples.is_empty() {
			return Ok(None);
		}
		let Some((at, item)) = self.pending.front() else {
			return Ok(None);
		};
		let Some(timestamp) = self.timestamp(*at)? else {
			return Ok(None);
		};
		Ok(Some((timestamp, item)))
	}

	pub(super) fn has_rate(&self) -> bool {
		self.samples
			.front()
			.zip(self.samples.back())
			.is_some_and(|(first, last)| first.ticks < last.ticks)
	}

	/// Commit the next run's extrapolated time once its deadline leaves no time for another PCR.
	pub(super) fn extrapolate(&mut self, timestamp: moq_net::Timestamp) {
		self.make_ready(timestamp);
	}

	fn enqueue(&mut self, input: &mut Input, end: u64) -> crate::Result<()> {
		if input.from == input.cursor {
			return Ok(());
		}
		let payload = input.frame.payload.slice(input.from..input.cursor);
		let at = end - payload.len() as u64;
		// A small slice must not pin a large external object in the jitter buffer.
		let payload = if payload.len() < input.frame.payload.len() / 2 {
			bytes::Bytes::copy_from_slice(&payload)
		} else {
			payload
		};
		self.pending_bytes += payload.len() as u64;
		if self.pending_bytes > GROUP_BYTES_MAX || self.pending.len() >= GROUP_OBJECTS_MAX {
			return Err(unsupported!("too much MPEG-TS data between PCR samples").into());
		}
		let frame = Frame {
			payload,
			keyframe: input.from == 0 && input.frame.keyframe,
			..input.frame
		};
		self.pending.push_back((
			at,
			Timed {
				frame,
				arrived: input.arrived,
				read: input.read,
				restart: self.restarts,
				after_loss: std::mem::take(&mut self.after_loss),
				// The object's first run carries it; the runs after it are the same delivery.
				delivered: std::mem::take(&mut input.delivered),
				provisional: false,
				pcr_pid: self.last.map(|(pid, ..)| pid).or(self.pid()),
			},
		));
		input.from = input.cursor;
		Ok(())
	}

	fn sample(&mut self, pid: u16, raw: u64, at: u64) -> crate::Result<()> {
		let flagged = std::mem::take(&mut self.pending_break);
		let mut ticks = raw;
		if let Some((last_pid, last_raw, last)) = self.last {
			let step = (raw + PCR_WRAP - last_raw) % PCR_WRAP;
			let flagged = flagged && !(self.samples.len() == 1 && last_raw == raw);
			if last_pid != pid || splice(step, flagged) {
				self.drain(false, false)?;
				// The packet count at the boundary is known unless the transport lost bytes.
				ticks = match self.samples.is_empty() {
					true => last.ticks,
					false => locate(at, &self.samples),
				}
				.max(self.last_micros.unwrap_or_default() * TICKS_PER_MICRO);
				self.samples.clear();
				self.restarts += 1;
				self.after_loss = true;
			} else {
				ticks = last.ticks + step;
			}
		}

		// A subscriber can start just before wrap, with its first sample just after zero.
		// Choose the next era while no timestamp has been committed, so the opening
		// bytes retain their spacing rather than all extrapolating to zero.
		if self.last_micros.is_none()
			&& let [first] = self.samples.make_contiguous()
			&& let Some((opening, _)) = self.pending.front()
			&& *opening < first.at - PCR_OFFSET
		{
			let back =
				(u128::from(first.at - opening) * u128::from(ticks - first.ticks)).div_ceil(u128::from(at - first.at));
			let eras = back
				.saturating_sub(u128::from(first.ticks))
				.div_ceil(u128::from(PCR_WRAP));
			let lift = eras as u64 * PCR_WRAP;
			first.ticks += lift;
			ticks += lift;
		}
		let sample = Sample { at, ticks };
		self.last = Some((pid, raw, sample));
		self.samples.push_back(sample);
		self.drain(true, false)?;
		if self.samples.len() > 2 {
			self.samples.pop_front();
		}
		Ok(())
	}

	fn drain(&mut self, interpolating: bool, immediate: bool) -> crate::Result<()> {
		let Some((_, _, last)) = self.last else {
			return Ok(());
		};
		while let Some((at, _)) = self.pending.front() {
			if interpolating && !immediate && (self.samples.len() < 2 || *at > last.at - PCR_OFFSET) {
				break;
			}
			let timestamp = self.timestamp(*at)?.expect("the clock has a PCR sample");
			self.make_ready(timestamp);
		}
		Ok(())
	}

	fn timestamp(&self, at: u64) -> crate::Result<Option<moq_net::Timestamp>> {
		let Some((_, _, last)) = self.last else {
			return Ok(None);
		};
		let ticks = if self.samples.is_empty() {
			last.ticks
		} else {
			locate(at, &self.samples)
		};
		let micros = self.last_micros.unwrap_or_default().max(ticks / TICKS_PER_MICRO);
		Ok(Some(moq_net::Timestamp::from_micros(micros)?))
	}

	fn make_ready(&mut self, timestamp: moq_net::Timestamp) {
		let (_, mut item) = self.pending.pop_front().expect("the run is pending");
		self.last_micros = Some(timestamp.value());
		item.frame.timestamp = timestamp;
		item.provisional = !self.has_rate();
		self.pending_bytes -= item.frame.payload.len() as u64;
		self.ready.push_back(item);
	}

	fn tables(&mut self, pid: u16, packet: &[u8; TsPacket::SIZE], arrived: Instant) {
		if self.declared.is_some() {
			return;
		}
		if pid == Pid::PAT {
			if let Some(psi::PatUpdate::Changed(pat)) = self.pat.push(packet, arrived) {
				let association = pat.programs.into_iter().find(|program| {
					program.program_number != 0 && self.program.is_none_or(|wanted| wanted == program.program_number)
				});
				if association != self.association {
					self.association = association;
					self.pmt = SectionReassembler::default();
					self.pmt_pcr_pid = None;
				}
			}
		} else if let Some(program) = &self.association
			&& pid == program.pmt_pid.as_u16()
		{
			let mut sections = Vec::new();
			self.pmt.push(packet, &mut sections);
			for section in sections {
				if section.first() == Some(&psi::PMT_TABLE_ID)
					&& psi::crc_ok(&section)
					&& let Some(pmt) = Pmt::parse(&section)
					&& pmt.program_number == program.program_number
				{
					self.pmt_pcr_pid = pmt.pcr_pid.map(|pid| pid.as_u16());
				}
			}
		}
	}
}

/// The catalog declares no `pcrPid` and the delivered packets carry no PMT naming one.
fn unknown_pcr_pid(when: &str) -> crate::Error {
	unsupported!(
		"{when} without a PAT and PMT naming the MPEG-TS PCR PID, and the catalog declares no `pcrPid`; \
		 import with `--pcr-pid` to declare it"
	)
	.into()
}

fn packet_pid(packet: &[u8; TsPacket::SIZE]) -> u16 {
	u16::from_be_bytes([packet[1] & 0x1f, packet[2]])
}
