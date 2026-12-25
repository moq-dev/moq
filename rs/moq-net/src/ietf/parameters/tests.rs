use super::super::Filter;
use super::*;

/// On draft 18, 0x08 is an unknown SETUP option, so a peer may repeat it.
#[test]
fn max_request_updates_is_unknown_on_draft_18() {
	// Draft 18: no count prefix, delta-encoded types, so the repeat is a delta of 0.
	let block = [0x08, 0x01, 0x00, 0x02];
	let mut r = Decoder::new(&block, Version::Draft18.into());
	let params = Parameters::decode(&mut r, Version::Draft18).expect("a repeated unknown option is legal");
	assert_eq!(params.get_varint(ParameterVarInt::MaxRequestUpdates), None);

	let mut r = Decoder::new(&block, Version::Draft22.into());
	assert!(matches!(
		Parameters::decode(&mut r, Version::Draft22),
		Err(DecodeError::Duplicate)
	));
}

#[test]
fn setup_allows_repeated_unknown_options() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for kind in [0x20, 0x21, 0x9d, 0x11c] {
			let mut buf = Vec::new();
			let mut w = Encoder::new(&mut buf, version.into());
			w.varint(kind).unwrap();
			for delta in [None, Some(0)] {
				if let Some(delta) = delta {
					w.varint(delta).unwrap();
				}
				if kind % 2 == 0 {
					w.varint(1).unwrap();
				} else {
					w.bytes(b"unknown").unwrap();
				}
			}
			Parameters::decode_slice(&buf, version).expect("unknown SETUP options may repeat");
		}
	}
}

#[test]
fn setup_rejects_repeated_known_options() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for bytes in [&[4, 1, 0, 2][..], &[7, 1, b'a', 0, 1, b'b'][..]] {
			assert!(matches!(
				Parameters::decode_slice(bytes, version),
				Err(DecodeError::Duplicate)
			));
		}
	}
}

#[test]
fn setup_repeated_unknown_options_still_require_complete_values() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		assert!(Parameters::decode_slice(&[0x21, 1, b'a', 0, 2, b'b'], version).is_err());
	}
}

#[test]
fn group_order_parameter_rejects_values_outside_one_and_two() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for value in [0u8, 3, 255] {
			let bytes = [value];
			let mut r = Decoder::new(&bytes, version.into());
			assert!(matches!(
				super::super::GroupOrder::param_decode(&mut r, version),
				Err(DecodeError::InvalidValue)
			));
		}
		for (value, expected) in [
			(1u8, super::super::GroupOrder::Ascending),
			(2, super::super::GroupOrder::Descending),
		] {
			let bytes = [value];
			let mut r = Decoder::new(&bytes, version.into());
			assert_eq!(
				super::super::GroupOrder::param_decode(&mut r, version).unwrap(),
				expected
			);
		}
	}
}

#[test]
fn setup_parameters_round_trip() {
	let mut params = Parameters::default();
	params.set_bytes(ParameterBytes::Path, b"/test".to_vec());
	params.set_varint(ParameterVarInt::MaxAuthTokenCacheSize, 4096);
	params.set_bytes(ParameterBytes::Implementation, b"test-impl".to_vec());

	let mut buf = Vec::new();
	params
		.encode(&mut Encoder::new(&mut buf, Version::Draft18.into()), Version::Draft18)
		.unwrap();
	// No count prefix: the first byte is the first type, PATH (0x01).
	assert_eq!(buf[0], 0x01);

	let (decoded, _) = Parameters::decode_slice(&buf, Version::Draft18).unwrap();
	assert_eq!(decoded.get_bytes(ParameterBytes::Path), Some(b"/test".as_ref()));
	assert_eq!(decoded.get_varint(ParameterVarInt::MaxAuthTokenCacheSize), Some(4096));
	assert_eq!(
		decoded.get_bytes(ParameterBytes::Implementation),
		Some(b"test-impl".as_ref())
	);
}

// ---- Message Parameter (encode_params!/decode_params!) tests ----

fn round_trip_params(
	version: Version,
	encode_fn: impl FnOnce(&mut Encoder<'_>, Version) -> Result<(), EncodeError>,
	decode_fn: impl FnOnce(&mut Decoder<'_>, Version) -> Result<(), DecodeError>,
) {
	let mut buf = Vec::new();
	encode_fn(&mut Encoder::new(&mut buf, version.into()), version).unwrap();
	let mut r = Decoder::new(&buf, version.into());
	decode_fn(&mut r, version).unwrap();
	assert!(r.is_empty(), "buffer not fully consumed for {version}");
}

#[test]
fn test_param_u8_wire_vectors() -> Result<(), EncodeError> {
	let version = Version::Draft18;
	let expected = &[0x01, 0x20, 0xff][..];
	let mut buf = Vec::new();
	encode_params!(&mut Encoder::new(&mut buf, version.into()), version, 0x20 => u8::MAX);
	assert_eq!(&buf[..], expected, "{version}");

	let mut encoded = Decoder::new(expected, version.into());
	let decoded = (|| -> Result<Option<u8>, DecodeError> {
		decode_params!(&mut encoded, version, 0x20 => value: Option<u8>);
		Ok(value)
	})()
	.expect("fixed uint8 vector should decode");
	assert_eq!(decoded, Some(u8::MAX), "{version}");
	assert!(encoded.is_empty(), "{version}");
	Ok(())
}

#[test]
fn test_param_bool_all_versions() {
	let version = Version::Draft18;
	round_trip_params(
		version,
		|w, v| {
			encode_params!(w, v, 0x10 => true);
			Ok(())
		},
		|r, v| {
			decode_params!(r, v, 0x10 => val: Option<bool>);
			assert_eq!(val, Some(true));
			Ok(())
		},
	);
}

#[test]
fn test_param_location_wire_vectors() -> Result<(), EncodeError> {
	let location = Location {
		group: 255,
		object: 128,
	};
	// A Message Parameter has no Length, so a Location value is two bare varints.
	for (version, expected) in [
		(Version::Draft18, &[0x01, 0x09, 0x80, 0xff, 0x80, 0x80][..]),
		(Version::Draft22, &[0x01, 0x09, 0x80, 0xff, 0x80, 0x80][..]),
		(Version::Draft23, &[0x01, 0x09, 0x80, 0xff, 0x80, 0x80][..]),
	] {
		let mut buf = Vec::new();
		encode_params!(&mut Encoder::new(&mut buf, version.into()), version, 0x09 => location.clone());
		assert_eq!(&buf[..], expected, "{version}");

		let mut encoded = Decoder::new(expected, version.into());
		let decoded = (|| -> Result<Option<Location>, DecodeError> {
			decode_params!(&mut encoded, version, 0x09 => value: Option<Location>);
			Ok(value)
		})()
		.expect("fixed Location vector should decode");
		assert_eq!(decoded, Some(location), "{version}");
		assert!(encoded.is_empty(), "{version}");
	}
	Ok(())
}

#[test]
fn test_param_filter_all_versions() {
	let version = Version::Draft18;
	round_trip_params(
		version,
		|w, v| {
			encode_params!(w, v, 0x21 => Filter::NextObject);
			Ok(())
		},
		|r, v| {
			decode_params!(r, v, 0x21 => val: Option<Filter>);
			assert_eq!(val, Some(Filter::NextObject));
			Ok(())
		},
	);
}

#[test]
fn test_param_multiple_delta_encoding() {
	let version = Version::Draft18;
	round_trip_params(
		version,
		|w, v| {
			encode_params!(w, v,
				0x10 => true,
				0x20 => 200u8,
				0x21 => Filter::NextObject,
				0x22 => 2u8,
			);
			Ok(())
		},
		|r, v| {
			decode_params!(r, v,
				0x10 => forward: Option<bool>,
				0x20 => sub_pri: Option<u8>,
				0x21 => filter: Option<Filter>,
				0x22 => group_order: Option<u8>,
			);
			assert_eq!(forward, Some(true));
			assert_eq!(sub_pri, Some(200));
			assert_eq!(filter, Some(Filter::NextObject));
			assert_eq!(group_order, Some(2));
			Ok(())
		},
	);
}

#[test]
fn test_param_empty_set() {
	let version = Version::Draft18;
	round_trip_params(
		version,
		|w, v| {
			encode_params!(w, v,);
			Ok(())
		},
		|r, v| {
			decode_params!(r, v,);
			Ok(())
		},
	);
}

#[test]
fn test_param_option_skip_none() {
	let version = Version::Draft18;
	round_trip_params(
		version,
		|w, v| {
			let loc: Option<Location> = None;
			encode_params!(w, v,
				0x09 => loc,
				0x10 => true,
			);
			Ok(())
		},
		|r, v| {
			decode_params!(r, v,
				0x09 => loc: Option<Location>,
				0x10 => forward: Option<bool>,
			);
			assert_eq!(loc, None);
			assert_eq!(forward, Some(true));
			Ok(())
		},
	);
}

#[test]
fn test_param_option_encode_some() {
	let version = Version::Draft18;
	round_trip_params(
		version,
		|w, v| {
			let loc = Some(Location { group: 10, object: 5 });
			encode_params!(w, v,
				0x09 => loc,
				0x10 => true,
			);
			Ok(())
		},
		|r, v| {
			decode_params!(r, v,
				0x09 => loc: Option<Location>,
				0x10 => forward: Option<bool>,
			);
			assert_eq!(loc, Some(Location { group: 10, object: 5 }));
			assert_eq!(forward, Some(true));
			Ok(())
		},
	);
}

#[test]
fn test_param_bare_type_defaults() {
	// Bare types use T::default() when the parameter is absent
	let version = Version::Draft18;
	round_trip_params(
		version,
		|w, v| {
			// Encode only 0x10, not 0x20
			encode_params!(w, v, 0x10 => true);
			Ok(())
		},
		|r, v| {
			decode_params!(r, v,
				0x10 => forward: bool,
				0x20 => priority: u8,
			);
			assert!(forward);
			assert_eq!(priority, 0); // u8::default()
			Ok(())
		},
	);
}

#[test]
fn test_param_unknown_rejected() {
	// 0x3E is not a message parameter, which closes the session.
	let version = Version::Draft18;
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	w.varint(1).unwrap();
	w.varint(0x3Eu64).unwrap();
	1u64.param_encode(&mut w, version).unwrap();

	let mut bytes = Decoder::new(&buf, version.into());
	let result: Result<Option<u8>, DecodeError> = (|| {
		decode_params!(&mut bytes, version, 0x20 => val: Option<u8>);
		Ok(val)
	})();
	assert!(
		matches!(result, Err(DecodeError::InvalidValue)),
		"expected InvalidValue for unknown param in {version}"
	);
}

/// EXPIRES (0x08) is a message parameter, but not for a message whose list is only
/// SUBSCRIBER_PRIORITY, so it closes the session.
#[test]
fn known_param_on_the_wrong_message() {
	let version = Version::Draft18;
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	w.varint(2).unwrap();
	w.varint(0x08u64).unwrap();
	5u64.param_encode(&mut w, version).unwrap();
	w.varint(0x18u64).unwrap(); // delta from 0x08 to 0x20
	7u8.param_encode(&mut w, version).unwrap();

	let mut bytes = Decoder::new(&buf, version.into());
	let result: Result<Option<u8>, DecodeError> = (|| {
		decode_params!(&mut bytes, version, 0x20 => val: Option<u8>);
		Ok(val)
	})();
	assert!(matches!(result, Err(DecodeError::InvalidValue)));
}

#[test]
fn test_param_duplicate_rejected() {
	// Manually construct a buffer with duplicate key 0x20
	let version = Version::Draft18;
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	// Encode count = 2
	w.varint(2).unwrap();
	// Delta-encoded: first delta=0x20 (abs=0x20), second delta=0 (abs=0x20)
	w.varint(0x20u64).unwrap();
	100u8.param_encode(&mut w, version).unwrap();
	w.varint(0).unwrap();
	200u8.param_encode(&mut w, version).unwrap();

	let mut bytes = Decoder::new(&buf, version.into());
	let result: Result<(), DecodeError> = (|| {
		decode_params!(&mut bytes, version, 0x20 => val: Option<u8>);
		let _ = val;
		Ok(())
	})();
	assert!(
		matches!(result, Err(DecodeError::Duplicate)),
		"expected Duplicate for {version}"
	);
}

/// A parameter the draft lets repeat, such as AUTHORIZATION TOKEN, keeps every
/// instance instead of failing the message as a duplicate.
#[test]
fn test_param_repeat_allowed() {
	use super::super::token::RequestToken;
	use crate::setup::Token;

	let token = |kind| {
		RequestToken(Token {
			kind,
			value: vec![0xAA],
		})
	};
	let version = Version::Draft22;
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	w.varint(2).unwrap();
	w.varint(0x03).unwrap();
	token(0).param_encode(&mut w, version).unwrap();
	w.varint(0).unwrap();
	token(1).param_encode(&mut w, version).unwrap();

	let mut r = Decoder::new(&buf, version.into());
	let tokens = (|| -> Result<Vec<RequestToken>, DecodeError> {
		decode_params!(&mut r, version, 0x03 => tokens: Vec<RequestToken>);
		Ok(tokens)
	})()
	.unwrap_or_else(|e| panic!("{version}: {e}"));
	assert_eq!(tokens, vec![token(0), token(1)], "{version}");
	assert!(r.is_empty(), "{version}");
}

/// Every known option converts back to the key it was read from, as does an unknown one.
#[test]
fn setup_option_keys_round_trip() {
	use crate::ietf::{active_count, cluster, flate, hidden, request_update, solicit};

	for (key, kind) in [
		(4, ParameterVarInt::MaxAuthTokenCacheSize),
		(request_update::OPTION, ParameterVarInt::MaxRequestUpdates),
		(cluster::HOP_ID, ParameterVarInt::HopId),
		(cluster::RELAY_COST, ParameterVarInt::RelayCost),
		(solicit::SOLICIT, ParameterVarInt::Solicit),
		(hidden::HIDDEN, ParameterVarInt::Hidden),
		(active_count::ACTIVE_COUNT, ParameterVarInt::ActiveCount),
		(flate::OPTION, ParameterVarInt::Flate),
		(0x20, ParameterVarInt::Unknown(0x20)),
	] {
		assert_eq!(ParameterVarInt::from(key), kind);
		assert_eq!(u64::from(kind), key);
	}

	for (key, kind) in [
		(1, ParameterBytes::Path),
		(3, ParameterBytes::AuthorizationToken),
		(5, ParameterBytes::Authority),
		(7, ParameterBytes::Implementation),
		(0x21, ParameterBytes::Unknown(0x21)),
	] {
		assert_eq!(ParameterBytes::from(key), kind);
		assert_eq!(u64::from(kind), key);
	}
}
