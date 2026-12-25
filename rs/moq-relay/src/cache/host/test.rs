use super::*;

/// The running OS reports a plausible amount: some memory, and no more available than installed.
#[test]
fn reads_this_host() {
	let memory = memory().unwrap();
	assert!(memory.total > 64 << 20, "{memory:?}");
	assert!(memory.available > 0 && memory.available <= memory.total, "{memory:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn parses_total_and_available() {
	let meminfo = "\
MemTotal:       65536000 kB
MemFree:         1024000 kB
MemAvailable:   32768000 kB
Buffers:          512000 kB
SwapTotal:             0 kB
HugePages_Total:       0
";
	assert_eq!(
		parse(meminfo),
		Some(Limit {
			total: 65_536_000 * 1024,
			available: 32_768_000 * 1024
		})
	);
}

/// Linux before 3.14 has no `MemAvailable`.
#[cfg(target_os = "linux")]
#[test]
fn falls_back_to_free() {
	assert_eq!(
		parse("MemTotal: 2000 kB\nMemFree: 500 kB\n"),
		Some(Limit {
			total: 2000 * 1024,
			available: 500 * 1024
		})
	);
}

#[cfg(target_os = "linux")]
#[test]
fn rejects_missing_or_garbage() {
	for meminfo in [
		"",
		"MemTotal: 2000 kB\n",
		"MemAvailable: 500 kB\n",
		"MemTotal: lots kB\nMemAvailable: 500 kB\n",
		"MemTotal: 2000\nMemAvailable: 500\n",
		"MemTotal: 18446744073709551615 kB\nMemAvailable: 500 kB\n",
	] {
		assert_eq!(parse(meminfo), None, "{meminfo:?}");
	}
}
