//! Subscribe to an encoded audio track and decode it to raw PCM.
//!
//! The decode counterpart to [`encode`](crate::encode), and the mirror of
//! `moq-video`'s [`decode`](https://docs.rs/moq-video) module.
//!
//! Entry points, high to low level:
//! - [`Consumer`] subscribes to a track and hands back decoded
//!   [`Read`] events.
//! - [`Decoder`] decodes packets you supply (bring your own payloads) into
//!   [`Decoded`] interleaved `f32` samples.
//!
//! [`Options`] keeps subscription and output policy separate from the
//! lower-level decoder [`Config`], whose [`Backend`] picks the implementation: a
//! platform decoder first where one takes the track (AudioToolbox on macOS and
//! iOS; Media Foundation on Windows, for HE-AAC v1 and v2 signaled in the config
//! and AAC-LC with three or more channels), then software (libopus, PCM,
//! symphonia for mono and stereo AAC-LC, oxideav-aac for multichannel AAC-LC and
//! HE-AAC signaled in the config, and oxideav for AC-3 and E-AC-3).

mod backend;
mod backpressure;
mod consumer;
mod decoded;
mod decoder;
mod observer;

pub(crate) use backend::{Rejected, Submitted};
pub use backpressure::Backpressure;
pub use consumer::{Consumer, Delay, Options, Output, Prepared, Read, Start, Stats};
pub use decoded::Decoded;
pub use decoder::{Backend, Config, Decoder};

#[cfg(test)]
pub(crate) use consumer::tests::{create_spaced, link, origin};
