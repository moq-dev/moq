use super::*;

fn data(name: &str, prefix: bool) -> Vec<u8> {
	let mut values = vec![
		Amf0Value::Utf8String(name.into()),
		Amf0Value::Object(
			[
				("framerate".to_string(), Amf0Value::Number(30.0)),
				("videodatarate".to_string(), Amf0Value::Number(2500.0)),
				("audiodatarate".to_string(), Amf0Value::Number(0.0)),
				("encoder".to_string(), Amf0Value::Utf8String("test".into())),
			]
			.into(),
		),
	];
	if prefix {
		values.insert(0, Amf0Value::Utf8String("@setDataFrame".into()));
	}
	kodecs_rtmp::amf0::serialize(&values).unwrap()
}

/// Only `onMetaData` describes the stream, and only the rates it states are passed on.
#[test]
fn only_stated_rates_reach_the_importer() {
	for prefix in [true, false] {
		let rates = parse(&data("onMetaData", prefix)).unwrap();
		assert_eq!(Some(rates), Rates::new(Some(30.0), Some(2500.0), None));
		assert_eq!(parse(&rates.script()), Some(rates));
	}
	assert!(parse(&data("onCuePoint", false)).is_none());
	assert!(parse(b"\x02\x00").is_none());
	assert!(Rates::of(&StreamMetadata::new()).is_none());
}

/// The script tag stating `value` for every rate, as an encoder's own message leads to.
fn restated(value: f64) -> Option<Vec<u8>> {
	let rates = ["framerate", "videodatarate", "audiodatarate"]
		.map(|name| (name.to_string(), Amf0Value::Number(value)))
		.into();
	let message = vec![Amf0Value::Utf8String("onMetaData".into()), Amf0Value::Object(rates)];
	parse(&kodecs_rtmp::amf0::serialize(&message).unwrap()).map(Rates::script)
}

/// A rate passes through as the encoder stated it, unless no stream can have it.
#[test]
fn a_rate_keeps_its_precision() {
	for value in [29.97, 128.5, 0.5] {
		let script = restated(value).unwrap();
		let mut values = Values::decode(&script).unwrap();
		assert_eq!(values.next().unwrap().get_string(), Some("onMetaData"));
		for name in ["framerate", "videodatarate", "audiodatarate"] {
			let stated = values.clone().next().unwrap().get_object_properties().unwrap();
			assert_eq!(stated.get(name).unwrap().get_number(), Some(value), "{name}");
		}
	}
	for value in [f64::INFINITY, f64::NAN, -1.0, 0.0] {
		assert!(restated(value).is_none(), "{value}");
	}
	// The client session saturates a rate past its integers instead.
	let mut metadata = StreamMetadata::new();
	metadata.video_bitrate_kbps = Some(u32::MAX);
	assert!(Rates::of(&metadata).is_none());
}
