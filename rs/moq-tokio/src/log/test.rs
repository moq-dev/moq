use std::io;
use std::sync::{Arc, Mutex};

use super::{Log, LogFormat, RedactedUrl, output, targets};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::util::SubscriberInitExt;
use url::Url;

/// Whether this process logs its own target at `level`.
macro_rules! enabled {
	($level:ident) => {
		tracing::enabled!(target: "moq_net", tracing::Level::$level)
	};
}

/// Through the whole subscriber, so it covers whichever filter this build has.
#[test]
fn an_empty_rust_log_falls_back_to_the_level() {
	for rust_log in [None, Some(""), Some(",")] {
		let (subscriber, handle) = Log::new(tracing::Level::DEBUG)
			.subscriber_with(rust_log, Recorder::default())
			.unwrap();
		let _guard = subscriber.set_default();
		assert!(enabled!(DEBUG) && !enabled!(TRACE), "{rust_log:?}");
		handle.set_level(tracing::Level::WARN).unwrap();
		assert!(enabled!(WARN) && !enabled!(INFO), "{rust_log:?}");
	}
}

/// `EnvFilter` ignores a directive it cannot parse, and one with no other keeps the level.
#[cfg(feature = "env-filter")]
#[test]
fn an_ignored_rust_log_keeps_the_level() {
	let (subscriber, handle) = Log::default()
		.subscriber_with(Some("moq_net=loud"), Recorder::default())
		.unwrap();
	let _guard = subscriber.set_default();
	assert!(enabled!(INFO) && !enabled!(DEBUG));
	handle.set_level(tracing::Level::DEBUG).unwrap();
	assert!(enabled!(DEBUG));
}

#[test]
fn targets_skip_empty_directives() {
	for rust_log in ["", " , "] {
		assert!(targets(rust_log).unwrap().is_none(), "{rust_log:?}");
	}
	// The trailing comma must not add a global `error` that hides `info`.
	let filter = targets("info,moq_net=trace,").unwrap().unwrap();
	assert!(filter.would_enable("moq_ffi", &tracing::Level::INFO));
	assert!(filter.would_enable("moq_net::session", &tracing::Level::TRACE));
	assert!(!filter.would_enable("kuic", &tracing::Level::DEBUG));
}

/// Through the whole subscriber, so it covers whichever filter this build has.
#[test]
fn a_cap_never_turns_a_target_up() {
	let logged = |level, rust_log| {
		let written = Output::default();
		let writer = written.clone();
		let layer = output(move || writer.clone()).with_ansi(false);
		let _guard = Log::new(level)
			.subscriber_with(rust_log, layer)
			.unwrap()
			.0
			.set_default();
		tracing::error!(target: "rustls", "at error");
		tracing::warn!(target: "rustls", "at warn");
		tracing::info!(target: "rustls", "at info");
		tracing::debug!(target: "rustls", "at debug");
		let written = written.take();
		["error", "warn", "info", "debug"].map(|level| written.contains(&format!("at {level}")))
	};
	use tracing::Level;
	assert_eq!(logged(Level::DEBUG, None), [true, true, true, false]);
	assert_eq!(logged(Level::WARN, None), [true, true, false, false]);
	assert_eq!(logged(Level::ERROR, None), [true, false, false, false]);
	assert_eq!(logged(Level::INFO, Some("off")), [false; 4]);
	// Naming only another target logs nothing here.
	assert_eq!(logged(Level::INFO, Some("moq_net=debug")), [false; 4]);
	// A directive of its own still applies, up to the cap.
	assert_eq!(
		logged(Level::INFO, Some("error,rustls=debug")),
		[true, true, true, false]
	);
}

/// The QUIC targets log past their cap only when a directive names them, through the whole
/// subscriber, so it covers whichever filter this build has.
#[test]
fn only_a_named_quic_target_logs_past_its_cap() {
	/// Whether each of the QUIC stack, its driver, `tungstenite`, `rustls` and `kuic_sock` logs at debug.
	fn debugs(level: tracing::Level, rust_log: Option<&str>) -> [bool; 5] {
		let written = Output::default();
		let writer = written.clone();
		let layer = output(move || writer.clone()).with_ansi(false);
		let _guard = Log::new(level)
			.subscriber_with(rust_log, layer)
			.unwrap()
			.0
			.set_default();
		tracing::debug!(target: "kuic::connection", "QUIC");
		tracing::debug!(target: "moq_tokio::quic::driver::connection", "DRIVER");
		tracing::debug!(target: "tungstenite::handshake::client", "JWT");
		tracing::debug!(target: "rustls::client", "TLS");
		tracing::debug!(target: "kuic_sock::shard", "SOCK");
		let written = written.take();
		["QUIC", "DRIVER", "JWT", "TLS", "SOCK"].map(|message| written.contains(message))
	}
	use tracing::Level;

	// Broad levels, and directives that only cover the QUIC targets by prefix, keep every cap.
	for (level, rust_log) in [
		(Level::DEBUG, None),
		(Level::TRACE, None),
		(Level::INFO, Some("debug")),
		(Level::INFO, Some("trace")),
		(Level::INFO, Some("trace,tungstenite=trace,rustls=debug")),
		(Level::INFO, Some("trace,kuic=trace,moq_tokio=trace")),
	] {
		assert_eq!(
			debugs(level, rust_log),
			[false, false, false, false, true],
			"{level} {rust_log:?}"
		);
	}

	for (rust_log, expected) in [
		("info,kuic::=debug", [true, false, false, false, false]),
		("info,moq_tokio::quic::driver=debug", [false, true, false, false, false]),
		(
			"info,kuic::=debug,moq_tokio::quic::driver=debug,tungstenite=trace,rustls=trace",
			[true, true, false, false, false],
		),
		("trace,kuic::=warn", [false, false, false, false, true]),
		// A bare target means everything it logs.
		("info,kuic::", [true, false, false, false, false]),
		("info,kuic::connection=debug", [true, false, false, false, false]),
	] {
		assert_eq!(debugs(Level::INFO, Some(rust_log)), expected, "{rust_log}");
	}
}

/// The span that names a connection in the QUIC stack's logs is on by default, though its
/// target is capped.
#[test]
fn the_default_level_keeps_the_driver_span() {
	let written = Output::default();
	let writer = written.clone();
	let _guard = Log::default()
		.subscriber_with(None, output(move || writer.clone()).with_ansi(false))
		.unwrap()
		.0
		.set_default();
	tracing::info_span!(target: "moq_tokio::quic::driver::connection", "drive", cid = 7)
		.in_scope(|| tracing::warn!(target: "kuic::connection", "refused"));
	assert!(written.take().contains("drive{cid=7}: kuic::connection: refused"));
}

#[test]
fn tungstenite_never_logs_handshake_requests() {
	for rust_log in [
		"info,tungstenite::handshake=trace",
		"info,tungstenite::handshake::client=trace",
		"trace,tungstenite=trace,kuic=trace,moq_tokio::quic::driver=trace",
	] {
		let written = Output::default();
		let _guard = subscribe_with(&written, false, Some(rust_log));
		for target in ["tungstenite::handshake", "tungstenite::handshake::client"] {
			log::trace!(target: target, "Request: GET /?jwt=s3cret");
			log::debug!(target: target, "Request: GET /?jwt=s3cret");
			assert_eq!(written.take(), "", "{rust_log}: {target}");
			assert!(!log::log_enabled!(target: target, log::Level::Debug));
			log::info!(target: target, "handshake info");
			assert!(written.take().contains("handshake info"), "{rust_log}: {target}");
		}
	}
}

#[test]
fn quic_needs_an_explicit_target_above_info() {
	for rust_log in [None, Some("debug"), Some("trace"), Some("trace,moq_tokio::quic=trace")] {
		let written = Output::default();
		let writer = written.clone();
		let layer = output(move || writer.clone()).with_ansi(false);
		let _guard = Log::new(tracing::Level::TRACE)
			.subscriber_with(rust_log, layer)
			.unwrap()
			.0
			.set_default();
		tracing::debug!(target: "kuic", "capped");
		tracing::debug!(target: "kuic::connection", "capped");
		tracing::debug!(target: "moq_tokio::quic::driver", "capped");
		tracing::debug!(target: "moq_tokio::quic::driver::connection", "capped");
		assert_eq!(written.take(), "", "{rust_log:?}");
		tracing::info!(target: "kuic::connection", "connection info");
		tracing::info!(target: "moq_tokio::quic::driver", "driver info");
		let logs = written.take();
		assert!(
			logs.contains("connection info") && logs.contains("driver info"),
			"{rust_log:?}: {logs}"
		);
	}
}

#[test]
fn explicit_quic_directives_override_only_the_named_targets() {
	for (rust_log, expected) in [
		("info,kuic=debug", [false, false, false, false]),
		("info,kuic::=debug", [false, true, false, false]),
		("info,kuic::connection=trace", [false, true, true, false]),
		("info,moq_tokio::quic::driver=trace", [false, false, false, true]),
		("trace,kuic::connection=trace", [false, true, true, false]),
	] {
		let written = Output::default();
		let _guard = subscribe_with(&written, false, Some(rust_log));
		tracing::debug!(target: "kuic", "root debug");
		tracing::debug!(target: "kuic::connection", "connection debug");
		tracing::trace!(target: "kuic::connection::recv", "connection trace");
		tracing::trace!(target: "moq_tokio::quic::driver", "driver trace");
		let logs = written.take();
		let actual = ["root debug", "connection debug", "connection trace", "driver trace"]
			.map(|message| logs.contains(message));
		assert_eq!(actual, expected, "{rust_log}: {logs}");
	}
}

#[test]
fn setting_the_level_keeps_caps() {
	let written = Output::default();
	let writer = written.clone();
	let layer = output(move || writer.clone()).with_ansi(false);
	let (subscriber, handle) = Log::default().subscriber_with(None, layer).unwrap();
	assert_eq!(
		tracing::Subscriber::max_level_hint(&subscriber),
		Some(LevelFilter::INFO)
	);
	let _guard = subscriber.set_default();
	handle.set_level(tracing::Level::TRACE).unwrap();
	tracing::debug!(target: "tungstenite::handshake::client", "Request: GET /?jwt=s3cret");
	tracing::trace!(target: "kuic::connection", "packet");
	assert_eq!(written.take(), "");
	let reloaded = || tracing::trace!(target: "moq_net", "reloaded trace");
	reloaded();
	assert!(written.take().contains("reloaded trace"));
	handle.set_level(tracing::Level::DEBUG).unwrap();
	reloaded();
	assert_eq!(written.take(), "");
}

/// A process of the test's own, for what installs a process-wide subscriber or logger.
fn isolated(rust_log: Option<&str>) -> bool {
	let env = test_env::Env::without(&["RUST_LOG"]).set("MOQ_TOKIO_LOG_TEST", "1");
	match rust_log {
		Some(rust_log) => env.set("RUST_LOG", rust_log),
		None => env,
	}
	.isolate()
}

#[test]
fn init_returns_a_handle_that_sets_the_level() {
	if !isolated(None) {
		return;
	}
	let handle = Log::new(tracing::Level::ERROR).init().unwrap();
	assert!(enabled!(ERROR) && !enabled!(WARN));

	handle.set_level(tracing::Level::DEBUG).unwrap();
	assert!(enabled!(DEBUG) && !enabled!(TRACE));
	// `log` records follow the level too.
	assert!(log::log_enabled!(target: "moq_net", log::Level::Debug));

	handle.set_level(tracing::Level::WARN).unwrap();
	assert!(enabled!(WARN) && !enabled!(INFO));

	// The process already has a subscriber, and keeps it.
	let err = Log::new(tracing::Level::TRACE).init().unwrap_err();
	assert!(matches!(err, crate::Error::SetSubscriber(_)), "{err}");
	drop(handle);
	assert!(enabled!(WARN) && !enabled!(INFO));
}

#[test]
fn rust_log_overrides_the_handle() {
	if !isolated(Some("warn")) {
		return;
	}
	let handle = Log::new(tracing::Level::TRACE).init().unwrap();
	assert!(enabled!(WARN) && !enabled!(INFO));
	handle.set_level(tracing::Level::DEBUG).unwrap();
	assert!(enabled!(WARN) && !enabled!(INFO));
}

struct NoLogger;

impl log::Log for NoLogger {
	fn enabled(&self, _: &log::Metadata<'_>) -> bool {
		false
	}

	fn log(&self, _: &log::Record<'_>) {}

	fn flush(&self) {}
}

#[test]
fn init_refuses_a_process_with_a_logger() {
	if !isolated(None) {
		return;
	}
	log::set_logger(&NoLogger).unwrap();
	let err = Log::default().init().unwrap_err();
	assert!(matches!(err, crate::Error::SetSubscriber(_)), "{err}");
}

#[test]
fn a_subscriber_leaves_the_logger_to_the_process() {
	if !isolated(None) {
		return;
	}
	let log = Log::default();
	let (subscriber, handle) = log.subscriber(log.output().unwrap()).unwrap();
	tracing::subscriber::set_global_default(subscriber).unwrap();
	assert!(enabled!(INFO) && !enabled!(DEBUG));
	handle.set_level(tracing::Level::DEBUG).unwrap();
	assert!(enabled!(DEBUG));
	log::set_logger(&NoLogger).unwrap();
}

/// A layer of an embedder's own, recording each event's target and level.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Recorder {
	fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
		let metadata = event.metadata();
		let event = format!("{} {}", metadata.target(), metadata.level());
		self.0.lock().unwrap().push(event);
	}
}

#[test]
fn a_custom_layer_sees_only_what_the_filter_passes() {
	let recorder = Recorder::default();
	let written = Output::default();
	let writer = written.clone();
	let both = tracing_subscriber::Layer::and_then(recorder.clone(), output(move || writer.clone()).with_ansi(false));
	let (subscriber, handle) = Log::default().subscriber_with(None, both).unwrap();
	let _guard = subscriber.set_default();
	let log = || {
		tracing::debug!(target: "moq_net", "one");
		tracing::info!(target: "moq_net", "two");
		tracing::debug!(target: "rustls", "capped");
		tracing::warn!(target: "retina::client", "rtsp://cam/?token=s3cret");
		(
			std::mem::take(&mut *recorder.0.lock().unwrap()),
			written.take().lines().count(),
		)
	};
	assert_eq!(log(), (vec!["moq_net INFO".to_string()], 1));
	handle.set_level(tracing::Level::DEBUG).unwrap();
	assert_eq!(
		log(),
		(vec!["moq_net DEBUG".to_string(), "moq_net INFO".to_string()], 2)
	);
}

#[test]
fn caps_match_only_exact_targets_and_children() {
	let written = Output::default();
	let rust_log = "trace,h2::proto=trace,rustls::client=trace,tracing::span::active=trace";
	let _guard = subscribe_with(&written, false, Some(rust_log));
	tracing::info!(target: "h2", "capped");
	tracing::info!(target: "h2::proto", "capped");
	tracing::debug!(target: "rustls::client", "capped");
	tracing::error!(target: "tracing::span::active", "capped");
	assert_eq!(written.take(), "");
	tracing::trace!(target: "tungstenite_other", "other target");
	tracing::debug!(target: "kuic_sock::shard", "socket");
	let logs = written.take();
	assert!(logs.contains("other target") && logs.contains("socket"), "{logs}");
}

#[test]
fn targets_refuse_what_they_cannot_apply() {
	for rust_log in [
		"info,moq_net[session]=debug",
		"moq_net::client[{version}]=debug",
		"moq_net::client[{version}]",
		"moq_net=loud",
	] {
		assert!(targets(rust_log).is_err(), "{rust_log}");
	}
}

#[test]
fn retina_never_logs_a_camera_url() {
	let mut directives = vec![
		"trace",
		"retina=trace",
		"trace,retina::client=trace,retina::client::parse=trace,retina::client::teardown=trace",
	];
	if cfg!(feature = "env-filter") {
		// A field makes a directive outrank any that names only a target.
		directives.push(
			"trace,retina::client[{message}]=trace,retina::client::parse[{message}]=trace,retina::client::teardown[{message}]=trace",
		);
	}
	for rust_log in directives {
		let written = Output::default();
		let _guard = subscribe_with(&written, false, Some(rust_log));
		macro_rules! refused {
			($($target:literal)*) => {$(
				assert!(!log::log_enabled!(target: $target, log::Level::Warn), "{rust_log}: {}", $target);
				log::warn!(target: $target, "rtsp://cam/?token=s3cret");
				assert_eq!(written.take(), "", "{rust_log}: {}", $target);
				log::error!(target: $target, "still logged");
				assert!(written.take().contains("still logged"), "{rust_log}: {}", $target);
			)*};
		}
		refused!("retina::client" "retina::client::parse" "retina::client::teardown");
		log::warn!(target: "retina::codec::h264", "bad SPS");
		assert!(written.take().contains("bad SPS"), "{rust_log}");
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

impl Output {
	fn take(&self) -> String {
		String::from_utf8(std::mem::take(&mut self.0.lock().unwrap())).unwrap()
	}
}

/// Log this thread through what [`Log::init`] installs, into `written`.
fn subscribe(written: &Output, ansi: bool) -> tracing::subscriber::DefaultGuard {
	subscribe_with(written, ansi, None)
}

/// [`subscribe`], for a `RUST_LOG` value.
fn subscribe_with(written: &Output, ansi: bool, rust_log: Option<&str>) -> tracing::subscriber::DefaultGuard {
	let writer = written.clone();
	let layer = output(move || writer.clone()).with_ansi(ansi);
	Log::new(tracing::Level::DEBUG)
		.subscriber_with(rust_log, layer)
		.unwrap()
		.0
		.set_default()
}

/// Log this thread through `tracing-subscriber`'s own format, into `written`.
fn subscribe_plain(written: &Output, ansi: bool) -> tracing::subscriber::DefaultGuard {
	let writer = written.clone();
	let layer = tracing_subscriber::fmt::layer()
		.with_writer(move || writer.clone())
		.with_ansi(ansi);
	Log::new(tracing::Level::DEBUG)
		.subscriber_with(None, layer)
		.unwrap()
		.0
		.set_default()
}

/// An error whose message and source both come from a peer.
#[derive(Debug, thiserror::Error)]
#[error("refused {0}")]
struct Refused(String, #[source] io::Error);

/// Each `(break, escaped)` pair a peer can send.
const BREAKS: [(&str, &str); 3] = [("\n", "\\n"), ("\r", "\\r"), ("\r\n", "\\r\\n")];

/// Assert `written` is one line holding `count` copies of the escaped hostile value.
fn assert_one_line(written: &str, escaped: &str, count: usize) {
	let line = written.strip_suffix('\n').expect("the event ends its line");
	assert!(!line.contains(['\n', '\r']), "{written:?}");
	assert_eq!(
		line.matches(&format!("demo{escaped}FORGED")).count(),
		count,
		"{written:?}"
	);
}

#[test]
fn a_message_stays_on_one_line() {
	for ansi in [false, true] {
		for (raw, escaped) in BREAKS {
			let written = Output::default();
			let _guard = subscribe(&written, ansi);
			let hostile = format!("demo{raw}FORGED");
			tracing::info!("announced {hostile}");
			assert_one_line(&written.take(), escaped, 1);
			// A break that ends the message is the peer's too.
			tracing::info!("{hostile}{raw}");
			assert_one_line(&written.take(), escaped, 1);
		}
	}
}

#[test]
fn a_field_stays_on_one_line() {
	for ansi in [false, true] {
		for (raw, escaped) in BREAKS {
			let written = Output::default();
			let _guard = subscribe(&written, ansi);
			let hostile = format!("demo{raw}FORGED");
			tracing::info!(path = %hostile, "display");
			assert_one_line(&written.take(), escaped, 1);
			// A `Debug` that writes the break itself, unlike `str`'s.
			tracing::info!(path = ?format_args!("{hostile}"), "debug");
			assert_one_line(&written.take(), escaped, 1);
			// `str`'s own `Debug` already escaped it, and it isn't escaped twice.
			tracing::info!(path = ?hostile, "debug str");
			assert_one_line(&written.take(), escaped, 1);

			let err = Refused(hostile.clone(), io::Error::other(hostile));
			tracing::info!(error = &err as &(dyn std::error::Error + 'static), "error");
			assert_one_line(&written.take(), escaped, 2);
		}
	}
}

#[test]
fn a_span_field_stays_on_one_line() {
	for ansi in [false, true] {
		for (raw, escaped) in BREAKS {
			let written = Output::default();
			let _guard = subscribe(&written, ansi);
			let hostile = format!("demo{raw}FORGED");
			let span = tracing::info_span!("session", path = %hostile, track = tracing::field::Empty);
			span.record("track", tracing::field::display(&hostile));
			let _entered = span.enter();
			tracing::info!("in the span");
			assert_one_line(&written.take(), escaped, 2);
		}
	}
}

/// Each `(control, escaped)` pair a peer can send to drive a terminal.
const CONTROLS: [(&str, &str); 7] = [
	("\x1b[31m", "\\x1b[31m"),
	("\x1b]0;title\x07", "\\x1b]0;title\\x07"),
	("\0", "\\x00"),
	("\x0e", "\\x0e"),
	("\x7f", "\\x7f"),
	("\u{85}", "\\u{85}"),
	("\u{9b}31m", "\\u{9b}31m"),
];

/// Assert `written` holds `count` copies of the escaped hostile value, and no control character
/// but our own colours, which it has only with `ansi`.
fn assert_escaped(written: &str, escaped: &str, count: usize, ansi: bool) {
	let line = written.strip_suffix('\n').expect("the event ends its line");
	assert_eq!(line.matches(&format!("demo{escaped}END")).count(), count, "{written:?}");
	assert_eq!(line.contains('\x1b'), ansi, "{written:?}");
	// The styles the formatter uses for a level, a name, and punctuation.
	let ours = ["\x1b[0m", "\x1b[1m", "\x1b[2m", "\x1b[3m", "\x1b[32m"];
	let rest = ours
		.iter()
		.fold(line.to_string(), |line, style| line.replace(style, ""));
	assert!(!rest.contains(char::is_control), "{written:?}");
}

#[test]
fn a_field_cannot_drive_the_terminal() {
	/// A `Debug` that writes its text as is, a character at a time.
	struct Raw<'a>(&'a str);

	impl std::fmt::Debug for Raw<'_> {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			self.0.chars().try_for_each(|c| std::fmt::Write::write_char(f, c))
		}
	}

	for ansi in [false, true] {
		for (raw, escaped) in CONTROLS {
			let written = Output::default();
			let _guard = subscribe(&written, ansi);
			let hostile = format!("demo{raw}END");
			tracing::info!("{hostile}");
			assert_escaped(&written.take(), escaped, 1, ansi);
			tracing::info!(path = %hostile, "display");
			assert_escaped(&written.take(), escaped, 1, ansi);
			tracing::info!(path = ?format_args!("{hostile}"), "debug");
			assert_escaped(&written.take(), escaped, 1, ansi);
			tracing::info!(path = ?Raw(&hostile), "custom debug");
			assert_escaped(&written.take(), escaped, 1, ansi);

			// `str`'s own `Debug` already escaped these, and they aren't escaped twice.
			let debug = format!("{raw:?}");
			tracing::info!(path = ?hostile, "debug str");
			assert_escaped(&written.take(), debug.trim_matches('"'), 1, ansi);
			tracing::info!(path = hostile.as_str(), "str");
			assert_escaped(&written.take(), debug.trim_matches('"'), 1, ansi);

			let err = Refused(hostile.clone(), io::Error::other(hostile));
			tracing::info!(error = &err as &(dyn std::error::Error + 'static), "error");
			assert_escaped(&written.take(), escaped, 2, ansi);
		}
	}
}

#[test]
fn a_span_field_cannot_drive_the_terminal() {
	for ansi in [false, true] {
		for (raw, escaped) in CONTROLS {
			let written = Output::default();
			let _guard = subscribe(&written, ansi);
			let hostile = format!("demo{raw}END");
			let span = tracing::info_span!("session", path = %hostile, track = tracing::field::Empty);
			span.record("track", tracing::field::display(&hostile));
			let _entered = span.enter();
			tracing::info!("in the span");
			assert_escaped(&written.take(), escaped, 2, ansi);
		}
	}
}

/// Everything but a control character reads as `tracing-subscriber` writes it: colours, and its own
/// escaping of a message's control characters.
#[test]
fn other_output_is_unchanged() {
	fn log() {
		let err = Refused("demo".into(), io::Error::other("gone"));
		let _entered = tracing::info_span!("session", id = 7, path = %"demo/caf\u{e9}").entered();
		tracing::warn!(path = %"demo\ttab", track = ?"a\nb", error = &err as &(dyn std::error::Error + 'static), "refused");
		tracing::info!("literal \\n and \x1b[31mred\x07 \u{85}");
		tracing::debug!(count = 3);
	}
	fn lines(written: &Output) -> Vec<String> {
		// Each line starts with its timestamp, which differs between the two.
		written
			.take()
			.split_inclusive('\n')
			.map(|line| line.split_once("Z").unwrap().1.to_string())
			.collect()
	}
	for ansi in [false, true] {
		let (ours, plain) = (Output::default(), Output::default());
		let guard = subscribe(&ours, ansi);
		log();
		drop(guard);
		let guard = subscribe_plain(&plain, ansi);
		log();
		drop(guard);

		let (ours, plain) = (lines(&ours), lines(&plain));
		assert!(ours.len() >= 3, "{ours:?}");
		assert_eq!(ours, plain);
		assert_eq!(ours.concat().contains("\x1b["), ansi, "{ours:?}");
		assert!(ours.concat().contains("\\x1b[31mred\\x07"), "{ours:?}");
	}
}

/// A dependency on the `log` crate asks whether a level is on before it builds a message, as
/// retina does for each packet. A no must not cost the thread its next event.
#[test]
fn a_refused_check_keeps_the_next_event() {
	let written = Output::default();
	let _guard = subscribe(&written, false);
	// `CAPS` holds h2 to `warn`.
	assert!(!log::log_enabled!(target: "h2", log::Level::Debug));
	tracing::error!("the next event");
	let written = written.take();
	assert!(written.contains("the next event"), "{written:?}");
}

#[cfg(feature = "json")]
fn subscribe_json(written: &Output, rust_log: Option<&str>) -> tracing::subscriber::DefaultGuard {
	let writer = written.clone();
	let layer = super::json_output(move || writer.clone());
	let mut log = Log::new(tracing::Level::DEBUG);
	log.format = LogFormat::Json;
	log.subscriber_with(rust_log, layer).unwrap().0.set_default()
}

#[cfg(feature = "json")]
#[test]
fn json_output_is_valid_and_nests_event_fields() {
	let written = Output::default();
	let _guard = subscribe_json(&written, None);
	tracing::info!(timestamp = 7, path = "demo", "announced");

	let line = written.take();
	assert_eq!(line.lines().count(), 1, "{line:?}");
	let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
	assert_eq!(value["fields"]["timestamp"], 7);
	assert_eq!(value["fields"]["path"], "demo");
	assert_eq!(value["fields"]["message"], "announced");
	assert!(value["timestamp"].is_string());
}

#[cfg(feature = "json")]
#[test]
fn json_output_escapes_del_and_c1_controls() {
	for control in ['\x7f', '\u{9b}'] {
		let written = Output::default();
		let _guard = subscribe_json(&written, None);
		let hostile = format!("demo{control}END");
		let span = tracing::info_span!("session", path = %hostile);
		let _entered = span.enter();
		tracing::info!(path = %hostile, "message {hostile}");
		let line = written.take();
		let escaped = format!("demo\\u{:04x}END", u32::from(control));
		assert!(line.contains(&escaped), "{line:?}");
		assert!(!line.contains(control), "{line:?}");
		let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
		assert_eq!(value["fields"]["path"], hostile);
		assert_eq!(value["span"]["path"], hostile);
	}
}

#[cfg(feature = "json")]
#[test]
fn json_output_keeps_caps_and_hides_camera_urls() {
	let written = Output::default();
	let _guard = subscribe_json(&written, Some("trace,rustls=debug,retina::client=trace"));
	tracing::warn!(target: "retina::client", "rtsp://cam/?token=s3cret");
	assert_eq!(written.take(), "");
	tracing::error!(target: "retina::client", "still logged");
	assert!(written.take().contains("still logged"));
	tracing::info!(target: "rustls", "at info");
	assert!(written.take().contains("at info"));
	tracing::debug!(target: "rustls", "at debug");
	assert_eq!(written.take(), "");
}

#[cfg(not(feature = "json"))]
#[test]
fn json_format_requires_the_feature() {
	let log = Log {
		format: LogFormat::Json,
		..Log::default()
	};
	assert!(matches!(log.output(), Err(crate::Error::LogFormatUnavailable(_))));
}

#[cfg(target_os = "android")]
#[test]
fn json_format_is_rejected_on_android() {
	let log = Log {
		format: LogFormat::Json,
		..Log::default()
	};
	assert!(matches!(
		log.output(),
		Err(crate::Error::LogFormatUnavailable(
			"JSON logging is not supported on Android"
		))
	));
}
