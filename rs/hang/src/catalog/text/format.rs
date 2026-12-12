use derive_more::Display;
use std::str::FromStr;

/// The serialization format of a text track's frames.
///
/// The frame timestamp always carries the cue's start time (so the media-agnostic relay never
/// parses the payload); the payload carries the cue itself in this format.
#[derive(Debug, Clone, PartialEq, Eq, Display, Default)]
#[non_exhaustive]
pub enum TextFormat {
	/// [WebVTT]. Each frame's payload is a self-contained `WEBVTT` segment whose cues carry absolute
	/// timing, so a consumer can render it without prior context.
	///
	/// [WebVTT]: https://www.w3.org/TR/webvtt1/
	#[display("vtt")]
	#[default]
	Vtt,

	/// TTML / IMSC1 ([W3C IMSC]). Each frame's payload is one complete TTML document with absolute
	/// timing, clipped to the frame: its `body` begins at the frame timestamp.
	///
	/// [W3C IMSC]: https://www.w3.org/TR/ttml-imsc1.1/
	#[display("ttml")]
	Ttml,

	/// Raw UTF-8 text with no embedded timing or styling. Each cue is shown from its frame
	/// timestamp until the next cue (an empty payload clears the caption), i.e. roll-up captions.
	#[display("utf8")]
	Utf8,

	/// One JSON segment revision per frame, grouped by utterance.
	#[display("transcript")]
	Transcript,
	/// Raw CEA-608 byte pairs for one caption channel (`CC1` to `CC4`, named by the rendition's
	/// `channel`). Each payload holds one or more 2-byte pairs in presentation order, odd parity bits
	/// kept as transmitted and padding pairs omitted. The decoder is stateful across frames and
	/// groups, so a consumer resets it on a track switch, group gap, or discontinuity.
	#[display("cea608")]
	Cea608,

	/// An unknown or unsupported format string, preserved verbatim so a newer format survives an
	/// older consumer.
	#[display("{_0}")]
	Unknown(String),
}

impl FromStr for TextFormat {
	type Err = std::convert::Infallible;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		Ok(match s {
			"vtt" => Self::Vtt,
			"ttml" => Self::Ttml,
			"utf8" => Self::Utf8,
			"transcript" => Self::Transcript,
			"cea608" => Self::Cea608,
			_ => Self::Unknown(s.to_string()),
		})
	}
}

/// The accessibility role of a text track, mirroring the roles registered by
/// [draft-ietf-moq-msf](https://datatracker.ietf.org/doc/draft-ietf-moq-msf/).
#[derive(Debug, Clone, PartialEq, Eq, Display, Default)]
#[non_exhaustive]
pub enum TextRole {
	/// A transcription of the spoken dialogue, same-language or translated (the common subtitle).
	#[display("subtitle")]
	#[default]
	Subtitle,

	/// A textual representation of all audio, including non-speech sounds, for viewers who cannot
	/// hear it (subtitles for the deaf and hard-of-hearing).
	#[display("caption")]
	Caption,

	/// An unknown or unsupported role string, preserved verbatim so a newer role survives an older
	/// consumer. The MSF registry it borrows from is expected to grow, and a rendition we can't
	/// classify is still worth listing in a picker.
	#[display("{_0}")]
	Unknown(String),
}

impl FromStr for TextRole {
	type Err = std::convert::Infallible;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		Ok(match s {
			"subtitle" => Self::Subtitle,
			"caption" => Self::Caption,
			_ => Self::Unknown(s.to_string()),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn format_unknown_preserved() {
		let parsed = TextFormat::from_str("cea708").unwrap();
		assert_eq!(parsed, TextFormat::Unknown("cea708".to_string()));
		assert_eq!(parsed.to_string(), "cea708");
	}

	#[test]
	fn format_cea608_round_trips() {
		let parsed = TextFormat::from_str("cea608").unwrap();
		assert_eq!(parsed, TextFormat::Cea608);
		assert_eq!(parsed.to_string(), "cea608");
	}

	#[test]
	fn role_unknown_preserved() {
		let parsed = TextRole::from_str("commentary").unwrap();
		assert_eq!(parsed, TextRole::Unknown("commentary".to_string()));
		assert_eq!(parsed.to_string(), "commentary");
	}
}
