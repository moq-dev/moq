use super::*;
use std::time::Duration;

#[test]
fn max_cache_duration_is_read_in_each_drafts_field() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for age in [0u64, 30_000] {
			let mut payload = vec![0, 0, 4];
			Encoder::new(&mut payload, version.into()).varint(age).unwrap();
			let got = crate::coding::decode_buf(&mut payload.as_slice(), version, |r, v| SubscribeOk::decode_msg(r, v))
				.unwrap();
			assert_eq!(
				got.properties.max_cache_duration,
				Some(Duration::from_millis(age)),
				"{version}"
			);
		}
	}
}

#[test]
fn cache_duration_preserves_optional_value() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for age in [None, Some(Duration::ZERO), Some(Duration::from_secs(30))] {
			let ok = SubscribeOk {
				track_alias: 0,
				largest: None,
				properties: Properties {
					max_cache_duration: age,
					..Default::default()
				},
			};
			let mut payload = Vec::new();
			ok.encode_msg(&mut Encoder::new(&mut payload, version.into()), version)
				.unwrap();
			let got = crate::coding::decode_buf(&mut payload.as_slice(), version, |r, v| SubscribeOk::decode_msg(r, v))
				.unwrap();
			assert_eq!(got.properties.max_cache_duration, age, "{version}");
		}
	}
}
