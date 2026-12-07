//! Hang extension for MoQ conversations and latency measurements.

use serde::{Deserialize, Serialize};

use crate::snapshot::Number;

/// The suffix recommended for agent output broadcast paths.
pub const SUFFIX: &str = ".agent.hang";

/// The catalog extension and record format version.
pub const VERSION: u64 = 1;

/// Extra root sections of a Hang catalog carrying agent data.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Extension {
	/// Track names and role for an agent or participant broadcast.
	#[serde(
		default,
		deserialize_with = "supported_config",
		skip_serializing_if = "Option::is_none"
	)]
	pub agent: Option<Config>,
}

fn supported_config<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Config>, D::Error> {
	#[serde_with::serde_as]
	#[derive(Deserialize)]
	struct Version {
		#[serde_as(as = "Number")]
		version: u64,
	}

	let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
		return Ok(None);
	};
	let Version { version } = Version::deserialize(&value).map_err(serde::de::Error::custom)?;
	if version != VERSION {
		return Ok(None);
	}
	Config::deserialize(&value).map(Some).map_err(serde::de::Error::custom)
}

// A record's version, refusing one this crate does not support.
mod record_version {
	use serde_with::{DeserializeAs, SerializeAs};

	use super::{Number, VERSION};

	pub fn serialize<S: serde::Serializer>(version: &u64, serializer: S) -> Result<S::Ok, S::Error> {
		Number::serialize_as(version, serializer)
	}

	pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
		let version: u64 = Number::deserialize_as(deserializer)?;
		if version != VERSION {
			return Err(serde::de::Error::custom(format!(
				"unsupported record version {version}"
			)));
		}
		Ok(version)
	}
}

// Tool JSON whose integral numbers stay within ±(2^53-1), so a JavaScript peer reads them exactly.
mod tool_json {
	use serde::{Deserialize, Serialize};
	use serde_json::{Number, Value};

	use crate::catalog::MAX_SAFE_INTEGER;

	pub fn serialize<S: serde::Serializer>(value: &Value, serializer: S) -> Result<S::Ok, S::Error> {
		check(value).map_err(serde::ser::Error::custom)?;
		value.serialize(serializer)
	}

	pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Value, D::Error> {
		let value = Value::deserialize(deserializer)?;
		check(&value).map_err(serde::de::Error::custom)?;
		Ok(value)
	}

	fn check(value: &Value) -> Result<(), String> {
		match value {
			Value::Number(number) if !safe(number) => Err(format!("integer {number} exceeds the JSON safe range")),
			Value::Array(items) => items.iter().try_for_each(check),
			Value::Object(members) => members.values().try_for_each(check),
			_ => Ok(()),
		}
	}

	fn safe(number: &Number) -> bool {
		if let Some(value) = number.as_u64() {
			value <= MAX_SAFE_INTEGER
		} else if let Some(value) = number.as_i64() {
			value.unsigned_abs() <= MAX_SAFE_INTEGER
		} else {
			// serde_json numbers are finite, so only an integral float can be out of range.
			number
				.as_f64()
				.is_some_and(|value| value.fract() != 0.0 || value.abs() <= MAX_SAFE_INTEGER as f64)
		}
	}
}

/// The conversational role of the catalog's publisher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
	/// Publishes the agent's output.
	Agent,
	/// Publishes one participant's input.
	Participant,
}

/// The root `agent` section of an extended Hang catalog.
#[serde_with::serde_as]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
	/// The format version of both advertised windows.
	#[serde_as(as = "Number")]
	pub version: u64,
	/// This publisher's role in the conversation.
	pub role: Role,
	/// The events window track name in this broadcast.
	pub events: String,
	/// The optional latency window track name in this broadcast.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub timeline: Option<String>,
	/// Whether this publisher supports client-side tool execution.
	pub tools: bool,
}

/// A publisher's phase in the active turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
	/// Collecting input.
	Listening,
	/// Processing input.
	Thinking,
	/// Rendering the reply.
	Speaking,
}

/// The active turn as reported by the agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
	/// The agent's identifier for this turn within its epoch.
	pub id: String,
	/// The active phase.
	pub phase: Phase,
}

/// A conversation peer's address and logical session epoch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
	/// The peer's broadcast path relative to the conversation root.
	pub path: String,
	/// The epoch the peer announced on its events track.
	pub epoch: String,
}

/// An acknowledgement of all reliable requests through a position in one publisher's epoch.
#[serde_with::serde_as]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
	/// The request publisher and epoch.
	pub peer: Peer,
	/// Inclusive acknowledgement watermark.
	#[serde_as(as = "Number")]
	pub through: u64,
}

/// Conversation input retained until delivered, or while a tool call is outstanding.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Request {
	/// A participant's text prompt.
	Prompt {
		/// Destination agent.
		to: Peer,
		/// The submitted text.
		text: String,
	},
	/// The agent requests a tool invocation.
	ToolCall {
		/// The participant requested to call the tool.
		to: Peer,
		/// The active turn.
		turn: String,
		/// The invocation identifier, unique in the agent's epoch.
		call: String,
		/// The selected tool name.
		name: String,
		/// Arguments in the tool's application format, with integers within ±(2^53-1).
		#[serde(with = "tool_json")]
		arguments: serde_json::Value,
	},
	/// A participant returns the result of a tool invocation.
	ToolResult {
		/// The agent whose epoch scopes the call identifier.
		to: Peer,
		/// The invocation this answers.
		call: String,
		/// Whether the tool completed successfully.
		ok: bool,
		/// Application-defined result or error details, with integers within ±(2^53-1).
		#[serde(with = "tool_json")]
		value: serde_json::Value,
	},
}

/// A request restated in a checkpoint at its original sequence number.
#[serde_with::serde_as]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
	/// The sequence of the original request, in the enclosing epoch.
	#[serde_as(as = "Number")]
	pub seq: u64,
	/// The original request.
	pub request: Request,
}

/// One record in the conversation events window.
#[serde_with::serde_as]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
	/// The publisher's epoch. A new logical publisher uses a new epoch.
	pub epoch: String,
	/// Sequence increasing within the epoch.
	#[serde_as(as = "Number")]
	pub seq: u64,
	/// The action or state update this record carries.
	pub event: Event,
}

/// The conversation event carried by a record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Event {
	/// Restate the recoverable conversation state at this sequence.
	Checkpoint {
		/// The currently active turn, if any.
		#[serde(skip_serializing_if = "Option::is_none")]
		turn: Option<Turn>,
		/// Outstanding requests written by this publisher, ordered by their original sequence.
		pending: Vec<Pending>,
		/// Latest acknowledgement of each peer's current epoch.
		receipts: Vec<Receipt>,
	},
	/// Send one reliable request to another publisher.
	Request {
		/// The input to deliver.
		request: Request,
	},
	/// Acknowledge reliable requests accepted from a peer.
	Ack {
		/// The peer and acknowledged position.
		receipt: Receipt,
	},
	/// Append to the agent's current turn reply.
	TextDelta {
		/// The turn this text belongs to.
		turn: String,
		/// Text to append.
		text: String,
	},
	/// Replace the turn's reply with the complete text.
	TextFinal {
		/// The turn this text belongs to.
		turn: String,
		/// The complete reply.
		text: String,
	},
	/// Report the current agent turn and phase.
	Turn {
		/// The latest turn state.
		turn: Turn,
	},
	/// Report interruption of the specified turn.
	Interrupt {
		/// Agent that assigned the turn identifier.
		agent: Peer,
		/// The interrupted turn.
		turn: String,
	},
	/// Report a clean session end.
	SessionEnd {},
}

/// A measurement in a publisher's latency timeline window.
#[serde_with::serde_as]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Measurement {
	/// The timeline record format version, which must be [`VERSION`].
	#[serde(with = "record_version")]
	pub version: u64,
	/// Turn identifier from the conversation events.
	pub turn: String,
	/// Observation time in microseconds on the publishing broadcast's clock.
	#[serde_as(as = "Number")]
	pub at: u64,
	/// The measurement details.
	pub event: Milestone,
}

/// Which latency measurement was recorded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Milestone {
	/// A raw input frame reached the publisher.
	FrameArrival {},
	/// The voice activity detector changed its verdict.
	Vad {
		/// Whether voice activity started.
		active: bool,
	},
	/// The conversation's active turn changed phase.
	Turn {
		/// The new phase.
		phase: Phase,
	},
	/// The language model request started.
	LlmRequest {},
	/// The first text from the language model arrived.
	LlmFirstText {},
	/// The language model request ended.
	LlmEnd {},
	/// The speech synthesis request started.
	TtsRequest {},
	/// The first synthesized audio arrived.
	TtsFirstAudio {},
	/// The speech synthesis request ended.
	TtsEnd {},
	/// The publisher wrote an audio span.
	Audio {
		/// The rendition's track name.
		track: String,
		/// The published media span.
		span: Span,
	},
	/// The publisher aligned a word to audio.
	Word {
		/// The word as rendered.
		text: String,
		/// The interval that speaks it.
		span: Span,
	},
	/// The publisher retired a track.
	Retire {
		/// The track name.
		track: String,
	},
}

/// A media interval in microseconds on the publishing broadcast's clock.
#[serde_with::serde_as]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
	/// Inclusive start PTS.
	#[serde_as(as = "Number")]
	pub start: u64,
	/// Exclusive end PTS.
	#[serde_as(as = "Number")]
	pub end: u64,
}

#[cfg(test)]
mod tests {
	use serde_json::Value;

	use super::*;
	use crate::Catalog;

	#[test]
	fn a_future_agent_section_leaves_base_catalog_tracks_readable() {
		let fixture: Value = serde_json::from_str(include_str!("../fixtures/agent.json")).unwrap();
		let typed: Catalog<Extension> = serde_json::from_value(fixture["futureCatalog"].clone()).unwrap();
		assert!(typed.ext.agent.is_none());
		assert!(typed.audio.renditions.contains_key("voice"));
		assert!(
			serde_json::from_value::<Catalog<Extension>>(serde_json::json!({
				"agent": { "version": 1, "channels": [] }
			}))
			.is_err()
		);
	}

	#[test]
	fn tool_json_refuses_unsafe_integers_on_serialize() {
		let to = Peer {
			path: "room/input.hang".into(),
			epoch: "input-1".into(),
		};
		let request = |arguments| Request::ToolCall {
			to: to.clone(),
			turn: "turn-1".into(),
			call: "call-1".into(),
			name: "lookup".into(),
			arguments,
		};
		for unsafe_value in [
			serde_json::json!(crate::catalog::MAX_SAFE_INTEGER + 1),
			serde_json::json!({ "id": -(crate::catalog::MAX_SAFE_INTEGER as i64) - 1 }),
			serde_json::json!([1e300]),
		] {
			assert!(
				serde_json::to_value(request(unsafe_value.clone())).is_err(),
				"{unsafe_value}"
			);
		}
		let safe = serde_json::json!([
			crate::catalog::MAX_SAFE_INTEGER,
			-(crate::catalog::MAX_SAFE_INTEGER as i64),
			0.5
		]);
		assert!(serde_json::to_value(request(safe)).is_ok());
	}

	#[test]
	fn agent_json_matches_typescript() {
		let fixture: Value = serde_json::from_str(include_str!("../fixtures/agent.json")).unwrap();
		for value in fixture["catalogs"].as_array().unwrap() {
			let typed: Catalog<Extension> = serde_json::from_value(value.clone()).unwrap();
			assert_eq!(&serde_json::to_value(typed).unwrap(), value);
			let media_only: Catalog = serde_json::from_value(value.clone()).unwrap();
			assert_eq!(serde_json::to_value(media_only).unwrap(), serde_json::json!({}));
		}
		for value in fixture["events"].as_array().unwrap() {
			let record: Record = serde_json::from_value(value.clone()).unwrap();
			assert_eq!(&serde_json::to_value(record).unwrap(), value);
		}
		for value in fixture["timeline"].as_array().unwrap() {
			let record: Measurement = serde_json::from_value(value.clone()).unwrap();
			assert_eq!(&serde_json::to_value(record).unwrap(), value);
		}
		for value in fixture["invalidEvents"].as_array().unwrap() {
			assert!(serde_json::from_value::<Record>(value.clone()).is_err(), "{value}");
		}
		for value in fixture["invalidTimeline"].as_array().unwrap() {
			assert!(serde_json::from_value::<Measurement>(value.clone()).is_err(), "{value}");
		}
	}
}
