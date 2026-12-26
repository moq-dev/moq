//! Standalone SI carriage over snapshot tracks.
//!
//! Import captures each `(PID, table_id)` pair onto its own MoQ track, mapped from
//! the catalog's `mpegts.si` section ([`catalog::SiEntry`]). The track format is
//! snapshot-shaped: every group is a complete picture of the table's current
//! sections, one frame per sub-table, each frame the sub-table's sections
//! concatenated verbatim in `section_number` order. Frames apply in order and a
//! later frame replaces an earlier one with the same sub-table identity, so a
//! writer may append incremental updates within a group; this writer never does
//! (every group is a full set), but readers honor the rule so that stays a writer
//! choice rather than a format change. A joiner reads only the newest group.
//!
//! [`Capture`] is the import half: it buffers each sub-table's sections until a
//! complete generation is assembled, commits the generation atomically, and cuts a
//! new snapshot group, so a torn multi-section transition (half old version, half
//! new) is unrepresentable on the track. [`Snapshot`] is the export half: it
//! reduces a track's frames back into the current section set.
//!
//! An import that selects a program ([`Capture::select`]) carries SI for that
//! service alone. Other services' EIT actual sub-tables are dropped on arrival, and
//! each SDT actual snapshot is rebuilt as one section holding only the selected
//! service's entry, with a fresh CRC. A revision commits only once every section has
//! arrived, so the last good snapshot stays in force until then or until the source
//! stops repeating it for its table's maximum interval on the program clock ([`Clock`]).
//! A retraction that leaves other sub-tables in place can also wait out the [`DEBOUNCE`].
//! An SDT that does not list the service carries no SDT actual, so a revision that drops
//! it retires the earlier one. Network-wide tables (NIT, BAT, SDT other, EIT other,
//! TDT/TOT) pass through verbatim, as does everything when no program is selected.
//!
//! The input is untrusted. Every section that carries a CRC-32 (every long-form section,
//! and the TOT) is dropped when it fails, so a fresh CRC never certifies corruption and a
//! corrupt section never displaces a good one. DVB Stuffing Tables are dropped as the
//! filler they are. What the capture holds is bounded twice over: each sub-table assembles
//! one generation at a time, and every table together stays within [`BUDGET`], past which
//! the largest table is refused for the rest of the import.

use moq_net::frame::Frame;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kio::clock::Instant;

use bytes::Bytes;
use moq_net::Timestamp;

use super::catalog;
use super::error::{Result, bail};
use super::mux_rate::{MAX_INTERVAL, PCR_WRAP};
use super::passthrough::{GROUP_BYTES_MAX, PCR_HZ};
use super::psi::{self, CRC};

/// Track properties for an SI table track, given `max_age`: the max age its catalog mints
/// media with ([`Config::with_max_age`](crate::catalog::Config::with_max_age)), `None` for
/// no publisher limit.
///
/// Declares that media max age rather than moq-net's zero default: the TS export reads a
/// clock table (TDT/TOT) in order under its delay, and holds each revision until media
/// reaches its stamped slot, leaving the next revisions on the subscription meanwhile. At
/// zero, a revision superseded before the export reads it would be stale at once and
/// skipped. SI describes the media it travels with, so it stays fresh as long as that
/// media does.
pub(crate) fn track_info(max_age: Option<Duration>) -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(max_age)
}

const SDT_PID: u16 = 0x0011;
const SDT_ACTUAL: u8 = 0x42;
const EIT_PID: u16 = 0x0012;
/// DVB's Stuffing Table (EN 300 468 5.2.7): filler that may replace any section on an SI PID
/// and that receivers discard.
const STUFFING: u8 = 0x72;
/// The Time Offset Table: short-form, yet it ends in a CRC-32 (EN 300 468 5.2.6).
const TOT: u8 = 0x73;

/// What the capture holds across every table, in [`weight`]: one group's bytes, the bound the
/// raw lane gives a group so a joiner takes it whole and the importer gives its staged input. A
/// table's snapshot is one group, so no table may outgrow it, and the tables of one multiplex
/// share it, so a source cannot multiply it by spreading across `table_id`s. The program clock
/// that retires SI is the source's own (a PCR that claims a vast rate barely moves it), so
/// expiry alone bounds nothing against a hostile source. Past it, the largest table alone is
/// refused for the rest of the import, so the other tables and the media carry on.
const BUDGET: usize = GROUP_BYTES_MAX as usize;

/// What one generation costs beyond its sections: its map entry and its expiry key.
const GENERATION_COST: usize = {
	let active = size_of::<(Identity, Generation)>();
	let pending = size_of::<(Identity, Pending)>();
	(if active > pending { active } else { pending }) + size_of::<(Duration, Identity, Slot)>()
};

/// What one section costs beyond its bytes: its map entry.
const SECTION_COST: usize = size_of::<(u8, Bytes)>();

// [`Capture::enforce`] refuses one table per fold: the largest of every `(PID, table_id)` holds
// more than a fold can add, a generation and its longest section (a 12-bit `section_length`).
const _: () = assert!(BUDGET / (catalog::SI_PIDS.len() * 256) > GENERATION_COST + SECTION_COST + 3 + 0xfff);

/// The memory a generation holding `sections` costs, as [`BUDGET`] counts it.
fn weight(sections: &BTreeMap<u8, Bytes>) -> usize {
	GENERATION_COST
		+ sections
			.values()
			.map(|section| SECTION_COST + section.len())
			.sum::<usize>()
}

/// Coalesce snapshot cuts: a junction revises many sub-tables inside a second
/// (every service's now/next rolls on the hour), and one group carrying all of them
/// beats a burst of near-identical groups. Measured on the host clock, not the
/// media clock: bursts arrive in real time, and an audio-only stream never
/// advances the media clock at all (which would wedge every revision behind the
/// debounce forever). The first snapshot is never delayed.
///
/// Updates and retractions each keep their own ([`Debounce`]), so tables expiring one
/// after another share a snapshot, and the first to expire never waits on an update
/// just cut. A retraction that empties the snapshot is never delayed.
const DEBOUNCE: Duration = Duration::from_secs(1);

/// One kind of change awaiting a snapshot, held to one cut per [`DEBOUNCE`].
#[derive(Default)]
struct Debounce {
	/// A change of this kind happened since the last cut.
	pending: bool,
	/// Host-clock instant of the last cut that holds this kind back; `None` until the first.
	last: Option<Instant>,
}

impl Debounce {
	/// Whether a pending change may be cut at `now`.
	fn due(&self, now: Instant) -> bool {
		self.pending
			&& self
				.last
				.is_none_or(|last| now.saturating_duration_since(last) >= DEBOUNCE)
	}
}

/// A sub-table's identity within its `(PID, table_id)` entry: what a revised
/// generation replaces.
///
/// Generic section syntax carries `table_id_extension`; for two documented table
/// families that alone is ambiguous, so the spec-fixed scope bytes join the key
/// (see [`scope`]). A section with no long-form header has no extension, version,
/// or numbering, so its table is a single latest-value slot: each arrival replaces
/// the last. That is exactly right for the short-form tables DVB defines (TDT/TOT
/// are clocks; ST is stuffing receivers discard), and it is what lets a time table
/// be proxied at all (#2914): content-keyed identity would mint a fresh key per
/// tick. A hypothetical multi-section *static* short-form table would collapse to
/// its most recent section and alternate; the debounce bounds that at one small
/// group per second, which is the acceptable cost of not parsing tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Identity {
	/// A long-form sub-table: `table_id_extension` plus any table-specific scope.
	Sub { ext: u16, scope: u32 },
	/// A short-form or runt section: one slot for the whole table, latest wins.
	Table,
}

/// Compute a section's sub-table identity.
pub(super) fn identity(section: &[u8]) -> Identity {
	if !long_form(section) {
		return Identity::Table;
	}
	let ext = u16::from_be_bytes([section[3], section[4]]);
	Identity::Sub {
		ext,
		scope: scope(section),
	}
}

/// The table-specific bytes that extend the generic identity, for the two table
/// families whose `table_id_extension` alone is ambiguous (#2842).
///
/// These are fixed offsets of published ETSI EN 300 468 layouts, gated on
/// `table_id`; reading them narrows *identity*, not what export claims to
/// understand (the sections stay opaque bytes).
fn scope(section: &[u8]) -> u32 {
	match section[0] {
		// SDT other: the extension is a transport_stream_id, unique only within a
		// network; original_network_id at bytes 8..10 disambiguates.
		0x46 if section.len() >= 10 => u32::from(u16::from_be_bytes([section[8], section[9]])),
		// EIT: the extension is a service_id, unique only within a transport stream;
		// transport_stream_id at 8..10 and original_network_id at 10..12 disambiguate.
		0x4E..=0x6F if section.len() >= 12 => u32::from_be_bytes([section[8], section[9], section[10], section[11]]),
		_ => 0,
	}
}

/// Whether the section has a complete long-form header (syntax indicator set and
/// the 8 header bytes present).
fn long_form(section: &[u8]) -> bool {
	section.len() >= 8 && section[1] & 0x80 != 0
}

/// Split a frame payload back into its individual sections (they are
/// self-delimiting via `section_length`). Stops at the first malformed or
/// truncated header.
pub(super) fn split_sections(payload: &Bytes) -> Vec<Bytes> {
	let mut out = Vec::new();
	let mut off = 0;
	while payload.len() >= off + 3 {
		let len = 3 + ((((payload[off + 1] & 0x0f) as usize) << 8) | payload[off + 2] as usize);
		if payload.len() < off + len {
			break;
		}
		out.push(payload.slice(off..off + len));
		off += len;
	}
	out
}

/// Rebuild an SDT sub-table as one section listing only `service`, wherever its
/// entry sat among `sections`. The header (transport_stream_id, version_number,
/// original_network_id) is kept, the numbering reset to section 0 of 0, and the
/// length and CRC recomputed. `None` when no section lists the service.
fn sdt_service<'a>(sections: impl IntoIterator<Item = &'a Bytes>, service: u16) -> Option<Vec<u8>> {
	for section in sections {
		// The service loop runs from the 11-byte header to the CRC.
		let end = section.len().saturating_sub(4);
		let mut off = 11;
		while off + 5 <= end {
			let len = 5 + ((usize::from(section[off + 3] & 0x0f) << 8) | usize::from(section[off + 4]));
			if off + len > end {
				break;
			}
			if u16::from_be_bytes([section[off], section[off + 1]]) == service {
				let mut out = section[..11].to_vec();
				out.extend_from_slice(&section[off..off + len]);
				let section_length = out.len() - 3 + 4;
				out[1] = (out[1] & 0xf0) | (section_length >> 8) as u8;
				out[2] = section_length as u8;
				out[6] = 0;
				out[7] = 0;
				out.extend_from_slice(&CRC.checksum(&out).to_be_bytes());
				return Some(out);
			}
			off += len;
		}
	}
	None
}

/// One committed generation of a sub-table: the sections currently in force.
///
/// Keyed by `section_number`, sparse on purpose: DVB EIT schedule segments skip
/// unused section numbers, so 0..=last is not a contiguous range there.
#[derive(Default, PartialEq)]
struct Generation {
	/// The program-clock deadline for this generation's next repetition.
	expires: Duration,
	version: Option<u8>,
	sections: BTreeMap<u8, Bytes>,
	/// A snapshot has a frame for it: false only for an SDT actual that does not list the
	/// selected service.
	carried: bool,
}

/// A generation still being assembled, section by section.
struct Pending {
	expires: Duration,
	version: u8,
	/// Highest section number this generation can hold, from `last_section_number`
	/// (also raised by any observed `section_number`, so a malformed header cannot
	/// hide a section).
	last: u8,
	sections: BTreeMap<u8, Bytes>,
}

/// How a generation was judged complete, deciding whether the commit replaces or
/// merges (see [`Entry::commit`]).
enum Complete {
	/// Every section of the declaration is present.
	Contiguous,
	/// The transmission cycle wrapped: complete as observed, bounded by the
	/// highest `last_section_number` seen.
	Wrapped,
}

/// Which of a sub-table's generations an expiry deadline retires.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
	Active,
	Pending,
}

impl Pending {
	/// All of 0..=last present: the fast path for densely-numbered tables (SDT, NIT,
	/// EIT now/next), committing the moment the last section lands. EIT schedule
	/// never satisfies this: its numbering is deliberately sparse (a real 8-day
	/// guide declares `last_section_number` 248 and transmits 32 sections), so the
	/// cycle-wrap path in [`Entry::section`] is its *only* commit path, not a
	/// fallback.
	fn contiguous(&self) -> bool {
		self.sections.len() == self.last as usize + 1
	}
}

/// One `(PID, table_id)` entry: its snapshot track and the state of every
/// sub-table riding it.
struct Entry {
	/// Created with the first snapshot that carries anything, so a table filtered
	/// to nothing never gets a track.
	track: Option<moq_net::track::Producer>,
	interval: Option<Duration>,
	/// The selected service an SDT actual snapshot is reduced to.
	service: Option<u16>,
	active: BTreeMap<Identity, Generation>,
	/// How many of `active` are [`carried`](Generation::carried).
	carried: usize,
	/// The generation each sub-table is assembling: one at a time, since only the newest
	/// version can become current. Tree nodes follow live generations instead of retaining a
	/// hash table's peak bucket allocation.
	pending: BTreeMap<Identity, Pending>,
	/// One deadline per retained generation. Renewal replaces its old key rather than leaving
	/// stale timer entries behind.
	expiry: BTreeSet<(Duration, Identity, Slot)>,
	/// The [`weight`] of every generation in `active` and `pending`.
	retained: usize,
	/// Refused for outgrowing [`BUDGET`]: it holds nothing and takes no more sections. Its
	/// last snapshot is the empty one that retracts it.
	refused: bool,
	/// Commits that changed `active`, held back by every cut.
	updates: Debounce,
	/// Generations retired from `active`, held back only by the cuts that retracted some.
	retractions: Debounce,
	/// The newest snapshot group carries at least one sub-table.
	populated: bool,
	/// The entry appears in the catalog's `mpegts.si` map: exactly while it is
	/// `populated`, so a subscriber never finds an empty track.
	advertised: bool,
}

impl Entry {
	fn new(interval: Option<Duration>, service: Option<u16>) -> Self {
		Self {
			track: None,
			interval,
			service,
			active: BTreeMap::new(),
			carried: 0,
			pending: BTreeMap::new(),
			expiry: BTreeSet::new(),
			retained: 0,
			refused: false,
			updates: Debounce::default(),
			retractions: Debounce::default(),
			populated: false,
			advertised: false,
		}
	}

	/// Fold one completed, current section into the store, committing its
	/// generation when it completes. Returns nothing; a commit leaves an update
	/// pending and [`Capture::flush`] cuts the group.
	fn section(&mut self, section: Bytes, now: Duration) {
		self.expire(now);
		let id = identity(&section);
		let expires = now + self.interval.unwrap_or(Duration::from_secs(30));

		let Identity::Sub { .. } = id else {
			// Latest-value slot: a short-form table has no version to buffer under, so
			// each arrival replaces the last (a TDT ticks ~every 30s and every section
			// is new bytes). A byte-identical repetition is not a change.
			if let Some(current) = self.active.get_mut(&id) {
				self.expiry.remove(&(current.expires, id, Slot::Active));
				self.expiry.insert((expires, id, Slot::Active));
				current.expires = expires;
				if current.sections.get(&0) == Some(&section) {
					return;
				}
			} else {
				self.expiry.insert((expires, id, Slot::Active));
			}
			let sections = BTreeMap::from([(0u8, section)]);
			self.retained += weight(&sections);
			let generation = Generation {
				expires,
				version: None,
				sections,
				carried: true,
			};
			match self.active.insert(id, generation) {
				Some(old) => self.retained -= weight(&old.sections),
				None => self.carried += 1,
			}
			self.updates.pending = true;
			return;
		};

		let version = (section[5] >> 1) & 0x1f;
		let number = section[6];
		let last = section[7];

		// A byte-identical repetition of the current state is the overwhelmingly
		// common case (SI repeats every couple of seconds); recognize it before
		// touching any pending state.
		if let Some(current) = self.active.get_mut(&id)
			&& current.version == Some(version)
			&& current.sections.get(&number) == Some(&section)
		{
			self.expiry.remove(&(current.expires, id, Slot::Active));
			current.expires = expires;
			self.expiry.insert((expires, id, Slot::Active));
			return;
		}

		// Another version than the one assembling supersedes it: the source moved on, and what
		// was gathered can no longer complete into the current state.
		if self.pending.get(&id).is_some_and(|pending| pending.version != version) {
			self.abandon(id);
		}
		let pending = self.pending.entry(id).or_insert_with(|| {
			self.retained += GENERATION_COST;
			Pending {
				expires,
				version,
				last,
				sections: BTreeMap::new(),
			}
		});
		self.expiry.remove(&(pending.expires, id, Slot::Pending));
		pending.expires = expires;
		self.expiry.insert((expires, id, Slot::Pending));
		pending.last = pending.last.max(last).max(number);

		if let Some(prior) = pending.sections.get(&number) {
			if *prior == section {
				// A reduced SDT reads a missing service as removal, so a dense SDT
				// missing a section (dropped for a bad CRC, or lost) must not commit as
				// complete-as-observed; it waits for the cycle that completes it.
				if self.service.is_some() {
					return;
				}
				// The same section came round again before the set completed: the
				// transmission cycle wrapped, so what we hold is the whole sub-table as
				// this mux transmits it. For EIT schedule this is the *only* commit
				// path (see [`Pending::contiguous`]). The limit: a section lost before
				// the wrap is indistinguishable from a legitimately skipped number, so
				// the committed set is complete-as-observed; the same-version merge in
				// [`Self::commit`] fills it in on the next cycle. No section-counting
				// receiver can do better; version mixing is still unrepresentable.
				self.commit(id, Complete::Wrapped);
				return;
			}
			// Same version, new bytes: non-conformant (a revision must bump the
			// version), but taking the newer bytes degrades more gracefully than
			// pinning the older ones.
			self.retained = self.retained - prior.len() + section.len();
			pending.sections.insert(number, section);
			return;
		}

		self.retained += SECTION_COST + section.len();
		pending.sections.insert(number, section);
		if pending.contiguous() {
			self.commit(id, Complete::Contiguous);
		}
	}

	/// Drop the generation `id` is assembling.
	fn abandon(&mut self, id: Identity) {
		if let Some(pending) = self.pending.remove(&id) {
			self.expiry.remove(&(pending.expires, id, Slot::Pending));
			self.retained -= weight(&pending.sections);
		}
	}

	/// Commit the sub-table's assembled generation atomically.
	///
	/// A contiguous commit replaces the old generation wholesale: it holds every
	/// section its declaration promises, so anything else active is stale, even
	/// under the same version number (versions are five bits, so a reception gap
	/// can bring the same value back with different content). A wrap commit is
	/// complete-as-observed, not complete, so it *merges* into a same-version
	/// active generation instead: a section lost before the cycle wrapped
	/// short-circuits as a repetition on the next cycle and the wrap only ever
	/// carries the stragglers, so replacing would flip-flop between incomplete
	/// subsets forever while merging converges. The merge is bounded by the new
	/// declaration's `last_section_number`, so a shrunken table cannot resurrect
	/// sections past its own end. Repetition of an unchanged set is not a change.
	fn commit(&mut self, id: Identity, complete: Complete) {
		let pending = self.pending.remove(&id).expect("a generation to commit");
		self.expiry.remove(&(pending.expires, id, Slot::Pending));
		self.retained -= weight(&pending.sections);
		let Pending {
			expires,
			version,
			last,
			sections,
		} = pending;
		if let Some(current) = self.active.get(&id) {
			self.expiry.remove(&(current.expires, id, Slot::Active));
			self.retained -= weight(&current.sections);
		}
		self.expiry.insert((expires, id, Slot::Active));
		let changed = match self.active.get_mut(&id) {
			// Merged in place, so a straggler copies and compares only its own bytes. The walks
			// over the sections held read their numbers and lengths. A wrap only commits with no
			// service selected, so the generation stays carried whatever its sections.
			Some(current) if matches!(complete, Complete::Wrapped) && current.version == Some(version) => {
				let held = current.sections.len();
				current.sections.retain(|number, _| *number <= last);
				let mut changed = current.sections.len() != held;
				for (number, section) in sections {
					changed |= current.sections.get(&number) != Some(&section);
					current.sections.insert(number, section);
				}
				current.expires = expires;
				self.retained += weight(&current.sections);
				changed
			}
			current => {
				let changed = current.is_none_or(|current| current.sections != sections);
				self.retained += weight(&sections);
				let carried = self
					.service
					.is_none_or(|service| sdt_service(sections.values(), service).is_some());
				let generation = Generation {
					expires,
					version: Some(version),
					sections,
					carried,
				};
				self.carried += usize::from(carried);
				if self.active.insert(id, generation).is_some_and(|old| old.carried) {
					self.carried -= 1;
				}
				changed
			}
		};
		if changed {
			self.updates.pending = true;
		}
	}

	/// Forget generations the source stopped repeating on its program clock.
	fn expire(&mut self, now: Duration) {
		while let Some(&(expires, id, slot)) = self.expiry.first() {
			if expires >= now {
				break;
			}
			self.expiry.pop_first();
			match slot {
				Slot::Pending => {
					if let Some(pending) = self.pending.remove(&id) {
						self.retained -= weight(&pending.sections);
					}
				}
				Slot::Active => {
					if let Some(active) = self.active.remove(&id) {
						self.retained -= weight(&active.sections);
						// Retiring what no snapshot carries changes none.
						if active.carried {
							self.carried -= 1;
							self.retractions.pending = true;
						}
					}
				}
			}
		}
	}

	/// Refuse the table for the rest of the import: drop everything it holds, and retract its
	/// snapshot at the next flush, without waiting out the debounce.
	fn refuse(&mut self) {
		self.active.clear();
		self.carried = 0;
		self.pending.clear();
		self.expiry.clear();
		self.retained = 0;
		self.refused = true;
		self.retractions.pending = true;
	}

	/// Whether a snapshot is due at `now`: a change is past its debounce, or a retraction left
	/// nothing for the published snapshot to carry.
	fn due(&self, now: Instant) -> bool {
		self.updates.due(now)
			|| self.retractions.due(now)
			|| (self.retractions.pending && self.populated && self.carried == 0)
	}

	/// Cut a snapshot group: the complete active set, one frame per sub-table, an
	/// SDT reduced to the selected service. Nothing is cut until a snapshot carries
	/// something, and that snapshot creates the entry's track on `broadcast`.
	/// `pts` stamps the frames; `now` is the host clock for the debounce.
	fn cut(
		&mut self,
		broadcast: &moq_net::broadcast::Producer,
		max_age: Option<Duration>,
		(pid, table_id): (u16, u8),
		pts: Timestamp,
		now: Instant,
	) -> Result<()> {
		let frames: Vec<Vec<u8>> = self
			.active
			.values()
			.filter_map(|generation| match self.service {
				Some(service) => sdt_service(generation.sections.values(), service),
				None => Some(generation.sections.values().flatten().copied().collect()),
			})
			.collect();
		debug_assert_eq!(frames.len(), self.carried, "one frame per carried generation");
		let retracted = std::mem::take(&mut self.retractions.pending);
		self.updates.pending = false;
		self.populated = !frames.is_empty();
		let track = match &mut self.track {
			Some(track) => track,
			None if frames.is_empty() => return Ok(()),
			// Deterministic, greppable name; fall back to a unique suffix on the
			// (pathological) collision with an existing track.
			None => {
				let info = track_info(max_age);
				self.track.insert(
					broadcast
						.create_track(format!("{pid:#06x}-{table_id:#04x}.si"), info.clone())
						.unwrap_or_else(|| broadcast.unique_track(".si", info)),
				)
			}
		};
		// A cut can land on the same millisecond as the last one (a retraction cuts at once, and SI
		// without media PTS cuts at zero), so it is stamped a unit later instead of refused.
		let (_, pts) = crate::start::next(track, pts)?;
		// A snapshot with nothing left is one zero-byte frame, which holds no sections.
		let mut frames = frames.into_iter();
		let mut group = track.append_group(Frame::new(pts, frames.next().unwrap_or_default()))?;
		for payload in frames {
			group.write_frame(Frame::new(pts, payload))?;
		}
		#[expect(
			deprecated,
			reason = "a snapshot closes when written, since a reader takes its group whole and nothing says when the next comes"
		)]
		group.finish()?;
		self.updates.last = Some(now);
		if retracted {
			self.retractions.last = Some(now);
		}
		Ok(())
	}
}

/// The program clock SI ages on. It starts at the first PCR: SI before it has no time to age
/// from and is dropped, as a whole PES before it is.
///
/// A valid PCR interval (forward, at most [`MAX_INTERVAL`]) advances it by its own ticks and
/// joins the measured multiplex rate. Any other, a stalled or rewound PCR, a corrupt jump, or
/// one across a clock break, advances it by the input packets it spans at the measured rate.
/// So does the interval still open past the last PCR, once it outruns any valid one: until
/// then the next PCR may yet close it, and a burst above the average rate must not retire SI
/// early. A valid interval that closes a longer open one keeps what the open one charged, so
/// PCR silence ages SI whatever step resumes it. Before any valid interval measures a rate,
/// nothing is extrapolated: SI between the first two PCRs ages from the first, and a source
/// that withholds its clock to hold SI is held to [`BUDGET`] instead.
///
/// The rate pools every valid interval since the last clock break or PCR PID change, rather
/// than reading the catalog's `mux_rate`, which a variable-rate source has none of. A break
/// can join another multiplex (a splice, a restarted encoder), so the new clock measures its
/// own rate once the interval across the break is charged at the old one.
#[derive(Default)]
struct Clock {
	/// Ticks elapsed through the last PCR.
	elapsed: u64,
	/// The last PCR (`None` past a clock break) and the input packet count at it.
	last: Option<(Option<u64>, u64)>,
	/// Ticks and packets over every valid interval since the last clock break.
	measured: (u64, u64),
}

impl Clock {
	/// A PCR on the program's clock PID, carried by input packet `count`.
	fn pcr(&mut self, pcr: u64, count: u64) {
		if let Some((last, at)) = self.last {
			let packets = count - at;
			let extrapolated = self.extrapolate(packets).unwrap_or(0);
			let step = last
				.map(|last| (pcr + PCR_WRAP - last) % PCR_WRAP)
				.filter(|step| (1..=MAX_INTERVAL).contains(step));
			let ticks = match step {
				// What [`Self::at`] already charged the open interval stays charged, or a
				// small step after a long silence would freeze SI for as long as it lasted.
				Some(step) => {
					let open = extrapolated.saturating_sub(MAX_INTERVAL);
					self.measured.0 += step;
					self.measured.1 += packets;
					step.max(open)
				}
				None => extrapolated,
			};
			self.elapsed = self.elapsed.saturating_add(ticks);
			if last.is_none() {
				self.measured = (0, 0);
			}
		}
		self.last = Some((Some(pcr), count));
	}

	/// The clock broke or changed PID: the interval across it is extrapolated, and the rate
	/// measured afresh past it.
	fn discontinuity(&mut self) {
		if let Some((pcr, _)) = &mut self.last {
			*pcr = None;
		}
	}

	/// Ticks `packets` span at the measured rate, or `None` before a valid interval.
	fn extrapolate(&self, packets: u64) -> Option<u64> {
		let (ticks, total) = self.measured;
		(total > 0)
			.then(|| u64::try_from(u128::from(packets) * u128::from(ticks) / u128::from(total)).unwrap_or(u64::MAX))
	}

	/// The clock at input packet `count`, or `None` before the first PCR.
	fn at(&self, count: u64) -> Option<Duration> {
		let (_, at) = self.last?;
		let open = self.extrapolate(count - at).unwrap_or(0).saturating_sub(MAX_INTERVAL);
		let ticks = self.elapsed.saturating_add(open);
		Some(Duration::from_secs(ticks / PCR_HZ) + Duration::from_nanos((ticks % PCR_HZ) * 1_000 / 27))
	}
}

/// Import-side SI capture: reassembled sections in, snapshot tracks and catalog
/// entries out.
///
/// Owned by the TS importer, which feeds it every completed section on a captured
/// SI PID and every PCR, and calls [`flush`](Self::flush) once per decode batch.
/// Dropping it removes the advertised entries from the catalog, mirroring the verbatim
/// tracks.
pub(super) struct Capture<E: crate::catalog::hang::CatalogExt> {
	broadcast: moq_net::broadcast::Producer,
	catalog: crate::catalog::Producer<E>,
	mpegts: catalog::Access<E>,
	entries: BTreeMap<(u16, u8), Entry>,
	clock: Clock,
	/// The latest [`Clock`] reading, independent of host time and media PTS. Monotonic:
	/// an open interval's extrapolation may run ahead of the PCR that closes it.
	now: Duration,
	/// The selected program_number, which is the service_id of the only service
	/// carried; `None` captures every service.
	program: Option<u16>,
	/// The [`weight`] every entry retains, at most [`BUDGET`].
	retained: usize,
}

/// What became of a section handed to [`Capture::section`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fold {
	/// Captured, or passed over as SI the import does not carry: a next-version section, a
	/// Stuffing Table, another service's EIT, or a section of a table already refused.
	Kept,
	/// Dropped before the first PCR: the program clock cannot place it ([`Clock`]).
	Unplaced,
	/// Dropped for a CRC-32 that does not match.
	Corrupt,
	/// Captured, and it took the capture past [`BUDGET`], so the largest table, on PID `pid`, was
	/// refused for the rest of the import.
	Refused { pid: u16 },
}

impl<E: crate::catalog::hang::CatalogExt> Capture<E> {
	pub fn new(
		broadcast: moq_net::broadcast::Producer,
		catalog: crate::catalog::Producer<E>,
		mpegts: catalog::Access<E>,
	) -> Self {
		Self {
			broadcast,
			catalog,
			mpegts,
			entries: BTreeMap::new(),
			clock: Clock::default(),
			now: Duration::ZERO,
			program: None,
			retained: 0,
		}
	}

	/// A PCR on the program's clock PID, carried by input packet `count`.
	pub fn pcr(&mut self, pcr: u64, count: u64) {
		self.clock.pcr(pcr, count);
		self.advance(count);
	}

	/// The program clock broke or changed PID.
	pub fn discontinuity(&mut self) {
		self.clock.discontinuity();
	}

	fn advance(&mut self, count: u64) -> bool {
		let Some(now) = self.clock.at(count) else {
			return false;
		};
		self.now = self.now.max(now);
		true
	}

	/// Carry only the service numbered `program`: its EIT actual, and an SDT actual
	/// listing it alone. SI keys services by `service_id`, assumed equal to the PAT
	/// `program_number`.
	pub fn select(&mut self, program: u16) {
		self.program = Some(program);
	}

	/// Fold one completed section from `pid`, completed by input packet `count`, into its
	/// `(pid, table_id)` entry, creating the entry on first sight of the pair.
	pub fn section(&mut self, pid: u16, section: Bytes, count: u64) -> Fold {
		let Some(&table_id) = section.first() else {
			return Fold::Kept;
		};
		if table_id == STUFFING {
			return Fold::Kept;
		}
		// A corrupt section is dropped before anything reads it, so the last good generation
		// stays, and a rebuilt SDT's fresh CRC never certifies corruption the source's flags.
		// EN 300 468 defines every table_id 0x40-0x6F long-form, so one whose syntax bit reads
		// clear is checked too: its CRC covers that bit.
		if (long_form(&section) || matches!(table_id, 0x40..=0x6F | TOT)) && !psi::crc_ok(&section) {
			return Fold::Corrupt;
		}
		// A next-version section (current_next_indicator clear) describes a future
		// state, not the current one; carrying it would need a second generation slot
		// per sub-table for a table nothing re-emits, so it is dropped until the
		// version becomes current.
		if long_form(&section) && section[5] & 0x01 == 0 {
			return Fold::Kept;
		}
		// EIT actual (now/next and schedule) is keyed by service_id: another
		// service's sub-table describes a program this import does not carry.
		if let Some(program) = self.program
			&& pid == EIT_PID
			&& matches!(table_id, 0x4E | 0x50..=0x5F)
			&& !matches!(identity(&section), Identity::Sub { ext, .. } if ext == program)
		{
			return Fold::Kept;
		}
		if !self.advance(count) {
			return Fold::Unplaced;
		}
		let service = self.program.filter(|_| (pid, table_id) == (SDT_PID, SDT_ACTUAL));
		let entry = self
			.entries
			.entry((pid, table_id))
			.or_insert_with(|| Entry::new(catalog::si_interval(table_id), service));
		if entry.refused {
			return Fold::Kept;
		}
		let before = entry.retained;
		entry.section(section, self.now);
		self.retained = self.retained - before + entry.retained;
		match self.enforce() {
			Some(pid) => Fold::Refused { pid },
			None => Fold::Kept,
		}
	}

	/// Refuse the table retaining the most once the capture outgrows [`BUDGET`], returning its
	/// PID.
	///
	/// One refusal always suffices: a fold grows the capture by at most one section and its
	/// generation, less than the largest of the `SI_PIDS × 256` tables holds once the capture
	/// is over (checked at compile time beside [`SECTION_COST`]).
	fn enforce(&mut self) -> Option<u16> {
		if self.retained <= BUDGET {
			return None;
		}
		// Generations the clock already retired still count until the next flush expires them,
		// and refusing over them would refuse a table the live SI fits beside.
		for entry in self.entries.values_mut() {
			let before = entry.retained;
			entry.expire(self.now);
			self.retained = self.retained - before + entry.retained;
		}
		if self.retained <= BUDGET {
			return None;
		}
		let (&(pid, table_id), entry) = self
			.entries
			.iter_mut()
			.max_by_key(|(_, entry)| entry.retained)
			.expect("a capture over budget holds a table");
		tracing::warn!(
			pid,
			table_id,
			retained = entry.retained,
			budget = BUDGET,
			"refused an SI table: the capture outgrew its budget"
		);
		self.retained -= entry.retained;
		entry.refuse();
		debug_assert!(self.retained <= BUDGET, "one refusal brings the capture within budget");
		Some(pid)
	}

	/// Cut snapshot groups for the entries due one, then advertise each entry whose
	/// snapshot now carries something and retract each whose snapshot went empty
	/// (one catalog lock for the whole batch).
	///
	/// `pts` is the media clock, used to stamp the frames; the cut debounce runs on
	/// the host clock ([`DEBOUNCE`]), and a first snapshot is never delayed. `force`
	/// overrides the debounce, for end of stream.
	pub fn flush(&mut self, pts: Timestamp, force: bool) -> Result<()> {
		let now = kio::clock::now();
		// The max age this catalog mints media with, which its SI shares.
		let max_age = self.catalog.track_info(hang::catalog::PRIORITY.catalog).max_age;
		for (key, entry) in self.entries.iter_mut() {
			let before = entry.retained;
			entry.expire(self.now);
			self.retained = self.retained - before + entry.retained;
			if entry.due(now) || (force && (entry.updates.pending || entry.retractions.pending)) {
				entry.cut(&self.broadcast, max_age, *key, pts, now)?;
			}
		}

		if self.entries.values().any(|e| e.advertised != e.populated) {
			let mut guard = self.catalog.edit_aside()?;
			let Some(mpegts) = (self.mpegts)(&mut guard.ext) else {
				bail!("catalog extension no longer carries an mpegts section");
			};
			for ((pid, table_id), entry) in self.entries.iter_mut() {
				// Either flag implies the track exists.
				let Some(track) = &entry.track else { continue };
				if entry.advertised == entry.populated {
					continue;
				}
				if entry.populated {
					mpegts.si.entry(*pid).or_default().insert(
						*table_id,
						catalog::SiEntry {
							track: track.name().to_string(),
							interval: entry.interval,
							..Default::default()
						},
					);
				} else {
					retract(&mut mpegts.si, *pid, *table_id, track.name());
				}
				entry.advertised = entry.populated;
			}
		}
		Ok(())
	}

	/// Flush everything and finish every track.
	pub fn finish(&mut self, pts: Timestamp) -> Result<()> {
		self.flush(pts, true)?;
		// Each entry keeps its own clone, whose appends the end refuses.
		for track in self.entries.values().filter_map(|entry| entry.track.as_ref()) {
			drop(track.clone().finish()?);
		}
		Ok(())
	}

	/// Remove every advertised entry from the catalog's `si` map.
	fn unadvertise(&mut self) {
		if !self.entries.values().any(|e| e.advertised) {
			return;
		}
		// A closed catalog has nothing left to unadvertise from.
		let Ok(mut guard) = self.catalog.edit_aside() else {
			return;
		};
		let Some(mpegts) = (self.mpegts)(&mut guard.ext) else {
			return;
		};
		for ((pid, table_id), entry) in self.entries.iter_mut() {
			let Some(track) = entry.track.as_ref().filter(|_| entry.advertised) else {
				continue;
			};
			entry.advertised = false;
			retract(&mut mpegts.si, *pid, *table_id, track.name());
		}
	}
}

/// Remove the `(pid, table_id)` mapping from the catalog's `si` map, and the PID
/// once nothing is left on it.
///
/// Only a mapping still naming `track` goes: a second capture on the same broadcast
/// (same key, unique fallback track name) may have overwritten it, and it will not
/// re-advertise, so blindly removing here would strip the live capture's table for
/// good.
fn retract(si: &mut BTreeMap<u16, BTreeMap<u8, catalog::SiEntry>>, pid: u16, table_id: u8, track: &str) {
	let Some(tables) = si.get_mut(&pid) else {
		return;
	};
	if tables.get(&table_id).is_some_and(|e| e.track == track) {
		tables.remove(&table_id);
	}
	if tables.is_empty() {
		si.remove(&pid);
	}
}

impl<E: crate::catalog::hang::CatalogExt> Drop for Capture<E> {
	fn drop(&mut self) {
		self.unadvertise();
	}
}

/// Export-side reduction of a snapshot track: frames apply in order, later-wins
/// by sub-table identity. Reset per group (a group is a complete snapshot).
/// Equality is by content, so a re-published identical snapshot is not a change.
#[derive(Default, PartialEq)]
pub(super) struct Snapshot {
	subs: BTreeMap<Identity, Vec<Bytes>>,
}

impl Snapshot {
	/// Apply one frame: the payload's sections replace the sub-table they identify.
	pub fn apply(&mut self, payload: &Bytes) {
		let sections = split_sections(payload);
		let Some(first) = sections.first() else {
			return;
		};
		self.subs.insert(identity(first), sections);
	}

	/// Every section in the snapshot, in stable sub-table order.
	pub fn sections(&self) -> impl Iterator<Item = &Bytes> {
		self.subs.values().flatten()
	}

	pub fn is_empty(&self) -> bool {
		self.subs.is_empty()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::container::ts::fixture::{Flags, Mux};

	/// The TS export reads a clock table in order under its delay and holds each revision
	/// until media reaches its stamped slot, so a revision superseded before the export reads
	/// it has to stay on the subscription for that budget. The SI track's max age caps the
	/// budget: at moq-net's zero default the superseded revision would be skipped at once.
	#[test]
	fn a_superseded_si_revision_stays_readable_within_the_export_budget() {
		// Each revision's group starts at its time, in the track's milliseconds.
		for (info, expected) in [
			(track_info(Some(hang::container::MAX_AGE)), vec![0, 100]),
			(track_info(Some(Duration::ZERO)), vec![100]),
		] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let mut track = broadcast.create_track("0x0014-0x70.si", info).unwrap();
			for revision in 0..2u64 {
				track
					.write_frame(Frame::new(
						Timestamp::from_millis(revision * 100).unwrap(),
						vec![revision as u8],
					))
					.unwrap();
			}
			// As the export subscribes: in order, joining live the CLI's default 500 ms back and
			// keeping each group that long.
			let delay = Duration::from_millis(500);
			let join = moq_net::track::Start::Live {
				min: None,
				max: Some(delay),
			};
			let mut reader = track
				.subscribe(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(join)]))
				.ordered();
			let waiter = kio::Waiter::noop();
			let mut read = Vec::new();
			// A group given up on is passed over.
			while let std::task::Poll::Ready(Ok(Some(group))) = reader.poll_next_group(&waiter) {
				read.push(group.start);
			}
			assert_eq!(read, expected);
		}
	}

	#[kio::test]
	async fn program_clock_places_and_retires_si_without_media_pts() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<catalog::Ext>::default()),
		)
		.unwrap();
		let mut import = super::super::Import::new(broadcast, catalog.reserve());
		let mut mux = Mux::default();
		mux.pat(&[(1, 0x20)]).pmt(0x20, 1, 0x1ff, &[], 0);
		let sdt = psi::section(0x42, 1, 0, 0, 0, &[0, 1, 0xff]);
		// Before the first PCR the program clock has no time to age SI from, so it is dropped as
		// an unplaced whole PES is.
		mux.section(0x11, &sdt);
		mux.packet(0x1ff, Flags::pcr(0));
		import.decode_at(&std::mem::take(&mut mux.out), None).unwrap();
		assert!(catalog.snapshot().ext.mpegts.si.is_empty());
		let row = &import.stats().streams[&0x11];
		assert_eq!((row.track.as_str(), row.unplaced), (".si", 1));
		// Past it, SI ages from the first PCR before any interval measures the rate.
		mux.section(0x11, &sdt);
		import.decode_at(&std::mem::take(&mut mux.out), None).unwrap();
		assert!(catalog.snapshot().ext.mpegts.si.contains_key(&0x11));
		assert_eq!(import.stats().streams[&0x11].unplaced, 1);
		// Accepted PCR intervals move the program clock; no video PTS or host time passes.
		for n in 1..=51 {
			mux.packet(0x1ff, Flags::pcr(n * 40 * 27_000));
			import.decode_at(&std::mem::take(&mut mux.out), None).unwrap();
		}
		assert!(catalog.snapshot().ext.mpegts.si.is_empty());
	}

	/// A PCR the PMT names only after it arrived still starts the SI clock.
	#[kio::test]
	async fn a_pcr_before_its_pmt_places_si() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<catalog::Ext>::default()),
		)
		.unwrap();
		let mut import = super::super::Import::new(broadcast, catalog.reserve());
		let mut mux = Mux::default();
		mux.packet(0x1ff, Flags::pcr(0));
		mux.pat(&[(1, 0x20)]).pmt(0x20, 1, 0x1ff, &[], 0);
		mux.section(0x11, &psi::section(0x42, 1, 0, 0, 0, &[0, 1, 0xff]));
		import.decode_at(&std::mem::take(&mut mux.out), None).unwrap();
		assert!(catalog.snapshot().ext.mpegts.si.contains_key(&0x11));
	}

	/// A section failing its CRC-32 is damage on its SI PID's row, and never reaches the
	/// capture.
	#[kio::test]
	async fn corrupt_si_counts_as_damage_on_its_pid() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<catalog::Ext>::default()),
		)
		.unwrap();
		let mut import = super::super::Import::new(broadcast, catalog.reserve());
		let mut mux = Mux::default();
		let mut sdt = psi::section(0x42, 1, 0, 0, 0, &[0, 1, 0xff]);
		sdt[9] ^= 0x01;
		mux.pat(&[(1, 0x20)])
			.pmt(0x20, 1, 0x1ff, &[], 0)
			.packet(0x1ff, Flags::pcr(0))
			.section(0x11, &sdt);
		import.decode_at(&std::mem::take(&mut mux.out), None).unwrap();
		assert!(catalog.snapshot().ext.mpegts.si.is_empty());
		let row = &import.stats().streams[&0x11];
		assert_eq!((row.track.as_str(), row.damaged, row.unplaced), (".si", 1, 0));
	}
	fn capture() -> (Capture<catalog::Ext>, crate::catalog::Producer<catalog::Ext>) {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<catalog::Ext>::default()),
		)
		.unwrap();
		(
			Capture::new(broadcast, catalog.clone(), catalog::Catalog::mpegts_mut),
			catalog,
		)
	}

	fn section(table: u8, id: u16, version: u8, last: u8) -> Bytes {
		psi::section(table, id, version, 0, last, &[0, 0, 0, 0, 0, 0]).into()
	}

	const MS: u64 = 27_000;

	/// Drives a capture's program clock from test time zero: a PCR every 40 ms, ten input
	/// packets apart, each section completed by the packet carrying the latest PCR.
	struct Input {
		/// Ticks past the first PCR, which every interval so far accepted.
		pcr: u64,
		count: u64,
	}

	impl Input {
		/// One valid interval measures the rate, so SI is placed from test time zero.
		fn new(capture: &mut Capture<catalog::Ext>) -> Self {
			capture.pcr(0, 0);
			let mut input = Self { pcr: 0, count: 0 };
			input.step(capture, 40 * MS);
			input
		}

		fn step(&mut self, capture: &mut Capture<catalog::Ext>, ticks: u64) {
			self.pcr += ticks;
			self.count += 10;
			capture.pcr(self.pcr % PCR_WRAP, self.count);
		}

		/// Advance the program clock to `t` past test time zero, rounding up to a whole tick.
		fn to(&mut self, capture: &mut Capture<catalog::Ext>, t: Duration) {
			let target = 40 * MS + u64::try_from((t.as_nanos() * 27).div_ceil(1_000)).unwrap();
			while self.pcr < target {
				self.step(capture, (target - self.pcr).min(40 * MS));
			}
		}

		fn section(&self, capture: &mut Capture<catalog::Ext>, pid: u16, section: Bytes) {
			assert_eq!(capture.section(pid, section, self.count), Fold::Kept);
		}
	}

	#[kio::test]
	async fn incomplete_generations_expire_on_their_table_intervals() {
		let (mut capture, _) = capture();
		let mut input = Input::new(&mut capture);
		for id in 0..4096 {
			for table in [0x4e, 0x80] {
				input.section(&mut capture, 0x12, section(table, id, 0, 1));
			}
		}
		let payload = capture.entries[&(0x12, 0x4e)].pending.values().next().unwrap().sections[&0].clone();
		assert!(!payload.is_unique());
		input.to(&mut capture, Duration::from_secs(2));
		capture.flush(Timestamp::ZERO, false).unwrap();
		assert_eq!(
			capture.entries[&(0x12, 0x4e)].pending.len(),
			4096,
			"the deadline is inclusive"
		);
		input.to(&mut capture, Duration::from_secs(2) + Duration::from_nanos(1));
		capture.flush(Timestamp::ZERO, false).unwrap();
		let eit = &capture.entries[&(0x12, 0x4e)];
		assert!(eit.pending.is_empty());
		assert!(eit.expiry.is_empty());
		assert!(
			payload.is_unique(),
			"expiry releases the generation's payload ownership"
		);
		assert_eq!(capture.entries[&(0x12, 0x80)].pending.len(), 4096);
		input.to(&mut capture, Duration::from_secs(30) + Duration::from_nanos(1));
		capture.flush(Timestamp::ZERO, false).unwrap();
		assert!(
			capture
				.entries
				.values()
				.all(|e| e.pending.is_empty() && e.expiry.is_empty())
		);
	}

	/// A straggler merges into its generation at its own cost, whatever the generation holds.
	#[kio::test]
	async fn a_wrap_merges_at_the_cost_of_what_arrived() {
		let merge = |last: u8| {
			let (mut capture, _) = capture();
			let input = Input::new(&mut capture);
			// The first four bytes are the EIT's scope.
			let section =
				|number, fill| -> Bytes { psi::section(0x50, 1, 0, number, last, &[0, 0, 0, 0, fill]).into() };
			for number in 0..=last {
				input.section(&mut capture, 0x12, section(number, 0));
			}
			let straggler = section(1, 1);
			let (_, usage) = crate::allocation::measure(|| {
				for _ in 0..2 {
					input.section(&mut capture, 0x12, straggler.clone());
				}
			});
			let entry = &capture.entries[&(0x12, 0x50)];
			let active = &entry.active.values().next().unwrap().sections;
			let expected: BTreeMap<_, _> = (0..=last).map(|n| (n, section(n, u8::from(n == 1)))).collect();
			assert_eq!(*active, expected);
			assert_eq!(entry.retained, weight(active));
			usage.allocated
		};
		assert_eq!(merge(255), merge(1));
	}

	/// A sub-table assembles one generation at a time: a section of another version starts it
	/// over, however the versions alternate, and renewal replaces its one deadline.
	#[kio::test]
	async fn another_version_supersedes_the_generation_assembling() {
		let (mut capture, _) = capture();
		let mut input = Input::new(&mut capture);
		// A reduced SDT never commits complete-as-observed, so repetitions only renew.
		capture.select(1);
		let id = Identity::Sub { ext: 1, scope: 0 };
		for version in [0, 1, 0, 1] {
			input.section(&mut capture, 0x11, section(0x42, 1, version, 2));
			let entry = &capture.entries[&(0x11, 0x42)];
			assert_eq!(entry.pending[&id].version, version);
			assert_eq!((entry.pending.len(), entry.expiry.len()), (1, 1));
			assert_eq!(entry.retained, weight(&entry.pending[&id].sections));
		}
		input.to(&mut capture, Duration::from_millis(1500));
		for _ in 0..1000 {
			input.section(&mut capture, 0x11, section(0x42, 1, 1, 2));
		}
		assert_eq!(capture.entries[&(0x11, 0x42)].expiry.len(), 1);
		input.to(&mut capture, Duration::from_millis(3500));
		capture.flush(Timestamp::ZERO, false).unwrap();
		assert_eq!(
			capture.entries[&(0x11, 0x42)].pending.len(),
			1,
			"the deadline is inclusive"
		);
		input.to(&mut capture, Duration::from_millis(3501));
		capture.flush(Timestamp::ZERO, false).unwrap();
		assert!(capture.entries[&(0x11, 0x42)].pending.is_empty());
		assert_eq!((capture.entries[&(0x11, 0x42)].retained, capture.retained), (0, 0));
	}

	/// Every section that carries a CRC-32 is checked before anything reads it: a corrupt
	/// revision never displaces the good generation, on a long-form table or the TOT, while the
	/// TDT, which carries none, is taken as it comes. A Stuffing Table is filler, never a table.
	#[kio::test]
	async fn corrupt_sections_and_stuffing_never_reach_a_table() {
		let (mut capture, _) = capture();
		let input = Input::new(&mut capture);
		let good = section(0x40, 1, 0, 0);
		input.section(&mut capture, 0x10, good.clone());
		let mut corrupt = section(0x40, 1, 1, 0).to_vec();
		corrupt[9] ^= 0x01;
		assert_eq!(capture.section(0x10, corrupt.into(), input.count), Fold::Corrupt);
		let nit = &capture.entries[&(0x10, 0x40)];
		assert!(nit.pending.is_empty());
		assert_eq!(nit.active[&Identity::Sub { ext: 1, scope: 0 }].sections[&0], good);
		// A long-form table whose syntax bit was damaged clear is still checked.
		let mut short = section(0x42, 1, 0, 0).to_vec();
		short[1] &= 0x7f;
		assert_eq!(capture.section(0x11, short.into(), input.count), Fold::Corrupt);
		assert!(!capture.entries.contains_key(&(0x11, 0x42)));

		let tot = |utc: u8| {
			let mut tot = vec![0x73, 0x70, 11, 0xe7, 0x7b, 0x12, 0x00, utc, 0xf0, 0x00];
			tot.extend_from_slice(&CRC.checksum(&tot).to_be_bytes());
			tot
		};
		input.section(&mut capture, 0x14, tot(0).into());
		let mut corrupt = tot(1);
		corrupt[7] = 2;
		assert_eq!(capture.section(0x14, corrupt.into(), input.count), Fold::Corrupt);
		assert_eq!(
			capture.entries[&(0x14, 0x73)].active[&Identity::Table].sections[&0],
			tot(0)
		);
		// A TDT has no CRC to fail.
		input.section(
			&mut capture,
			0x14,
			Bytes::from(vec![0x70, 0x70, 5, 0xe7, 0x7b, 0x12, 0x00, 0x00]),
		);
		assert_eq!(capture.entries[&(0x14, 0x70)].active.len(), 1);

		for pid in catalog::SI_PIDS.iter().copied() {
			input.section(
				&mut capture,
				pid,
				Bytes::from(vec![0x72, 0x70, 4, 0xff, 0xff, 0xff, 0xff]),
			);
			assert!(!capture.entries.contains_key(&(pid, STUFFING)), "{pid:#x}");
		}
	}

	/// Every entry's incremental [`Entry::retained`] against a recount from what it holds, the
	/// capture's total against their sum, and one deadline per generation.
	fn check_retained(capture: &Capture<catalog::Ext>) {
		let mut total = 0;
		for entry in capture.entries.values() {
			let recount = entry
				.active
				.values()
				.map(|generation| weight(&generation.sections))
				.sum::<usize>()
				+ entry
					.pending
					.values()
					.map(|pending| weight(&pending.sections))
					.sum::<usize>();
			assert_eq!(entry.retained, recount);
			assert_eq!(entry.expiry.len(), entry.active.len() + entry.pending.len());
			total += recount;
		}
		assert_eq!(capture.retained, total);
		assert!(capture.retained <= BUDGET);
	}

	/// The capture's accounting follows every path a generation takes (assembled, superseded,
	/// replaced with new bytes, committed whole or as observed and merged, renewed, expired),
	/// checked against a recount after each step of a long pseudo-random input.
	#[kio::test]
	async fn retained_weight_matches_a_recount_through_every_transition() {
		let (mut capture, _) = capture();
		let mut input = Input::new(&mut capture);
		let mut seed = 0x2545_f491_4f6c_dd1d_u64;
		let mut next = |range: u64| {
			seed ^= seed << 13;
			seed ^= seed >> 7;
			seed ^= seed << 17;
			seed % range
		};
		for step in 0..20_000 {
			let pid = [0x10, 0x11, 0x12, 0x14][next(4) as usize];
			let section: Bytes = match next(8) {
				// Short-form: a clock tick or a repetition.
				0 => vec![0x70, 0x70, 5, 0, 0, 0, 0, next(3) as u8].into(),
				_ => {
					let last = next(3) as u8;
					let number = next(u64::from(last) + 1) as u8;
					let body = vec![next(2) as u8; 1 + next(64) as usize];
					psi::section(0x40 + next(3) as u8, next(4) as u16, next(3) as u8, number, last, &body).into()
				}
			};
			assert_ne!(capture.section(pid, section, input.count), Fold::Unplaced);
			if step % 64 == 0 {
				input.step(&mut capture, next(1_000) * MS);
				capture.flush(Timestamp::ZERO, true).unwrap();
			}
			check_retained(&capture);
		}
	}

	/// A source that never lets its clock run cannot grow the capture past [`BUDGET`]: the
	/// table holding the most is refused, retracted, and takes no more, while the rest carry on.
	#[kio::test]
	async fn a_flood_of_sub_tables_refuses_the_largest_table_alone() {
		let (mut capture, catalog) = capture();
		let input = Input::new(&mut capture);
		input.section(&mut capture, 0x10, section(0x40, 1, 0, 0));
		input.section(&mut capture, 0x12, section(0x4e, 0, 0, 0));
		capture.flush(Timestamp::ZERO, true).unwrap();
		assert_eq!(catalog.snapshot().ext.mpegts.si.len(), 2);
		// Sub-tables that never complete, at one input position.
		let body = vec![0; 4000];
		let mut refused = None;
		for id in 1..=u16::MAX {
			match capture.section(0x12, psi::section(0x4e, id, 0, 0, 1, &body).into(), input.count) {
				Fold::Kept => {}
				Fold::Refused { pid } => {
					refused = Some((id, pid));
					break;
				}
				fold => panic!("{fold:?}"),
			}
			if id % 256 == 0 {
				check_retained(&capture);
			}
		}
		let (id, pid) = refused.expect("the flood outgrows the budget");
		assert_eq!(pid, 0x12);
		let per = GENERATION_COST + SECTION_COST + 12 + body.len();
		assert!(usize::from(id) + 1 >= BUDGET / per, "refused only past the budget");
		check_retained(&capture);
		let eit = &capture.entries[&(0x12, 0x4e)];
		assert!(eit.refused && eit.retained == 0);
		// A refused table takes nothing more, even a section it would have committed.
		input.section(&mut capture, 0x12, section(0x4e, 0, 1, 0));
		assert_eq!(capture.entries[&(0x12, 0x4e)].retained, 0);
		capture.flush(Timestamp::ZERO, false).unwrap();
		let si = catalog.snapshot().ext.mpegts.si;
		assert!(!si.contains_key(&0x12), "the refused table is retracted");
		assert!(si[&0x10].contains_key(&0x40), "the others carry on");
		assert!(!capture.entries[&(0x10, 0x40)].active.is_empty());
	}

	/// SI the clock retired, though no flush has expired it yet, never gets a live table refused.
	#[kio::test]
	async fn retired_si_expires_before_the_budget_refuses_a_table() {
		let (mut capture, _) = capture();
		let mut input = Input::new(&mut capture);
		let body = vec![0; 4000];
		let per = GENERATION_COST + SECTION_COST + 12 + body.len();
		let mut id = 0;
		while capture.retained + per <= BUDGET {
			id += 1;
			input.section(&mut capture, 0x12, psi::section(0x4e, id, 0, 0, 1, &body).into());
		}
		input.to(&mut capture, Duration::from_secs(120));
		// Over budget counting the retired EIT, within it once that expires.
		input.section(&mut capture, 0x10, psi::section(0x40, 1, 0, 0, 0, &body).into());
		assert!(capture.entries.values().all(|entry| !entry.refused));
		assert!(capture.entries[&(0x12, 0x4e)].active.is_empty());
		check_retained(&capture);
	}

	#[kio::test]
	async fn retirement_publishes_reduced_and_empty_snapshots_without_host_debounce() {
		let (mut capture, catalog) = capture();
		let mut input = Input::new(&mut capture);
		for id in [1, 2] {
			input.section(&mut capture, 0x10, section(0x40, id, 0, 0));
		}
		capture.flush(Timestamp::ZERO, false).unwrap();
		let name = catalog.snapshot().ext.mpegts.si[&0x10][&0x40].track.clone();
		let mut reader = capture
			.broadcast
			.consume()
			.track(&name)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		let mut original = reader.recv_group().await.unwrap().unwrap();
		input.to(&mut capture, Duration::from_secs(9));
		for _ in 0..1000 {
			input.section(&mut capture, 0x10, section(0x40, 1, 0, 0));
		}
		assert_eq!(capture.entries[&(0x10, 0x40)].expiry.len(), 2);
		input.to(&mut capture, Duration::from_millis(10_001));
		capture.flush(Timestamp::ZERO, false).unwrap();
		let mut reduced = reader.recv_group().await.unwrap().unwrap();
		let frame = reduced.read_frame().await.unwrap().unwrap();
		assert_eq!(identity(&frame.payload), Identity::Sub { ext: 1, scope: 0 });
		assert!(reduced.read_frame().await.unwrap().is_none());
		assert_eq!(catalog.snapshot().ext.mpegts.si[&0x10][&0x40].track, name);
		input.to(&mut capture, Duration::from_millis(19_001));
		capture.flush(Timestamp::ZERO, false).unwrap();
		// An empty snapshot is one frame with no sections.
		let mut empty = reader.recv_group().await.unwrap().unwrap();
		assert!(empty.read_frame().await.unwrap().unwrap().payload.is_empty());
		assert!(empty.read_frame().await.unwrap().is_none());
		assert!(catalog.snapshot().ext.mpegts.si.is_empty());
		assert!(capture.entries[&(0x10, 0x40)].active.is_empty());
		assert!(capture.entries[&(0x10, 0x40)].expiry.is_empty());
		// Retraction cannot invalidate a reader already holding a prior snapshot.
		assert!(original.read_frame().await.unwrap().is_some());
		input.section(&mut capture, 0x10, section(0x40, 1, 0, 0));
		capture.flush(Timestamp::ZERO, true).unwrap();
		let mut resumed = reader.recv_group().await.unwrap().unwrap();
		assert!(resumed.read_frame().await.unwrap().is_some());
		assert_eq!(catalog.snapshot().ext.mpegts.si[&0x10][&0x40].track, name);
	}

	#[kio::test]
	async fn host_time_and_new_si_at_one_input_position_do_not_age_si() {
		let (mut capture, _) = capture();
		let input = Input::new(&mut capture);
		input.section(&mut capture, 0x12, section(0x4e, 0, 0, 0));
		capture.flush(Timestamp::ZERO, false).unwrap();
		kio::clock::sleep(Duration::from_secs(60)).await;
		for id in 1..1024 {
			input.section(&mut capture, 0x12, section(0x4e, id, 0, 1));
		}
		capture.flush(Timestamp::ZERO, false).unwrap();
		let entry = &capture.entries[&(0x12, 0x4e)];
		assert_eq!(entry.active.len(), 1);
		assert_eq!(entry.pending.len(), 1023);
		assert_eq!(entry.expiry.len(), 1024);
	}

	#[test]
	fn the_clock_counts_valid_intervals_and_extrapolates_the_rest() {
		let mut clock = Clock::default();
		let at = |clock: &Clock, count| clock.at(count).map(|t| t.as_millis());
		assert_eq!(at(&clock, 0), None, "no PCR starts the clock");
		clock.pcr(PCR_WRAP - 40 * MS, 0);
		// No interval measures the rate, so nothing is extrapolated: SI ages from this PCR.
		assert_eq!(at(&clock, 0), Some(0));
		assert_eq!(at(&clock, 1_000_000), Some(0));
		// Across the wrap: 40 ms over 10 packets.
		clock.pcr(0, 10);
		assert_eq!(at(&clock, 10), Some(40));
		// A stall, a rewind and a corrupt jump each charge the input they span at the measured
		// rate, not their PCR values.
		clock.pcr(0, 20);
		clock.pcr(PCR_WRAP - 1_000 * MS, 30);
		clock.pcr(100_000 * MS, 40);
		assert_eq!(at(&clock, 40), Some(160));
		// The interval still open is charged only once it outruns any valid interval.
		assert_eq!(at(&clock, 40 + 250), Some(160));
		assert_eq!(at(&clock, 40 + 260), Some(200));
		clock.pcr(100_040 * MS, 50);
		assert_eq!(at(&clock, 50), Some(200));
		// Ten seconds of PCR silence, then a valid step: the silence stays charged and the
		// clock runs on from there rather than freezing until the PCR catches up.
		assert_eq!(at(&clock, 50 + 2_500), Some(9_200));
		clock.pcr(100_080 * MS, 2_550);
		assert_eq!(at(&clock, 2_550), Some(9_200));
		clock.pcr(100_120 * MS, 2_560);
		assert_eq!(at(&clock, 2_560), Some(9_240));
	}

	/// Past a clock break the rate is measured afresh: the multiplex across it may run at
	/// another, and the old one would misjudge how long the input past the next PCR spans.
	#[test]
	fn a_clock_break_measures_the_rate_afresh() {
		let mut clock = Clock::default();
		let at = |clock: &Clock, count| clock.at(count).map(|t| t.as_millis());
		// 40 ms per 10 packets for four seconds.
		for n in 0..=100 {
			clock.pcr(n * 40 * MS, n * 10);
		}
		assert_eq!(at(&clock, 1_000), Some(4_000));
		// The interval across the break is charged at the old rate.
		clock.discontinuity();
		clock.pcr(7 * MS, 1_010);
		assert_eq!(at(&clock, 1_010), Some(4_040));
		// Unmeasured past the break, the open interval charges nothing.
		assert_eq!(at(&clock, 1_010 + 10_000), Some(4_040));
		// 40 ms per 100 packets now: two seconds of silence span 5,000 packets, not 500.
		clock.pcr(47 * MS, 1_110);
		assert_eq!(at(&clock, 1_110), Some(4_080));
		assert_eq!(at(&clock, 1_110 + 5_000), Some(4_080 + 2_000 - 1_000));
	}

	#[test]
	fn the_clock_follows_a_rate_increase() {
		let mut clock = Clock::default();
		let at = |clock: &Clock, count| clock.at(count).map(|t| t.as_millis());
		for n in 0..=10 {
			clock.pcr(n * 40 * MS, n * 10);
		}
		let mut count = 100;
		// 26 times the packets per interval: each valid step still counts as its own 40 ms,
		// rather than the second its packets span at the old rate.
		for n in 11..=100 {
			count += 260;
			clock.pcr(n * 40 * MS, count);
		}
		assert_eq!(at(&clock, count), Some(4_000));
	}

	#[kio::test]
	async fn fresh_si_ages_out_while_the_pcr_stalls() {
		for silent in [false, true] {
			let (mut capture, _) = capture();
			let mut input = Input::new(&mut capture);
			let stalled = input.pcr;
			let mut peak = 0;
			for id in 0..2000 {
				input.count += 10;
				if !silent {
					capture.pcr(stalled, input.count);
				}
				input.section(&mut capture, 0x12, section(0x4e, id, 0, 1));
				capture.flush(Timestamp::ZERO, false).unwrap();
				let entry = &capture.entries[&(0x12, 0x4e)];
				assert_eq!(entry.expiry.len(), entry.pending.len());
				peak = peak.max(entry.pending.len());
			}
			// Each identity arrives 40 ms of input after the last and lives the table's 2 s. A
			// silent clock charges nothing for the open interval's first second, so the 25
			// identities in it outlive their 2 s once.
			assert_eq!(peak, if silent { 75 } else { 51 }, "silent: {silent}");
			assert_eq!(capture.entries[&(0x12, 0x4e)].pending.len(), 51, "silent: {silent}");
		}
	}

	/// An SI track takes the max age its catalog mints media with: the default, a configured
	/// window, or an explicit no limit.
	#[kio::test]
	async fn si_tracks_share_the_catalogs_media_max_age() {
		for (config, expected) in [
			(crate::catalog::Config::default(), Some(hang::container::MAX_AGE)),
			(
				crate::catalog::Config::default().with_max_age(Duration::from_secs(120)),
				Some(Duration::from_secs(120)),
			),
			(crate::catalog::Config::default().with_max_age(None), None),
		] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = crate::catalog::Producer::new(
				&mut broadcast,
				config.with_catalog(crate::catalog::hang::Catalog::<catalog::Ext>::default()),
			)
			.unwrap();
			let mut capture = Capture::new(broadcast, catalog, catalog::Catalog::mpegts_mut);
			let input = Input::new(&mut capture);
			input.section(&mut capture, 0x14, Bytes::from(vec![0x70, 0x70, 5, 0, 0, 0, 0, 0]));
			capture.flush(Timestamp::ZERO, true).unwrap();
			let track = capture.entries[&(0x14, 0x70)].track.as_ref().expect("the TDT track");
			assert_eq!(track.info().max_age, expected);
			drop(consumer);
		}
	}

	#[kio::test]
	async fn short_form_repetitions_replace_their_deadline_and_latest_value() {
		let (mut capture, _) = capture();
		let mut input = Input::new(&mut capture);
		let mut time = vec![0x70, 0x70, 5, 0, 0, 0, 0, 0];
		input.section(&mut capture, 0x14, Bytes::from(time.clone()));
		input.to(&mut capture, Duration::from_secs(29));
		input.section(&mut capture, 0x14, Bytes::from(time.clone()));
		input.to(&mut capture, Duration::from_secs(31));
		time[7] = 1;
		input.section(&mut capture, 0x14, Bytes::from(time.clone()));
		input.to(&mut capture, Duration::from_secs(60));
		capture.flush(Timestamp::ZERO, false).unwrap();
		let entry = &capture.entries[&(0x14, 0x70)];
		assert_eq!(entry.expiry.len(), 1);
		assert_eq!(entry.active[&Identity::Table].sections[&0], Bytes::from(time));
		input.to(&mut capture, Duration::from_millis(61_001));
		capture.flush(Timestamp::ZERO, false).unwrap();
		assert!(capture.entries[&(0x14, 0x70)].active.is_empty());
		assert!(capture.entries[&(0x14, 0x70)].expiry.is_empty());
	}
}
