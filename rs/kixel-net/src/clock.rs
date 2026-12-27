//! Caller-supplied time for protocol and model drivers.
//!
//! Drivers take the current [`Instant`] on every poll and never read a clock, but for the wall
//! time a [`Grant`](crate::auth::Grant) that expires is held to, and the instant by which a switch
//! dates that an end had no room.

pub use kio::clock::{Deadline, Deadlines, Instant};

/// The protocol epoch, 2020-01-01T00:00:00Z: wall times on the wire count from it.
///
/// Counting from 50 years after the Unix epoch keeps a millisecond count about 1.5e12
/// smaller, trimming a byte or two off its varint.
pub const EPOCH: kio::clock::Wall = kio::clock::Wall::from_unix_secs(1_577_836_800);
