//! MPEG-TS catalog extension (the `mpegts` section).
//!
//! The `mpegts` section carries everything needed to faithfully re-mux a broadcast
//! back to MPEG-TS that doesn't belong in the codec-neutral media configs: one
//! entry per track (its original PID and PMT descriptors), a `verbatim` or
//! `pesPacket` carriage record for every elementary stream we don't decode (SCTE-35,
//! teletext, DVB subtitles, private data, ...), the program-level PMT descriptors, the program
//! identity ([`Program`]), and the standalone SI table map ([`SiEntry`]).
//! Demuxed media tracks keep their codec config in the base `video`/`audio`
//! sections; only their MPEG-TS identity lands here. A constant-rate source also
//! records its multiplex rate ([`Mpegts::mux_rate`]), so export can pad the rebuilt
//! stream back to it. A multiplex carried whole instead names its one track in
//! [`Mpegts::passthrough`].
//!
//! The section is specified by `drafts/draft-lcurley-moq-mpegts.md` and rides the
//! root of either catalog: the hang track alongside `video`/`audio`, and the MSF
//! track alongside `tracks`.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_with::base64::Base64;
use serde_with::{DurationMilliSeconds, serde_as};

use super::error::{Result, ensure};
use crate::catalog::hang::CatalogExt;
use hang::catalog::Reference;

/// The standalone SI PIDs we capture. Everything on a captured PID is carried,
/// whatever its `table_id`: the SDT PID also carries the BAT, the EIT PID carries
/// both now/next and the full schedule, and a table we've never heard of is exactly
/// as worth preserving as one we have.
///
/// TDT/TOT (0x0014) is proxied, not synthesized (#2914): EIT event times are
/// expressed on the source's clock, so a locally-minted time next to a relayed
/// schedule can disagree with it, and TOT's `local_time_offset` descriptors (DST
/// transitions, per-country offsets) are operator data an exporter cannot invent.
/// Each tick replaces the last on its latest-value slot, so staleness is bounded by
/// the source's own repetition interval plus path latency, the same class a TS
/// receiver already lives with.
pub(super) const SI_PIDS: &[u16] = &[
	0x0010, // NIT (network description)
	0x0011, // SDT and BAT (service and bouquet description)
	0x0012, // EIT (event information: now/next and schedule)
	0x0014, // TDT and TOT (time and local-time offset)
];

/// The DVB maximum repetition interval for a known `table_id` (ETSI TS 101 211).
///
/// Export treats the interval as an upper bound and repeats at half of it, not at
/// the source's observed cadence, which is a property of that multiplexer's bitrate
/// shaping and means nothing downstream. `None` for a table we don't recognize;
/// export then falls back to its PSI cadence, so an unknown table degrades to a safe
/// (fast) rate rather than being dropped. Keyed by `table_id` rather than PID because that is the granularity the
/// spec defines: the EIT PID alone carries tables wanting 2s and 30s.
pub(super) fn si_interval(table_id: u8) -> Option<Duration> {
	match table_id {
		// NIT actual/other.
		0x40..=0x41 => Some(Duration::from_secs(10)),
		// SDT actual.
		0x42 => Some(Duration::from_secs(2)),
		// SDT other.
		0x46 => Some(Duration::from_secs(10)),
		// BAT.
		0x4A => Some(Duration::from_secs(10)),
		// EIT now/next actual.
		0x4E => Some(Duration::from_secs(2)),
		// EIT now/next other.
		0x4F => Some(Duration::from_secs(10)),
		// EIT schedule actual.
		0x50..=0x5F => Some(Duration::from_secs(10)),
		// EIT schedule other.
		0x60..=0x6F => Some(Duration::from_secs(30)),
		// TDT and TOT.
		0x70 | 0x73 => Some(Duration::from_secs(30)),
		_ => None,
	}
}

/// The `mpegts` catalog section.
///
/// Omitted from the catalog when empty, so a broadcast that needs none of it stays
/// byte-identical to one without the extension. Reading refuses a section that names its
/// [`passthrough`](Self::passthrough) track in [`tracks`](Self::tracks) or [`si`](Self::si) too.
// `remote = "Self"` derives inherent (de)serializers, which the trait impls below wrap.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(remote = "Self", rename_all = "camelCase")]
#[non_exhaustive]
pub struct Mpegts {
	/// Per-track MPEG-TS info, keyed by MoQ track name. Media tracks record their
	/// PID and PMT descriptors; undecoded tracks add a [`Verbatim`] or [`PesPacket`]
	/// carriage record.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub tracks: BTreeMap<String, Track>,

	/// PMT program-level descriptors (`program_info`), carried verbatim. Export
	/// re-emits these; the SCTE-35 'CUEI' registration is derived when absent.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub program_descriptors: Vec<Descriptor>,

	/// Program identity from the PAT. Present only for a source that carries one (a TS
	/// input); omitted for media-only broadcasts, so export then synthesizes a minimal
	/// identity.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub program: Option<Program>,

	/// Standalone SI tables, keyed by the PID they ride on (0x0011 SDT, 0x0010 NIT,
	/// 0x0012 EIT, ...) and then by `table_id`. The section bytes themselves live on
	/// each entry's snapshot [track](SiEntry::track); the catalog only maps where they
	/// are and how often export must re-emit them. Export re-emits each entry's
	/// sections byte-for-byte on its PID, so the service name, provider, network, and
	/// EPG survive without anyone parsing them.
	///
	/// `table_id` is byte 0 of generic section syntax (ISO 13818-1), so the key is no
	/// less generic than the PID: which *ranges* mean what is a DVB convention, and
	/// none appears here.
	///
	/// JSON object keys are strings, so both keys are written in decimal (`"17"`)
	/// rather than as numbers. The catalog is parsed via `serde_json::Value`, which
	/// will not coerce a string key back to an integer on its own.
	///
	/// Reading also accepts the form every published moq-cli through 0.11 wrote,
	/// `{"17": {"interval": 2000, "sections": ["<base64>"]}}`: the sections inline
	/// under the PID with no `table_id` level. Those decode into one entry per
	/// `table_id` (byte 0 of each section) carrying its sections in
	/// `SiEntry::sections` and naming no track. Nothing writes that form:
	/// serializing such an entry fails rather than emit a dangling track reference.
	#[serde(
		default,
		skip_serializing_if = "BTreeMap::is_empty",
		serialize_with = "serialize_si",
		deserialize_with = "deserialize_si"
	)]
	pub si: BTreeMap<u16, BTreeMap<u8, SiEntry>>,

	/// The rate the PCR clock paces the whole multiplex at, in bits per second:
	/// every PID plus PSI plus null stuffing, measured between PCRs on import. Not a
	/// sum of elementary streams; each rendition's `bitrate` keeps its codec meaning.
	/// Absent until import has measured the source, and zero once measured as variable-rate,
	/// as a VBR or file-paced input is. An export of the full multiplex uses it to size its
	/// padding.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mux_rate: Option<u64>,

	/// The track carrying the multiplex whole, when a [`Passthrough`](super::Passthrough)
	/// publishes it rather than demultiplexing it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub passthrough: Option<PassthroughTrack>,
}

impl Serialize for Mpegts {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		Mpegts::serialize(self, serializer)
	}
}

impl<'de> Deserialize<'de> for Mpegts {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let mpegts = Mpegts::deserialize(deserializer)?;
		mpegts.validate().map_err(serde::de::Error::custom)?;
		Ok(mpegts)
	}
}

impl Mpegts {
	fn validate(&self) -> Result<()> {
		let pid = |pid: u16| -> Result<()> {
			ensure!((1..=8190).contains(&pid), "invalid MPEG-TS PID {pid}");
			Ok(())
		};
		if let Some(passthrough) = &self.passthrough {
			ensure!(
				!self.names(&passthrough.track),
				"the passthrough track '{}' is also described as a demultiplexed one",
				passthrough.track
			);
			if let Some(pcr) = passthrough.pcr_pid {
				pid(pcr)?;
			}
		}
		if let Some(program) = &self.program {
			pid(program.pmt_pid)?;
		}
		for &key in self.si.keys() {
			pid(key)?;
		}
		for (name, track) in &self.tracks {
			pid(track.pid)?;
			ensure!(
				track.verbatim.is_none() || track.pes_packet.is_none(),
				"mpegts track '{name}' names both verbatim and pesPacket carriage"
			);
		}
		Ok(())
	}

	/// Check the full snapshot before selecting a track or assigning PIDs, including
	/// snapshots supplied directly by a catalog stream without a JSON round trip.
	pub(super) fn validate_catalog<E>(&self, catalog: &hang::Catalog<E>, base: &moq_net::Path) -> Result<()> {
		self.validate()?;
		let undecoded = |name: &str| {
			self.tracks
				.get(name)
				.is_some_and(|track| track.verbatim.is_some() || track.pes_packet.is_some())
		};
		let check = |id: &str, config: &dyn Reference| -> Result<()> {
			// Export indexes both media and undecoded streams by ID.
			ensure!(
				!undecoded(id),
				"mpegts track '{id}' is also described as a media rendition"
			);
			if config
				.broadcast()
				.is_some_and(|path| base.try_resolve(path).as_ref() != Some(base))
			{
				return Ok(());
			}
			let name = config.track(id);
			ensure!(
				self.passthrough.as_ref().is_none_or(|pass| pass.track != name) && !undecoded(name),
				"mpegts track '{name}' is also described as a media rendition"
			);
			Ok(())
		};
		for (id, config) in &catalog.video.renditions {
			check(id, config)?;
		}
		for (id, config) in &catalog.audio.renditions {
			check(id, config)?;
		}
		for (id, config) in &catalog.text.renditions {
			check(id, config)?;
		}
		Ok(())
	}

	/// True when the section carries nothing, so it's omitted from the catalog.
	pub fn is_empty(&self) -> bool {
		self.tracks.is_empty()
			&& self.program_descriptors.is_empty()
			&& self.program.is_none()
			&& self.si.is_empty()
			&& self.mux_rate.is_none()
			&& self.passthrough.is_none()
	}

	/// Whether the section lists a track it carries itself: an undecoded stream, an SI table, or
	/// the passthrough.
	pub(crate) fn has_track(&self) -> bool {
		self.passthrough.is_some()
			|| self
				.tracks
				.values()
				.any(|track| track.verbatim.is_some() || track.pes_packet.is_some())
			|| self
				.si
				.values()
				.flat_map(BTreeMap::values)
				.any(|entry| !entry.track.is_empty())
	}

	/// The entry describing elementary stream `id`: a media rendition's is under the track it
	/// resolves to, an undecoded stream's under its own name.
	pub(super) fn recorded<E>(&self, catalog: &hang::Catalog<E>, id: &str) -> Option<&Track> {
		let video = catalog.video.renditions.get(id).map(|config| config.track(id));
		let audio = || catalog.audio.renditions.get(id).map(|config| config.track(id));
		self.tracks.get(video.or_else(audio).unwrap_or(id))
	}

	/// Whether `tracks` or `si` names `track`.
	fn names(&self, track: &str) -> bool {
		self.tracks.contains_key(track)
			|| self
				.si
				.values()
				.flat_map(BTreeMap::values)
				.any(|entry| entry.track == track)
	}
}

/// A transport stream carried whole, as one track of verbatim packets.
///
/// The track's objects are runs of whole 188-byte packets in source order, including PAT, PMT,
/// SI, and scrambled payloads. The section's [`mux_rate`](Mpegts::mux_rate) is measured over
/// every packet of the track.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct PassthroughTrack {
	/// The track carrying the packets, published in the same broadcast as the catalog.
	pub track: String,

	/// The PID to pace on. When absent, use the PCR PID in the first program's PMT.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub pcr_pid: Option<u16>,

	/// Whether every group starts at a random access point of the multiplex's video stream, or of
	/// its clock PID when it has none, so a subscriber can decode from the first object of any.
	///
	/// Only ever true for a single program with at most one video stream, not counting temporal
	/// video subsets (stream types 0x25 and 0x34), which share their base layer's random access
	/// points: programs or video streams sharing a clock can stagger their GOPs, leaving no
	/// packet that starts all of them.
	/// Always written; a reader treats it as false when absent.
	#[serde(default)]
	pub random_access: bool,
}

impl PassthroughTrack {
	/// A passthrough on `track`, with no random access promised.
	pub fn new(track: impl Into<String>) -> Self {
		Self {
			track: track.into(),
			pcr_pid: None,
			random_access: false,
		}
	}
}

/// Program identity, from the PAT.
///
/// The only part of the service layer we parse, because export has to: these three
/// values rebuild a PAT/PMT consistent with the SI tables carried on the tracks
/// [`SiEntry`] maps. Everything else about the program (its name, provider, type,
/// network) stays opaque bytes. Named for the MPEG concept rather than the DVB one: DVB calls
/// a program a service, but the same PAT fields carry an ATSC or ISDB stream too.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Program {
	/// Transport stream ID from the PAT, preserved so the rebuilt PAT stays
	/// consistent with the carried SI.
	pub transport_stream_id: u16,

	/// Program number from the PAT (the DVB service ID). Re-emitted as the PAT program
	/// number and the PMT `program_number`.
	pub program_number: u16,

	/// Original PMT PID from the PAT, preserved so PMT cross-references survive.
	pub pmt_pid: u16,
}

/// One standalone SI table's carriage: which track holds its sections, and how
/// often export must re-emit them.
///
/// The sections themselves ride the named snapshot track (see the `ts` module docs
/// for the track format), not the catalog, so a table revision republishes a small
/// track group instead of the whole catalog. Sections stay opaque: nothing here
/// parses a table, so an SDT, a BAT, an EPG, or a table we've never heard of all
/// round-trip the same way.
#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct SiEntry {
	/// Name of the snapshot track carrying this table's sections, on the same
	/// broadcast as the catalog. Each group is a complete snapshot of the table's
	/// current sections; a joiner reads only the newest group.
	pub track: String,

	/// Re-emit at least this often. A hint: import fills in the DVB maximum for the
	/// tables it recognizes, and export repeats at half of it. Absent for an unknown
	/// `table_id`, which export then re-emits on its own PSI cadence, so an unknown
	/// table degrades to a safe rate rather than being dropped.
	///
	/// Serialized as an integer number of milliseconds (sub-ms precision is truncated).
	#[serde_as(as = "Option<DurationMilliSeconds<u64>>")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub interval: Option<Duration>,

	/// The sections themselves, only for an entry read from the pre-`table_id`
	/// catalog form (see [`Mpegts::si`]): that form carried them inline, so there
	/// is no track to subscribe to and export re-emits these instead. Empty for an
	/// entry that names a track. Serializing an entry that carries them fails.
	#[serde(skip)]
	pub(crate) sections: Vec<Bytes>,
}

/// Encode [`Mpegts::si`] with both integer keys as decimal strings.
///
/// An entry carrying inline sections (see [`Mpegts::si`]) names no track, so
/// there is nothing faithful to write for it: serialization fails rather than
/// emit a dangling empty track reference.
fn serialize_si<S: serde::Serializer>(
	si: &BTreeMap<u16, BTreeMap<u8, SiEntry>>,
	serializer: S,
) -> Result<S::Ok, S::Error> {
	use serde::ser::{Error, SerializeMap};
	let mut map = serializer.serialize_map(Some(si.len()))?;
	for (pid, tables) in si {
		for entry in tables.values() {
			if !entry.sections.is_empty() {
				return Err(S::Error::custom(format!(
					"inline SI sections on PID {pid} name no track and cannot be serialized"
				)));
			}
		}
		let tables: BTreeMap<String, &SiEntry> = tables.iter().map(|(id, entry)| (id.to_string(), entry)).collect();
		map.serialize_entry(&pid.to_string(), &tables)?;
	}
	map.end()
}

/// Decode [`Mpegts::si`] in either form: the `table_id`-keyed map of track
/// references, or the pre-`table_id` inline form under the same PID keys.
fn deserialize_si<'de, D>(deserializer: D) -> Result<BTreeMap<u16, BTreeMap<u8, SiEntry>>, D::Error>
where
	D: serde::Deserializer<'de>,
{
	use serde::de::Error;

	/// The pre-`table_id` form of one PID's entry.
	#[serde_as]
	#[derive(Deserialize)]
	#[serde(rename_all = "camelCase", deny_unknown_fields)]
	struct Inline {
		#[serde_as(as = "Vec<Base64>")]
		sections: Vec<Bytes>,
		#[serde_as(as = "Option<DurationMilliSeconds<u64>>")]
		#[serde(default)]
		interval: Option<Duration>,
	}

	fn decimal<T: std::str::FromStr, E: Error>(key: &str) -> Result<T, E> {
		if key.starts_with('+') || (key.len() > 1 && key.starts_with('0')) {
			return Err(E::custom("non-canonical SI key"));
		}
		key.parse().map_err(|_| E::custom("invalid SI key"))
	}

	let raw: BTreeMap<String, serde_json::Value> = Deserialize::deserialize(deserializer)?;
	let mut si = BTreeMap::new();
	for (pid, value) in raw {
		let pid: u16 = decimal::<u16, D::Error>(&pid)?;
		let tables = if value.get("sections").is_some() {
			let inline: Inline = serde_json::from_value(value).map_err(D::Error::custom)?;
			let mut tables: BTreeMap<u8, SiEntry> = BTreeMap::new();
			for section in inline.sections {
				let Some(&table_id) = section.first() else {
					return Err(D::Error::custom(format!("empty SI section on PID {pid}")));
				};
				tables
					.entry(table_id)
					.or_insert_with(|| SiEntry {
						// The inline form's interval covered the whole PID; a table it
						// left unbounded gets the DVB maximum export would use anyway.
						interval: inline.interval.or_else(|| si_interval(table_id)),
						..Default::default()
					})
					.sections
					.push(section);
			}
			tables
		} else {
			let tables: BTreeMap<String, SiEntry> = serde_json::from_value(value).map_err(D::Error::custom)?;
			tables
				.into_iter()
				.map(|(table_id, entry)| Ok((decimal(&table_id)?, entry)))
				.collect::<Result<_, D::Error>>()?
		};
		si.insert(pid, tables);
	}
	Ok(si)
}

/// One track's MPEG-TS identity and signaling.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Track {
	/// Original MPEG-TS PID. Export prefers it so PID cross-references survive;
	/// tracks without an entry are renumbered.
	pub pid: u16,

	/// PMT ES-level descriptors (ISO-639 language, registration, ...), carried
	/// verbatim so they survive the round-trip.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub descriptors: Vec<Descriptor>,

	/// Present when the stream is carried as sections (not decoded into `video`/`audio`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub verbatim: Option<Verbatim>,

	/// Present when each frame is one whole PES packet, sent at its timestamp. An entry
	/// carries this or [`Self::verbatim`], never both.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pes_packet: Option<PesPacket>,
}

impl Track {
	/// A new media track entry (decoded; no verbatim carriage), recording its PID.
	pub fn new(pid: u16) -> Self {
		Self {
			pid,
			descriptors: Vec::new(),
			verbatim: None,
			pes_packet: None,
		}
	}
}

/// Carriage record for an undecoded elementary stream carried as complete sections.
///
/// Each frame includes the section header and CRC, timestamped at its first section byte
/// on the PCR-derived program clock, as for [`PesPacket`]. SCTE-35 splice times ride inside
/// the payload, shifted onto the catalog clock through `pts_adjustment`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Verbatim {
	/// Raw PMT `stream_type` to re-announce, including types the muxer does not recognize.
	pub stream_type: u8,

	/// How the verbatim payload is framed, so export knows how to repacketize it. Required:
	/// draft -00 let an absent one mean PES payloads, which nothing carries any more.
	pub framing: Framing,
}

impl Verbatim {
	/// A new verbatim carriage record of the given `stream_type` and `framing`.
	pub fn new(stream_type: u8, framing: Framing) -> Self {
		Self { stream_type, framing }
	}
}

/// Carriage record for an undecoded elementary stream whose frames are whole PES packets.
///
/// Each frame is one complete PES packet, start code through payload, with its PTS, DTS
/// and every other header field already on the catalog clock. Its timestamp is the
/// packet's placement: the program clock at its first byte, which export sends it at.
/// Each frame is a group of its own, except MPEG-1/2 video's, grouped from one sequence header
/// to the next. A member beside [`Verbatim`] rather than a [`Framing`], so a consumer that predates it
/// ignores the track instead of refusing the catalog.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct PesPacket {
	/// PMT `stream_type` to re-announce (0x06 private PES, ...). The `stream_id` rides
	/// in each packet.
	pub stream_type: u8,
}

impl PesPacket {
	/// A new whole-PES carriage record of the given `stream_type`.
	pub fn new(stream_type: u8) -> Self {
		Self { stream_type }
	}
}

/// How a verbatim stream's payload is framed on the wire, so export can repacketize it.
///
/// A PES stream rides [`PesPacket`] instead. The `"pes"` framing draft -00 defined is refused
/// rather than read as a section.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum Framing {
	/// Private sections (table_id + section_length framing). Each frame is one
	/// complete section. Used by SCTE-35 and other private-section signaling.
	#[default]
	Section,
}

/// One PMT descriptor, carried verbatim so language/registration/etc. survive the
/// round-trip without a per-descriptor parser.
#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
	/// The descriptor tag (e.g. 0x05 registration, 0x0A ISO-639 language).
	pub tag: u8,
	/// The descriptor body, base64-encoded in the catalog.
	#[serde_as(as = "Base64")]
	pub data: Bytes,
}

/// The application catalog extension carrying the `mpegts` section. Empty by
/// default, so the section is omitted until an MPEG-TS detail is recorded.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Ext {
	#[serde(default, skip_serializing_if = "Mpegts::is_empty")]
	/// MPEG-TS program, stream, and descriptor metadata.
	pub mpegts: Mpegts,
}

/// How an importer reaches the `mpegts` section of a catalog extension: [`Catalog::mpegts_mut`]
/// for one that carries it, or a function returning `None` for one that doesn't.
pub(crate) type Access<E> = fn(&mut E) -> Option<&mut Mpegts>;

/// An extension that can carry an `mpegts` catalog section.
///
/// Implement this for an application extension to compose MPEG-TS carriage with
/// additional sections.
pub trait Catalog: CatalogExt {
	/// The section to record MPEG-TS details into, or `None` for an extension that
	/// doesn't carry them.
	///
	/// Keep this stable per catalog: an importer samples support once at
	/// construction, so a result that flips between `Some` and `None` mid-stream
	/// would disable verbatim carriage or fail.
	fn mpegts_mut(&mut self) -> Option<&mut Mpegts>;
}

impl Catalog for () {
	fn mpegts_mut(&mut self) -> Option<&mut Mpegts> {
		None
	}
}

// The untyped passthrough carries no typed mpegts section (a TS importer driving an `Extra`
// catalog records verbatim streams as raw JSON sections, not the typed `Mpegts` view).
impl Catalog for crate::catalog::hang::Extra {
	fn mpegts_mut(&mut self) -> Option<&mut Mpegts> {
		None
	}
}

impl Catalog for Ext {
	fn mpegts_mut(&mut self) -> Option<&mut Mpegts> {
		Some(&mut self.mpegts)
	}
}

#[cfg(test)]
mod test {
	use super::*;

	#[test]
	fn mux_rate_alone_is_not_empty() {
		// The rate is the only field of a media-only CBR source, so it must keep the
		// section alive rather than be dropped with it.
		let mpegts = Mpegts {
			mux_rate: Some(2_500_000),
			..Default::default()
		};
		assert!(!mpegts.is_empty());
		let json = serde_json::to_string(&Ext { mpegts }).unwrap();
		assert_eq!(json, r#"{"mpegts":{"muxRate":2500000}}"#);
		// An absent rate is omitted, never `null`.
		assert_eq!(serde_json::to_string(&Ext::default()).unwrap(), "{}");
	}

	#[test]
	fn passthrough_roundtrip() {
		let mut passthrough = PassthroughTrack::new("0.m2ts");
		passthrough.random_access = true;
		let mpegts = Mpegts {
			passthrough: Some(passthrough),
			mux_rate: Some(2_499_999),
			..Default::default()
		};

		let json = serde_json::to_string(&Ext { mpegts: mpegts.clone() }).unwrap();
		assert_eq!(
			json,
			r#"{"mpegts":{"muxRate":2499999,"passthrough":{"track":"0.m2ts","randomAccess":true}}}"#
		);
		assert_eq!(serde_json::from_str::<Ext>(&json).unwrap().mpegts, mpegts);

		// `randomAccess` is always written, and read as false when absent.
		let json = serde_json::to_string(&PassthroughTrack::new("0.m2ts")).unwrap();
		assert_eq!(json, r#"{"track":"0.m2ts","randomAccess":false}"#);
		let read: PassthroughTrack = serde_json::from_str(r#"{"track":"0.m2ts"}"#).unwrap();
		assert_eq!(read, PassthroughTrack::new("0.m2ts"));
		serde_json::from_str::<PassthroughTrack>(r#"{"randomAccess":true}"#)
			.expect_err("a passthrough names its track");
	}

	/// A track is carried whole or demultiplexed, never both, while the two lanes of one source can
	/// share the section.
	#[test]
	fn a_passthrough_track_described_as_demultiplexed_is_refused() {
		let passthrough = r#""passthrough":{"track":"0.m2ts","randomAccess":true}"#;
		for other in [
			r#""tracks":{"0.m2ts":{"pid":256}}"#,
			r#""si":{"17":{"66":{"track":"0.m2ts"}}}"#,
		] {
			let json = format!("{{{passthrough},{other}}}");
			serde_json::from_str::<Mpegts>(&json).expect_err(&json);
		}

		let json = format!(
			r#"{{{passthrough},"tracks":{{"0.avc3":{{"pid":256}}}},"program":{{"transportStreamId":1,"programNumber":1,"pmtPid":4096}}}}"#
		);
		let mpegts: Mpegts = serde_json::from_str(&json).unwrap();
		assert_eq!(mpegts.passthrough.unwrap().track, "0.m2ts");
	}

	#[test]
	fn section_roundtrip() {
		let mut mpegts = Mpegts::default();
		// A media track: PID + a language descriptor, no verbatim carriage.
		mpegts.tracks.insert(
			"audio".to_string(),
			Track {
				pid: 0x101,
				descriptors: vec![Descriptor {
					tag: 0x0a,
					data: Bytes::from_static(b"eng\x00"),
				}],
				verbatim: None,
				pes_packet: None,
			},
		);
		// A verbatim SCTE-35 track.
		mpegts.tracks.insert(
			".scte35".to_string(),
			Track {
				pid: 0x102,
				descriptors: Vec::new(),
				verbatim: Some(Verbatim::new(0x86, Framing::Section)),
				pes_packet: None,
			},
		);
		// A whole-PES private data track.
		mpegts.tracks.insert(
			"0.ts".to_string(),
			Track {
				pid: 0x103,
				descriptors: Vec::new(),
				verbatim: None,
				pes_packet: Some(PesPacket::new(0x06)),
			},
		);
		mpegts.program_descriptors.push(Descriptor {
			tag: 0x05,
			data: Bytes::from_static(b"CUEI"),
		});
		mpegts.mux_rate = Some(2_500_000);

		let json = serde_json::to_string(&Ext { mpegts: mpegts.clone() }).unwrap();
		// Descriptor bytes are base64 ("CUEI" -> "Q1VFSQ==").
		assert!(json.contains("\"Q1VFSQ==\""), "descriptor data is base64: {json}");
		assert!(
			json.contains("\"muxRate\":2500000"),
			"mux rate is a bare integer: {json}"
		);
		assert!(
			json.contains("\"pesPacket\":{\"streamType\":6}"),
			"the whole-PES member is camelCase: {json}"
		);

		let parsed: Ext = serde_json::from_str(&json).unwrap();
		assert_eq!(parsed.mpegts, mpegts, "mpegts section round-trips");
	}

	#[test]
	fn program_and_si_roundtrip() {
		let entry = SiEntry {
			track: "0x0011-0x42.si".to_string(),
			interval: Some(Duration::from_secs(2)),
			..Default::default()
		};

		let mpegts = Mpegts {
			program: Some(Program {
				transport_stream_id: 0x1234,
				program_number: 1,
				pmt_pid: 0x0064,
				..Default::default()
			}),
			si: BTreeMap::from([(0x0011, BTreeMap::from([(0x42u8, entry)]))]),
			..Default::default()
		};
		assert!(!mpegts.is_empty(), "a program record is not empty");

		let json = serde_json::to_string(&Ext { mpegts: mpegts.clone() }).unwrap();
		assert!(json.contains("\"pmtPid\":100"), "identity stays structured: {json}");
		// Both keys are decimal strings, since JSON object keys are strings.
		assert!(json.contains("\"17\":"), "PID key written as a string: {json}");
		assert!(json.contains("\"66\":"), "table_id key written as a string: {json}");
		assert!(
			json.contains("\"track\":\"0x0011-0x42.si\""),
			"the entry names its track: {json}"
		);
		// Lock in the interval's wire shape: a bare integer number of milliseconds.
		// Without the `DurationMilliSeconds` adapter this regresses to serde's default
		// `{secs, nanos}` object.
		assert!(json.contains("\"interval\":2000"), "interval is bare millis: {json}");

		let parsed: Ext = serde_json::from_str(&json).unwrap();
		assert_eq!(parsed.mpegts, mpegts, "program and SI round-trip");
	}

	#[test]
	fn inline_si_form_is_read() {
		// The `mpegts` section moq-cli 0.11.0 publishes for an ffmpeg TS with an SDT:
		// the sections inline under the PID, no `table_id` level. Every published CLI
		// through 0.11 writes this, so a consumer that refuses it drops SRT/TS export
		// for every one of them.
		let json = r#"{
			"program": {"pmtPid": 4096, "programNumber": 1, "transportStreamId": 1},
			"si": {
				"17": {
					"interval": 2000,
					"sections": ["QvAlAAHBAAD/Af8AAfyAFEgSAQZGRm1wZWcJU2VydmljZTAxd3xDyg=="]
				}
			},
			"tracks": {"0.avc3": {"pid": 256}}
		}"#;
		let mpegts: Mpegts = serde_json::from_str(json).expect("the 0.11.0 form must decode");

		// The one SDT section keys itself by its table_id (0x42), carries its bytes
		// inline, keeps the PID's interval, and names no track.
		let sdt = &mpegts.si[&0x0011][&0x42];
		assert_eq!(sdt.track, "");
		assert_eq!(sdt.interval, Some(Duration::from_secs(2)));
		assert_eq!(sdt.sections.len(), 1);
		assert_eq!(sdt.sections[0][0], 0x42);
		assert_eq!(mpegts.si[&0x0011].len(), 1);

		// Two tables on one PID split into two entries, and a PID without an
		// interval falls back to the DVB maximum for each table it carries.
		let json = r#"{"si": {"18": {"sections": ["TgAB", "UAAB", "TgAC"]}}}"#;
		let mpegts: Mpegts = serde_json::from_str(json).unwrap();
		let eit = &mpegts.si[&0x0012];
		assert_eq!(eit.len(), 2);
		assert_eq!(eit[&0x4e].sections.len(), 2);
		assert_eq!(eit[&0x4e].interval, Some(Duration::from_secs(2)));
		assert_eq!(eit[&0x50].sections.len(), 1);
		assert_eq!(eit[&0x50].interval, Some(Duration::from_secs(10)));

		// The inline form never comes back out: an entry carrying sections names
		// no track, so serialization fails rather than emit a dangling reference.
		serde_json::to_string(&mpegts).expect_err("inline sections must not serialize");
	}

	#[test]
	fn track_backed_si_roundtrip_after_legacy_read() {
		// A catalog mixing the legacy inline form with a track-backed entry still
		// writes the track-backed half; only the entry naming no track is refused.
		let json = r#"{"si": {
			"17": {"sections": ["QvAlAAHBAAD/Af8AAfyAFEgSAQZGRm1wZWcJU2VydmljZTAxd3xDyg=="]},
			"18": {"78": {"track": "si/18/78", "interval": 2000}}
		}}"#;
		let mut mpegts: Mpegts = serde_json::from_str(json).unwrap();
		serde_json::to_string(&mpegts).expect_err("the inline entry must not serialize");
		mpegts.si.remove(&0x0011);
		let json = serde_json::to_string(&mpegts).unwrap();
		assert!(json.contains("\"si/18/78\""), "track-backed entry still writes: {json}");
		let parsed: Mpegts = serde_json::from_str(&json).unwrap();
		assert_eq!(parsed, mpegts);
	}

	#[test]
	fn unknown_framing_is_refused() {
		let json = r#"{
			"tracks": {
				"x.ts": {
					"pid": 500,
					"verbatim": { "streamType": 6, "framing": "future" }
				}
			}
		}"#;
		let err = serde_json::from_str::<Mpegts>(json).expect_err("unknown framing must fail");
		assert!(
			err.to_string().contains("future"),
			"error should name the unknown variant: {err}"
		);
	}

	/// Draft -00's PES framing, named or implied by an absent `framing`, is refused rather than
	/// read as a section: its frames are bare PES payloads, which nothing can re-emit faithfully.
	#[test]
	fn legacy_pes_framing_is_refused() {
		for verbatim in [
			r#"{ "streamType": 6, "framing": "pes", "streamId": 189 }"#,
			r#"{ "streamType": 6 }"#,
		] {
			let json = format!(r#"{{ "tracks": {{ "x.ts": {{ "pid": 500, "verbatim": {verbatim} }} }} }}"#);
			serde_json::from_str::<Mpegts>(&json).expect_err(&format!("{verbatim} must be refused"));
		}
	}

	#[test]
	fn invalid_si_pid_key_is_refused() {
		let json = r#"{ "si": { "not-a-pid": { "66": { "track": "si" } } } }"#;
		serde_json::from_str::<Mpegts>(json).expect_err("a non-integer SI PID key must fail");
	}

	#[test]
	fn mixed_si_forms_are_refused() {
		// `sections` alongside any other key would silently drop the new-form
		// entries: the inline reader ignores unknown keys without this.
		let json = r#"{ "si": { "17": {
			"sections": ["QvAlAAHBAAD/Af8AAfyAFEgSAQZGRm1wZWcJU2VydmljZTAxd3xDyg=="],
			"66": { "track": "si/17/66" }
		} } }"#;
		serde_json::from_str::<Mpegts>(json).expect_err("sections with a table_id entry must fail");
	}

	/// The `mpegts` section is not hang-only: the same JSON rides the MSF catalog track, so a
	/// broadcast demuxed from MPEG-TS can be re-muxed from either catalog.
	#[tokio::test(start_paused = true)]
	async fn section_rides_the_msf_catalog() {
		use crate::catalog::Stream as _;

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut producer = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
		)
		.unwrap();

		let mut guard = producer.modify(producer.next_timestamp()).unwrap();
		guard.ext.mpegts.program = Some(Program {
			transport_stream_id: 0x1234,
			program_number: 1,
			pmt_pid: 0x0064,
			..Default::default()
		});
		guard.ext.mpegts.tracks.insert(
			".ts".to_string(),
			Track {
				pid: 0x0102,
				descriptors: vec![Descriptor {
					tag: 0x05,
					data: Bytes::from_static(b"CUEI"),
				}],
				verbatim: Some(Verbatim::new(0x86, Framing::Section)),
				pes_packet: None,
			},
		);
		let expected = guard.ext.mpegts.clone();
		drop(guard);

		let mut consumer =
			crate::catalog::Consumer::<Ext>::new(&broadcast.consume(), crate::catalog::CatalogFormat::Msf)
				.await
				.unwrap();

		let catalog = consumer.next().await.unwrap().expect("catalog published").value;
		assert_eq!(
			catalog.ext.mpegts, expected,
			"the mpegts section survives the MSF track"
		);
	}
}
