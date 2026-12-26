//! RTSP camera ingest for MoQ.
//!
//! Pulls an IP camera's H.264 or H.265 video and AAC audio over RTSP and publishes it into a
//! [`moq_net::broadcast::Producer`] the caller supplies, without re-encoding. RTP rides the
//! RTSP connection (TCP interleaved), so it crosses NAT and firewalls with the session it
//! already has: run it on the camera's network and the camera needs no inbound port.
//!
//! [`Client::pull`] pulls continuously by default. Enable [`Config::on_demand`] to probe once
//! for the catalog and release the camera between viewers. Each resume keeps the same tracks
//! and catalog clock. A server close, failure, timeline jump, or incompatible resume ends the
//! pull. After [`End::Jumped`], restart under a fresh identity with a fresh catalog. Two
//! sessions (say a camera's SD and HD URLs) can publish renditions of one broadcast by
//! sharing its catalog; each shifts onto the catalog's clock.
//! [`Client::pull_finished`] additionally returns finished rendition handles. Keep those handles
//! alive until after `catalog.finish()` so late subscribers still see the finished renditions.
//!
//! `moq import rtsp` in `moq-cli` wraps this with reconnect and a fresh identity per run.
//!
//! Pure Rust: RTSP and depacketizing come from [`retina`](https://docs.rs/retina).

#![warn(missing_docs)]

mod client;
mod error;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;

pub use client::{Client, Config, End, Finished};
pub use error::{Error, Result};
