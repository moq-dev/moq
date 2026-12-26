use super::*;
use crate::registry::IETF;

#[test]
fn object_properties() {
	let props = &IETF["objectProperties"];
	assert_eq!(IETF["limits"]["MAX_OBJECT_EXTENSIONS"], MAX_BLOCK);
	assert_eq!(props["PRIOR_GROUP_ID_GAP"], PRIOR_GROUP_ID_GAP);
	assert_eq!(props["PRIOR_OBJECT_ID_GAP"], PRIOR_OBJECT_ID_GAP);
	assert_eq!(props["TIMESTAMP_TIE"], TIMESTAMP_TIE);
	assert_eq!(props["GROUP_FIN"], GROUP_FIN);
	assert_eq!(props["INFLATED"], crate::ietf::flate::INFLATED);
	let timeout = Property {
		id: props["SUBGROUP_DELIVERY_TIMEOUT"].as_u64().unwrap(),
		value: Value::Int(1),
	};
	let immutable = Property {
		id: props["IMMUTABLE"].as_u64().unwrap(),
		value: Value::Bytes(Bytes::new()),
	};
	let properties = Properties {
		block: block(&[timeout, immutable], Version::Draft22).unwrap(),
	};
	assert!(properties.block.as_ref().unwrap().immutable);
	let legacy = write(&properties, Some(Version::Draft22), Version::Draft18).unwrap();
	assert_eq!(legacy, [props["IMMUTABLE"].as_u64().unwrap() as u8, 0]);
}
