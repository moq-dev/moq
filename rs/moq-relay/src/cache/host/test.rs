use super::*;

/// The running OS reports a plausible amount: some memory, and no more available than installed.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple", windows))]
#[test]
fn reads_this_host() {
	let memory = memory().unwrap();
	assert!(memory.total > 64 << 20, "{memory:?}");
	assert!(memory.available > 0 && memory.available <= memory.total, "{memory:?}");
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple", windows)))]
#[test]
fn fixed_cache_needs_no_host_memory() {
	assert_eq!(memory().unwrap_err().kind(), io::ErrorKind::Unsupported);
	let mut config = crate::cache::Config::default();
	config.headroom = Some(crate::Size::NONE);
	config.pins = Some(1024.into());
	config.capacity = Some(4096.into());
	assert!(config.init().unwrap().governor.is_none());
}

#[cfg(any(target_os = "linux", target_os = "android"))]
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
#[cfg(any(target_os = "linux", target_os = "android"))]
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

#[cfg(any(target_os = "linux", target_os = "android"))]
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
