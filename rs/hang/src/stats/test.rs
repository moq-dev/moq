use super::*;
use serde_json::json;

#[test]
fn transport_kinds_roundtrip_alone() {
	for (kind, name) in [
		(TransportKind::Quic, "quic"),
		(TransportKind::WebTransport, "webtransport"),
		(TransportKind::WebSocket, "websocket"),
		(TransportKind::Tcp, "tcp"),
		(TransportKind::Tls, "tls"),
		(TransportKind::Unix, "unix"),
	] {
		let wire = json!({"transport": {"transport": name}});
		let report: Snapshot = serde_json::from_value(wire.clone()).unwrap();
		assert_eq!(report.transport.transport, Some(kind));
		assert_eq!(serde_json::to_value(report).unwrap(), wire);
	}
}

#[test]
fn unknown_transport_leaves_the_rest_of_the_report_intact() {
	let wire = json!({"transport": {"creditStalls": 2, "creditStalled": 35, "transport": "future"}});
	let report: Snapshot = serde_json::from_value(wire).unwrap();
	assert_eq!(report.transport.transport, None);
	assert_eq!(report.transport.credit_stalled, Some(Duration::from_millis(35)));
	assert_eq!(
		serde_json::to_value(report).unwrap(),
		json!({"transport": {"creditStalls": 2, "creditStalled": 35}})
	);
	let legacy: Snapshot = serde_json::from_str(r#"{"transport":{"rate":123}}"#).unwrap();
	assert_eq!(
		serde_json::to_value(legacy).unwrap(),
		json!({"transport": {"rate": 123}})
	);
	let nulls: Snapshot = serde_json::from_value(json!({
		"transport": {"creditStalls": null, "creditStalled": null, "transport": null}
	}))
	.unwrap();
	assert_eq!(serde_json::to_value(nulls).unwrap(), json!({}));
}

#[test]
fn either_credit_measurement_keeps_the_transport_section() {
	let mut report = Snapshot::<()>::default();
	report.transport.credit_stalls = Some(0);
	assert_eq!(
		serde_json::to_value(&report).unwrap(),
		json!({"transport": {"creditStalls": 0}})
	);
	report.transport.credit_stalls = None;
	report.transport.credit_stalled = Some(Duration::from_micros(35_900));
	assert_eq!(
		serde_json::to_value(report).unwrap(),
		json!({"transport": {"creditStalled": 35}})
	);
}

#[test]
fn malformed_transport_measurements_are_rejected() {
	for field in ["creditStalls", "creditStalled"] {
		for value in [json!(-1), json!(0.5), json!(1_u64 << 53), json!("1")] {
			assert!(serde_json::from_value::<Transport>(json!({field: value})).is_err());
		}
	}
	assert!(serde_json::from_value::<Transport>(json!({"transport": 1})).is_err());
}
