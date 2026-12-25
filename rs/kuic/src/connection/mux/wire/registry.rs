use super::*;
use serde_json::json;

#[test]
fn versions_and_frames() {
	let registry: serde_json::Value =
		serde_json::from_str(include_str!("../../../../../../vectors/protocol/qmux.json")).unwrap();
	assert_eq!(
		registry["alpns"],
		json!(Version::ALL.iter().map(|v| v.alpn()).collect::<Vec<_>>())
	);
	for version in Version::ALL {
		assert_eq!(version.prefix(), format!("{}.", version.alpn()));
	}
	assert_eq!(registry["limits"]["MAX_FRAME_SIZE"], MAX_FRAME_SIZE);
	assert_eq!(
		registry["frames"],
		json!({
			"QX_TRANSPORT_PARAMETERS": format!("{QX_TRANSPORT_PARAMETERS:#018x}"),
			"QX_PING_REQUEST": format!("{QX_PING_REQUEST:#018x}"),
			"QX_PING_RESPONSE": format!("{QX_PING_RESPONSE:#018x}"),
		})
	);
}
