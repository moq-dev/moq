//! The counters [`Export::stats`](super::Export::stats) returns.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

fn is_zero(value: &u64) -> bool {
	*value == 0
}

/// What an fMP4 export has written, one row per track it wrote samples for.
///
/// Take one with [`Export::stats`](super::Export::stats) or
/// [`mp4::Export::stats`](crate::container::mp4::Export::stats). Counts are cumulative and
/// cover only fragments the fMP4 export handed out, so media read but still buffered is not
/// counted. Once an export fails, its counts are no longer meaningful.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[non_exhaustive]
pub struct Export {
	/// One row per output track, keyed and ordered by its `tkhd` track id.
	pub tracks: BTreeMap<u32, Track>,
}

/// What one output track has written.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[non_exhaustive]
pub struct Track {
	/// The catalog rendition most recently written to this track. A rendition that continues
	/// a failed or departed one writes under its declared track, so this name can change.
	pub rendition: String,
	/// Samples written: frames carried in the fragments handed to the caller.
	#[serde(skip_serializing_if = "is_zero")]
	pub samples: u64,
}
