use std::time::Duration;

use serde_json::{Map, Value, json};

use super::*;

/// One catalog of the fixture `js/watch/src/msf.test.ts` replays too: refused whole, or converted to
/// the listed renditions.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Case {
	name: String,
	catalog: Value,
	#[serde(default)]
	base: String,
	#[serde(default)]
	refused: bool,
	#[serde(default)]
	video: Map<String, Value>,
	#[serde(default)]
	audio: Map<String, Value>,
	#[serde(default)]
	text: Map<String, Value>,
	sync_interval: Option<u64>,
}

/// The members every rendition shares, leaving out the absent ones as the fixture does.
fn rendition(
	container: &Container,
	jitter: Option<Duration>,
	delay: Option<Duration>,
	broadcast: Option<&moq_net::path::Relative>,
	members: Value,
) -> Value {
	// Whole milliseconds rounded up, as the hang catalog writes them.
	let millis = |duration: Duration| duration.as_nanos().div_ceil(1_000_000) as u64;
	let mut out = members;
	out["container"] = serde_json::to_value(container).unwrap()["kind"].clone();
	out["jitter"] = json!(jitter.map(millis));
	out["delay"] = json!(delay.map(millis));
	out["broadcast"] = json!(broadcast.map(|broadcast| broadcast.as_str()));
	out.as_object_mut().unwrap().retain(|_, value| !value.is_null());
	out
}

/// Rust and JavaScript accept the same MSF catalogs with the same meaning.
#[test]
fn shared_parity_fixtures() {
	let cases: Vec<Case> =
		serde_json::from_str(include_str!("../../../../../../moq-msf/fixtures/catalog-parity.json")).unwrap();
	for case in cases {
		let name = &case.name;
		let base = moq_net::Path::new(&case.base).unwrap();
		let decoded = decode::<()>(case.catalog.to_string().as_bytes(), &base);
		if case.refused {
			assert!(decoded.is_err(), "{name}: accepted");
			continue;
		}
		let (catalog, _) = decoded.unwrap_or_else(|err| panic!("{name}: {err}"));
		let description = |bytes: &Option<bytes::Bytes>| {
			let hex = |bytes: &bytes::Bytes| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
			bytes.as_ref().map(hex)
		};

		let video: Map<String, Value> = (catalog.video.renditions.iter())
			.map(|(id, c)| {
				let members = json!({ "codec": c.codec.to_string(), "description": description(&c.description) });
				let value = rendition(&c.container, c.jitter, c.delay, c.broadcast.as_ref(), members);
				(id.clone(), value)
			})
			.collect();
		assert_eq!(video, case.video, "{name}: video");

		let audio: Map<String, Value> = (catalog.audio.renditions.iter())
			.map(|(id, c)| {
				let members = json!({
					"codec": c.codec.to_string(),
					"description": description(&c.description),
					"sampleRate": c.sample_rate,
					"numberOfChannels": c.channel_count,
				});
				let value = rendition(&c.container, c.jitter, c.delay, c.broadcast.as_ref(), members);
				(id.clone(), value)
			})
			.collect();
		assert_eq!(audio, case.audio, "{name}: audio");

		let text: Map<String, Value> = (catalog.text.renditions.iter())
			.map(|(id, c)| {
				let members = json!({ "format": c.format.to_string() });
				let value = rendition(&c.container, c.jitter, c.delay, c.broadcast.as_ref(), members);
				(id.clone(), value)
			})
			.collect();
		assert_eq!(text, case.text, "{name}: text");

		let interval = catalog.sync.interval.map(|interval| interval.as_millis() as u64);
		assert_eq!(interval, case.sync_interval, "{name}: sync.interval");
	}
}
