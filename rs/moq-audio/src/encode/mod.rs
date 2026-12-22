//! Encode raw PCM and publish it as a moq audio track.
//!
//! The output codec is selected via [`Codec`], and the implementation behind it
//! via [`Backend`]: a platform encoder when the host has one, software otherwise.
//! [`Kind`] says what the audio carries, so Opus tunes for voice or music.
//! AAC encodes in software only on hosts with no platform encoder, such as Linux.
//!
//! Entry points, high to low level:
//! - `publish_capture` publishes an independent capture consumer.
//!   Requires the `capture` feature.
//! - [`Encoder`] encodes raw PCM you supply into [`Encoded`] packets, and
//!   [`Producer`] publishes them (bring your own PCM).
//! - [`Producer`] alone publishes PCM you hand it, encoding as it goes.
//!
//! [`Input`] declares the source PCM while [`Config`] describes exactly what
//! the codec accepts. [`Options`] combines that config with publication policy.
//!
//! `publish_capture` is unlinked above because it only exists with the `capture`
//! feature, so a default-feature rustdoc build has nothing to link to.

mod backend;
mod backlog;
mod drift;
mod encoded;
mod encoder;
mod producer;

#[cfg(feature = "capture")]
mod capture;

pub use encoded::Encoded;
pub use encoder::{Backend, Codec, Config, Encoder, Finish, Input, Kind};
pub use producer::{Clock, Finished, Opened, Options, Producer};

#[cfg(feature = "capture")]
pub use capture::{Capture, Driver, PacketWrite, Publication, State, Stats, Status, publish_capture};
