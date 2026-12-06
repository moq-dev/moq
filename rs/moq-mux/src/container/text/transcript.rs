//! The `transcript` text format: one JSON segment revision per frame.
//!
//! Only the members an export needs are read; the rest (`words`, `entities`, `lang`) are left to
//! consumers that render or analyze them.

use serde::Deserialize;

use super::Error;

/// One revision of a transcript segment.
#[derive(Deserialize)]
pub(super) struct Revision {
	/// The segment this revision replaces the previous revision of, within its group.
	pub id: u64,
	/// Whether this is the segment's last revision.
	#[serde(rename = "final")]
	pub done: bool,
	pub text: String,
	/// Seconds on the source clock; the frame timestamp carries the same start.
	pub start: f64,
	pub end: f64,
	/// The recognizer's speaker number, local to its session.
	#[serde(default)]
	pub speaker: Option<u64>,
}

impl Revision {
	/// Parse and validate a revision.
	pub fn parse(payload: &[u8]) -> Result<Self, Error> {
		let revision: Self =
			serde_json::from_slice(payload).map_err(|err| Error::InvalidTranscript(err.to_string()))?;
		let valid = |value: f64| value.is_finite() && value >= 0.0;
		if !valid(revision.start) || !valid(revision.end) {
			return Err(Error::InvalidTranscript(
				"start and end must be nonnegative seconds".into(),
			));
		}
		if revision.end < revision.start {
			return Err(Error::InvalidTranscript("segment ends before it starts".into()));
		}
		Ok(revision)
	}

	/// The segment's span in whole microseconds, rounded up so a short segment still shows.
	pub fn duration_micros(&self) -> u64 {
		// Bounded by f64's range, which saturates rather than wrapping.
		((self.end - self.start) * 1_000_000.0).ceil() as u64
	}

	/// The cue text: the transcript escaped as WebVTT, in a voice span naming its speaker.
	pub fn cue_text(&self) -> String {
		let text = super::escape(self.text.trim());
		match self.speaker {
			Some(speaker) => format!("<v Speaker {}>{text}", speaker.saturating_add(1)),
			None => text,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn revisions_are_validated() {
		let revision = Revision::parse(
			br#"{"id":41,"final":true,"start":12.48,"end":12.70,"lang":"en","speaker":0,"text":"like <a>","words":[]}"#,
		)
		.unwrap();
		assert!(revision.done);
		assert_eq!(revision.cue_text(), "<v Speaker 1>like &lt;a&gt;");
		assert_eq!(revision.duration_micros(), 220_000);

		for bad in [
			br#"{"id":1,"final":true,"start":2,"end":1,"text":""}"#.as_slice(),
			br#"{"id":1,"final":true,"start":-1,"end":1,"text":""}"#,
			br#"{"id":-1,"final":true,"start":0,"end":1,"text":""}"#,
			br#"{"id":1,"start":0,"end":1,"text":""}"#,
			b"not json",
		] {
			assert!(Revision::parse(bad).is_err());
		}
	}
}
