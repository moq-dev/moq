//! The wire fixtures that `moq-net` in Rust and in JS both replay, against the codecs in Rattle.

use lite07_cases::{Message, reencode};
use serde_json::Value;

fn unhex(text: &str) -> Vec<u8> {
	(0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap()).collect()
}

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn number(version: &str) -> u64 {
	version.strip_prefix("moq-lite-").unwrap().parse().unwrap()
}

#[test]
fn every_message_reads_and_writes_the_same() {
	let corpus = rattle_test_support::fixture!("rs/moq-net/fixtures/lite.json");
	let cases: Vec<Value> = serde_json::from_str(&corpus).unwrap();
	let mut count = 0;
	for case in &cases {
		let text = |field: &str| case[field].as_str().unwrap_or_default();
		let (name, version) = (text("name"), text("version"));
		// What an endpoint has room for is no matter of the bytes.
		if !version.starts_with("moq-lite-") || case.get("budget").is_some() {
			continue;
		}
		// The answer to an offer and an acceptance say what this side does, and what a subscription continues only helps a relay
		// that keeps both, so those are read alone.
		let mut is_read_alone = name.contains("continuing another");
		let message = match text("message") {
			"AnnounceBroadcast" => Message::Announce,
			"AnnounceInit" => Message::AnnounceFirst,
			"Group" => Message::Group,
			"Subscribe" => Message::Subscribe,
			"SubscribeUpdate" => Message::SubscribeUpdate,
			"TrackInfo" => Message::TrackInfo,
			"ClientSetup" => {
				is_read_alone = true;
				Message::Offer { version: number(text("server")) }
			}
			"Datagrams" => Message::Datagrams,
			"DatagramsUpdate" => Message::DatagramsUpdate,
			"DatagramsInfo" => Message::DatagramsInfo,
			// Their types come first, and these versions have none of them.
			"SubscribeStart" | "SubscribeEnd" | "SubscribeDrop" => continue,
			"SubscribeOk" => {
				is_read_alone = true;
				Message::Answer
			}
			other => panic!("{other}"),
		};
		let mut bytes = unhex(text("hex"));
		if message == Message::Answer {
			// Its type.
			bytes.insert(0, 0);
		}
		let got = reencode(number(version), message, &bytes);
		match case["result"]["reencoded"].as_str() {
			None => assert!(got.is_none(), "{name}: {got:?}"),
			Some(expected) => {
				let (consumed, again) = got.unwrap_or_else(|| panic!("{name}: refused"));
				assert_eq!(consumed, bytes.len() as u64, "{name}");
				if !is_read_alone {
					assert_eq!(hex(&again), expected, "{name}");
				}
			}
		}
		count += 1;
	}
	assert!(count > 50, "only {count} cases");
}
