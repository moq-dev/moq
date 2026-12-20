use super::*;

const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

fn trace(parent: &str, state: Option<&str>) -> Trace {
	Trace::from_context(TraceContext::new(parent, state).expect("valid parent"))
}

#[test]
fn invalid_parent_is_rejected() {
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
		assert!(TraceContext::new(&invalid, None).is_none(), "{invalid}");
	}
}

#[test]
fn valid_context_is_converted_to_headers() {
	let future = PARENT.replacen("00-", "01-", 1);
	let trace = trace(&future, Some("1tenant@vendor=one, key=two words,other=three"));
	assert_eq!(trace.parent.to_str().unwrap(), future);
	assert_eq!(
		trace.state.unwrap().to_str().unwrap(),
		"1tenant@vendor=one, key=two words,other=three"
	);
}

#[test]
fn invalid_or_oversized_state_is_discarded() {
	for state in [
		Some("bad"),
		Some("a="),
		Some("a=x=y"),
		Some("a=b\tc"),
		Some("A=b"),
		Some("1=x"),
		Some("tenant@1=x"),
		Some(&format!("a={}", "x".repeat(257))),
	] {
		let context = TraceContext::new(PARENT, state);
		assert!(context.is_some());
		assert!(Trace::from_context(context.unwrap()).state.is_none());
	}
	let members = (0..32).map(|i| format!("k{i}=x")).collect::<Vec<_>>().join(",");
	assert!(TraceContext::new(PARENT, Some(&members)).unwrap().state.is_some());
	assert!(
		TraceContext::new(PARENT, Some(&format!("{members},too=many")))
			.unwrap()
			.state
			.is_none()
	);
}

#[test]
fn duplicate_state_keys_are_discarded() {
	let context = TraceContext::new(PARENT, Some("key=one,key=duplicate")).unwrap();
	assert!(Trace::from_context(context).state.is_none());
}
