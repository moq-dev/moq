use super::*;

/// A version 1.3 `gpu_metrics` table recorded from an RX 9070 while VA-API ran, when
/// `vcn_busy_percent` read 61 too.
const RECORDED: &str = "78000103140019001600190019001900060001003d002200ffffffffffffffff252ed9c437910000\
	4804ffff020660074c050000000048045b050403750b9808750b980800000000000010001900ffffffffffffffffffff\
	ffffffffffffffffffffffffffffffff94038d02e204ffff0000000000000000";

/// [`RECORDED`] relabelled as `version`.
fn table(version: [u8; 2]) -> Vec<u8> {
	let hex: String = RECORDED.split_whitespace().collect();
	let mut table: Vec<u8> = (0..hex.len())
		.step_by(2)
		.map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
		.collect();
	assert_eq!(table.len(), usize::from(u16::from_ne_bytes([table[0], table[1]])));
	table[2..4].copy_from_slice(&version);
	table
}

/// A device directory holding `files`.
fn device(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Device) {
	let dir = tempfile::tempdir().unwrap();
	for (name, content) in files {
		std::fs::write(dir.path().join(name), content).unwrap();
	}
	let device = Device::new(dir.path());
	(dir, device)
}

#[test]
fn reads_the_video_engine_from_the_discrete_metrics_layouts() {
	for revision in 1..=3 {
		assert_eq!(metrics(&table([1, revision])), Some(61));
	}
	// 1.0 and 2.x place other values there.
	for version in [[1, 0], [1, 4], [2, 1], [3, 0]] {
		assert_eq!(metrics(&table(version)), None, "{version:?}");
	}
	assert_eq!(metrics(&table([1, 3])[..21]), None, "a short read");
	assert_eq!(metrics(&[]), None);
}

#[test]
fn an_unmeasured_engine_is_absent() {
	let mut table = table([1, 3]);
	table[20..22].fill(0xff);
	assert_eq!(metrics(&table), None);
}

#[test]
fn the_named_percentage_wins_over_the_table() {
	let (_dir, device) = device(&[
		("vcn_busy_percent", b"37\n"),
		("gpu_metrics", &table([1, 3])),
		("mem_info_vram_used", b"59912192\n"),
		("mem_info_vram_total", b"17095983104\n"),
	]);
	let reading = device.read();
	assert_eq!(reading.utilization, Utilization::shared(Some(0.37)));
	assert_eq!(
		reading.memory,
		Some(Memory {
			used: 59912192,
			total: 17095983104
		})
	);
	assert_eq!(reading.encoders, None);
}

#[test]
fn an_older_kernel_reports_only_the_table() {
	let (_dir, device) = device(&[("gpu_metrics", &table([1, 3]))]);
	assert_eq!(device.read().utilization, Utilization::shared(Some(0.61)));
}

#[test]
fn a_missing_or_malformed_counter_is_absent() {
	let (_dir, empty) = device(&[]);
	assert_eq!(empty.read(), Reading::default());
	let (_dir, broken) = device(&[
		("vcn_busy_percent", b"busy"),
		("gpu_metrics", &table([1, 3])),
		("mem_info_vram_used", b"1"),
	]);
	assert_eq!(broken.read(), Reading::default());
}
