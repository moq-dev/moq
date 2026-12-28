//! Sliding-window JSON publishing over [`moq-net`](moq_net) tracks.
//!
//! A window is an ordered run of records the publisher appends to the back of and drops from the
//! front of. Unlike [`stream`](crate::stream), which preserves a log forever in one group, and
//! [`snapshot`](crate::snapshot), which keeps only the latest value, a window keeps a bounded
//! stretch of records and lets a reader join it at any point.
//!
//! # Why a log can't do this
//!
//! The obvious alternative is an append-only log that rolls its group and re-seeds the new one with
//! the records it still holds. That breaks the reader: re-seeded records are indistinguishable from
//! new ones, so a reader that was keeping up receives them twice. This mode exists to make the
//! restatement explicit, so a reader can tell "you already have these" from "here is another one".
//!
//! # On the wire
//!
//! The first frame of every group names the retained `offset` and a decodable `records` suffix. Its
//! optional `start` identifies the suffix when a checkpoint bound omits older records. Later frames
//! are tagged `push` and `pop` ops, positional against the group header.
//! Indices stop at 2^53 - 1, the largest integer represented exactly by both implementations.
//!
//! Trimming is therefore an op, not a group boundary. Dropping a record costs one small frame
//! instead of a roll that restates the whole window (and, on a
//! [compressed](moq_net::track::Info::compression) track, throws away the group's DEFLATE window).
//!
//! # Group boundaries are invisible
//!
//! The publisher rolls a group when a joiner wants a fresh one, exactly as
//! [`snapshot`](crate::snapshot) does: on a track created with a
//! [`refresh`](moq_net::track::Info::refresh) ratio, a subscriber joining once the open group's ops
//! outweigh that ratio times its header asks for one, and [`Producer::poll_refresh`] restates the
//! window in it. Otherwise a group runs to the frame and byte caps. A [`Consumer`] never surfaces a
//! roll: a header restating records a reader already has yields nothing, so however often the
//! publisher rolls, the reader sees one continuous stream of [`Event`]s.
//! [`Config::checkpoint_records`] bounds the suffix repeated on each roll for a long-lived
//! window.
//!
//! # What a reader is told
//!
//! The first header delivers its records together in [`Event::Checkpoint`], even when the first
//! write happens after the reader joins. An empty header delivers no records. Each subsequent
//! append yields [`Event::Push`], even when it opens a group.
//!
//! A reader catching up sees [`Event::Pop`] for records that left the window, then [`Event::Skip`]
//! for records it missed. If the header also adds records, or adds several records at once,
//! it delivers just the unseen suffix in one checkpoint. The consumer's `at` is the header time.
//!
//! # Choosing a layer
//!
//! [`Producer`] and [`Consumer`] own a track. [`Encoder`] and [`Decoder`] are the same logic
//! without it, for when something else is already in charge of the track; the encoder owns the
//! retained window and says where the group boundaries fall, and the decoder turns frames into
//! events.

pub mod consumer;
mod decoder;
mod encoder;
mod op;
pub mod producer;

#[cfg(test)]
mod properties;
#[cfg(test)]
mod rollover;

pub use consumer::Consumer;
pub use decoder::{Decoder, Event, Group};
pub use encoder::{Config, Encoded, Encoder, Pending};
pub use producer::{Finished, Producer};

#[cfg(test)]
use futures_util::FutureExt;

#[cfg(test)]
mod test;
