//! JSON publishing over [`moq-net`](moq_net) tracks, in three modes:
//!
//! - [`snapshot`]: **lossy**. One JSON value updated over time; `next` yields states in order,
//!   while `latest` skips to the newest state. Superseded groups are lost.
//! - [`stream`]: **lossless**. An ordered append-log of self-contained records; every record is
//!   preserved and delivered in order, nothing is ever superseded.
//! - [`window`]: **bounded**. An ordered run of records appended to the back and dropped from the
//!   front, which a reader can join at any point.
//!
//! Pick [`snapshot`] when consumers care about "what is the value now" (a catalog, a status
//! document), [`stream`] when they care about every record of an unbounded log, and [`window`] when
//! the publisher retires old records and a late reader should start from what is still retained.
//!
//! Every consumer takes a [`track::Consumer`](moq_net::track::Consumer) and subscribes itself, with
//! the `subscription` in its config. `update` retunes it, and `info` waits for it to resolve.
//!
//! Each mode comes in two layers. `Producer`/`Consumer` own a [`moq_net`] track and manage its
//! groups. `Encoder`/`Decoder` are the same logic without the track: values in, frame payloads out
//! (and back), with the encoder saying where the group boundaries fall. Reach for the codec layer
//! when something else already owns the track, such as a `moq_mux::container::Producer` also
//! managing a timeline and a catalog estimate.
//!
//! Each `poll_*` method has an `async fn` that awaits it, such as `next`, `latest`, and `refresh`.

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

mod diff;
/// Test support for the `fuzz/` harness: the target body and its seeds.
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
mod merge;
#[cfg(test)]
mod on_demand;
#[cfg(test)]
mod property;
mod refresh;
pub mod snapshot;
mod state;
pub mod stream;
mod strict;
mod timed;
mod track;
pub mod window;

pub use timed::Timed;

// Reads take `&mut self`, so their reused key buffers must not cost a reader its `Sync`.
const _: () = {
	const fn assert_sync<T: Sync>() {}
	assert_sync::<stream::Consumer<serde_json::Value>>();
	assert_sync::<stream::Decoder<serde_json::Value>>();
	assert_sync::<window::Consumer<serde_json::Value>>();
	assert_sync::<window::Decoder<serde_json::Value>>();
	assert_sync::<window::Group<'static, serde_json::Value>>();
	assert_sync::<snapshot::Consumer<serde_json::Value>>();
	assert_sync::<snapshot::Decoder<serde_json::Value>>();
};

/// Test support for the codec bench, enabled by the `bench` feature: the merge-patch diff.
#[cfg(feature = "bench")]
pub mod bench {
	pub use crate::diff::{Diff, diff};
}

/// The most a frame, or a group's frames together, may hold: 32 MiB, which moq-net's group cache
/// also holds, so a larger frame is refused before it is written.
pub(crate) const MAX_GROUP_BYTES: u64 = 32 * 1024 * 1024;

/// Whether a group whose first frame is at `timestamp`, rescaled to `track`, would start past
/// every group on `track`, which a new group must: two groups never share a start. A timed group
/// starts at its first frame's time, and a scale-less one at the key its unscaled timestamp names.
pub(crate) fn starts_past(track: &moq_net::track::Producer, timestamp: moq_net::Timestamp) -> bool {
	track.largest().is_none_or(|largest| timestamp.value() > largest.group)
}

/// `timestamp` for a frame of `group`: a scale-less track's frames carry their group's key, so a
/// frame appended to an open group carries that group's key, whatever key the caller named.
pub(crate) fn frame_time(group: &moq_net::group::Producer, timestamp: moq_net::Timestamp) -> moq_net::Timestamp {
	match timestamp.scale() {
		Some(_) => timestamp,
		None => moq_net::Timestamp::unscaled(group.start),
	}
}

/// Finish a track's last group whole: at its latest frame, or just past its key on a scale-less track.
pub(crate) fn finish_last(
	group: moq_net::group::Producer,
) -> std::result::Result<moq_net::group::Finished, moq_net::Error> {
	let end = group.latest().map_or(group.start + 1, |latest| latest.value());
	group.finish_at(end)
}

/// Errors produced while publishing or consuming JSON.
#[derive(thiserror::Error, Debug, Clone)]
#[non_exhaustive]
pub enum Error {
	/// An error from the underlying track.
	#[error(transparent)]
	Net(#[from] moq_net::Error),

	/// A value failed to serialize, deserialize, or apply as a merge patch.
	///
	/// Stored as a string since [`serde_json::Error`] is not [`Clone`].
	#[error("json: {0}")]
	Json(String),

	/// A merge patch arrived with no snapshot to apply it to.
	///
	/// Every group opens with a full snapshot, so this means frames reached
	/// [`snapshot::Decoder`] out of order, or a group's first frame was routed as a delta.
	#[error("delta before snapshot")]
	MissingSnapshot,

	/// A [`stream`] track carried a second group, which a lossless log cannot do.
	///
	/// A stream is a single group by construction: a publisher that cannot write a record ends the
	/// track rather than rolling. A second group therefore means the records that would have
	/// completed the first one are gone, so the read fails instead of presenting the remainder as
	/// a continuous log.
	#[error("stream rolled to a second group")]
	Rolled,

	/// A decoded frame or reconstructed snapshot exceeded its configured byte budget.
	#[error("decoded JSON exceeded {0} bytes")]
	TooLarge(usize),

	/// A value being encoded or a frame being decoded repeated a key within one JSON object, which
	/// parsers resolve differently.
	#[error("duplicate JSON object key")]
	DuplicateKey,
}

impl From<serde_json::Error> for Error {
	fn from(err: serde_json::Error) -> Self {
		Error::Json(err.to_string())
	}
}

/// A [`Result`](std::result::Result) using this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
