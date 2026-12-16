use crate::catalog::Catalog;

use super::*;

/// A section hang defines is hang's, whatever an application puts there: one with the wrong
/// shape refuses the catalog rather than passing to `Extra` or reading as empty.
#[test]
fn a_mis_shaped_text_section_refuses_the_catalog() {
	let json = r#"{"text":{"overlay":"hi"},"scte35":{"spliceId":7}}"#;
	serde_json::from_str::<Catalog<Extra>>(json).expect_err("a mis-shaped text section");

	// Republishing drops the empty media sections an older payload carried.
	let json = r#"{"video":{"renditions":{}},"audio":{"renditions":{}},"scte35":{"spliceId":7}}"#;
	let catalog: Catalog<Extra> = serde_json::from_str(json).unwrap();
	assert_eq!(serde_json::to_string(&catalog).unwrap(), r#"{"scte35":{"spliceId":7}}"#);
}

/// A publisher from before `sync` writes its clock at the root or under `media`: those keys are
/// dropped rather than refusing the catalog, and are never written back.
#[test]
fn an_older_clock_is_dropped() {
	for older in [
		r#""clock":{"wall":1000,"timescale":1000000}"#,
		r#""media":{"clock":{"wall":1000},"join":{"interval":2000}}"#,
	] {
		let json = format!(r#"{{{older},"audio":{{"renditions":{{}}}},"scte35":{{"spliceId":7}}}}"#);
		let catalog = serde_json::from_str::<Catalog<Extra>>(&json).expect(older);
		assert_eq!(catalog.ext.get("clock"), None);
		assert_eq!(catalog.ext.get("media"), None);
		assert_eq!(catalog.sync, Default::default(), "an older clock is not read as sync's");
		assert_eq!(serde_json::to_string(&catalog).unwrap(), r#"{"scte35":{"spliceId":7}}"#);
	}
}

#[test]
fn retired_timeline_section_is_rejected() {
	let json = r#"{"timeline":{"track":"timeline.json"}}"#;

	let error = serde_json::from_str::<Catalog<Extra>>(json).expect_err("retired timeline section was accepted");
	assert!(error.to_string().contains("reserved catalog section: timeline"));
}

#[test]
fn set_refuses_reserved_names() {
	let mut extra = Extra::default();
	extra
		.set("transcript", serde_json::json!({ "track": "transcript.json" }))
		.unwrap();
	assert_eq!(
		extra.get("transcript"),
		Some(&serde_json::json!({ "track": "transcript.json" }))
	);

	// Every hang root, the retired keys, and every MSF root.
	let hang = crate::catalog::root::RESERVED;
	let retired = ["archive", "clock", "media", "timeline"];
	let msf = ["generatedAt", "isComplete", "tracks", "initDataList"];
	for name in hang.into_iter().chain(retired).chain(msf) {
		assert!(
			matches!(
				extra.set(name, serde_json::json!({})),
				Err(crate::Error::ReservedSection(_))
			),
			"{name} must be refused",
		);
	}
	assert_eq!(extra.len(), 1);
}
