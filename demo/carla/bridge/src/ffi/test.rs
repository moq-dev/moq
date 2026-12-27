use std::io::Write;
use std::mem::offset_of;
use std::process::{Command, Stdio};

use super::*;

/// The plugin compares the header's version with the library's, so the two must agree.
#[test]
fn abi_constants_match_header() {
	assert_eq!(carla_bridge_abi_version(), 1);
	assert_eq!((RGBA, BGRA), (0, 1));
	assert_eq!((SLOT_FRESH, SLOT_ENCODED, SLOT_SKIPPED), (0, 1, 2));
	let header = include_str!("../../include/carla_bridge.h");
	for line in [
		"#define CARLA_BRIDGE_ABI_VERSION 1u",
		"uint32_t carla_bridge_abi_version(void);",
		"#define CARLA_BRIDGE_RGBA 0u",
		"#define CARLA_BRIDGE_BGRA 1u",
		"#define CARLA_BRIDGE_SLOT_FRESH 0u",
		"#define CARLA_BRIDGE_SLOT_ENCODED 1u",
		"#define CARLA_BRIDGE_SLOT_SKIPPED 2u",
	] {
		assert!(header.lines().any(|l| l == line), "header lacks `{line}`");
	}
}

#[test]
fn acquired_layout_matches_abi_v1() {
	assert_eq!(size_of::<CarlaBridgeAcquired>(), 24);
	assert_eq!(offset_of!(CarlaBridgeAcquired, slot), 0);
	assert_eq!(offset_of!(CarlaBridgeAcquired, previous), 4);
	assert_eq!(offset_of!(CarlaBridgeAcquired, wait), 8);
	assert_eq!(offset_of!(CarlaBridgeAcquired, ready), 16);

	// Check the plugin's view too, including a header-only field reorder.
	let mut cc = Command::new("cc")
		.args(["-std=c11", "-x", "c", "-fsyntax-only", "-"])
		.stdin(Stdio::piped())
		.spawn()
		.unwrap();
	writeln!(
		cc.stdin.take().unwrap(),
		r#"
		#include <stddef.h>
		{}
		_Static_assert(sizeof(CarlaBridgeAcquired) == 24, "size");
		_Static_assert(offsetof(CarlaBridgeAcquired, slot) == 0, "slot");
		_Static_assert(offsetof(CarlaBridgeAcquired, previous) == 4, "previous");
		_Static_assert(offsetof(CarlaBridgeAcquired, wait) == 8, "wait");
		_Static_assert(offsetof(CarlaBridgeAcquired, ready) == 16, "ready");
	"#,
		include_str!("../../include/carla_bridge.h")
	)
	.unwrap();
	assert!(cc.wait().unwrap().success());
}

/// Set only in the child [`open_logs`] spawns.
const CHILD: &str = "CARLA_BRIDGE_TEST_CHILD";

/// Open a source twice in a process whose `RUST_LOG` is `filter`, returning its stderr.
///
/// A process of its own because the subscriber and the environment are
/// process-wide. The socket's directory does not exist, so each open fails.
fn open_logs(filter: Option<&str>) -> String {
	let mut child = Command::new(std::env::current_exe().unwrap());
	child
		.args(["--exact", "ffi::test::open_child", "--nocapture"])
		.env(CHILD, "1")
		.env_remove("RUST_LOG");
	if let Some(filter) = filter {
		child.env("RUST_LOG", filter);
	}
	let output = child.output().unwrap();
	assert!(output.status.success(), "{output:?}");
	String::from_utf8(output.stderr).unwrap()
}

#[test]
fn open_child() {
	if std::env::var_os(CHILD).is_none() {
		return;
	}
	let uuid = [0u8; 16];
	for _ in 0..2 {
		// SAFETY: the strings are NUL-terminated and each UUID is 16 bytes.
		let source = unsafe {
			carla_bridge_source_open(
				c"/nonexistent/bridge.sock".as_ptr(),
				c"truck1/front".as_ptr(),
				uuid.as_ptr(),
				uuid.as_ptr(),
				1280,
				720,
				0,
				3,
			)
		};
		assert!(source.is_null());
	}
	tracing::info!("info event");
	tracing::debug!("debug event");
}

#[test]
fn open_logs_to_stderr_once() {
	let log = open_logs(None);
	assert_eq!(log.matches("CARLA bridge call failed").count(), 2, "{log}");
	assert!(log.contains("info event"), "{log}");
	assert!(!log.contains("debug event"), "{log}");
}

#[test]
fn rust_log_filters() {
	let log = open_logs(Some("off"));
	assert!(!log.contains("CARLA bridge call failed"), "{log}");
	assert!(open_logs(Some("carla_bridge=debug")).contains("debug event"));
}
