//! Errors for the RTSP ingest.

use std::borrow::Cow;
use url::Position;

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

/// Keep only the scheme, host and port of absolute URLs in retina's errors.
/// Also drop queries and fragments on relative targets, and dumps of raw messages, hex or SDP.
fn redact(text: &str) -> String {
	let text = &drop_sdp(text);
	let mut redacted = String::with_capacity(text.len());
	for line in text.split_inclusive('\n').filter(|line| !is_hex_dump(line)) {
		// Whitespace and double quotes end a URL, since a serialized one percent-encodes both.
		let delimiter = |c: char| c.is_whitespace() || c == '"';
		for part in line.split_inclusive(delimiter) {
			let word = part.trim_end_matches(delimiter);
			redact_word(word, &mut redacted);
			redacted.push_str(&part[word.len()..]);
		}
	}
	redacted
}

/// Append `word` without its credentials. It may be a relative target, or hold several URLs.
fn redact_word(word: &str, redacted: &mut String) {
	// A query or fragment may hold any separator, or a URL of its own, so all that follows goes.
	let target = word.split(['?', '#']).next().unwrap_or_default();
	let scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
	let mut starts = target
		.match_indices("://")
		.map(|(at, _)| target[..at].trim_end_matches(scheme).len())
		.peekable();
	redacted.push_str(&target[..starts.peek().copied().unwrap_or(target.len())]);
	while let Some(start) = starts.next() {
		let piece = &target[start..starts.peek().copied().unwrap_or(target.len())];
		// Punctuation around the URL would otherwise read as part of its port.
		let url = piece.trim_end_matches([',', ';', ':', ')', '\'']);
		match url::Url::parse(url) {
			Ok(url) => {
				redacted.push_str(&url[..Position::BeforeUsername]);
				redacted.push_str(&url[Position::BeforeHost..Position::AfterPort]);
				// The rest of a path may itself be a credential-bearing URL, even across
				// punctuation that looks like a separator between URLs.
				if !url.path().is_empty() {
					break;
				}
			}
			Err(_) => redacted.push_str("[invalid URL]"),
		}
		redacted.push_str(&piece[url.len()..]);
	}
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
