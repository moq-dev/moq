//! Hang catalog.
//!
//! A JSON document listing every track in a broadcast, republished on the `catalog.json` track
//! whenever a track is added, removed, or reconfigured. `Consumer` reads the hang track; the
//! shared [`Producer`](crate::catalog::Producer) writes it (alongside MSF). [`Wire`] is the
//! runtime-dispatched wire-format type built from a catalog entry, suitable for use with
//! [`Consumer<C>`](crate::container::Consumer) and [`Producer<C>`](crate::container::Producer).

mod consumer;
mod container;
#[cfg(test)]
mod ext;

pub(crate) use consumer::Consumer;
pub use container::Wire;
pub(crate) use container::{supported, supported_text};
pub use hang::Catalog;
pub use hang::catalog::{CatalogExt, Extra};
