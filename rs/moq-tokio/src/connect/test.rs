use super::*;

/// The SETUP extensions are no setting: a file naming them is refused.
#[test]
fn extensions_are_not_a_setting() {
	assert!(toml::from_str::<Config>("[extensions]\nsolicit = false\n").is_err());
}

#[test]
fn auth_statuses_are_terminal() {
	assert_eq!(ConnectError::from_status_u16(401), Some(ConnectError::Unauthorized));
	assert_eq!(ConnectError::from_status_u16(403), Some(ConnectError::Forbidden));
}

/// Released TOML keys still parse so the process can name the replacements, but
/// they configure nothing.
#[test]
fn released_toml_keys_are_reported_not_applied() {
	let dial: Peer = toml::from_str(
		r#"
connect = "https://relay.example/anon"
failover_delay = "1s"
"#,
	)
	.expect("parse");
	assert!(dial.target.url.is_none());
	assert_eq!(dial.config.resolve().race, DEFAULT_RACE);
	let reported = dial.deprecated().to_string();
	assert!(reported.contains("connect -> url"), "{reported}");
	assert!(reported.contains("failover_delay -> race"), "{reported}");
}

#[test]
fn non_auth_statuses_are_not_terminal() {
	for status in [400, 404, 500] {
		assert_eq!(ConnectError::from_status_u16(status), None);
	}
}

fn url(s: &str) -> Url {
	s.parse().expect("valid url")
}

#[test]
fn parsing_a_single_url_leaves_resolution_to_the_dialer() {
	for value in [
		"https://relay.example/anon?jwt=a,b",
		"moqt://[::1]:4443",
		"unix:/run/moq.sock",
	] {
		let addr = value.parse::<Addr>().unwrap();
		assert_eq!(addr, Addr::new(url(value)));
		assert_eq!(value.parse::<Addrs>().unwrap().as_slice(), [addr]);
	}
}

#[test]
fn parse_errors_omit_credentials() {
	let value = "https://relay.example:bad/anon?jwt=secret";
	let error: Error = value.parse::<Addr>().unwrap_err();
	assert_eq!(value.parse::<Addrs>().unwrap_err(), error);
	assert!(!error.to_string().contains("secret"));
}

/// Dial order is the order the addresses went in, and a lone URL converts
/// implicitly so `connect(url)` keeps reading the same.
#[test]
fn addrs_preserve_dial_order() {
	let one = Addrs::from(url("moqt://a:4443"));
	assert_eq!(one.as_slice(), [Addr::new(url("moqt://a:4443"))]);

	let three = Addrs::new(url("moqt://a:4443"))
		.or(url("moqt://b:4443"))
		.or(url("moqt://c:4443"));
	assert_eq!(
		three.as_slice(),
		[
			Addr::new(url("moqt://a:4443")),
			Addr::new(url("moqt://b:4443")),
			Addr::new(url("moqt://c:4443"))
		]
	);
}

/// The whole point of [`Endpoint`]: a dial URL's credentials live in its path
/// and query, so neither may survive into anything loggable.
///
/// The LAN mesh case is the sharp one. Its membership proof is a path segment
/// (raw QUIC has no headers to put it in), so a dial URL logged verbatim hands
/// a replayable credential to anyone who can read logs.
#[test]
fn endpoint_keeps_credentials_out_of_logs() {
	const SECRET: &str = "a4f1c93e8b7d";

	for dial in [
		// A LAN mesh dial: the proof is a path segment.
		&format!("moqt://192.168.1.5:4443/.cluster/{SECRET}"),
		&format!("moqt:/.cluster/{SECRET}"),
		// A relay dial: the token is in the query.
		&format!("https://relay.example.com/anon?jwt={SECRET}"),
		// Both at once, plus userinfo.
		&format!("https://user:{SECRET}@relay.example.com:8443/room/{SECRET}?jwt={SECRET}"),
	] {
		let rendered = Endpoint(&url(dial)).to_string();
		assert!(!rendered.contains(SECRET), "{dial} leaked through as {rendered}");
	}

	// It still names the peer, which is what a log line is for.
	assert_eq!(
		Endpoint(&url("moqt://192.168.1.5:4443/.cluster/abc")).to_string(),
		"moqt://192.168.1.5:4443"
	);
	// A default port is elided rather than invented.
	assert_eq!(
		Endpoint(&url("https://relay.example.com/anon?jwt=abc")).to_string(),
		"https://relay.example.com"
	);
	// A socket path is the address, not a credential, so it survives.
	assert_eq!(Endpoint(&url("unix:/run/moq.sock")).to_string(), "unix:///run/moq.sock");
}

/// A peer that advertised nothing reachable is `None` at construction, not a
/// connection that retries an empty list forever.
#[test]
fn addrs_collect_rejects_an_empty_list() {
	assert_eq!(Addrs::collect([] as [Url; 0]), None);
	assert_eq!(
		Addrs::collect([url("moqt://a:4443"), url("moqt://b:4443")]),
		Some(Addrs::new(url("moqt://a:4443")).or(url("moqt://b:4443")))
	);
}
