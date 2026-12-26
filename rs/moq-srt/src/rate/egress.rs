//! Paces the muxed MPEG-TS of one capped pull, skipping whole groups it can't afford.
//!
//! The muxer keeps running while media waits for credit, since it drops frames from the middle of
//! a group once its reader blocks. What it wrote waits here instead, in order.

use std::collections::{HashMap, VecDeque};

use bytes::{Bytes, BytesMut};
use kio::clock::{self, Instant};
use moq_net::bandwidth::Limit;

use super::Credit;

const PACKET: usize = 188;
const NULL_PID: u16 = 0x1fff;
/// The PIDs up to here carry the tables of MPEG-2 systems and DVB, never media.
const LAST_TABLE_PID: u16 = 0x1f;
const PMT_TABLE_ID: u8 = 2;
/// The start code of an MPEG-1/2 video sequence header, where such a group starts.
const SEQUENCE_HEADER: [u8; 4] = [0, 0, 1, 0xb3];

/// The most that waits for credit before the muxer does too: what moq-net holds of one group, so
/// a longer group isn't there to be paced anyway.
const MAX_WAITING: usize = 32 * 1024 * 1024;

/// Which packets one pull sends, and when.
pub(crate) struct Egress {
	credit: Credit,
	/// The cap to wait on, `None` for a pull that never has one, which passes everything on as is.
	limit: Option<Limit>,
	filter: Filter,
	/// What the credit doesn't cover yet, and what it has covered.
	waiting: VecDeque<Waiting>,
	ready: VecDeque<(Instant, Bytes)>,
	/// The bytes in `waiting`, and the cost of what isn't video in it.
	waiting_bytes: usize,
	waiting_other: u64,
	/// Video has waited since the credit last covered everything.
	behind_video: bool,
	/// When the credit covers the next payload, or `None` if not before the cap changes.
	due: Option<Instant>,
}

/// A payload waiting for the credit to send it.
struct Waiting {
	at: Instant,
	since: Instant,
	payload: Bytes,
	cost: Cost,
}

/// The media a payload carries, in bytes.
#[derive(Clone, Copy, Default)]
struct Cost {
	video: u64,
	other: u64,
	filler: u64,
}

impl Cost {
	fn total(self) -> u64 {
		self.video + self.other + self.filler
	}
}

impl Egress {
	/// Draw on `credit`, dropping packets of a `passthrough` multiplex rather than rewriting any.
	pub fn new(credit: Credit, passthrough: bool) -> Self {
		Self {
			limit: credit.limit(),
			credit,
			filter: Filter {
				group: passthrough.then_some(true),
				pids: HashMap::new(),
			},
			waiting: VecDeque::new(),
			ready: VecDeque::new(),
			waiting_bytes: 0,
			waiting_other: 0,
			behind_video: false,
			due: None,
		}
	}

	/// Take one muxed payload to go out at `at`, at most
	/// [`MAX_PAYLOAD`](super::MAX_PAYLOAD) of whole TS packets, the first of a passthrough
	/// group's if it `starts` one.
	///
	/// A group that starts while media waits, or without the credit for its first packet, is
	/// skipped. Once one starts, all of it goes out, each payload as soon as the credit covers it.
	pub fn push(&mut self, at: Instant, payload: Bytes, starts: bool, now: Instant) {
		if self.limit.is_none() {
			self.ready.push_back((at, payload));
			return;
		}
		// A timer may have yet to release what is due.
		self.settle(now);
		let idle = self.waiting.is_empty();
		// Audio rides behind the video group being paced, or each one would mute it. What it may
		// add to the wait is bounded, so audio that never fits is skipped too.
		let room = match self.behind_video || self.filter.sends_video() {
			true => (self.credit.burst(now).unwrap_or(u64::MAX)).saturating_sub(self.waiting_other),
			false => 0,
		};
		let credit = &self.credit;
		let burst = credit.burst(now);
		let (payload, cost) = self.filter.apply(payload, starts, idle, |video, cost| {
			if cost.filler > 0 {
				return burst.is_none_or(|burst| credit.affords(cost.total() + burst / 2, now));
			}
			(idle && credit.affords(cost.total(), now)) || (!video && cost.other <= room && room > 0)
		});
		// Under a zero cap the group in progress may wait for good, and tables and clocks with it.
		let paused = !idle && self.credit.burst(now) == Some(0);
		if payload.is_empty() || (paused && cost.total() == 0) {
			return;
		}
		self.waiting_bytes += payload.len();
		self.waiting_other += cost.other;
		self.waiting.push_back(Waiting {
			at,
			since: now,
			payload,
			cost,
		});
		self.settle(now);
		self.behind_video |= !self.waiting.is_empty() && cost.video > 0;
	}

	/// Release what the credit covers by `now`.
	fn settle(&mut self, now: Instant) {
		self.due = None;
		while let Some(head) = self.waiting.front() {
			if let Err(due) = self.credit.spend(head.cost.total(), now) {
				self.due = due;
				return;
			}
			let head = self.waiting.pop_front().expect("checked above");
			self.waiting_bytes -= head.payload.len();
			self.waiting_other -= head.cost.other;
			// SRT delivers a payload a latency after its stamp and drops it once that has passed,
			// so the wait moves the stamp.
			let waited = now.saturating_duration_since(head.since);
			self.ready.push_back((head.at.saturating_add(waited), head.payload));
		}
		self.behind_video = false;
	}

	/// The next payload to send, with its origin time, if the credit covers one.
	pub fn ready(&mut self) -> Option<(Instant, Bytes)> {
		self.ready.pop_front()
	}

	/// Whether nothing is left to send.
	pub fn is_empty(&self) -> bool {
		self.waiting.is_empty() && self.ready.is_empty()
	}

	/// Whether so much waits that the muxer should too.
	pub fn is_full(&self) -> bool {
		self.waiting_bytes >= MAX_WAITING
	}

	/// Wait until the credit covers more, or the cap changes, and take note of it. Cancel safe.
	pub async fn wait(&mut self) {
		let due = self.due;
		tokio::select! {
			_ = super::changed(&mut self.limit) => {}
			() = async {
				match due {
					Some(due) => clock::sleep_until(due).await,
					None => std::future::pending().await,
				}
			} => {}
		}
		let now = Instant::now();
		self.credit.follow(now);
		self.settle(now);
	}
}

/// Drops the packets of skipped groups.
struct Filter {
	/// Whether the current group of a passthrough multiplex goes out, or `None` for one muxed
	/// here, whose PIDs each carry groups of their own.
	group: Option<bool>,
	pids: HashMap<u16, Pid>,
}

/// One PID's place in its stream.
#[derive(Clone, Copy)]
struct Pid {
	/// The unit in progress, and for a stream muxed here the group, goes out.
	sending: bool,
	unit: Unit,
	/// The bytes of the unit's PES header still to come.
	header: usize,
	/// The stream has shown where a group starts, so its other units don't start one.
	marked: bool,
	/// How many packets the PID skipped, to number the rest as if the muxer never wrote them.
	skipped: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
	/// A program table, muxing overhead that is always sent.
	Table,
	Video,
	Other,
}

/// The fields of a TS packet the filter reads.
struct Packet<'a> {
	pid: u16,
	/// `payload_unit_start_indicator`.
	starts: bool,
	/// `random_access_indicator`.
	access: bool,
	/// `discontinuity_indicator`.
	breaks: bool,
	/// `PCR_flag`.
	clock: bool,
	/// `None` for an adaptation field alone.
	payload: Option<&'a [u8]>,
}

impl<'a> Packet<'a> {
	fn new(bytes: &'a [u8; PACKET]) -> Self {
		let field = bytes[3] & 0x20 != 0;
		let from = 4 + if field { 1 + usize::from(bytes[4]) } else { 0 };
		let flags = if field && bytes[4] > 0 { bytes[5] } else { 0 };
		Self {
			pid: u16::from(bytes[1] & 0x1f) << 8 | u16::from(bytes[2]),
			starts: bytes[1] & 0x40 != 0,
			access: flags & 0x40 != 0,
			breaks: flags & 0x80 != 0,
			clock: flags & 0x10 != 0,
			payload: (bytes[3] & 0x10 != 0).then(|| bytes.get(from..).unwrap_or_default()),
		}
	}
}

/// `bytes` numbered as if `skipped` packets of its PID before it were never written.
fn renumber(bytes: &[u8; PACKET], skipped: u8) -> [u8; PACKET] {
	let mut packet = *bytes;
	packet[3] = bytes[3] & 0xf0 | bytes[3].wrapping_sub(skipped) & 0x0f;
	packet
}

/// The clock and break `packet` signals without its payload, stuffed to a whole packet. It takes
/// the number of the packet sent before it, as ISO 13818-1 2.4.3.3 has it without a payload.
fn signals(mut packet: [u8; PACKET]) -> [u8; PACKET] {
	packet[1] &= !0x40;
	packet[3] = 0x20 | packet[3] & 0x0f;
	packet[4] = (PACKET - 5) as u8;
	packet[5] &= 0x90;
	let from = if packet[5] & 0x10 != 0 { 12 } else { 6 };
	packet[from..].fill(0xff);
	packet
}

/// The length of the PES header `payload` starts with, or `None` if it starts a section.
fn pes_header(payload: &[u8]) -> Option<usize> {
	let &[0, 0, 1, stream_id, ..] = payload else {
		return None;
	};
	Some(match stream_id {
		// ISO 13818-1 2.4.3.6: these carry no optional header.
		0xbc | 0xbe | 0xbf | 0xf0 | 0xf1 | 0xf2 | 0xf8 | 0xff => 6,
		_ => 9 + usize::from(payload.get(8).copied().unwrap_or(0)),
	})
}

impl Filter {
	/// Keep what goes out of `payload`, and what it costs: the bytes of its elementary streams, or
	/// of a passthrough multiplex all of them, since its publisher chose the muxing and could pad.
	///
	/// Asks `admits` whether a group goes out, given whether it is video and the payload's cost up
	/// to and including its first packet. `idle` keeps null packets, which only fill a gap that
	/// waiting media already does.
	fn apply(
		&mut self,
		payload: Bytes,
		starts: bool,
		idle: bool,
		admits: impl Fn(bool, Cost) -> bool,
	) -> (Bytes, Cost) {
		let mut cost = Cost::default();
		if starts && let Some(group) = &mut self.group {
			// The group is video and audio alike, so it waits for both.
			*group = admits(
				true,
				Cost {
					video: payload.len() as u64,
					other: 0,
					filler: 0,
				},
			);
		}
		// The packets rewritten so far, once one had to go or change.
		let mut kept: Option<BytesMut> = None;
		for (i, bytes) in payload.as_chunks::<PACKET>().0.iter().enumerate() {
			let packet = Packet::new(bytes);
			let packet = match packet.pid {
				NULL_PID => (if self.group.is_some() {
					idle && self.group != Some(false)
				} else {
					idle && self.pids.values().all(|pid| pid.sending)
						&& admits(
							false,
							Cost {
								filler: cost.filler + PACKET as u64,
								..cost
							},
						)
				})
				.then(|| {
					if self.group.is_some() {
						cost.video += PACKET as u64;
					} else {
						cost.filler += PACKET as u64;
					}
					*bytes
				}),
				_ => match self.group {
					Some(group) => self.passes(&packet, group).then(|| {
						cost.video += PACKET as u64;
						*bytes
					}),
					None => self.admit(bytes, &packet, &mut cost, &admits),
				},
			};
			if kept.is_none() && packet.as_ref() != Some(bytes) {
				let mut before = BytesMut::with_capacity(payload.len());
				before.extend_from_slice(&payload[..i * PACKET]);
				kept = Some(before);
			}
			if let (Some(kept), Some(packet)) = (&mut kept, packet) {
				kept.extend_from_slice(&packet);
			}
		}
		(kept.map_or(payload, BytesMut::freeze), cost)
	}

	/// Whether a video group is going out.
	fn sends_video(&self) -> bool {
		self.pids.values().any(|pid| pid.unit == Unit::Video && pid.sending)
	}

	/// Whether a packet of a passthrough multiplex goes out. A PID's unit in progress ends whole
	/// before a skip reaches it, and one cut by a skip stays out to its end. A break declared on
	/// its own, as where another publisher takes over, always goes out.
	fn passes(&mut self, packet: &Packet, group: bool) -> bool {
		if packet.payload.is_none() {
			return group || packet.breaks;
		}
		let pid = self.pids.entry(packet.pid).or_insert(Pid::new(group));
		if packet.starts {
			pid.sending = group;
		}
		pid.sending
	}

	/// What goes out of a packet muxed here, counting it into `cost`. A skipped one still sends the
	/// program's clock, which a multiplex of constant rate carries on its video.
	fn admit(
		&mut self,
		bytes: &[u8; PACKET],
		packet: &Packet,
		cost: &mut Cost,
		admits: impl Fn(bool, Cost) -> bool,
	) -> Option<[u8; PACKET]> {
		let pid = self.pids.entry(packet.pid).or_insert(Pid::new(true));
		let Some(payload) = packet.payload else {
			return Some(renumber(bytes, pid.skipped));
		};
		let mut opens = false;
		if packet.starts {
			let header = pes_header(payload);
			pid.header = header.unwrap_or(0);
			pid.unit = match header {
				Some(_) if (0xe0..=0xef).contains(&payload[3]) => Unit::Video,
				Some(_) => Unit::Other,
				None => {
					let section = payload.get(1 + usize::from(payload.first().copied().unwrap_or(0))..);
					match section.unwrap_or_default().first() {
						Some(&PMT_TABLE_ID) => Unit::Table,
						_ if packet.pid <= LAST_TABLE_PID => Unit::Table,
						_ => Unit::Other,
					}
				}
			};
			// The muxer marks each video group it packetizes. Video it carries verbatim has a group
			// per sequence header if MPEG-1/2, or else per unit. Anything else decodes from any unit,
			// and a group that starts inside one isn't marked.
			opens = match pid.unit {
				Unit::Table => false,
				Unit::Video => {
					let start = packet.access || payload.windows(4).any(|bytes| bytes == SEQUENCE_HEADER);
					pid.marked |= start;
					start || !pid.marked
				}
				Unit::Other => true,
			};
		}
		let header = pid.header.min(payload.len());
		pid.header -= header;
		let mut through = *cost;
		match pid.unit {
			Unit::Table => {}
			Unit::Video => through.video += (payload.len() - header) as u64,
			Unit::Other => through.other += (payload.len() - header) as u64,
		}
		if opens {
			// Filler is charged after the media decision. A null packet may use only
			// surplus credit and must not make an otherwise affordable group skip.
			pid.sending = admits(pid.unit == Unit::Video, Cost { filler: 0, ..through });
		}
		if !pid.sending && pid.unit != Unit::Table {
			pid.skipped = (pid.skipped + 1) & 0x0f;
			return (packet.clock || packet.breaks).then(|| signals(renumber(bytes, pid.skipped)));
		}
		*cost = through;
		Some(renumber(bytes, pid.skipped))
	}
}

impl Pid {
	fn new(sending: bool) -> Self {
		Self {
			sending,
			unit: Unit::Other,
			header: 0,
			marked: false,
			skipped: 0,
		}
	}
}

#[cfg(test)]
mod test;
