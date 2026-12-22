use std::io;
use std::sync::{Arc, Mutex};

use super::{Log, RedactedUrl, targets};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::util::SubscriberInitExt;
use url::Url;

#[test]
fn targets_fall_back_to_the_level_and_keep_the_caps() {
	for rust_log in [None, Some(""), Some(" , ")] {
		let filter = targets(rust_log, LevelFilter::DEBUG).unwrap();
		assert!(filter.would_enable("moq_net", &tracing::Level::DEBUG), "{rust_log:?}");
		assert!(!filter.would_enable("h2", &tracing::Level::INFO), "{rust_log:?}");
		assert!(
			!filter.would_enable("kuic::connection", &tracing::Level::DEBUG),
			"{rust_log:?}"
		);
		assert!(
			filter.would_enable("kuic_sock::shard", &tracing::Level::DEBUG),
			"{rust_log:?}"
		);
	}
}

#[test]
fn targets_take_rust_log_over_the_level() {
	// The trailing comma must not add a global `error` that hides `info`.
	let filter = targets(Some("info,moq_net=trace,"), LevelFilter::ERROR).unwrap();
	assert!(filter.would_enable("moq_ffi", &tracing::Level::INFO));
	assert!(filter.would_enable("moq_net::session", &tracing::Level::TRACE));
	assert!(!filter.would_enable("kuic", &tracing::Level::DEBUG));
}

#[test]
fn targets_refuse_what_they_cannot_apply() {
	for rust_log in [
		"info,moq_net[session]=debug",
		"moq_net::client[{version}]=debug",
		"moq_net::client[{version}]",
		"moq_net=loud",
	] {
		assert!(targets(Some(rust_log), LevelFilter::INFO).is_err(), "{rust_log}");
	}
}

fn redact(url: &str) -> String {
	RedactedUrl::new(&Url::parse(url).unwrap()).to_string()
}

#[test]
fn drops_query_and_userinfo() {
	let rendered = redact("https://user:pass@relay.example.com/anon/demo?jwt=secret#frag");
	assert_eq!(rendered, "https://relay.example.com/anon/demo");
	for secret in ["jwt", "secret", "user", "pass", "frag"] {
		assert!(!rendered.contains(secret), "{rendered} leaked {secret}");
	}
}

#[test]
fn debug_matches_display() {
	let url = Url::parse("https://user:pass@relay.example.com/anon/demo?jwt=secret").unwrap();
	let redacted = RedactedUrl::new(&url);
	assert_eq!(format!("{redacted:?}"), redacted.to_string());
}

#[test]
fn keeps_the_dial_target() {
	assert_eq!(redact("https://relay.example.com/"), "https://relay.example.com/");
	assert_eq!(
		redact("tcp://relay.example.com:4443/anon"),
		"tcp://relay.example.com:4443/anon"
	);
	assert_eq!(redact("https://[::1]:8443/anon"), "https://[::1]:8443/anon");
	assert_eq!(redact("unix:///run/moq/internal.sock"), "unix:///run/moq/internal.sock");
}

/// What a subscriber wrote.
#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl io::Write for Output {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.0.lock().unwrap().write(buf)
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

/// A dependency on the `log` crate asks whether a level is on before it builds a message, as
/// retina does for each packet. A no must not cost the thread its next event.
#[test]
fn a_refused_check_keeps_the_next_event() {
	let output = Output::default();
	let writer = output.clone();
	let layer = tracing_subscriber::fmt::layer().with_writer(move || writer.clone());
	let _guard = Log::new(tracing::Level::DEBUG).subscriber(layer).unwrap().set_default();
	// `CAPS` holds h2 to `warn`.
	assert!(!log::log_enabled!(target: "h2", log::Level::Debug));
	tracing::error!("the next event");
	let output = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
	assert!(output.contains("the next event"), "{output:?}");
}
