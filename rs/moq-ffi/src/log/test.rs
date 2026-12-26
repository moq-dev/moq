use super::*;

const CHILD: &str = "MOQ_FFI_LOG_CHILD";

/// What `body` writes to stderr with this `RUST_LOG`, or `None` in the child process that runs it.
///
/// The subscriber is process-wide and logs to stderr, so each case needs a process of its own.
fn logged(rust_log: Option<&str>, body: fn()) -> Option<String> {
	if std::env::var_os(CHILD).is_some() {
		body();
		return None;
	}
	let mut child = std::process::Command::new(std::env::current_exe().unwrap());
	child
		.args([std::thread::current().name().unwrap(), "--exact", "--nocapture"])
		.env(CHILD, "1")
		.env_remove("RUST_LOG");
	if let Some(rust_log) = rust_log {
		child.env("RUST_LOG", rust_log);
	}
	let output = child.output().unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	Some(stderr)
}

/// Log one event at each level, as we do and as a dependency with a cap of its own does.
fn log_each_level(when: &str) {
	tracing::error!("{when} error");
	tracing::warn!("{when} warn");
	tracing::info!("{when} info");
	tracing::warn!(target: "rustls", "{when} rustls warn");
}

#[test]
fn errors_show_until_the_app_picks_a_level() {
	let Some(stderr) = logged(None, || {
		log_each_level("unstarted");
		crate::ffi::runtime();
		log_each_level("default");
		moq_log_level("warn".into()).unwrap();
		log_each_level("chosen");
		assert!(moq_log_level("info".into()).is_err());
		log_each_level("refused");
	}) else {
		return;
	};
	let lines: Vec<_> = stderr
		.lines()
		.filter_map(|line| {
			["unstarted", "default", "chosen", "refused"]
				.iter()
				.find_map(|when| line.find(&format!("{when} ")).map(|at| &line[at..]))
		})
		.collect();
	let expected = [
		"default error",
		"chosen error",
		"chosen warn",
		"chosen rustls warn",
		"refused error",
		"refused warn",
		"refused rustls warn",
	];
	assert_eq!(lines, expected, "{stderr}");
}

#[test]
fn a_level_picked_first_survives_the_start() {
	let Some(stderr) = logged(None, || {
		moq_log_level("info".into()).unwrap();
		crate::ffi::runtime();
		tracing::info!("still info");
	}) else {
		return;
	};
	assert!(stderr.contains("still info"), "{stderr}");
}

#[test]
fn rust_log_overrides_the_default() {
	let Some(stderr) = logged(Some("off"), || {
		crate::ffi::runtime();
		log_each_level("off");
		tracing::error!(target: "rustls", "off rustls error");
	}) else {
		return;
	};
	assert!(!stderr.contains("off "), "{stderr}");
}
