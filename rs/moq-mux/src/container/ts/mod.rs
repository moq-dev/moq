//! MPEG-TS (transport stream).
//!
//! An interchange format only, not a wire format: [`Import`] demuxes a TS byte
//! stream into a broadcast and [`Export`] muxes a broadcast back into TS. The
//! codec layer (H.264/H.265/AAC, plus the legacy MP2/AC-3/E-AC-3 parsers) does
//! the elementary-stream parsing; this module only handles PAT/PMT/PES framing,
//! PTS, and ADTS framing for AAC.
//!
//! Elementary streams we don't decode (SCTE-35, teletext, DVB subtitles, private
//! data, ...) are carried verbatim, one MoQ track per PID, described in the
//! [`Mpegts`] catalog section. SCTE-35 is just one such stream (`stream_type` 0x86).
//! The service layer rides alongside: the transport/service identity as a
//! [`Program`] record, and the standalone SI tables (SDT, NIT, EIT, ...) as opaque
//! sections on per-`(PID, table_id)` snapshot tracks mapped by [`SiEntry`] and
//! re-emitted on their original PIDs, so the service name, provider, network, and
//! EPG survive the round-trip without anything parsing them. Each SI track group is
//! a complete snapshot (one frame per sub-table, sections concatenated verbatim);
//! frames apply in order with later-wins by sub-table identity, and a joiner reads
//! only the newest group.
//!
//! [`Passthrough`] is the other shape: it publishes the multiplex whole, every packet
//! verbatim on one track named by [`Mpegts::passthrough`], for what
//! demultiplexing cannot carry (TS-level scrambling, PSI and SI as authored), and
//! [`Release`] writes that track back out on a fixed delay. A [`Follower`] carries either
//! across its broadcast's returns and replacements.

use crate::codec::aac::adts;
mod damage;
mod demux;
mod error;
mod export;
mod follower;
mod health;
mod import;
mod mux_rate;
pub mod passthrough;
pub mod programs;
mod psi;
mod release;
mod release_clock;
pub mod republish;
pub mod rtp;
mod schedule;
mod seam;
mod si;
mod step;
mod unclaimed;

// The `mpegts` catalog section (per-track PID + descriptors plus verbatim carriage
// of undecoded elementary streams) and the `Catalog` capability, re-exported flat so
// they read as `ts::Catalog`, `ts::Mpegts`, ... instead of stuttering under `catalog`.
mod catalog;
pub(crate) use catalog::Access;

pub use catalog::{
	Catalog, Descriptor, Ext, Framing, Mpegts, PassthroughTrack, PesPacket, Program, SiEntry, Track, Verbatim,
};
pub use error::Error;
pub use export::{Export, TrackFilter, TrackKind};
pub use follower::{Followed, Follower};
pub use import::*;
pub use passthrough::Passthrough;
pub use programs::Programs;
pub use release::Release;
pub use republish::{Republish, Republished};
use step::Restart;
pub use step::Step;

pub mod stats;

#[cfg(test)]
mod audio_test;
#[cfg(test)]
mod export_test;
#[cfg(test)]
mod export_timing_test;
#[cfg(test)]
mod fixture;
#[cfg(test)]
mod import_test;
#[cfg(test)]
mod oracle;
#[cfg(test)]
mod passthrough_test;
#[cfg(test)]
mod pat_test;
#[cfg(test)]
mod pes_packet_test;
#[cfg(test)]
mod recovery_test;
#[cfg(test)]
mod release_test;
#[cfg(test)]
mod revision_test;
#[cfg(test)]
mod routes_test;
#[cfg(test)]
mod rtp_test;
#[cfg(test)]
mod seam_test;
#[cfg(test)]
mod si_test;
#[cfg(test)]
mod step_test;
