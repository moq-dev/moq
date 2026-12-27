use super::*;

#[test]
fn redacts_credentials_but_keeps_path() {
	let url = Url::parse("https://user:pass@[::1]:8443/a/b?jwt=secret#frag").unwrap();
	assert_eq!(redact_url(&url), "https://[::1]:8443/a/b");
}

#[test]
fn extracts_first_non_empty_jwt() {
	for (input, expected) in [
		("https://relay.example/?jwt=", None),
		("https://relay.example/?jwt=&jwt=one&jwt=two", Some("one")),
		("https://relay.example/?auth=other#jwt=secret", None),
		("https://relay.example/?%6awt=a%2Bb+c", Some("a+b c")),
		("unix:///run/moq.sock?jwt=outer&path=%2Fx%3Fjwt%3Dinner", Some("inner")),
	] {
		assert_eq!(extract_jwt(&Url::parse(input).unwrap()).as_deref(), expected);
	}
}
