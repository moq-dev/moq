//! Stream-clocked RTP (RFC 2250) for a constant-rate passthrough multiplex, so that two exports
//! of one source, reading it through independent importers and relays, send an SMPTE ST 2022-7
//! receiver the same datagrams.
//!
//! A [`Packetizer`] numbers each TS packet by its place on the source's PCR at the multiplex
//! rate both legs are told (`rate`), never by what this export received or sent: packet `n` of
//! the stream is the one whose PCR time, unwrapped, is `n` packet times from zero. Datagram `k`
//! carries packets `7k` to `7k + 6`, under sequence number `k` and the 90 kHz time of its first
//! packet, each modulo its field's width, so a leg that joins late, restarts or loses packets
//! numbers what it does send exactly as its partner does.
//!
//! The place comes from the PCRs, so the packetizer sends only what they confirm. It anchors on
//! eight consecutive PCRs that agree, then holds each packet until the next PCR, placed on its
//! own, puts it where the anchor does: no packet was lost or added before it, and no leg
//! anchoring on that PCR could number it apart. A datagram it cannot fill with packets it is
//! sure of, at a join, a loss, a clock break or a phase crossing a packet boundary, is
//! withheld rather than padded, so a receiver merging the pair takes the partner's intact
//! copy; so is one already past its send time when the PCR confirms it. A PCR off its anchored
//! place by less than a packet, or PCRs moving off their places in step with the packets
//! counted, mean the multiplex does not run at `rate`, and fail the export: numbering it would
//! split the pair silently. PCRs moving by whole packets alike, a loss repeating each interval,
//! are a loss rather than a rate, and re-anchor. So does a packet added between two PCRs, as a
//! stitched release adds ahead of a PID's first packet that has no adaptation field to flag the
//! seam in (often the tables, up to a GOP after it): it moves every later packet's place by one,
//! and a leg anchoring after it numbers them there. Each costs the datagrams eight PCRs take to
//! agree less [`HOLD`], about 200 ms at 40 ms PCRs. A datagram carrying a packet flagged with a
//! transport error is withheld too, so the receiver keeps the partner's intact copy.
//!
//! A clock break that steps the PCR back, as a looped playout, a splice or an encoder restart
//! does, re-anchors as one stepping forward does: the sequence numbers and timestamps jump
//! back by the same amount on every leg, so the pair still merges, and a receiver resyncs as
//! after any jump (RFC 3550 A.1). [`Packetizer::steps_back`] counts them.
//!
//! The 33-bit PCR wraps every 26.5 hours. Each anchoring counts the wraps from the wall clock,
//! which every leg reads alike when NTP keeps them within a minute, so legs that anchored on
//! either side of a wrap still agree. Between anchorings a leg carries the count PCR to PCR, so
//! a source whose clock drifts from the wall clock across half a wrap from it, weeks at 30 ppm
//! from the minute's margin, leaves a leg anchored before that a wrap apart from one anchoring
//! after; restarting the leg recounts it.

use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::{Instant, Wall};
use mpeg2ts::ts::TsPacket;

use super::error::unsupported;
use super::import::{adaptation_valid, discontinuity_indicator, pcr};
use super::mux_rate::PCR_WRAP;

/// TS packets a datagram carries: the most a 1500-byte MTU takes (SMPTE ST 2022-2).
pub const PACKETS: usize = 7;

/// How long after the release of its last packet a datagram is due: ISO 13818-1's longest PCR
/// interval as the release's clock may stretch it, running within 30 ppm of the source's, plus
/// 25 ms for the run carrying the next PCR to come late: about 125 ms. So the PCR
/// confirming its packets' place has arrived by then, and each datagram keeps the spacing the
/// release gave its packets. Those already past it when a PCR confirms them, the packets an
/// anchoring waited on, are withheld rather than sent in a burst.
pub const HOLD: Duration =
	Duration::from_nanos((100_000_000.0 * (1.0 + crate::jitter::MAX_DRIFT)) as u64 + SLACK.as_nanos() as u64);

/// How late the run carrying a PCR may reach the packetizer, a timer firing late or a read
/// batching runs, before the datagrams it confirms are past due.
const SLACK: Duration = Duration::from_millis(25);

/// The consecutive PCRs that must agree on the packets' places before any is numbered.
const ACQUIRE: usize = 8;

/// RTP's static payload type for MPEG-2 TS (RFC 3551).
const PAYLOAD_TYPE: u8 = 33;

/// Version 2, no padding, extension or contributing sources (RFC 3550 5.1).
const VERSION: u8 = 0x80;

const HEADER: usize = 12;

const PCR_HZ: u128 = 27_000_000;

const PACKET_BITS: u64 = TsPacket::SIZE as u64 * 8;

/// One packet's time on the PCR, in ticks, scaled by the rate in bits per second, so that every
/// comparison of a PCR with a packet count is exact.
const PACKET: i128 = PACKET_BITS as i128 * PCR_HZ as i128;

/// The PCR's accuracy, ISO 13818-1's 500 ns, in half ticks.
const ACCURACY: i128 = 27;

/// How near half a wrap from the wall clock a PCR may anchor: past it, two legs whose wall
/// clocks differ by that much could count its wraps one apart.
const WRAP_MARGIN: u128 = 60 * PCR_HZ;

/// Cuts a constant-rate passthrough multiplex into the RTP datagrams every leg of a 2022-7 pair
/// sends alike.
pub struct Packetizer {
	rate: u64,
	ssrc: u32,
	/// The PID whose PCRs place the packets.
	pid: Option<u16>,
	/// Packets pushed so far: the offset of the next one.
	pushed: u64,
	/// Packets neither sent nor withheld, oldest first, each with when it was released.
	pending: VecDeque<([u8; TsPacket::SIZE], Instant)>,
	state: State,
	ready: VecDeque<Datagram>,
	withheld: u64,
	errored: u64,
	anchors: u64,
	steps_back: u64,
	/// The stream index past the last datagram cut.
	next: Option<i128>,
}

enum State {
	Acquiring {
		/// Consecutive PCRs that agree, the first one after the packets pending.
		marks: Vec<Mark>,
		/// The span in packets and the deviation of each PCR in a row that moved off the one
		/// before, across the anchorings they restarted.
		moves: VecDeque<(u64, i128)>,
	},
	Anchored(Anchor),
}

impl State {
	fn acquiring() -> Self {
		Self::Acquiring {
			marks: Vec::new(),
			moves: VecDeque::new(),
		}
	}
}

/// A PCR, at its packet's offset.
#[derive(Clone, Copy)]
struct Mark {
	offset: u64,
	pcr: u64,
	/// The PCR with its wraps counted, in ticks.
	unwrapped: u128,
}

struct Anchor {
	/// The stream index of the packet at offset 0.
	base: i128,
	/// The PCRs' anchored residual: [`Mark::residual`] where every packet sits on its place.
	residual: i128,
	/// The last PCR confirmed.
	last: Mark,
	/// The offset past the last packet confirmed.
	confirmed: u64,
}

/// A datagram, due [`HOLD`] after [`released`](Self::released).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Datagram {
	/// When the release wrote the last of its packets.
	pub released: Instant,
	/// The RTP header and the seven TS packets it carries.
	pub payload: Bytes,
}

enum Judged {
	/// Where the anchor puts it, give or take a quarter packet of PCR jitter.
	On,
	/// Off by less than a packet: the rate is not the multiplex's.
	Off(i128),
	/// Off by a packet or more: packets were lost or added, or the clock jumped.
	Moved,
}

impl Mark {
	/// The first PCR of an anchoring, its wraps counted from the wall clock.
	fn first(offset: u64, pcr: u64, wall: Wall) -> crate::Result<Self> {
		let nanos = wall
			.checked_duration_since(Wall::UNIX_EPOCH)
			.unwrap_or_default()
			.as_nanos();
		let since = (nanos * PCR_HZ / 1_000_000_000).saturating_sub(u128::from(pcr));
		let wrap = u128::from(PCR_WRAP);
		if (since % wrap).abs_diff(wrap / 2) < WRAP_MARGIN {
			return Err(unsupported!(
				"the MPEG-TS PCR sits half a 33-bit wrap from the wall clock, so legs could count its wraps apart; \
				 a PCR locked to its source keeps this offset, so every attempt is refused until the source's \
				 clock is reset or drifts a minute further"
			)
			.into());
		}
		let wraps = (since + wrap / 2) / wrap;
		Ok(Self {
			offset,
			pcr,
			unwrapped: wraps * wrap + u128::from(pcr),
		})
	}

	/// A later PCR, `offset` packets in, unwrapped from this one.
	fn next(&self, offset: u64, pcr: u64) -> Self {
		let ahead = (pcr + PCR_WRAP - self.pcr) % PCR_WRAP;
		Self {
			offset,
			pcr,
			unwrapped: self.unwrapped + u128::from(ahead),
		}
	}

	/// How far the PCR runs past the place of the packet at offset 0, scaled by the rate.
	fn residual(&self, rate: u64) -> i128 {
		self.unwrapped as i128 * i128::from(rate) - i128::from(self.offset) * PACKET
	}
}

impl Packetizer {
	/// Number packets at `rate` bits per second, the multiplex's exact rate and the same on
	/// every leg, and send them under `ssrc`.
	pub fn new(rate: u64, ssrc: u32) -> crate::Result<Self> {
		if rate < PACKET_BITS * PACKETS as u64 {
			return Err(unsupported!("an RTP rate of {rate} b/s fills less than a datagram a second").into());
		}
		Ok(Self {
			rate,
			ssrc,
			pid: None,
			pushed: 0,
			pending: VecDeque::new(),
			state: State::acquiring(),
			ready: VecDeque::new(),
			withheld: 0,
			errored: 0,
			anchors: 0,
			steps_back: 0,
			next: None,
		})
	}

	/// Take the next run of whole TS packets, released at `released`, placed by the PCRs on
	/// `pcr_pid`, with `wall` the wall time, from which an anchoring counts the PCR's wraps.
	///
	/// Fails if the PCRs show that the multiplex does not run at the rate given, or sit so near a
	/// packet boundary or half a wrap that two legs could number them apart.
	pub fn push(&mut self, packets: &[u8], pcr_pid: u16, released: Instant, wall: Wall) -> crate::Result<()> {
		let (packets, rest) = packets.as_chunks::<{ TsPacket::SIZE }>();
		if !rest.is_empty() || packets.iter().any(|packet| packet[0] != 0x47) {
			return Err(crate::Error::from(super::Error::InvalidObject));
		}
		if self.pid != Some(pcr_pid) {
			self.pid = Some(pcr_pid);
			self.restart(released);
		}
		for packet in packets {
			// A packet flagged corrupt, or whose adaptation field is malformed, is counted, but its
			// clock is not read.
			let clock = packet_pid(packet) == pcr_pid && !transport_error(packet) && adaptation_valid(packet);
			if clock && discontinuity_indicator(packet) {
				self.restart(released);
			}
			let offset = self.pushed;
			self.pushed += 1;
			self.pending.push_back((*packet, released));
			if clock
				&& let Some(pcr) = pcr(packet)
				&& let Err(err) = self.clock(offset, pcr, wall, released)
			{
				// What the PCRs before this one confirmed is still sent.
				self.cut(released);
				return Err(err);
			}
			// No PCR has confirmed a second of packets: what they hold is past placing.
			if self.pending.len() as u64 > self.rate / PACKET_BITS {
				self.restart(released);
			}
		}
		self.cut(released);
		Ok(())
	}

	/// The next datagram due, oldest first.
	pub fn pop(&mut self) -> Option<Datagram> {
		self.ready.pop_front()
	}

	/// How many packets were withheld for want of a place both legs agree on.
	pub fn withheld(&self) -> u64 {
		self.withheld
	}

	/// How many packets were withheld in datagrams carrying a packet flagged with a transport
	/// error, apart from [`withheld`](Self::withheld).
	pub fn errored(&self) -> u64 {
		self.errored
	}

	/// How many times the packetizer anchored on the PCRs.
	pub fn anchors(&self) -> u64 {
		self.anchors
	}

	/// How many times a clock break numbered the stream behind the datagrams already sent, so
	/// that their sequence numbers and timestamps jumped back.
	pub fn steps_back(&self) -> u64 {
		self.steps_back
	}

	/// Cut what the PCRs confirmed, withhold every other packet pending and anchor afresh.
	fn restart(&mut self, now: Instant) {
		self.cut(now);
		self.withhold(self.pending.len());
		self.state = State::acquiring();
	}

	fn withhold(&mut self, count: usize) {
		self.pending.drain(..count);
		self.withheld += count as u64;
	}

	/// Withhold the packets pending before `offset`.
	fn withhold_before(&mut self, offset: u64) {
		let front = self.pushed - self.pending.len() as u64;
		self.withhold(offset.saturating_sub(front) as usize);
	}

	fn judge(deviation: i128) -> Judged {
		match deviation.unsigned_abs() {
			off if off <= PACKET.unsigned_abs() / 4 => Judged::On,
			off if off < PACKET.unsigned_abs() * 3 / 4 => Judged::Off(deviation),
			_ => Judged::Moved,
		}
	}

	fn off_rate(rate: u64, deviation: i128) -> crate::Error {
		let nanos = deviation * 1_000_000_000 / (PCR_HZ as i128 * i128::from(rate));
		unsupported!(
			"an MPEG-TS PCR runs {nanos} ns off where {} b/s places its packet: the multiplex does not run \
			 at --rtp-rate, or its PCRs wander more than a quarter packet",
			rate
		)
		.into()
	}

	/// Whether the PCRs that moved in a row, `ACQUIRE` of them, all moved by one drift per packet
	/// counted, as a wrong rate moves them, rather than by the whole number of packets a loss
	/// does, varying or not.
	///
	/// Each move starts at the PCR the last one ended on, so the deviations of the moves from the
	/// first up to any one sum to that one's PCR against the first, with only those two PCRs'
	/// jitter: after a run of losses every such sum is whole packets within the quarter packet a
	/// PCR may stray, while a drift's grows by its rate error each move and leaves whole packets.
	fn drifting(moves: &VecDeque<(u64, i128)>) -> bool {
		if moves.len() < ACQUIRE {
			return false;
		}
		let span: i128 = moves.iter().map(|(span, _)| i128::from(*span)).sum();
		let deviation: i128 = moves.iter().map(|(_, deviation)| deviation).sum();
		let proportional = moves.iter().all(|(packets, moved)| {
			(moved * span - deviation * i128::from(*packets)).unsigned_abs() <= (PACKET * span).unsigned_abs() / 4
		});
		let off_whole = |sum: i128| sum.rem_euclid(PACKET).min(PACKET - sum.rem_euclid(PACKET)) > PACKET / 4;
		proportional
			&& moves
				.iter()
				.scan(0, |sum, (_, moved)| {
					*sum += moved;
					Some(*sum)
				})
				.any(off_whole)
	}

	/// Place the PCR the packet at `offset` carries.
	fn clock(&mut self, offset: u64, pcr: u64, wall: Wall, now: Instant) -> crate::Result<()> {
		let rate = self.rate;
		match &mut self.state {
			State::Acquiring { marks, moves } => {
				let mark = match marks.last() {
					Some(last) => last.next(offset, pcr),
					None => Mark::first(offset, pcr, wall)?,
				};
				let first = marks.first().copied();
				let deviation = first.map(|first| mark.residual(rate) - first.residual(rate));
				match deviation.map(Self::judge) {
					None => {}
					Some(Judged::On) => moves.clear(),
					Some(Judged::Off(deviation)) => return Err(Self::off_rate(rate, deviation)),
					Some(Judged::Moved) => {
						let (first, deviation) = (first.expect("a PCR moved off one"), deviation.unwrap_or_default());
						moves.push_back((offset - first.offset, deviation));
						if moves.len() > ACQUIRE {
							moves.pop_front();
						}
						if Self::drifting(moves) {
							return Err(Self::off_rate(rate, deviation));
						}
						let moves = std::mem::take(moves);
						self.state = State::Acquiring {
							marks: Vec::new(),
							moves,
						};
						return self.clock(offset, pcr, wall, now);
					}
				}
				if marks.is_empty() {
					marks.push(mark);
					self.withhold_before(offset);
					return Ok(());
				}
				marks.push(mark);
				if marks.len() == ACQUIRE {
					let anchor = Self::anchor(marks, rate)?;
					self.state = State::Anchored(anchor);
					self.anchors += 1;
				}
			}
			State::Anchored(anchor) => {
				let mark = anchor.last.next(offset, pcr);
				let residual = mark.residual(rate);
				match Self::judge(residual - anchor.residual) {
					Judged::On if place(residual) == anchor.base => {
						anchor.last = mark;
						anchor.confirmed = offset + 1;
					}
					Judged::Off(deviation) => return Err(Self::off_rate(rate, deviation)),
					// Packets lost or added, or a PCR within its jitter of the anchor that places its
					// packet one over: a leg anchoring on it would number the stream apart.
					Judged::On | Judged::Moved => {
						self.cut(now);
						self.withhold_before(offset);
						self.state = State::acquiring();
						return self.clock(offset, pcr, wall, now);
					}
				}
			}
		}
		Ok(())
	}

	/// The anchor `marks` agree on: their mean residual, refused if the spread they show could
	/// put a partner anchoring on other PCRs of the stream across a packet boundary.
	fn anchor(marks: &[Mark], rate: u64) -> crate::Result<Anchor> {
		let residuals = marks.iter().map(|mark| mark.residual(rate));
		let (low, high) = residuals.clone().fold((i128::MAX, i128::MIN), |(low, high), residual| {
			(low.min(residual), high.max(residual))
		});
		let residual = residuals.sum::<i128>().div_euclid(marks.len() as i128);
		// What the PCRs vary by, and what each may be off by even when none varies: two legs'
		// importers could each read a constant error of opposite sign.
		let bound = high - low + ACCURACY * i128::from(rate) / 2;
		if place(low - bound) != place(high + bound) {
			return Err(unsupported!(
				"MPEG-TS PCRs sit too near the boundary between two packets at --rtp-rate for legs to agree \
				 which packet each is on: the multiplex does not run at --rtp-rate, its PCRs jitter more \
				 than a constant-rate clock's, or they sit within the PCR's 500 ns accuracy of half a packet"
			)
			.into());
		}
		let last = *marks.last().expect("an anchoring has its PCRs");
		Ok(Anchor {
			base: place(residual),
			residual,
			last,
			confirmed: last.offset + 1,
		})
	}

	/// Cut every datagram the confirmed packets complete, withholding the packets of one begun
	/// before them, already past its send time at `now`, or carrying a packet flagged with a
	/// transport error, which a receiver taking the first copy it gets could keep over the
	/// partner's intact one. A datagram behind one already cut,
	/// where a PCR stepped back, counts a step back, once, and is cut where its place is.
	fn cut(&mut self, now: Instant) {
		let State::Anchored(anchor) = &self.state else {
			return;
		};
		let (base, confirmed) = (anchor.base, anchor.confirmed);
		loop {
			let front = self.pushed - self.pending.len() as u64;
			let index = i128::from(front) + base;
			let into = index.rem_euclid(PACKETS as i128) as usize;
			if into != 0 {
				let partial = (PACKETS - into).min(self.pending.len());
				if partial == 0 {
					return;
				}
				self.withhold(partial);
				continue;
			}
			if front + PACKETS as u64 > confirmed {
				return;
			}
			let released = self.pending[PACKETS - 1].1;
			if released.saturating_add(HOLD) < now {
				self.withhold(PACKETS);
				continue;
			}
			if self.pending.range(..PACKETS).any(|(packet, _)| transport_error(packet)) {
				self.pending.drain(..PACKETS);
				self.errored += PACKETS as u64;
				continue;
			}
			if self.next.is_some_and(|next| index < next) {
				self.steps_back += 1;
			}
			self.next = Some(index + PACKETS as i128);
			let mut payload = Vec::with_capacity(HEADER + PACKETS * TsPacket::SIZE);
			payload.extend_from_slice(&[VERSION, PAYLOAD_TYPE]);
			payload.extend_from_slice(&sequence(index as u128).to_be_bytes());
			payload.extend_from_slice(&timestamp(index as u128, self.rate).to_be_bytes());
			payload.extend_from_slice(&self.ssrc.to_be_bytes());
			let mut released = None;
			for (packet, at) in self.pending.drain(..PACKETS) {
				payload.extend_from_slice(&packet);
				released = Some(at);
			}
			self.ready.push_back(Datagram {
				released: released.expect("a datagram has its packets"),
				payload: Bytes::from(payload),
			});
		}
	}
}

/// The stream index of the packet at offset 0 that a PCR's `residual` puts it at.
fn place(residual: i128) -> i128 {
	(residual + PACKET / 2).div_euclid(PACKET)
}

/// The sequence number of the datagram starting at stream packet `index`.
fn sequence(index: u128) -> u16 {
	(index / PACKETS as u128) as u16
}

/// The RTP timestamp of the datagram starting at stream packet `index`: its first packet's
/// time at `rate`, at 90 kHz, modulo 2^32.
fn timestamp(index: u128, rate: u64) -> u32 {
	(index * u128::from(PACKET_BITS) * 90_000 / u128::from(rate)) as u32
}

/// The SSRC every leg of the broadcast at `path` derives alike: FNV-1a over the path. The
/// collision resolution of RFC 3550 8.2 is not applied: it would have each leg pick its own.
pub fn ssrc(path: &str) -> u32 {
	path.bytes().fold(0x811c_9dc5, |hash: u32, byte| {
		(hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
	})
}

fn packet_pid(packet: &[u8; TsPacket::SIZE]) -> u16 {
	u16::from_be_bytes([packet[1] & 0x1f, packet[2]])
}

/// Whether the packet's `transport_error_indicator` is set.
fn transport_error(packet: &[u8; TsPacket::SIZE]) -> bool {
	packet[1] & 0x80 != 0
}
