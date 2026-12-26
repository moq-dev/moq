use super::*;
use crate::{
	ietf::{active_count, cluster, hidden},
	registry::IETF,
};

#[test]
fn setup_options() {
	use ParameterBytes as B;
	use ParameterVarInt as V;
	let setup = &IETF["setup"];
	for option in [B::Path, B::AuthorizationToken, B::Authority, B::Implementation] {
		let id = u64::from(option);
		assert_eq!(setup[format!("{option:?}")], id);
		assert_eq!(B::from(id), option);
	}
	for option in [
		V::MaxAuthTokenCacheSize,
		V::MaxRequestUpdates,
		V::HopId,
		V::RelayCost,
		V::Solicit,
		V::Hidden,
		V::ActiveCount,
		V::Flate,
	] {
		let id = u64::from(option);
		assert_eq!(setup[format!("{option:?}")], id);
		assert_eq!(V::from(id), option);
	}
	assert_eq!(IETF["limits"]["MAX_PARAMETERS"], MAX_PARAMS);
	assert_eq!(IETF["limits"]["MAX_KVP_VALUE_LEN"], MAX_KVP_VALUE_LEN);
}

#[test]
fn extension_parameters() {
	let params = &IETF["parameters"];
	assert_eq!(params["HOP_PATH"], cluster::HOP_PATH);
	assert_eq!(params["ROUTE_COST"], cluster::ROUTE_COST);
	assert_eq!(params["HIDDEN"], hidden::HIDDEN_PARAM);
	assert_eq!(params["ACTIVE_COUNT"], active_count::ACTIVE_COUNT_PARAM);
}

// Most message parameters are literal keys in decode_params!, not named
// constants. Feed those decoders wire IDs from the manifest. All these
// headers and individual keys fit in single-byte varints.
fn key(name: &str) -> u8 {
	u8::try_from(IETF["parameters"][name].as_u64().unwrap()).unwrap()
}

#[test]
fn subscribe_parameters() {
	use crate::ietf::{Message, Subscribe, SubscribeTracks};
	let version = Version::Draft22;
	for (name, value) in [
		("DELIVERY_TIMEOUT", &[1][..]),
		("AUTHORIZATION_TOKEN", &[3, 3, 0, 1]),
		("RENDEZVOUS_TIMEOUT", &[1]),
		("SUBGROUP_DELIVERY_TIMEOUT", &[1]),
		("FORWARD", &[0]),
		("SUBSCRIBER_PRIORITY", &[7]),
		("SUBSCRIPTION_FILTER", &[1, 1]),
		("GROUP_ORDER", &[1]),
		("FILL_PARAMETERS", &[1, 0]),
		("SUBGROUP_FILTER", &[0]),
		("OBJECT_ID_FILTER", &[0]),
		("PRIORITY_FILTER", &[0]),
		("OBJECT_PROPERTY_FILTER", &[0]),
		("NEW_GROUP_REQUEST", &[7]),
		("INCLUDE_PROPERTIES", &[0]),
	] {
		// Request 1, namespace "n", track "t", one parameter.
		let body = [&[1, 1, 1, b'n', 1, b't', 1, key(name)][..], value].concat();
		let mut r = Decoder::new(&body, version.into());
		let msg = Subscribe::decode_msg(&mut r, version).unwrap_or_else(|e| panic!("{name}: {e}"));
		assert!(r.is_empty(), "{name}");
		assert_eq!(msg.rendezvous, name == "RENDEZVOUS_TIMEOUT");
		assert_eq!(msg.forward, name != "FORWARD");
		assert_eq!(msg.properties_wanted, name != "INCLUDE_PROPERTIES");
		assert_eq!(msg.new_group, (name == "NEW_GROUP_REQUEST").then_some(7));
		assert_eq!(msg.subscriber_priority == 7, name == "SUBSCRIBER_PRIORITY");
		assert_eq!(
			msg.group_order == crate::ietf::GroupOrder::Ascending,
			name == "GROUP_ORDER"
		);
	}
	let body = [1, 1, 1, b'n', 1, key("TRACK_PROPERTY_FILTER"), 0];
	SubscribeTracks::decode_msg(&mut Decoder::new(&body, version.into()), version).unwrap();
}

#[test]
fn other_message_parameters() {
	use crate::ietf::{Fetch, Message, Publish, RequestOk, Subscribe};
	let v = Version::Draft23;
	let mut body = [1, 1, 1, b'n', 1, b't', 1, key("PAUSED"), 1];
	assert!(
		!Subscribe::decode_msg(&mut Decoder::new(&body, v.into()), v)
			.unwrap()
			.forward
	);
	body[7] = key("FILL_TIMEOUT");
	Fetch::decode_msg(&mut Decoder::new(&body, v.into()), v).unwrap();
	let publish = [1, 1, 1, b'n', 1, b't', 0, 1, key("SUBSCRIBE_TRACKS_ID"), 1];
	Publish::decode_msg(&mut Decoder::new(&publish, v.into()), v).unwrap();
	let expires = key("EXPIRES");
	let ok = [2, expires, 1, key("LARGEST_OBJECT") - expires, 1, 2];
	let msg = RequestOk::decode_msg(&mut Decoder::new(&ok, v.into()), v).unwrap();
	assert_eq!(msg.largest, Some(Location { group: 1, object: 2 }));
}

#[cfg(feature = "async")]
#[test]
fn namespace_prefix() {
	use crate::ietf::{Message, NamespaceUpdate, SubscribeUpdate, message};
	let v = Version::Draft22;
	let bytes = message::framed(SubscribeUpdate::ID, &[1, 1, key("NAMESPACE_PREFIX"), 1, 1, b'n'], v);
	let msg = NamespaceUpdate::decode(&mut Decoder::new(&bytes, v.into()), v).unwrap();
	assert_eq!(msg.prefix, Some(crate::Path::from_static("n")));
}

#[test]
fn parameter_count_limit() {
	use crate::ietf::{Fill, Message, Subscribe};
	let max = IETF["limits"]["MAX_PARAMETERS"].as_u64().unwrap();
	let v = Version::Draft23;
	// A Range Filter can repeat. Use zero deltas and empty values to isolate
	// the count limit in both the message and the nested fill decoder.
	for count in [max, max + 1] {
		let mut params = Vec::new();
		let mut w = Encoder::new(&mut params, v.into());
		w.varint(count).unwrap();
		for i in 0..count {
			w.u8(if i == 0 { key("SUBGROUP_FILTER") } else { 0 });
			w.u8(0);
		}
		let body = [&[1, 1, 1, b'n', 1, b't'][..], &params].concat();
		assert_eq!(
			Subscribe::decode_msg(&mut Decoder::new(&body, v.into()), v).is_ok(),
			count == max
		);
		assert_eq!(
			Fill::param_decode(&mut Decoder::new(&params, v.into()), v).is_ok(),
			count == max
		);
	}
}
