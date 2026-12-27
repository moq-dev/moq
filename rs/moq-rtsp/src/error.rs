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
		// Whitespace and quotes delimit serialized URLs. A camera may also send
		// a relative target, so strip query and fragment even without a scheme.
		let delimiter = |c: char| c.is_whitespace() || c == '"';
		for part in line.split_inclusive(delimiter) {
			let word = part.trim_end_matches(delimiter);
			let mut rest = word;
			loop {
				let split = rest.find(',').filter(|at| {
					let suffix = &rest[*at + 1..];
					suffix.split_once("://").is_some_and(|(scheme, _)| {
						!scheme.is_empty()
							&& scheme
								.chars()
								.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
					})
				});
				let (piece, next) = split.map_or((rest, ""), |at| (&rest[..at], &rest[at + 1..]));
				let target = piece.split(['?', '#']).next().unwrap_or_default();
				if let Some((before, _)) = target.split_once("://") {
					let prefix =
						before.trim_end_matches(|c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
					redacted.push_str(prefix);
					match url::Url::parse(&target[prefix.len()..]) {
						Ok(url) => redacted.push_str(&moq_net::redact_url(&url)),
						Err(_) => redacted.push_str("[invalid URL]"),
					}
				} else {
					redacted.push_str(target);
				}
				if split.is_none() {
					break;
				}
				redacted.push(',');
				rest = next;
			}
			redacted.push_str(&part[word.len()..]);
		}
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
