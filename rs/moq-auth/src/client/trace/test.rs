use super::*;

const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

#[test]
fn invalid_or_ambiguous_parent_discards_state() {
	let mut headers = HeaderMap::new();
	headers.insert("tracestate", "vendor=one".parse().unwrap());
	assert!(Trace::extract(&headers).is_none());
	for invalid in [
		PARENT.to_uppercase(),
		PARENT.replacen("00-", "ff-", 1),
		PARENT.replace("4bf92f3577b34da6a3ce929d0e0e4736", &"0".repeat(32)),
		PARENT.replace("00f067aa0ba902b7", &"0".repeat(16)),
		PARENT.replace("4bf9", "4bf"),
		PARENT.replace("00f0", "00x0"),
		PARENT.replace("-01", "-0"),
		format!("{PARENT}-extra"),
		format!("{PARENT},{PARENT}"),
	] {
		headers.insert("traceparent", invalid.parse().unwrap());
		assert!(Trace::extract(&headers).is_none(), "{invalid}");
	}
	headers.insert("traceparent", PARENT.parse().unwrap());
	headers.append("traceparent", PARENT.parse().unwrap());
	assert!(Trace::extract(&headers).is_none());
}

#[test]
fn ordered_state_across_field_lines() {
	let mut headers = HeaderMap::new();
	let future = format!("{}-extra", PARENT.replacen("00-", "01-", 1));
	headers.insert("traceparent", future.parse().unwrap());
	headers.append("tracestate", "1tenant@vendor=one, key=two words".parse().unwrap());
	headers.append("tracestate", "other=three".parse().unwrap());
	let trace = Trace::extract(&headers).unwrap();
	assert_eq!(trace.parent, future);
	assert_eq!(trace.state.unwrap(), "1tenant@vendor=one, key=two words,other=three");

	headers.append("tracestate", "key=duplicate".parse().unwrap());
	assert!(Trace::extract(&headers).unwrap().state.is_none());
}

#[test]
fn bad_state_preserves_parent() {
	let mut headers = HeaderMap::new();
	headers.insert("traceparent", PARENT.parse().unwrap());
	let members = (0..32).map(|i| format!("k{i}=x")).collect::<Vec<_>>().join(",");
	let full = format!("a={},b={}", "x".repeat(256), "y".repeat(251));
	for valid in [&members, &full] {
		headers.insert("tracestate", valid.parse().unwrap());
		assert_eq!(Trace::extract(&headers).unwrap().state.unwrap(), valid.as_str());
	}
	for invalid in [
		"bad".to_owned(),
		"a=".to_owned(),
		"a=x=y".to_owned(),
		"a=b\tc".to_owned(),
		"A=b".to_owned(),
		"1=x".to_owned(),
		"tenant@1=x".to_owned(),
		format!("a={}", "x".repeat(257)),
		format!("{members},too=many"),
		format!("{full}z"),
	] {
		headers.insert("tracestate", invalid.parse().unwrap());
		let trace = Trace::extract(&headers).unwrap();
		assert_eq!(trace.parent, PARENT);
		assert!(trace.state.is_none(), "{invalid}");
	}
}
