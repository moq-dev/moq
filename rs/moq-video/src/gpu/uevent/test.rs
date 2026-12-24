use super::*;

const PREFIX: &str = "/devices/pci0000:00/0000:00:01.0/0000:04:00.0/drm/";

/// A message as `kobject_uevent_env` lays it out, with the driver's own `fields`.
fn message(device: &str, fields: &[&str]) -> Vec<u8> {
	let mut message = format!("change@{device}\0ACTION=change\0DEVPATH={device}\0SUBSYSTEM=drm\0");
	for field in fields.iter().chain(&[
		"MAJOR=226",
		"MINOR=2",
		"DEVNAME=dri/card2",
		"DEVTYPE=drm_minor",
		"SEQNUM=9001",
	]) {
		message.push_str(field);
		message.push('\0');
	}
	message.into_bytes()
}

fn event(fields: &[&str]) -> Option<Kind> {
	let event = parse(&message(&format!("{PREFIX}card2"), fields), PREFIX)?;
	assert_eq!(event.sequence, 9001);
	Some(event.kind)
}

#[test]
fn a_wedge_names_whether_the_device_recovered() {
	// amdgpu, after a successful reset, with the task it blames.
	assert_eq!(event(&["WEDGED=none", "PID=4242", "TASK=game"]), Some(Kind::Reset));
	// i915 and xe, and the fallback for a method the kernel cannot name.
	for method in ["rebind,bus-reset", "vendor-specific", "cold-reset", "unknown"] {
		assert_eq!(event(&[&format!("WEDGED={method}")]), Some(Kind::Wedged), "{method}");
	}
}

#[test]
fn an_i915_reset_counts_once_it_ends() {
	assert_eq!(event(&["ERROR=1"]), None);
	assert_eq!(event(&["RESET=1"]), None);
	assert_eq!(event(&["ERROR=0"]), Some(Kind::Reset));
}

#[test]
fn other_events_and_other_devices_are_ignored() {
	assert_eq!(event(&["HOTPLUG=1", "CONNECTOR=97"]), None);
	// The bridge this GPU sits behind has its own path as a prefix.
	let other = "/devices/pci0000:00/0000:00:02.0/drm/card1";
	assert_eq!(parse(&message(other, &["WEDGED=unknown"]), PREFIX), None);
	assert_eq!(
		parse(
			&message("/devices/pci0000:00/0000:00:01.0/drm/card0", &["WEDGED=unknown"]),
			PREFIX
		),
		None
	);
	assert_eq!(parse(b"", PREFIX), None);
	assert_eq!(parse(b"\xff\0WEDGED=none\0", PREFIX), None);
}
