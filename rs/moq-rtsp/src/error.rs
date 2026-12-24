//! Errors for the RTSP ingest.

use std::borrow::Cow;

/// Errors produced while pulling an RTSP session into a broadcast.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Error from the moq-net transport, such as creating a track.
	#[error("moq: {0}")]
	Moq(#[from] moq_net::Error),

	/// Error from a moq-mux importer.
	#[error("mux: {0}")]
	Mux(#[from] moq_mux::Error),

	/// Error from the RTSP session: connecting, negotiating, or depacketizing.
	#[error("rtsp: {0}")]
	Rtsp(String),

	/// The URL is not one an RTSP session can dial.
	#[error("invalid RTSP URL: {0}")]
	InvalidUrl(String),

	/// The server refused access: the credentials are wrong or missing (401), or lack
	/// permission for the stream (403).
	#[error("RTSP server refused access: {0}")]
	Unauthorized(String),

	/// A request went unanswered, or the session sent no frame, for this long.
	#[error("RTSP session stalled for {0:?}")]
	Stalled(std::time::Duration),

	/// The session offers no stream the stack can publish.
	#[error("no H.264, H.265, or AAC stream in the session (found {0})")]
	NoSupportedStream(String),
}

impl Error {
	/// Whether redialing with the same URL cannot recover from this failure.
	pub fn is_final(&self) -> bool {
		match self {
			Self::InvalidUrl(_) | Self::Unauthorized(_) | Self::NoSupportedStream(_) => true,
			Self::Moq(_) | Self::Mux(_) | Self::Rtsp(_) | Self::Stalled(_) => false,
		}
	}
}

impl From<retina::Error> for Error {
	fn from(err: retina::Error) -> Self {
		let text = redact(&err.to_string());
		match err.status_code() {
			Some(401 | 403) => Self::Unauthorized(text),
			_ => Self::Rtsp(text),
		}
	}
}

/// Drop what may hold a camera's token from retina's error text: every URL query, whether of the
/// URL dialed or of one the camera sent back, and the dumps of raw messages, hex or SDP.
fn redact(text: &str) -> String {
	let text = &drop_sdp(text);
	let mut redacted = String::with_capacity(text.len());
	for line in text.split_inclusive('\n').filter(|line| !is_hex_dump(line)) {
		let mut rest = line;
		while let Some((before, query)) = rest.split_once('?') {
			redacted.push_str(before);
			// A serialized URL percent-encodes whitespace and quotes, so either ends it.
			let end = query
				.find(|c: char| c.is_whitespace() || c == '"')
				.unwrap_or(query.len());
			rest = &query[end..];
		}
		redacted.push_str(rest);
	}
	redacted
}

/// Drop the SDP body that retina quotes in full after failing to parse it, as in
/// `Unable to parse SDP: Invalid version at line 1: x\n\n"v=x..."\n\nconn: ...`.
fn drop_sdp(text: &str) -> Cow<'_, str> {
	const FAILED: &str = "Unable to parse SDP: ";
	let Some((before, rest)) = text.split_once(FAILED) else {
		return Cow::Borrowed(text);
	};
	// The parser's own words end at a colon: what follows may be the camera's.
	let reason = rest.split([':', '\n']).next().unwrap_or_default();
	// The body may hold this marker too, so only the last one is retina's.
	let context = rest.rfind("\n\nconn: ").map_or("", |at| &rest[at..]);
	Cow::Owned(format!("{before}{FAILED}{reason}{context}"))
}

/// Whether `line` is a row of a hex dump, as in `0010:   72 74 73 70 ...   rtsp...`.
fn is_hex_dump(line: &str) -> bool {
	line.split_once(':')
		.is_some_and(|(offset, _)| offset.len() >= 4 && offset.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Result alias for the RTSP ingest.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod test;
