//! The plugin's own subscriber: its `RUST_LOG` directives, its escaping, and what it leaves the host.
//!
//! Its own test binary, since the global subscriber is process-wide.

#[test]
fn rust_log_filters_by_span_and_field() {
	if !test_env::Env::default()
		.set("RUST_LOG", "warn,moq_net[conn]=debug,moq_net[{id=7}]=debug")
		.isolate()
	{
		return;
	}

	gst::init().unwrap();
	gstmoq::plugin_register_static().expect("register moq plugin");

	let debug = || tracing::enabled!(target: "moq_net", tracing::Level::DEBUG);
	assert!(!debug());
	tracing::info_span!(target: "moq_net", "conn").in_scope(|| assert!(debug()));
	tracing::info_span!(target: "moq_net", "other", id = 7).in_scope(|| assert!(debug()));
	tracing::info_span!(target: "moq_net", "other", id = 8).in_scope(|| assert!(!debug()));
}

#[test]
fn a_host_can_set_its_log_logger_after_the_plugin() {
	const CHILD: &str = "MOQ_GST_LOG_CHILD";

	struct Host;

	impl log::Log for Host {
		fn enabled(&self, _: &log::Metadata<'_>) -> bool {
			true
		}

		fn log(&self, record: &log::Record<'_>) {
			eprintln!("host got {}", record.args());
		}

		fn flush(&self) {}
	}

	// A child of its own rather than `test_env`'s, to read what the subscriber writes to stderr.
	if std::env::var_os(CHILD).is_none() {
		let output = std::process::Command::new(std::env::current_exe().unwrap())
			.args([
				"a_host_can_set_its_log_logger_after_the_plugin",
				"--exact",
				"--nocapture",
			])
			.env(CHILD, "1")
			.env("RUST_LOG", "warn,moq_net[conn]=debug")
			.output()
			.unwrap();
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		assert_eq!(stderr.matches("host got record").count(), 1, "{stderr:?}");
		assert!(stderr.contains("demo\\x1b[31m\\x07"), "{stderr:?}");
		return;
	}

	gst::init().unwrap();
	gstmoq::plugin_register_static().expect("register moq plugin");

	log::set_logger(&Host).expect("the plugin left the logger to its host");
	log::set_max_level(log::LevelFilter::Info);
	log::info!("record");
	tracing::info_span!(target: "moq_net", "conn")
		.in_scope(|| tracing::debug!(target: "moq_net", path = %"demo\x1b[31m\x07", "dialed"));
}
