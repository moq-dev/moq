//! End-to-end encryption for MoQ groups, datagrams, and track names.
//!
//! Implements profile `moq-e2ee-01` from [draft-lcurley-moq-e2ee]. Relays forward ciphertext;
//! content keys never enter `moq-net`, and nothing on the wire says a track is encrypted.
//!
//! [draft-lcurley-moq-e2ee]: https://datatracker.ietf.org/doc/draft-lcurley-moq-e2ee/
//!
//! A [`Credential`] is what the application distributes out of band. A publisher binds it to a
//! semantic broadcast name and its instance with [`Credential::produce`], announces its route at
//! [`Credential::path`] under the generation's [`instance`](generation::Producer::instance), and
//! wraps its `moq-net` broadcast in a [`broadcast::Producer`]. A subscriber follows the path,
//! binds the identity of the route it resolved with [`Credential::consume`], and wraps the
//! broadcast in a [`broadcast::Consumer`]. Both sides name tracks by their semantic names; only
//! the derived physical names reach `moq-net`.
//!
//! An application that holds a single track under a name both ends agree on protects it with
//! [`generation::Producer::produce`] and reads it with [`generation::Consumer::consume`], without
//! a broadcast wrapper choosing its name.
//!
//! Every group has a key of its own and every run of `2^16` datagram timestamps shares one, so
//! a broadcast never runs a key out.
//!
//! AES-128-GCM is inline and synchronous: a 1 KiB frame costs a few microseconds on one core,
//! key derivation included (see the `protect` bench), so there is no async encryption pump.
//!
//! The `poll_*` methods are always available. Enable the `async` feature for their generated
//! async wrappers (such as `read_frame` and `recv_group`); it is off by default.

#![warn(missing_docs)]
#![expect(deprecated, reason = "0.23 deletes this crate instead of migrating it")]

pub mod broadcast;
pub mod credential;
pub mod datagram;
pub mod generation;
pub mod group;
pub mod track;

mod error;
mod key;
mod limits;
mod name;
mod profile;
mod protect;
mod terminal;
mod window;

pub use credential::Credential;
pub use error::{Error, Result};
pub use limits::{MAX_DATAGRAM_PLAINTEXT, MAX_GROUPED_PLAINTEXT, SECRET_LEN};
pub use name::Name;
pub use profile::Profile;

#[cfg(test)]
mod tests;
