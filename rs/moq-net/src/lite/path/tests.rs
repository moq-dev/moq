use super::*;
use crate::lite::{DatagramsInfo, SubscribeResponse};

fn encode<T: Encode<Version>>(message: &T, version: Version) -> Result<Vec<u8>, EncodeError> {
	let mut buf = Vec::new();
	message.encode(&mut Encoder::new(&mut buf, version.into()), version)?;
	Ok(buf)
}

fn decode<T: for<'a> Decode<'a, Version>>(mut buf: &[u8], version: Version) -> Result<T, DecodeError> {
	let decoded = crate::coding::decode_from(&mut buf, version, T::decode)?;
	assert!(buf.is_empty(), "left over: {buf:?}");
	Ok(decoded)
}

fn path(relays: impl IntoIterator<Item = u64>) -> RelayPath {
	RelayPath(relays.into_iter().map(|id| NodeId::new(id).unwrap()).collect())
}

/// Between types 0x20 and 0x2f: SUBSCRIBE_PATH is type 6, and DATAGRAMS_PATH type 1.
#[test]
fn a_path_round_trips() {
	for path in [path([7]), path([3, 1, 2]), path(1..=MAX_HOPS as u64)] {
		let wire = encode(&SubscribeResponse::Path(path.clone()), Version::Kixel).unwrap();
		assert_eq!(wire[..3], [6, path.0.len() as u8 + 1, path.0.len() as u8]);
		let SubscribeResponse::Path(back) = decode(&wire, Version::Kixel).unwrap() else {
			panic!("not a path");
		};
		assert_eq!(back, path);

		let wire = encode(&DatagramsResponse::Path(path.clone()), Version::Kixel).unwrap();
		assert_eq!(wire[0], 1);
		let DatagramsResponse::Path(back) = decode(&wire, Version::Kixel).unwrap() else {
			panic!("not a path");
		};
		assert_eq!(back, path);
	}
}

#[test]
fn a_malformed_path_is_refused() {
	let wire = |relays: &[u64]| {
		let mut body = vec![relays.len() as u8];
		body.extend(relays.iter().map(|id| *id as u8));
		[&[6, body.len() as u8], &body[..]].concat()
	};
	let long: Vec<_> = (1..=MAX_HOPS as u64 + 1).collect();
	for relays in [&[][..], &[0], &[1, 0], &[1, 2, 1], &long] {
		decode::<SubscribeResponse>(&wire(relays), Version::Kixel).expect_err("malformed");
	}
	// Bytes past the last relay.
	decode::<SubscribeResponse>(&[6, 3, 1, 1, 2], Version::Kixel).expect_err("trailing bytes");
}

/// Off a link there is no path to send or take, and DATAGRAMS_INFO keeps its wire.
#[test]
fn published_versions_have_none() {
	let info = DatagramsInfo::from(crate::datagram::Info::default());
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		encode(&SubscribeResponse::Path(path([1])), version).expect_err("no such message");
		encode(&DatagramsResponse::Path(path([1])), version).expect_err("no such message");
		decode::<SubscribeResponse>(&[6, 2, 1, 1], version).expect_err("no such message");
	}
	let wire = encode(&DatagramsResponse::Info(info), Version::Lite07).unwrap();
	assert_eq!(wire, encode(&info, Version::Lite07).unwrap());
	let link = encode(&DatagramsResponse::Info(info), Version::Kixel).unwrap();
	assert_eq!(link, [&[0], &encode(&info, Version::Kixel).unwrap()[..]].concat());
}
