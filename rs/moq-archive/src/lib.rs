//! Broadcast archives on any [`object_store::ObjectStore`].
//!
//! A [`Producer`] stores every track of one broadcast under a key prefix the host picks, and a
//! [`Consumer`] serves that prefix back as an ordinary `moq_net` broadcast. Callers that need runtime
//! dispatch supply `Arc<dyn ObjectStore>`; the archive API itself stays generic.
//!
//! # Layout
//!
//! A [`Producer`] writes, under its prefix:
//!
//! - `<track>/.info`: the track's properties as JSON, `{"version":2,"priority":0,"timescale":1000}`,
//!   written before its first object. `timescale` is absent on an untimed track. Properties never
//!   change for a track name. The source's max age is not stored: it bounds the live cache, not
//!   the archive.
//! - `<track>/<group>-<frame>`: an object, keyed by its first group's start and the index of its
//!   first frame within that group. Each field is 19 zero-padded decimal digits, so a sorted
//!   listing is content order; on a timed track a group's start is its time in the track's
//!   timescale, so the same listing answers time lookups, and there is no index object. A group
//!   may split between frames across objects, which the frame index keeps unique and ordered.
//!   Every object is written once. If the last frame already flushed when the group declares
//!   its end, a separate object contains only that end and takes the next unused frame index.
//! - `<track>/end`: the track's clean end, `{"finish":{"group":5,"frame":0}}` for that exclusive
//!   position. A track whose last run stopped without finishing has none, and a completed
//!   archive's replay ends it cleanly just past its newest stored group. A later run that
//!   continues the track deletes it first. It sorts after every object key, and DVR pruning never
//!   deletes it.
//! - `.skips/<track>/<seq>`: a write-once skip-only record, keyed by a 19-digit zero-padded
//!   sequence number in a sibling directory beside the tracks (since `<track>` percent-encodes
//!   `.` to `%2E`, `.skips` never collides with any track name, and `<track>/` stays media-only
//!   so live refreshes list only new media objects). A v3 writer flushes a batch when full, at the
//!   flush deadline or at track end. These are skips that cannot ride inline on a media object, like trailing
//!   skips with no following group yet, late skips whose neighboring media objects already
//!   flushed, and skips below a resumed continuation object.
//! - `.end`, empty: the broadcast ended and no track will be added. It is written after the
//!   track markers. Without it the archive is still growing, or its producer stopped early.
//!
//! Resuming needs read-after-write LIST consistency: before restarting a producer, ensure LIST
//! sees the preceding run's writes, or use a fresh prefix when you cannot. In particular,
//! finishing with media still invisible can seal the track before its last stored group.
//! The producer writes `.info`, objects and inferred ends create-only (`If-None-Match: *` on S3).
//! A collision with different stored content fails with [`Error::Conflict`] or a property mismatch,
//! instead of replacing it. On a store without conditional create, a host that guarantees its
//! producer is the prefix's only writer sets [`producer::Config::exclusive`] to write them with
//! plain PUTs instead.
//!
//! A host finishes a producer early with a [`producer::Finisher`]: the prefix then reads exactly
//! like one whose broadcast ended, each track's `end` just past its last stored frame or group
//! end, mid-group if need be. If the store refuses a track, the producer logs the error and
//! skips that track's `end` even on a requested finish. Other tracks continue recording.
//!
//! Under a store lifecycle rule that expires every object by its own age, a track's `.info`,
//! written once, would expire first while newer objects of its track remain.
//! [`producer::Config::info_refresh`] rewrites it and each track's newest object(s), byte for byte,
//! while the broadcast is recorded, so every track stays readable, an idle one included, while
//! older objects expire on schedule. A [`Consumer`] skips any track directory whose
//! `.info` is gone, serving the rest, and a producer's resume skips one too unless that run lists
//! the track while objects remain.
//!
//! A track holds up to one object of about 32 MiB in memory, and a producer records every track at
//! once. [`producer::budget`] limits what the producers of one process hold together.
//!
//! `<track>` is the track name percent-encoded as one segment: everything but `A-Z a-z 0-9 _ -`
//! is escaped with uppercase hex, so a name holding `/` stays one segment and none starts with
//! `.`. A reader refuses a segment that is not in this canonical form.
//!
//! An object is a table followed by every payload in order. Table fields are QUIC varints
//! except for the 64-bit big-endian end:
//!
//! ```text
//! Object {
//!   Version (i) = 2..=3,
//!   Frame Start (i),      // the first group's first frame index, or the next unused index
//!   Entry Count (i),
//!   Entry (..) ...,
//!   [Skip Count (i)],     // version 3+: count of disjoint, non-adjacent inline skip runs
//!   [Skip (..) ...],      // version 3+: upstream skip runs strictly below the last entry
//!   Payload (..),         // every frame's bytes, in table order
//! }
//!
//! Entry {
//!   Group Start (i),      // absolute for the first entry, then current - previous - 1
//!   End Present (i),      // 0 or 1
//!   [End (64)],           // absolute exclusive presentation end, in the track's units
//!   Frame Count (i),      // 0 only in an end-only object
//!   Frame (..) ...,
//! }
//!
//! Frame {
//!   [Timestamp (i)],      // absolute, exactly when the track's .info declares a timescale
//!   Length (i),
//! }
//!
//! Skip {
//!   Start (i),            // absolute for the first run, then current.start - previous.end - 1
//!   Count (i),            // run.end - run.start - 1 (at least one skipped key)
//! }
//!
//! SkipRecord {
//!   Version (i) = 3,
//!   Skip Count (i),       // >= 1
//!   Skip (..) ...,
//! }
//! ```
//!
//! An end-only object has one entry with a declared end and a nonzero Frame Start. In version 3,
//! a continuation or end-only object (`Frame Start > 0`) carries no inline skip runs at or below
//! its first entry's group start.
//!
//! Track `.info` version 2 is independent of the binary object version. JSON readers ignore
//! unknown members, so writers can add members that readers can safely skip.
//! Additions to the binary layout take a new per-object version. Readers decode versions `2..=3`
//! and reject versions outside that range with [`Error::Version`]. Producers write [`VERSION`]
//! (`3`), which `moq-archive` releases before 0.0.30 cannot read.
//!
//! Replay answers a key the archive holds no group for the same live and later when version 3
//! objects bound it: skipped when an inline run or a `.skips/` record covers it, and not found
//! otherwise. A version 2 object records no skips, so a hole it bounds, including one between the
//! last version 2 and first version 3 object of a track recorded across the switch, reads as
//! skipped live and not found from history, as it did before version 3.
//!
//! An archive records stream tracks only. A datagram track is live-only, so a broadcast's
//! archive holds none of its datagram tracks.

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

pub mod consumer;
mod error;
/// Test support for the `fuzz/` harness: the target body and its seeds.
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
/// The `.info` object holding a track's immutable properties.
pub mod info;
mod layout;
#[cfg(test)]
mod mock;
mod path;
pub mod producer;
/// The object store and key prefix an archive lives under.
mod store;

pub use consumer::Consumer;
pub use error::{Error, Result};
pub use info::Info;
pub use producer::Producer;
pub use store::Store;

/// The binary object version producers write.
pub const VERSION: u64 = 3;

/// Largest group start, frame index, or frame timestamp the format allows (`2^53 - 1`).
pub const ID_MAX: u64 = (1 << 53) - 1;

/// Decimal width of each object key field.
pub(crate) const ID_WIDTH: usize = 19;
