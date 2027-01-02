/// Errors from encoding, decoding, or storing recording objects.
#[derive(thiserror::Error, Debug, Clone)]
#[non_exhaustive]
pub enum Error {
	/// The backing object store failed.
	#[error("object store: {0}")]
	Store(String),

	/// No object exists at this key.
	#[error("not found: {0}")]
	NotFound(String),

	/// The version of a stored object or track's `.info` is unsupported.
	#[error("unsupported archive version {0}")]
	Version(u64),

	/// A sequence, frame index, or timestamp is outside 0 through 2^53 - 1.
	#[error("{0} exceeds the recording id range")]
	Id(u64),

	/// `.info` timescale is not in 1 through 2^53 - 1.
	#[error("timescale {0} is outside 1..=9007199254740991")]
	Timescale(u64),

	/// An existing `.info` has a different priority.
	#[error("priority {existing} does not match {intended}")]
	Priority {
		/// The priority already recorded.
		existing: i8,
		/// The priority the caller wanted to record.
		intended: i8,
	},

	/// An existing `.info` has a different timescale, `None` when untimed.
	#[error("timescale {existing:?} does not match {intended:?}")]
	TimescaleMismatch {
		/// The timescale already recorded.
		existing: Option<moq_net::Timescale>,
		/// The timescale the caller wanted to record.
		intended: Option<moq_net::Timescale>,
	},

	/// The object has no groups.
	#[error("empty object")]
	Empty,

	/// Group sequences are not strictly ascending.
	#[error("group sequences are not strictly ascending")]
	Sequence,

	/// The binary table is truncated, overlapping, gapped, or out of range.
	#[error("malformed table")]
	Table,

	/// Arithmetic overflowed while encoding or decoding.
	#[error("overflow")]
	Overflow,

	/// The track name is empty or its encoding is not canonical.
	#[error("invalid track name")]
	Track,

	/// An object path is not a recording key.
	#[error("invalid path: {0}")]
	Path(String),

	/// A create collided with different object bytes.
	#[error("conflicting object: {0}")]
	Conflict(String),

	/// `.info` JSON is malformed.
	#[error("json: {0}")]
	Json(String),

	/// Serving the archive on its broadcast failed.
	#[error("moq: {0}")]
	Moq(#[from] moq_net::Error),

	/// A frame's timestamp does not match its track: missing on a timed track, or present on an
	/// untimed one.
	#[error("frame timing does not match the track")]
	Timing,

	/// Reading the recording input failed, or a local finish interrupted its resume.
	#[error("{0}")]
	Source(String),

	/// [`producer::Config::info_refresh`](crate::producer::Config::info_refresh) is zero, which
	/// would rewrite without pause.
	#[error("info refresh interval is zero")]
	InfoRefresh,

	/// A share of a [`producer::budget::Limits`](crate::producer::budget::Limits) is below
	/// [`MIN`](crate::producer::budget::MIN), so it could never admit the largest object.
	#[error("a budget share of {0} bytes is below the {min} byte minimum", min = crate::producer::budget::MIN)]
	Budget(u64),
}

impl From<object_store::Error> for Error {
	fn from(err: object_store::Error) -> Self {
		match err {
			object_store::Error::NotFound { path, .. } => Self::NotFound(path),
			other => Self::Store(other.to_string()),
		}
	}
}

impl From<serde_json::Error> for Error {
	fn from(err: serde_json::Error) -> Self {
		Self::Json(err.to_string())
	}
}

/// A [`Result`](std::result::Result) using this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
