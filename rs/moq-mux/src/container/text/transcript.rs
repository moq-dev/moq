//! The `transcript` text format: one JSON segment revision per frame.
//!
//! Only the members an export needs are read, beside the entity ranges every reader must check. The
//! rest is left to consumers that render or analyze it.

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
	/// Counted only, to validate [`entities`](Self::entities).
	words: Option<Vec<serde::de::IgnoredAny>>,
	entities: Option<Vec<Entity>>,
}

/// An annotation, read only to refuse a range outside the segment's words.
#[derive(Deserialize)]
struct Entity {
	words: Words,
}

/// Word indices, `end` excluded.
#[derive(Deserialize)]
struct Words {
	start: u64,
	end: u64,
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
		if let Some(entities) = &revision.entities {
			let count = revision.words.as_ref().map_or(0, |words| words.len() as u64);
			let valid = |words: &Words| words.start < words.end && words.end <= count;
			if !revision.done || revision.words.is_none() || !entities.iter().all(|entity| valid(&entity.words)) {
				return Err(Error::InvalidTranscript("entity range outside the final words".into()));
			}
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
mod test;
