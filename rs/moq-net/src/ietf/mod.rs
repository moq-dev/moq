//! An implementation of the IETF MoQ specification.
//!
//! Not all features are supported; just to provide compatibility with the crate API.
//!
//! You should not use this module directly; see [crate] for the high-level API.

#[macro_use]
mod parameters;
pub mod active_count;
pub mod cluster;
mod control;
mod datagram;
pub(crate) mod error;
mod fetch;
mod filter;
pub(crate) mod flate;
mod goaway;
mod group;
pub mod hidden;
mod location;
pub mod message;
pub(crate) mod namespace;
pub(crate) mod object;
pub mod peer;
mod priority;
pub(crate) mod properties;
mod publish;
mod publish_namespace;
mod publisher;
mod request;
mod request_stream;
mod request_update;
mod session;
pub mod solicit;
mod subscribe;
mod subscribe_namespace;
mod subscribe_tracks;
mod subscriber;
pub(crate) mod token;
mod track;
mod version;

use control::Control;
pub use datagram::*;
pub use fetch::*;
pub use filter::*;
pub use goaway::*;
pub use group::*;
pub use location::*;
pub use message::{Body, Message};
pub use parameters::*;
pub use properties::Properties;
pub use publish::*;
pub use publish_namespace::*;
use publisher::*;
pub use request::*;
pub use session::*;
pub use subscribe::*;
pub use subscribe_namespace::*;
pub use subscribe_tracks::*;
use subscriber::*;
// The fuzz harness drives a subgroup stream's ingest directly.
pub use track::*;
pub use version::Version;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) use {
	request_stream::{Framed, NamespaceUpdate, Next, Update},
	subscriber::GroupIngest,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod registry;
