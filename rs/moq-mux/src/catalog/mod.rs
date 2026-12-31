//! Catalog publish/subscribe.
//!
//! The catalog is a JSON document listing every track in a broadcast:
//! its codec, container, dimensions, and any decoder configuration the
//! subscriber needs. Two encodings coexist on every broadcast:
//!
//! - [`hang`] is hang's original shape, served on the `catalog.json` track.
//! - [`msf`] is the IETF-proposed alternative, served on the `catalog` track.
//!
//! Publishing through [`Producer`] writes both tracks together;
//! subscribers pick one based on the broadcast's filename suffix. See
//! [`CatalogFormat`] for the suffix-to-format mapping. The producer is
//! generic over an application extension `E` (see [`hang::CatalogExt`]),
//! defaulting to `()` for media-only catalogs.
//!
//! On the consume side, [`Consumer`] is the unified entry point: it
//! subscribes to whichever catalog track `format` advertises and yields
//! [`Catalog<E>`](hang::Catalog) snapshots. Wrap it with [`Select`] (driven by a
//! [`select::Broadcast`](crate::select::Broadcast)) to narrow the set before
//! handing it to an exporter; both also implement [`Stream`] so they compose
//! either direction.

pub mod hang;
pub mod msf;

mod claim;
mod consumer;
mod data;
mod entry;
mod estimate;
mod format;
mod history;
pub(crate) mod interval;
#[cfg(test)]
mod limits_test;
mod producer;
mod retained;
#[cfg(test)]
mod retained_test;
pub(crate) mod schedule;
mod select;
mod stream;
mod timebase;
pub(crate) mod tracks;
mod wait;
#[cfg(test)]
mod wait_test;
mod window;

pub(crate) use crate::hold::Kept;
pub(crate) use claim::Claim;
pub use consumer::Consumer;
pub use consumer::Subscribing;
pub use data::IntoRendition;
pub(crate) use data::Listing;
pub use entry::Entry;
pub use estimate::Estimate;
pub(crate) use estimate::Estimator;
pub use format::*;
pub use history::History;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) use producer::to_msf;
pub(crate) use producer::{Batch, Change, MAX_RENDITIONS};
pub use producer::{Config, Guard, Producer};
pub use select::Select;
pub use stream::Stream;
pub(crate) use timebase::Offset;
pub use timebase::Timebase;
pub(crate) use tracks::{AudioTrack, Rendition, VideoTrack};
pub use tracks::{Published, RenditionConfig, Reserved, VideoHint};
pub use window::Window;
pub(crate) use window::{Clip, Reach, Span, unwindowed};
