use super::*;

#[test]
fn only_this_host_is_loopback() {
	for url in [
		"http://localhost/",
		"http://LOCALHOST:4440/",
		"http://127.0.0.2/",
		"http://[::1]/",
	] {
		assert!(contains(&url.parse().unwrap()), "{url}");
	}
	for url in [
		"http://localhost.example.com/",
		"http://example.localhost/",
		"http://192.0.2.1/",
		"http://0.0.0.0/",
		"http://[2001:db8::1]/",
		"unix:///run/auth.sock",
	] {
		assert!(!contains(&url.parse().unwrap()), "{url}");
	}
	assert!(ADDRS.iter().all(|addr| addr.ip().is_loopback()));
}
