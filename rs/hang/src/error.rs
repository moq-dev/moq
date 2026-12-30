/// Error types for the hang media library.
///
/// This enum represents all possible errors that can occur when working with
/// hang media streams, codecs, and containers.
#[derive(Debug, thiserror::Error, Clone)]
#[non_exhaustive]
pub enum Error {
	/// An error from the underlying MoQ transport layer.
	#[error("moq error: {0}")]
	Moq(#[from] moq_net::Error),

	/// JSON serialization/deserialization error.
	#[error("json error: {0}")]
	Json(String),

	/// A catalog uses one rendition ID for both a video and an audio rendition.
	#[error("catalog rendition ID is both video and audio: {0}")]
	DuplicateRendition(String),

	/// A catalog's JSON is over this many bytes, the most any reader accepts.
	#[error("catalog JSON exceeds {0} bytes")]
	TooLarge(usize),

	/// A catalog lists more than this many renditions, the most any reader accepts.
	///
	/// Counted across video, audio, text, and thumbnails. Includes are counted
	/// [separately](Self::TooManyIncludes), since each names a catalog of its own.
	#[error("catalog lists more than {0} renditions")]
	TooManyRenditions(usize),

	/// A catalog lists more than this many includes, the most any reader accepts.
	#[error("catalog lists more than {0} includes")]
	TooManyIncludes(usize),

	/// A catalog needs a newer moq-hang draft than this reader implements.
	#[error("unsupported catalog version {0}: upgrade to read it")]
	UnsupportedVersion(u64),

	/// A catalog or composition broadcast reference escapes its root.
	#[error("broadcast reference escapes the root: {0}")]
	EscapingBroadcast(String),

	/// The specified codec is invalid or malformed.
	#[error("invalid codec")]
	InvalidCodec,

	/// The timestamp is too large.
	#[error("timestamp overflow")]
	TimestampOverflow(#[from] moq_net::TimeOverflow),

	/// A track with this name already exists in the catalog.
	#[error("duplicate track: {0}")]
	Duplicate(String),

	/// A catalog timescale is zero, so no timestamp can be expressed in it.
	#[error("invalid timescale: {0}")]
	InvalidTimescale(u64),

	/// A rendition's exclusive presentation end precedes its inclusive start.
	#[error("rendition end {end} precedes start {start}")]
	InvalidRenditionWindow {
		/// Inclusive window start.
		start: u64,
		/// Exclusive window end.
		end: u64,
	},

	/// A catalog wall-clock value is outside the JSON-safe integer range.
	#[error("invalid wall clock: {0}")]
	InvalidWall(u64),

	/// The shared video rotation is not a finite number.
	#[error("video rotation must be finite")]
	InvalidVideoRotation,

	/// An equirectangular video's field of view is outside (0, 360] degrees.
	#[error("video field of view {0} must be in (0, 360] degrees")]
	InvalidFieldOfView(f64),

	/// An ambisonic audio rendition's channel count is not a square of at least 4.
	#[error("ambisonic audio needs a square channel count of at least 4, not {0}")]
	InvalidAmbisonicChannels(u32),

	/// A catalog field that counts something is zero, such as a picture dimension or sample rate.
	#[error("catalog {0} must not be zero")]
	Zero(&'static str),

	/// An application catalog section's name collides with a member either catalog reserves.
	#[error("reserved catalog section: {0}")]
	ReservedSection(String),

	/// A catalog number is NaN or infinite, which JSON writes as `null` and readers refuse.
	#[error("catalog {0} must be finite")]
	NotFinite(&'static str),

	/// A catalog field that cannot be negative is below zero.
	#[error("catalog {0} must not be negative")]
	Negative(&'static str),
}

/// A Result type alias for hang operations.
///
/// This is used throughout the hang crate as a convenient shorthand
/// for `std::result::Result<T, hang::Error>`.
pub type Result<T> = std::result::Result<T, Error>;

// Foreign errors are flattened to their message so they stay out of this crate's public API.
impl From<serde_json::Error> for Error {
	fn from(err: serde_json::Error) -> Self {
		Error::Json(err.to_string())
	}
}
