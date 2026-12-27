//! Errors for the HLS and DASH gateway.

/// Which HLS sequence counter a value belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SequenceKind {
	/// `EXT-X-MEDIA-SEQUENCE`: names a segment within the live window.
	Media,
	/// `EXT-X-DISCONTINUITY-SEQUENCE`: names a media timeline.
	Discontinuity,
}

impl std::fmt::Display for SequenceKind {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Media => write!(f, "media"),
			Self::Discontinuity => write!(f, "discontinuity"),
		}
	}
}

/// Errors produced by the HLS <-> MoQ gateway (import and export).
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Error from the underlying moq-net transport.
	#[error("moq: {0}")]
	Moq(#[from] moq_net::Error),

	/// Error from the moq-mux CMAF import/export layer.
	#[error("mux: {0}")]
	Mux(#[from] moq_mux::Error),

	/// An import resource or redirect hop left the playlist's origin, or the playlist uses an unsupported scheme.
	#[error("resource is outside the playlist's origin")]
	ResourceRefused,

	/// A `file://` URL could not be turned back into a filesystem path.
	#[error("invalid file URL")]
	InvalidFileUrl,

	/// The fetched HLS playlist could not be parsed.
	///
	/// Carries only the parser's error kind: its unparsed input holds segment URIs, and so any
	/// signed query they carry.
	#[error("failed to parse HLS playlist: {0}")]
	ParsePlaylist(String),

	/// The master playlist contained no variant this gateway can import.
	#[error("no usable variants found in master playlist")]
	NoVariants,

	/// A media playlist had no `EXT-X-MAP`, so its segments are not fMP4 (most likely MPEG-TS).
	#[error("only fMP4 HLS segments are supported, not MPEG-TS: playlist has no EXT-X-MAP")]
	MissingMap,

	/// A media segment had an empty URI.
	#[error("encountered segment with empty URI")]
	EmptySegmentUri,

	/// An implicit HLS byte range had no preceding range for the same resource.
	#[error("implicit byte range for {url} has no preceding range for the same resource")]
	MissingByteRangeOffset {
		/// The resource whose range omitted an offset, without its credentials.
		url: url::Url,
	},

	/// An HLS byte range was empty or overflowed its integer representation.
	#[error("invalid byte range {start}+{length} for {url}")]
	InvalidByteRange {
		/// The ranged resource, without its credentials.
		url: url::Url,
		/// The first requested byte.
		start: u64,
		/// The requested byte count.
		length: u64,
	},

	/// A ranged resource response had a different length than requested.
	#[error("byte range for {url} returned {actual} bytes, expected {expected}")]
	ByteRangeLengthMismatch {
		/// The ranged resource, without its credentials.
		url: url::Url,
		/// The requested byte count.
		expected: u64,
		/// The returned byte count, or the count read when an overrun was refused.
		actual: usize,
	},

	/// A partial HTTP response identified a different byte range than requested.
	#[error("byte range for {url} returned a mismatched Content-Range, expected bytes {start}-{end}")]
	ByteRangeResponseMismatch {
		/// The ranged resource, without its credentials.
		url: url::Url,
		/// The first requested byte.
		start: u64,
		/// The last requested byte, inclusive.
		end: u64,
	},

	/// An HTTP origin answered a byte range request with a status other than `206 Partial Content`,
	/// such as a `200` carrying the whole resource.
	#[error("byte range for {url} was answered with status {status}, expected 206 Partial Content")]
	ByteRangeIgnored {
		/// The ranged resource.
		url: url::Url,
		/// The status the origin answered with.
		status: u16,
	},

	/// A playlist or init segment, which import must hold whole, was larger than it holds.
	#[error("{url} is larger than the {limit} bytes import holds")]
	ResourceTooLarge {
		/// The resource, without its credentials.
		url: url::Url,
		/// The most bytes import holds for this kind of resource.
		limit: usize,
	},

	/// An HLS media or discontinuity sequence ran past `u64`.
	#[error("HLS {kind} sequence {value} is too large")]
	SequenceOverflow {
		/// Which sequence overflowed.
		kind: SequenceKind,
		/// The offending sequence value.
		value: u64,
	},

	/// An export generation had characters a URL path segment can't carry verbatim.
	#[error("invalid generation {0:?}: expected ASCII letters, digits, '-', or '_'")]
	InvalidGeneration(String),

	/// A playlist or segment URI could not be resolved against its base.
	#[error("url parse: {0}")]
	UrlParse(#[from] url::ParseError),

	/// HTTP error while fetching a playlist or segment.
	///
	/// Opaque, so the HTTP client is not part of this crate's API; [`status`](Self::status) reads
	/// the status the origin answered with.
	#[error("http: {0}")]
	Http(std::sync::Arc<dyn std::error::Error + Send + Sync>),

	/// I/O error while reading a local playlist or segment.
	#[error("io: {0}")]
	Io(std::sync::Arc<std::io::Error>),

	/// A rendition's media track failed, so its listings refuse rather than read as a finished
	/// recording.
	#[error("media track {track} failed: {source}")]
	MediaFailed {
		/// The media track's name.
		track: String,
		/// Why the track failed.
		source: Box<Error>,
	},

	/// The catalog failed before it finished, so every rendition's listings refuse and its
	/// recording cursors end, rather than read as a finished recording or a transient fetch error.
	#[error("catalog failed: {source}")]
	CatalogFailed {
		/// Why the catalog failed.
		source: Box<Error>,
	},

	/// A media playlist already carried `EXT-X-ENDLIST` when import first saw it; import follows live playlists only.
	#[error("playlist already ended (EXT-X-ENDLIST); HLS import follows live playlists only")]
	PlaylistEnded,

	/// Import refused a rendition's media segment, such as one whose timestamps went backwards
	/// at an `EXT-X-DISCONTINUITY` under the same init segment. No later pass imports it, so the
	/// import ends; a restarted source is a new broadcast.
	#[error("rendition {rendition} failed to decode: {source}")]
	Decode {
		/// The rendition's label.
		rendition: String,
		/// The failure the importer reported.
		source: moq_mux::Error,
	},

	/// A recording source closed without confirming its complete end.
	#[error("recording closed before finishing")]
	IncompleteRecording,

	/// A recording cursor missed rows that left its window or were reset.
	#[error("recording cursor missed segments")]
	RecordingLagged,

	/// A listed recording segment no longer has all its media available.
	#[error("recording segment {segment} is unavailable")]
	SegmentUnavailable {
		/// The segment whose media cannot be recorded.
		segment: u64,
	},

	/// A [`vod`](crate::export::Rendition::vod) range holds more than one playlist lists.
	#[error("range holds more media than one playlist lists")]
	RangeTooLong,

	/// A media track declares no timescale, so nothing places its groups in time.
	#[error("media track {track} declares no timescale, so its recording has no ranges")]
	UntimedTrack {
		/// The media track's name.
		track: String,
	},
}

impl Error {
	/// The HTTP status the origin answered with, if it answered with one at all.
	/// Without the `async` feature there is no HTTP client, so this always returns `None`.
	///
	/// The import loop consults it: a `503` on a playlist fetch is worth another pass, a `404` is
	/// the origin's settled answer. Nothing else here is classified; a failure with no status falls
	/// through to the backoff budget.
	pub fn status(&self) -> Option<u16> {
		#[cfg(feature = "async")]
		if let Self::Http(err) = self {
			return err
				.downcast_ref::<reqwest::Error>()?
				.status()
				.map(|status| status.as_u16());
		}
		None
	}

	/// Whether the source denied access to a broadcast or track, which a server answers with `403`.
	pub fn is_denied(&self) -> bool {
		match self {
			Self::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized))
			| Self::Mux(moq_mux::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized))) => true,
			Self::CatalogFailed { source } | Self::MediaFailed { source, .. } => source.is_denied(),
			_ => false,
		}
	}

	/// Whether no playlist can serve the range asked for, which a server answers with `400`.
	pub fn is_range_refused(&self) -> bool {
		matches!(self, Self::RangeTooLong | Self::UntimedTrack { .. })
	}

	/// Whether this is the source's settled answer, which another import pass cannot change.
	///
	/// A response that arrived is the server's answer, and only a narrow set of statuses invites
	/// another attempt: request timeout, rate limit, and the gateway/overload statuses. Every other
	/// status, `404` and `403` included, is settled, as is a playlist that had already ended when
	/// the import joined it. A failure with no answer at all is left to the backoff budget.
	#[cfg(feature = "async")]
	pub(crate) fn settled(&self) -> bool {
		match self {
			Self::PlaylistEnded => true,
			_ => self
				.status()
				.is_some_and(|status| !matches!(status, 408 | 429 | 502 | 503 | 504)),
		}
	}
}

/// `url` without its userinfo, query, or fragment, any of which may carry a signed credential.
///
/// Every variant naming a resource stores it through here rather than redacting at display, so
/// its `Debug` print is as safe as its `Display`.
#[cfg(feature = "async")]
pub(crate) fn redact(url: &url::Url) -> url::Url {
	let mut url = url.clone();
	// Fails only for a URL that cannot carry userinfo at all, such as `file:`.
	let _ = url.set_username("");
	let _ = url.set_password(None);
	url.set_query(None);
	url.set_fragment(None);
	url
}

impl Error {
	/// An HTTP failure, kept opaque so the HTTP client stays out of this crate's API.
	#[cfg(feature = "async")]
	pub(crate) fn http(err: reqwest::Error) -> Self {
		// reqwest prints the full URL in its error, and a playlist or segment URL
		// routinely carries a signed token in its query.
		Error::Http(std::sync::Arc::new(err.without_url()))
	}
}

impl From<std::io::Error> for Error {
	fn from(err: std::io::Error) -> Self {
		Error::Io(std::sync::Arc::new(err))
	}
}

/// Convenience alias for results from the HLS gateway.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
	use super::*;

	/// A denial stays one however the export wraps it.
	#[test]
	fn denial_survives_wrapping() {
		let denied = Error::Mux(moq_mux::Error::Moq(moq_net::Error::Stream(
			moq_net::StreamError::Unauthorized,
		)));
		let wrapped = Error::CatalogFailed {
			source: Box::new(Error::MediaFailed {
				track: "video".into(),
				source: Box::new(denied),
			}),
		};
		assert!(wrapped.is_denied());
		assert!(!Error::Moq(moq_net::Error::Stream(moq_net::StreamError::NotFound)).is_denied());
	}

	#[cfg(feature = "async")]
	#[tokio::test]
	async fn http_error_redacts_url() {
		// A bound, unlistening socket keeps the port reserved while refusing dials with ECONNREFUSED,
		// so reqwest fails with the dialed URL attached without racing parallel tests.
		let socket = tokio::net::TcpSocket::new_v4().expect("socket");
		socket.bind("127.0.0.1:0".parse().expect("address")).expect("bind");
		let address = socket.local_addr().expect("local address");

		// reqwest reads rustls's process default, as the importer installs it.
		moq_crypto::provider::install_default();
		let err = Error::http(
			reqwest::get(format!("http://user:pass@{address}/media.m3u8?jwt=secret"))
				.await
				.expect_err("dial a closed port"),
		);
		drop(socket);

		let printed = format!("{err} {err:?}");
		for secret in ["jwt", "secret", "user:pass"] {
			assert!(!printed.contains(secret), "error leaked {secret}: {printed}");
		}
	}
}
