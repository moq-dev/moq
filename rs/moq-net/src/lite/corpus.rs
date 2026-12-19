//! Replay complete wire fixtures using the same observations as the weekly corpus.
//! A refusal here must be definitive, even without an end-of-stream signal.

use crate::coding::{Decode, DecodeError, Decoder, Encode, Form};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
	name: String,
	version: crate::Version,
	message: Message,
	hex: String,
	/// `AnnounceInit`: the announce slots left, unbounded when absent.
	budget: Option<usize>,
	/// `ClientSetup`: the one version the server accepts.
	server: Option<crate::Version>,
	target: Target,
	comparison: Comparison,
	result: Option<Decoded>,
}

#[derive(serde::Deserialize)]
enum Message {
	/// One announcement on the announce stream, type and length prefix included.
	AnnounceBroadcast,
	/// A lite-01/02 ANNOUNCE_INIT, length prefix included.
	AnnounceInit,
	/// A group stream header, length prefix included.
	Group,
	/// A SUBSCRIBE, length prefix included.
	Subscribe,
	/// A `moql` CLIENT_SETUP.
	ClientSetup,
	SubscribeStart,
	SubscribeEnd,
	SubscribeDrop,
	SubscribeUpdate,
	SubscribeOk,
	TrackInfo,
	RequestOk,
	Fetch,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Target {
	Wire,
}

#[derive(serde::Deserialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
enum Comparison {
	Exact,
	Routing,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Decoded {
	consumed: usize,
	reencoded: String,
}

/// What a decode came to: our own encoding of what it decoded, as hex, or why it did not.
fn outcome<T: Encode<V>, V: Copy + Into<Form>>(
	data: &[u8],
	version: V,
	decoded: Result<(T, usize), DecodeError>,
) -> String {
	match decoded {
		Ok((_, used)) if used != data.len() => format!("left {} bytes", data.len() - used),
		Ok((value, _)) => match value.encode_bytes(version) {
			Ok(bytes) => hex(&bytes),
			Err(err) => format!("could not re-encode: {err}"),
		},
		// Asking for more bytes is neither outcome: every input is complete.
		Err(DecodeError::Short) => "short".to_string(),
		Err(_) => "refused".to_string(),
	}
}

/// Decode `data` the way a session does, with what it refuses checked before what it decodes.
fn run(case: &Case, data: &[u8]) -> String {
	let version = match case.version.0 {
		crate::Draft::Ietf(v) => {
			return match case.message {
				Message::RequestOk => outcome(data, v, crate::ietf::RequestOk::decode_slice(data, v)),
				Message::Fetch => outcome(data, v, crate::ietf::Fetch::decode_slice(data, v)),
				_ => panic!("expected a moq-transport message"),
			};
		}
		crate::Draft::Lite(v) => v,
	};
	let decoder = || Decoder::new(data, version.into());
	match case.message {
		Message::Fetch => outcome(data, version, super::Fetch::decode_slice(data, version)),
		Message::RequestOk => panic!("expected a moq-lite message"),
		Message::SubscribeStart => outcome(data, version, super::SubscribeStart::decode_slice(data, version)),
		Message::SubscribeEnd => outcome(data, version, super::SubscribeEnd::decode_slice(data, version)),
		Message::SubscribeDrop => outcome(data, version, super::SubscribeDrop::decode_slice(data, version)),
		Message::SubscribeUpdate => outcome(data, version, super::SubscribeUpdate::decode_slice(data, version)),
		Message::SubscribeOk => outcome(data, version, super::SubscribeOk::decode_slice(data, version)),
		Message::TrackInfo => outcome(data, version, super::TrackInfo::decode_slice(data, version)),
		Message::AnnounceBroadcast => outcome(data, version, super::AnnounceBroadcast::decode_slice(data, version)),
		Message::AnnounceInit => {
			let mut r = decoder();
			let decoded = super::AnnounceInit::decode_within(&mut r, version, case.budget.unwrap_or(usize::MAX));
			let used = data.len() - r.remaining();
			outcome(data, version, decoded.map(|init| (init, used)))
		}
		Message::Group => outcome(data, version, super::Group::decode_slice(data, version)),
		Message::Subscribe => outcome(data, version, super::Subscribe::decode_slice(data, version)),
		Message::ClientSetup => {
			let decoded = crate::setup::Client::decode_slice(data, case.version);
			if let (Ok((client, _)), Some(server)) = (&decoded, case.server)
				&& client.select(&server.into()).is_err()
			{
				return "refused".to_string();
			}
			outcome(data, case.version, decoded)
		}
	}
}

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
	assert!(text.len().is_multiple_of(2), "odd hex length");
	(0..text.len())
		.step_by(2)
		.map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("invalid hex"))
		.collect()
}

#[test]
fn corpus() {
	let cases: Vec<Case> = serde_json::from_str(include_str!("../../fixtures/lite.json")).expect("a malformed corpus");
	assert!(!cases.is_empty(), "the corpus is empty");
	let mut failures = Vec::new();
	for case in &cases {
		let Target::Wire = case.target;
		let data = unhex(&case.hex);
		let routing = matches!((case.version.0,&case.message),(crate::Draft::Lite(v),Message::AnnounceBroadcast) if super::AnnounceBroadcast::routing(&data,v));
		assert_eq!(case.comparison == Comparison::Routing, routing, "{}", case.name);
		let want = match &case.result {
			Some(d) => {
				assert_eq!(d.consumed * 2, case.hex.len());
				d.reencoded.clone()
			}
			None => "refused".to_string(),
		};
		let got = run(case, &data);
		if got != want {
			failures.push(format!("{}: expected {want}, got {got}", case.name));
		}
	}
	assert!(failures.is_empty(), "{}", failures.join("\n"));
}
