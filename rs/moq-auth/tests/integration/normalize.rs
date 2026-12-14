#[test]
fn normalize() {
	let cases: Vec<(&str, &str)> = serde_json::from_str(include_str!("../normalize.json")).unwrap();
	for (input, expected) in cases {
		assert_eq!(moq_auth::path::normalize(input), expected, "{input:?}");
	}
}
