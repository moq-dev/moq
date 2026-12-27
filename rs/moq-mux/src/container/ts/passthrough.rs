//! Carrying a transport stream whole, without demultiplexing it.

use std::collections::{BTreeMap, HashMap, VecDeque};

use bytes::{Bytes, BytesMut};
use mpeg2ts::ts::{Pid, TsPacket};

use super::import::{Framer, PatReader, SectionReassembler, adaptation_valid, discontinuity_indicator, pcr};
use super::mux_rate::{Meter, PCR_WRAP};
use super::psi::{self, Pmt};

/// The PCR clock, in Hz.
pub(super) const PCR_HZ: u64 = 27_000_000;

/// The longest a group runs without a random access point before a PCR starts the next, in
/// PCR ticks: one second.
const FALLBACK_TICKS: u64 = PCR_HZ;

/// PCR ticks in a microsecond, the unit of an object's timestamp.
pub(super) const TICKS_PER_MICRO: u64 = PCR_HZ / 1_000_000;

/// The longest step forward taken as elapsed time, in PCR ticks: the media-aware import's
/// [`LEAP`](super::step::LEAP).
const LEAP_TICKS: u64 = super::step::LEAP.as_micros() as u64 * TICKS_PER_MICRO;

/// The most bytes a group holds before its next object starts another, so a source with sparse
/// random access points still gives a joiner a group it can take whole.
pub(super) const GROUP_BYTES_MAX: u64 = 16 * 1024 * 1024;

/// The most objects a group holds before its next object starts another, which a source stamping
/// PCRs far more often than the 40 ms norm could otherwise grow without a boundary.
pub(super) const GROUP_OBJECTS_MAX: usize = 4096;

/// The bytes a PCR sits into its packet: four of header, the adaptation field's length and flags,
/// and the five bytes the 33-bit base ends in.
pub(super) const PCR_OFFSET: u64 = 10;

/// The packet sizes a sync byte can recur at: 188, BDAV's 192, and 204 with Reed-Solomon parity.
const PACKET_SIZES: [usize; 3] = [TsPacket::SIZE, 192, 204];

/// The sync bytes in a row, at one stride, that settle the packet size: payload rarely fakes that.
const SYNC_RUN: usize = 4;

/// The bytes from a candidate first sync byte to the last one a run of the widest stride needs.
const SYNC_WINDOW: usize = 204 * (SYNC_RUN - 1) + 1;

/// Publishes a transport stream verbatim, as one track of whole 188-byte packets.
///
/// Every packet goes out in input order, on the track the catalog's `mpegts` section names in
/// [`passthrough`](super::Mpegts::passthrough), with the multiplex rate in its
/// [`mux_rate`](super::Mpegts::mux_rate). It reads the PAT and PMT to find the program clock and
/// the video stream, and reads nothing else past an adaptation field, so a scrambled multiplex
/// groups and paces exactly like its clear twin.
///
/// # Objects and groups
///
/// An object runs from one PCR packet on the clock PID to the next, and is also cut wherever a
/// group starts. A group starts at:
///
/// - a packet with `random_access_indicator` on the video PID, or on the clock PID when the
///   program has no video (a temporal video subset, stream type 0x25 or 0x34, shares its base
///   layer's random access points and counts as no video stream, here or below);
/// - a PCR that breaks the count (see Timestamps): one with `discontinuity_indicator`, or a
///   step not taken as elapsed time, since no group may hold a PCR discontinuity;
/// - the first PCR at least one second after the group's start, for a source that never marks
///   random access;
/// - the first object that would take the group past half of what `moq-net` caches of one group,
///   in bytes or in frames, so a long GOP cannot outgrow what a relay caches. Objects are never
///   split to meet the bound.
///
/// Only the first of these makes a group a random access point, so any other start publishes
/// [`random_access`](super::PassthroughTrack::random_access) false from then on, as does any group
/// carried while the layout allows no random access (more than one program or video stream). A
/// group the PCR discontinuity starts is behind a break even when it is also a random access
/// point.
///
/// Bytes before the first group are dropped: until the PMT, a PCR, and a group start have all
/// been seen there is no group to put them in. The track is byte-identical to the input from its
/// first group on, and only from there. Bytes off the 188-byte packet grid are dropped too.
///
/// # Timestamps
///
/// An object's timestamp is the PCR time of its first byte, interpolated at the rate between the
/// PCRs either side of it, floored to microseconds. A PCR stamps the byte holding the last bit of
/// its base, ten bytes into its packet, so even an object that starts at a PCR packet sits ten
/// bytes of that rate before its own PCR.
///
/// Every timestamp is then shifted onto the catalog's [`Clock`](crate::Clock) by one offset, fixed
/// through the reservation's [`Timebase`](crate::catalog::Timebase) by the first object: zero when
/// that object places the clock, and otherwise whatever lands it at now on a clock already in use.
///
/// PCRs are unwrapped into a 64-bit count of 27 MHz ticks that never goes back. A step forward of
/// at most 10 s adds to the count, across the wrap included. Every other step (back, a leap
/// further forward, or any step a PCR with `discontinuity_indicator` declares) is another
/// timeline, such as a switch between two encoders whose clocks were never locked, and is
/// spliced: the count carries on from the time the rate before the PCR gives it, so no break
/// moves the timeline by more than the bytes before it took, and a group cached before it stays
/// within a subscriber's live window. The bytes before it are timed at the rate before it, and
/// the next group starts at the break. The bytes still go out verbatim, so a decoder downstream
/// sees the step as the source sent it. The timeline therefore depends only on the bytes since
/// the importer's first PCR and its shift, and two importers of one feed started at the same
/// packet each placing its own catalog's clock publish identical objects.
///
/// The catalog's extension must carry the `mpegts` section ([`Catalog`](super::Catalog)), such as
/// [`Ext`](super::Ext): [`new`](Self::new) refuses one that does not.
pub struct Passthrough<E: super::Catalog = super::Ext> {
	catalog: crate::catalog::Producer<E>,
	/// Held until the first group is written, so the first catalog already names the track with
	/// its final `randomAccess`.
	reservation: Option<crate::catalog::Reserved<E>>,
	/// Shifts every object's PCR time onto the catalog clock, anchored by the first object.
	shift: crate::catalog::Timebase<E>,
	media: crate::container::Producer<crate::catalog::hang::Wire>,
	/// The section as last written to the catalog, `None` before the first group.
	section: Option<Section<E>>,

	scratch: Vec<u8>,
	framer: Framer,
	/// Set once the packet size has been confirmed as 188.
	sized: bool,
	/// Bytes of whole packets seen so far: the position every PCR and object is placed at.
	offset: u64,

	pat: PatReader,
	/// The programs the PAT lists, in PAT order, without the network PID.
	programs: Vec<psi::Association>,
	pmt_sections: HashMap<Pid, SectionReassembler>,
	/// Each listed program's clock and video PIDs, once its PMT has been read.
	pmts: BTreeMap<u16, Program>,
	/// The PCR PID given by [`with_pcr_pid`](Self::with_pcr_pid), overriding the PMT's.
	pcr_override: Option<u16>,
	/// The PID pacing the multiplex.
	pcr_pid: Option<u16>,
	/// The PID whose `random_access_indicator` starts a group.
	access_pid: Option<u16>,
	/// Whether the layout allows random access at all: one program, at most one video PID, and
	/// that program's own clock.
	single: bool,
	/// Whether the PMT of the clock's program has been read.
	mapped: bool,

	timing: Clock,
	/// The packets of the object being filled. Each closed object takes an exact copy, so what
	/// it pins is only what `moq-net` counts of it, and this buffer is reused for the next.
	filling: BytesMut,
	/// A `discontinuity_indicator` on the clock PID, waiting for the PCR that it flags (normally
	/// in the same packet).
	pending_break: bool,
	/// The PCR time of the last object written, which no later one goes below.
	written: u64,

	groups: Groups,
	/// Whether every group so far started at a random access point, and the layout allowed random
	/// access throughout.
	all_random_access: bool,

	mux_rate: Meter,
	/// The rate as this passthrough last saw it in the catalog: written by it, or there when it
	/// started. Only a change of its own meter's value from this overwrites a co-resident lane's.
	recorded_rate: Option<u64>,
}

/// Owns the passthrough's catalog entry once written, removing it however the track ends, as the
/// demultiplexed lane's catalog entries are.
struct Section<E: super::Catalog> {
	catalog: crate::catalog::Producer<E>,
	written: Written,
}

/// What a passthrough last wrote into the `mpegts` section.
#[derive(Clone, PartialEq)]
struct Written {
	track: super::PassthroughTrack,
	program_number: Option<u16>,
	multiplex: bool,
}

/// A passthrough that [finished](Passthrough::finish): its track has ended, and it can still be
/// read, but it takes no more input.
///
/// Dropping it releases the track and removes it from the catalog's `mpegts` section.
///
/// ```compile_fail,E0599
/// # fn cannot_decode(mut passthrough: moq_mux::container::ts::passthrough::Finished) {
/// passthrough.decode(b"").unwrap();
/// # }
/// ```
#[must_use = "dropping it releases the track and its catalog section"]
pub struct Finished<E: super::Catalog = super::Ext> {
	passthrough: Passthrough<E>,
}

impl<E: super::Catalog> Finished<E> {
	/// The name of the track carrying the packets.
	pub fn track(&self) -> &str {
		self.passthrough.track()
	}
}

impl<E: super::Catalog> Drop for Section<E> {
	fn drop(&mut self) {
		// A closed catalog has nothing left to remove it from. The rate stays: it is the
		// multiplex's, which a demultiplexing importer of the same source may also write, and
		// that importer leaves it in place when it ends too.
		if let Ok(mut catalog) = self.catalog.edit() {
			if let Some(mpegts) = catalog.ext.mpegts_mut() {
				mpegts.passthrough = None;
			}
			catalog.mpeg2ts(None);
			let _ = catalog.commit();
		}
	}
}

#[derive(Default)]
struct Program {
	pcr_pid: Option<u16>,
	video: Vec<u16>,
}

/// The clock pacing the multiplex.
enum Clock {
	/// No PCR yet: nothing can be timed, so no object opens.
	Unseen,
	Seen {
		timebase: Timebase,
		/// The object being filled, from its first packet, its bytes in
		/// [`filling`](Passthrough::filling).
		open: Option<Open>,
		/// Closed objects waiting on the next PCR for their timestamps.
		queue: VecDeque<Object>,
	},
}

/// The groups written so far.
enum Groups {
	/// Before the first group: the PCR time the importer started waiting for a group start at,
	/// once the clock's program is mapped and a PCR seen.
	Waiting(Option<u64>),
	/// The group being written.
	Writing(Group),
}

/// The PCRs since the importer's first, or since the last break.
struct Timebase {
	/// The last PCR, raw.
	raw: u64,
	/// The last few PCRs, newest last: enough to time every object since the one before last.
	samples: VecDeque<Sample>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sample {
	/// Where the PCR's byte sits in the input.
	pub(super) at: u64,
	/// The unwrapped PCR, in 27 MHz ticks.
	pub(super) ticks: u64,
}

/// An object being filled.
struct Open {
	/// Where the object's first byte sits in the input.
	at: u64,
	/// Why this object starts a group, if it does.
	start: Option<Start>,
}

struct Object {
	/// Where the object's first byte sits in the input.
	at: u64,
	payload: Bytes,
	/// Why this object starts a group, if it does.
	start: Option<Start>,
}

impl Open {
	/// Close the object, copying its bytes out of `filling` and clearing it for the next.
	fn close(self, filling: &mut BytesMut) -> Object {
		let payload = Bytes::copy_from_slice(filling);
		filling.clear();
		Object {
			at: self.at,
			payload,
			start: self.start,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
	RandomAccess,
	Discontinuity,
	Fallback,
	/// The group before would have outgrown [`GROUP_BYTES_MAX`] or [`GROUP_OBJECTS_MAX`].
	Full,
}

struct Group {
	/// The PCR time of the group's first byte.
	ticks: u64,
	bytes: u64,
	objects: usize,
}

impl<E: super::Catalog> Passthrough<E> {
	/// A passthrough importer publishing one track on `broadcast`, listed in the catalog behind
	/// `reserved`.
	///
	/// Fails with [`NoMpegtsSection`](crate::container::ts::Error::NoMpegtsSection) when the catalog's extension
	/// carries no `mpegts` section to list the track in.
	pub fn new(broadcast: moq_net::broadcast::Producer, reserved: crate::catalog::Reserved<E>) -> crate::Result<Self> {
		let catalog = reserved.producer();
		let mut snapshot = catalog.snapshot();
		let Some(mpegts) = snapshot.ext.mpegts_mut() else {
			return Err(crate::Error::from(crate::container::ts::Error::NoMpegtsSection));
		};
		// A rate the catalog already records measured this multiplex; the meter confirms or
		// replaces it.
		let measured = mpegts.mux_rate;
		catalog.count_ext_tracks(|ext: &mut E| ext.mpegts_mut().is_some_and(|mpegts| mpegts.has_track()));
		let track = broadcast.unique_track(".m2ts", catalog.track_info(hang::catalog::PRIORITY.video));
		let media = catalog.media_raw(track, crate::catalog::hang::Wire::mpeg2ts())?;
		Ok(Self {
			shift: catalog.timebase(),
			catalog,
			reservation: Some(reserved),
			media,
			section: None,
			scratch: Vec::new(),
			framer: Framer::default(),
			sized: false,
			offset: 0,
			pat: PatReader::default(),
			programs: Vec::new(),
			pmt_sections: HashMap::new(),
			pmts: BTreeMap::new(),
			pcr_override: None,
			pcr_pid: None,
			access_pid: None,
			single: false,
			mapped: false,
			timing: Clock::Unseen,
			filling: BytesMut::new(),
			pending_break: false,
			written: 0,
			groups: Groups::Waiting(None),
			all_random_access: true,
			mux_rate: Meter::measured(measured),
			recorded_rate: measured,
		})
	}

	/// Shift the multiplex's timestamps through `timebase`, a timestamp base of the catalog
	/// `reserved` belongs to, instead of a fresh one: importers of one source share its offset.
	///
	/// Set it before the first [`decode`](Self::decode), which may anchor the timebase.
	pub fn with_timebase(mut self, timebase: crate::catalog::Timebase<E>) -> Self {
		self.shift = timebase;
		self
	}

	/// Pace the multiplex on `pid` rather than on the `PCR_PID` of the PAT's first program.
	///
	/// Groups then start at random access points of the video stream of the first program whose
	/// PMT names `pid` as its clock. When no program does, they start at `pid`'s own random access
	/// points, which mark no program's decoding boundary, so the track never claims random access.
	pub fn with_pcr_pid(mut self, pid: u16) -> Self {
		self.pcr_override = Some(pid);
		self.pcr_pid = Some(pid);
		self
	}

	#[cfg(test)]
	pub(super) fn pacing_pid(&self) -> Option<u16> {
		self.pcr_pid
	}

	/// The name of the track carrying the packets.
	pub fn track(&self) -> &str {
		self.media.name()
	}

	/// Append `data` and publish every whole packet it completes. A trailing partial packet is
	/// kept for the next call.
	pub fn decode(&mut self, data: &[u8]) -> crate::Result<()> {
		self.scratch.extend_from_slice(data);
		if !self.sized {
			self.probe_packet_size(false)?;
		}
		self.packets()
	}

	/// Publish what is left at the end of the input, close the track, and return the
	/// [`Finished`] passthrough.
	///
	/// No later PCR will arrive, so the objects since the last one are timed at the rate of the
	/// interval before it. The catalog keeps listing the track until the [`Finished`] passthrough
	/// drops.
	///
	/// A finish that fails drops the track instead, so it can't be retried.
	pub fn finish(mut self) -> crate::Result<Finished<E>> {
		self.end()?;
		Ok(Finished { passthrough: self })
	}

	/// Finish at the last complete 188-byte packet while cooperatively stopping an import.
	///
	/// Unlike [`finish`](Self::finish), this skips short-stream packet-size probing if the input
	/// stopped before framing settled.
	pub fn finish_partial(mut self) -> crate::Result<Finished<E>> {
		self.end_partial()?;
		Ok(Finished { passthrough: self })
	}

	/// Publish the rest of the input and finish the track, stopping at the first failure.
	fn end(&mut self) -> crate::Result<()> {
		if !self.sized {
			self.probe_packet_size(true)?;
			self.packets()?;
		}
		self.close_object();
		self.drain_queue()?;
		self.reservation = None;
		self.media.finish_in_place()?;
		Ok(())
	}

	/// Finish the track with whole packets already framed, skipping EOF packet-size probing.
	fn end_partial(&mut self) -> crate::Result<()> {
		if self.sized {
			self.close_object();
			self.drain_queue()?;
		}
		self.reservation = None;
		self.media.finish_in_place()?;
		Ok(())
	}

	/// Publish every whole packet in the scratch buffer, once the packet size is settled.
	fn packets(&mut self) -> crate::Result<()> {
		if !self.sized {
			return Ok(());
		}
		let mut off = 0;
		let mut result = Ok(());
		while let Some(at) = self.framer.next(&self.scratch, &mut off) {
			let pkt: [u8; TsPacket::SIZE] = self.scratch[at..at + TsPacket::SIZE].try_into().unwrap();
			result = self.packet(&pkt);
			if result.is_err() {
				break;
			}
		}
		// The packets read, the failing one included, are gone either way: a later call must not
		// read them again.
		self.scratch.drain(..off);
		result
	}

	/// Settle the packet size before the 188-byte framer can lock onto a false grid, refusing a
	/// 192- or 204-byte source, and drop the bytes before the first sync byte of the grid.
	///
	/// Each offset is tried, in order, once the bytes a run of every stride needs from it have
	/// arrived, so where the grid is found does not depend on how the input was chunked. At the
	/// end of the input a shorter run of at least two settles the offsets left, so a stream too
	/// short for a full run still publishes, while a lone `0x47` in trailing junk does not.
	fn probe_packet_size(&mut self, eof: bool) -> crate::Result<()> {
		let scratch = &self.scratch;
		let syncs = |k: usize, size: usize, run: usize| (0..run).all(|i| scratch.get(k + i * size) == Some(&0x47));
		let checkable = (scratch.len() + 1).saturating_sub(SYNC_WINDOW);

		let mut found = (0..checkable).find_map(|k| {
			PACKET_SIZES
				.iter()
				.find(|&&size| syncs(k, size, SYNC_RUN))
				.map(|&size| (k, size))
		});
		if found.is_none() && eof {
			// Every sync byte at the stride that still fits in what is left.
			let fits = |k: usize, size: usize| (scratch.len() - k).div_ceil(size);
			found = (checkable..scratch.len())
				.filter(|&k| scratch.len() - k >= TsPacket::SIZE)
				.find_map(|k| {
					PACKET_SIZES
						.iter()
						.find(|&&size| fits(k, size) >= 2 && syncs(k, size, fits(k, size)))
						.map(|&size| (k, size))
				});
		}

		match found {
			Some((k, TsPacket::SIZE)) => {
				self.scratch.drain(..k);
				self.sized = true;
			}
			Some((_, size)) => return Err(crate::Error::from(crate::container::ts::Error::PacketSize(size))),
			// No grid starts at any offset tried: leading junk.
			None => {
				self.scratch.drain(..checkable);
			}
		}
		Ok(())
	}

	fn packet(&mut self, pkt: &[u8; TsPacket::SIZE]) -> crate::Result<()> {
		let at = self.offset;
		self.offset += TsPacket::SIZE as u64;
		let pid = u16::from_be_bytes([pkt[1] & 0x1f, pkt[2]]);

		if pid == Pid::PAT {
			self.pat_packet(pkt)?;
		} else if let Ok(pmt_pid) = Pid::new(pid)
			&& self.pmt_sections.contains_key(&pmt_pid)
		{
			self.pmt_packet(pmt_pid, pkt)?;
		}

		// A packet the demodulator flagged corrupt, or whose adaptation field overruns it, is
		// carried like any other, but nothing is read from it.
		let readable = pkt[1] & 0x80 == 0 && adaptation_valid(pkt);
		let access = readable && self.access_pid == Some(pid) && random_access_indicator(pkt);
		let mut start = None;
		let mut clock = false;
		if readable && self.pcr_pid == Some(pid) {
			if discontinuity_indicator(pkt) {
				self.pending_break = true;
			}
			if let Some(raw) = pcr(pkt) {
				clock = true;
				start = self.clock(raw, at)?;
			}
		}
		if access && self.can_start() {
			if start != Some(Start::Discontinuity) {
				start = Some(Start::RandomAccess);
			}
		} else if !self.started() && start == Some(Start::Discontinuity) {
			// A break alone cannot open the first group.
			start = None;
		}

		let opens = start.is_some() || (clock && self.started());
		let Clock::Seen { open, queue, .. } = &mut self.timing else {
			return Ok(());
		};
		if opens {
			// A PCR packet already closed the object before it.
			if !clock && let Some(object) = open.take() {
				queue.push_back(object.close(&mut self.filling));
			}
			*open = Some(Open { at, start });
		}
		if open.is_some() {
			self.filling.extend_from_slice(pkt);
		}

		// Once the first object opens, every packet lands in one, so what waits on a PCR runs
		// from the oldest waiting object's first byte to here. Counting objects too bounds what
		// each costs beyond its bytes.
		let oldest = queue
			.front()
			.map(|object| object.at)
			.or(open.as_ref().map(|open| open.at));
		let waiting = oldest.map_or(0, |oldest| self.offset - oldest);
		if waiting > GROUP_BYTES_MAX || queue.len() >= GROUP_OBJECTS_MAX {
			return Err(crate::Error::from(crate::container::ts::Error::PcrGap {
				pid: self.pcr_pid.unwrap_or_default(),
				bytes: waiting,
			}));
		}
		Ok(())
	}

	/// A PCR at `at` on the clock PID: close the object it ends, time everything waiting on it,
	/// and say whether its packet starts a group.
	fn clock(&mut self, raw: u64, at: u64) -> crate::Result<Option<Start>> {
		let at = at + PCR_OFFSET;
		self.close_object();
		let flagged = std::mem::take(&mut self.pending_break);

		let Clock::Seen { timebase, .. } = &mut self.timing else {
			// The first PCR starts the count at its own value.
			self.timing = Clock::Seen {
				timebase: Timebase {
					raw,
					samples: VecDeque::from([Sample { at, ticks: raw }]),
				},
				open: None,
				queue: VecDeque::new(),
			};
			if let Groups::Waiting(since) = &mut self.groups {
				*since = self.mapped.then_some(raw);
			}
			if self.mux_rate.pcr(raw, self.offset / TsPacket::SIZE as u64) {
				self.record()?;
			}
			return Ok(None);
		};

		// A retransmitted break (the same flagged PCR again) declares nothing new.
		let flagged = flagged && !(timebase.samples.len() == 1 && timebase.raw == raw);
		let step = (raw + PCR_WRAP - timebase.raw) % PCR_WRAP;
		let last = timebase.samples.back().expect("a timebase has a sample").ticks;

		if splice(step, flagged) {
			// Another timeline: the count carries on from where the rate before it puts this
			// PCR, ignoring the step. No PCR on the old side is coming, so what waits on one is
			// timed by that rate too.
			let ticks = locate(at, &timebase.samples);
			self.drain_queue()?;
			let ticks = ticks.max(self.written);
			// The object before was closed and the queue drained, so both start empty.
			self.timing = Clock::Seen {
				timebase: Timebase {
					raw,
					samples: VecDeque::from([Sample { at, ticks }]),
				},
				open: None,
				queue: VecDeque::new(),
			};
			self.mux_rate.discontinuity();
			if self.mux_rate.pcr(raw, self.offset / TsPacket::SIZE as u64) {
				self.record()?;
			}
			// The jump is not elapsed time, so the wait for the first group starts over.
			if let Groups::Waiting(Some(since)) = &mut self.groups {
				*since = ticks;
			}
			return Ok(Some(Start::Discontinuity));
		}

		let ticks = last + step;
		timebase.raw = raw;
		timebase.samples.push_back(Sample { at, ticks });
		if timebase.samples.len() > 3 {
			timebase.samples.pop_front();
		}
		self.drain_queue()?;
		if self.mux_rate.pcr(raw, self.offset / TsPacket::SIZE as u64) {
			self.record()?;
		}

		let since = match &mut self.groups {
			Groups::Writing(group) => Some(group.ticks),
			Groups::Waiting(since) if self.mapped => Some(*since.get_or_insert(ticks)),
			Groups::Waiting(_) => None,
		};
		Ok(since
			.filter(|since| ticks.saturating_sub(*since) >= FALLBACK_TICKS && self.can_start())
			.map(|_| Start::Fallback))
	}

	/// Whether a group may start here: once the first one has, always; before it, only once the
	/// clock's program is mapped and a PCR has been seen.
	fn can_start(&self) -> bool {
		self.started() || (self.mapped && matches!(self.timing, Clock::Seen { .. }))
	}

	/// Whether the first group has started, written or still waiting on its timestamp.
	fn started(&self) -> bool {
		matches!(self.groups, Groups::Writing(_))
			|| matches!(&self.timing, Clock::Seen { open, queue, .. } if open.is_some() || !queue.is_empty())
	}

	fn close_object(&mut self) {
		if let Clock::Seen { open, queue, .. } = &mut self.timing
			&& let Some(object) = open.take()
		{
			queue.push_back(object.close(&mut self.filling));
		}
	}

	/// Time and write every waiting object against the current timebase.
	fn drain_queue(&mut self) -> crate::Result<()> {
		loop {
			let Clock::Seen { timebase, queue, .. } = &mut self.timing else {
				return Ok(());
			};
			let Some(object) = queue.pop_front() else {
				return Ok(());
			};
			let ticks = locate(object.at, &timebase.samples);
			self.write(object, ticks)?;
		}
	}

	fn write(&mut self, object: Object, ticks: u64) -> crate::Result<()> {
		// A group start must have a distinct timestamp even when two PCRs repeat or round
		// down to the same microsecond. Keep following objects on that group's timeline.
		let mut ticks = ticks.max(self.written);
		let size = object.payload.len() as u64;
		let start = match (object.start, &mut self.groups) {
			(Some(start), _) => Some(start),
			(None, Groups::Writing(group)) => {
				if group.bytes + size > GROUP_BYTES_MAX || group.objects >= GROUP_OBJECTS_MAX {
					Some(Start::Full)
				} else {
					group.bytes += size;
					group.objects += 1;
					None
				}
			}
			(None, Groups::Waiting(_)) => Some(Start::Fallback),
		};
		if start.is_some() && matches!(self.groups, Groups::Writing(_)) {
			ticks = ticks.max((self.written / TICKS_PER_MICRO + 1) * TICKS_PER_MICRO);
		}
		self.written = ticks;
		let timestamp = moq_net::Timestamp::from_micros(ticks / TICKS_PER_MICRO)?;
		// The first object, which starts a group, anchors the shift and is live on arrival.
		let timestamp = self.shift.shift(timestamp)?;
		if let Some(start) = start {
			if start != Start::RandomAccess || !self.single {
				self.all_random_access = false;
			}
			self.groups = Groups::Writing(Group {
				ticks,
				bytes: size,
				objects: 1,
			});
		}
		self.media.write(crate::container::Frame {
			timestamp,
			decode: None,
			duration: None,
			payload: object.payload,
			keyframe: start.is_some(),
		})?;
		if start.is_some() {
			self.record()?;
			self.reservation = None;
		}
		Ok(())
	}

	/// Write the track and rate to the catalog if they changed. Nothing is written before the first
	/// group.
	fn record(&mut self) -> crate::Result<()> {
		if matches!(self.groups, Groups::Waiting(_)) && self.section.is_none() {
			return Ok(());
		}
		let mut track = super::PassthroughTrack::new(self.media.name());
		track.random_access = self.single && self.all_random_access;
		// The tables in a cached group describe its clock even after a later PMT changes it.
		track.pcr_pid = self.pcr_override;
		let written = Written {
			track,
			program_number: self.programs.iter().find_map(|program| {
				self.pmts
					.get(&program.program_number)
					.filter(|pmt| self.pcr_override.is_some() && pmt.pcr_pid == self.pcr_override)
					.map(|_| program.program_number)
			}),
			multiplex: self.programs.len() > 1,
		};
		// The demultiplexing lane of the same source may record the rate too, so write it only
		// when this meter's own value changes: one that has measured nothing leaves it alone.
		let rate = self.mux_rate.published();
		let rate_changed = rate != self.recorded_rate;
		if !rate_changed && self.section.as_ref().is_some_and(|section| section.written == written) {
			return Ok(());
		}
		{
			let mut catalog = self.catalog.edit()?;
			// `new` checked the section exists, and an extension keeps it for its life.
			if let Some(mpegts) = catalog.ext.mpegts_mut() {
				mpegts.passthrough = Some(written.track.clone());
				if rate_changed {
					mpegts.mux_rate = rate;
				}
			}
			let mut track = moq_msf::Track::new(&written.track.track, moq_msf::Packaging::Mpeg2ts);
			track.is_live = true;
			track.mpeg2ts_mode = Some(
				if written.multiplex {
					"unmodified-multiplex"
				} else {
					"unmodified-program"
				}
				.into(),
			);
			track.mpeg2ts_packet_size = Some(TsPacket::SIZE as u16);
			track.mpeg2ts_program_number = written.program_number;
			track.mpeg2ts_pcr_pid = written.track.pcr_pid;
			track.mpeg2ts_random_access = written.track.random_access.then_some(true);
			catalog.mpeg2ts(Some(track));
			catalog.commit()?;
		}
		self.recorded_rate = rate;
		match &mut self.section {
			Some(section) => section.written = written,
			None => {
				self.section = Some(Section {
					catalog: self.catalog.clone(),
					written,
				})
			}
		}
		Ok(())
	}

	fn pat_packet(&mut self, pkt: &[u8; TsPacket::SIZE]) -> crate::Result<()> {
		// A section with a bad CRC is dropped: the passthrough reports no table health.
		// The programs already follow a repeated table.
		let Some(psi::PatUpdate::Changed(pat)) = self.pat.push(pkt, kio::clock::Instant::now()) else {
			return Ok(());
		};
		let programs: Vec<_> = pat
			.programs
			.into_iter()
			.filter(|program| program.program_number != 0)
			.collect();
		if programs == self.programs {
			return Ok(());
		}
		self.pmt_sections
			.retain(|pid, _| programs.iter().any(|program| program.pmt_pid == *pid));
		for program in &programs {
			self.pmt_sections.entry(program.pmt_pid).or_default();
		}
		self.pmts
			.retain(|number, _| programs.iter().any(|program| program.program_number == *number));
		self.programs = programs;
		self.remap()
	}

	fn pmt_packet(&mut self, pid: Pid, pkt: &[u8; TsPacket::SIZE]) -> crate::Result<()> {
		let mut sections = Vec::new();
		self.pmt_sections.entry(pid).or_default().push(pkt, &mut sections);
		let mut changed = false;
		for section in sections {
			if section.first() != Some(&psi::PMT_TABLE_ID) || !psi::crc_ok(&section) {
				continue;
			}
			let Some(pmt) = Pmt::parse(&section) else {
				continue;
			};
			let listed = self
				.programs
				.iter()
				.any(|program| program.program_number == pmt.program_number && program.pmt_pid == pid);
			if !listed {
				continue;
			}
			let program = Program {
				pcr_pid: pmt.pcr_pid.map(|pid| pid.as_u16()),
				video: pmt
					.streams
					.iter()
					// A temporal subset (HEVC's 0x25, VVC's 0x34) carries only pictures above the
					// base layer's lowest sub-layer, so it has no random access point of its own:
					// the base layer's cover it.
					.filter(|es| psi::is_video_stream_type(es.stream_type) && !matches!(es.stream_type, 0x25 | 0x34))
					.map(|es| es.pid.as_u16())
					.collect(),
			};
			let known = self.pmts.get(&pmt.program_number);
			if known.is_none_or(|known| known.pcr_pid != program.pcr_pid || known.video != program.video) {
				self.pmts.insert(pmt.program_number, program);
				changed = true;
			}
		}
		if changed {
			self.remap()?;
		}
		Ok(())
	}

	/// The PAT or a PMT changed: find the clock, the PID that marks random access, and whether
	/// the layout allows random access at all.
	fn remap(&mut self) -> crate::Result<()> {
		let clock = match self.pcr_override {
			Some(pid) => self
				.programs
				.iter()
				.find(|program| {
					self.pmts
						.get(&program.program_number)
						.is_some_and(|pmt| pmt.pcr_pid == Some(pid))
				})
				.or(self.programs.first()),
			None => self.programs.first(),
		};
		let pmt = clock.and_then(|program| self.pmts.get(&program.program_number));

		let pcr_pid = self.pcr_override.or(pmt.and_then(|pmt| pmt.pcr_pid));
		// Whether the clock is the mapped program's own. An overriding clock no program names
		// marks its own random access points, which are no program's decoding boundary.
		let owned = pmt.is_some_and(|pmt| pmt.pcr_pid == pcr_pid);
		let access_pid = match pmt {
			Some(pmt) if owned => pmt.video.first().copied().or(pcr_pid),
			_ => pcr_pid,
		};
		let mapped = pmt.is_some();
		let single = self.programs.len() == 1 && owned && pmt.is_some_and(|pmt| pmt.video.len() <= 1);

		if pcr_pid != self.pcr_pid {
			// A new clock PID is a new clock: its next PCR is taken as flagged, and no interval
			// the meter pools spans the two.
			if self.pcr_pid.is_some() {
				self.pending_break = true;
				self.mux_rate.discontinuity();
			}
			self.pcr_pid = pcr_pid;
		}
		self.access_pid = access_pid;
		self.mapped = mapped;
		self.single = single;
		// The group in progress now carries what no random access point covers, and it stays cached.
		if !single && self.started() {
			self.all_random_access = false;
		}
		self.record()
	}
}

/// Whether a packet's adaptation field sets `random_access_indicator`.
fn random_access_indicator(pkt: &[u8; TsPacket::SIZE]) -> bool {
	pkt[3] & 0x20 != 0 && pkt[4] > 0 && pkt[5] & 0x40 != 0
}

/// The PCR time of the byte at `at`, from the PCRs of its timebase.
///
/// Interpolated between the two PCRs either side of it; extrapolated at the rate of the nearest
/// interval when it lies before the timebase's first PCR or after its last. With a single PCR
/// there is no rate, and the byte takes that PCR's time.
pub(super) fn locate(at: u64, samples: &VecDeque<Sample>) -> u64 {
	let (first, last) = (samples[0], samples[samples.len() - 1]);
	let (a, b) = match samples.iter().zip(samples.iter().skip(1)).find(|(_, b)| at < b.at) {
		Some((a, b)) => (*a, *b),
		None if samples.len() >= 2 => (samples[samples.len() - 2], last),
		None => return last.ticks,
	};
	let span = u128::from(b.at - a.at);
	let ticks = u128::from(b.ticks - a.ticks);
	if at >= a.at {
		a.ticks + (u128::from(at - a.at) * ticks / span) as u64
	} else {
		debug_assert_eq!(a.at, first.at);
		a.ticks
			.saturating_sub((u128::from(a.at - at) * ticks).div_ceil(span) as u64)
	}
}

/// A PCR step that belongs to another clock instead of extending this one: any a
/// `discontinuity_indicator` declares, and any back or too far forward to be elapsed time. A
/// step back wraps to more than half the period, far past [`LEAP_TICKS`].
pub(super) fn splice(step: u64, flagged: bool) -> bool {
	flagged || step > LEAP_TICKS
}

#[cfg(test)]
mod test {
	use super::super::fixture::{ACCESS, Flags, MS, Mux, paced, program};
	use super::*;

	fn open() -> (Passthrough, crate::catalog::Producer<super::super::Ext>) {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config =
			crate::catalog::Config::default().with_catalog(hang::catalog::Catalog::<super::super::Ext>::default());
		let catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
		(Passthrough::new(broadcast, catalog.reserve()).unwrap(), catalog)
	}

	/// A one-packet object allocates its packet and no more, so the cache governor, which counts
	/// payload bytes, sees all it pins; the buffer it was filled in is kept for the next.
	#[test]
	fn an_object_pins_only_its_own_bytes() {
		let mut filling = BytesMut::with_capacity(TsPacket::SIZE * 8);
		filling.extend_from_slice(&[0x47; TsPacket::SIZE]);
		let object = Open { at: 0, start: None }.close(&mut filling);
		let payload = object.payload.try_into_mut().expect("the only reference");
		assert_eq!(payload.capacity(), TsPacket::SIZE);
		assert!(filling.is_empty());
		assert_eq!(filling.capacity(), TsPacket::SIZE * 8);
	}

	/// A random access point in every packet with no PCR between them queues an object per
	/// packet, each a few hundred bytes: the count is refused long before the bytes would be, and
	/// the packets read up to the refusal are not read again.
	#[test]
	fn a_flood_of_objects_waiting_on_a_pcr_is_refused() {
		let mut mux = Mux::default();
		program(&mut mux, 0x100);
		mux.packet(0x100, Flags::pcr(0).random_access());
		for _ in 0..GROUP_OBJECTS_MAX {
			mux.packet(0x100, ACCESS);
		}
		let (mut passthrough, _catalog) = open();
		let err = passthrough
			.decode(&mux.bytes())
			.expect_err("an untimed flood was accepted");
		assert!(
			matches!(
				err,
				crate::Error::Ts(crate::container::ts::Error::PcrGap { pid: 0x100, bytes }) if bytes < GROUP_BYTES_MAX
			),
			"{err:?}"
		);
		assert!(passthrough.scratch.is_empty());
		passthrough.decode(&[]).expect("nothing is left to read again");
	}

	/// At the end of the input, one sync byte a packet before the end is junk, not a stream.
	#[test]
	fn a_lone_sync_byte_at_the_end_is_not_a_grid() {
		let (mut passthrough, _catalog) = open();
		let mut junk = vec![0; 300];
		junk[300 - TsPacket::SIZE] = 0x47;
		passthrough.decode(&junk).unwrap();
		passthrough.probe_packet_size(true).unwrap();
		assert!(!passthrough.sized);

		// Two in a row settle it.
		let (mut passthrough, _catalog) = open();
		let mut short = vec![0; 2 * TsPacket::SIZE + 5];
		short[5] = 0x47;
		short[5 + TsPacket::SIZE] = 0x47;
		passthrough.decode(&short).unwrap();
		passthrough.probe_packet_size(true).unwrap();
		assert!(passthrough.sized);
	}

	/// A flagged clock break keeps the multiplex's rate in the catalog: the packets keep their
	/// pace across it, and a window on the new clock confirms it.
	#[test]
	fn a_clock_break_keeps_the_recorded_rate() {
		let (mut passthrough, catalog) = open();
		let mut mux = Mux::default();
		program(&mut mux, 0x100);
		paced(&mut mux, 0x100, 0, 100, 1, 4);
		passthrough.decode(&mux.bytes()).unwrap();
		let rate = catalog.snapshot().ext.mpegts.mux_rate;
		assert!(rate.is_some(), "a constant-rate multiplex records its rate");

		let mut mux = Mux::default();
		mux.packet(0x100, Flags::pcr(3_600_000 * MS).discontinuity());
		mux.packet(0x100, ACCESS);
		mux.fill(0x101, 4);
		paced(&mut mux, 0x100, 3_600_040 * MS, 10, 1, 4);
		passthrough.decode(&mux.bytes()).unwrap();
		assert_eq!(catalog.snapshot().ext.mpegts.mux_rate, rate, "the break keeps it");
	}

	/// A rate another lane records after the passthrough started is not overwritten by the one
	/// that was there before, which this passthrough never measured.
	#[test]
	fn a_rate_recorded_by_another_lane_is_kept() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config =
			crate::catalog::Config::default().with_catalog(hang::catalog::Catalog::<super::super::Ext>::default());
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
		catalog
			.mutate(|catalog| catalog.ext.mpegts.mux_rate = Some(400_000), None)
			.unwrap();
		let mut passthrough = Passthrough::new(broadcast, catalog.reserve()).unwrap();
		catalog
			.mutate(|catalog| catalog.ext.mpegts.mux_rate = Some(500_000), None)
			.unwrap();

		let mut mux = Mux::default();
		program(&mut mux, 0x100);
		paced(&mut mux, 0x100, 0, 10, 5, 4);
		passthrough.decode(&mux.bytes()).unwrap();
		let snapshot = catalog.snapshot();
		assert!(snapshot.ext.mpegts.passthrough.is_some(), "the first group is listed");
		assert_eq!(snapshot.ext.mpegts.mux_rate, Some(500_000));
	}

	/// A PMT moving the clock to another PID restarts the meter's window at once, before any PCR
	/// on the new PID.
	#[test]
	fn a_new_clock_pid_restarts_the_meter() {
		let (mut passthrough, _catalog) = open();
		let mut mux = Mux::default();
		program(&mut mux, 0x100);
		paced(&mut mux, 0x100, 0, 10, 5, 4);
		passthrough.decode(&mux.bytes()).unwrap();
		assert!(passthrough.mux_rate.started());

		let mut mux = Mux::default();
		mux.pmt_at(1, 0x20, 1, 0x101, &[(0x1b, 0x100, &[][..]), (0x0f, 0x101, &[][..])], 0);
		passthrough.decode(&mux.bytes()).unwrap();
		assert_eq!(passthrough.pcr_pid, Some(0x101));
		assert!(!passthrough.mux_rate.started());
	}
}
