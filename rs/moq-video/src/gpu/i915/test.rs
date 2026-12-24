use super::*;

/// A perf device directory as i915 publishes it, recorded from an Arrow Lake GPU.
fn source(root: &Path, name: &str) -> PathBuf {
	let pmu = root.join(name);
	std::fs::create_dir_all(pmu.join("events")).unwrap();
	for (file, content) in [
		("type", "43\n"),
		("cpumask", "0\n"),
		("events/vcs0-busy", "config=0x2000\n"),
		("events/vcs0-busy.unit", "ns\n"),
		("events/vcs0-sema", "config=0x2002\n"),
		("events/vcs1-busy", "config=0x2010\n"),
		("events/vecs0-busy", "config=0x3000\n"),
		("events/rcs0-busy", "config=0x0\n"),
	] {
		std::fs::write(pmu.join(file), content).unwrap();
	}
	pmu
}

#[test]
fn opens_the_busy_counter_of_every_video_engine_only() {
	let root = tempfile::tempdir().unwrap();
	let expected = Events {
		pmu: 43,
		cpu: 0,
		busy: vec![0x2000, 0x2010],
	};
	assert_eq!(Events::read(&source(root.path(), "i915")), Some(expected));
	assert_eq!(Events::read(&root.path().join("missing")), None);
}

#[test]
fn the_perf_device_is_the_gpus_own() {
	let root = tempfile::tempdir().unwrap();
	let integrated = Path::new("/sys/devices/pci0000:00/0000:00:02.0");
	let discrete = Path::new("/sys/devices/pci0000:00/0000:00:01.0/0000:03:00.0");
	assert_eq!(pmu(integrated, root.path()), None);

	let shared = source(root.path(), "i915");
	assert_eq!(pmu(integrated, root.path()), Some(shared));
	assert_eq!(pmu(discrete, root.path()), None, "another GPU's counters");

	let named = source(root.path(), "i915_0000_03_00.0");
	assert_eq!(pmu(discrete, root.path()), Some(named));
}

#[test]
fn utilization_is_the_busy_share_of_the_interval() {
	let at = |busy, elapsed| Sample { busy, elapsed };
	assert_eq!(busy(at(100, 1_000), at(350, 2_000)), Some(0.25));
	// The two counters are not read at one instant, so a saturated engine can pass its interval.
	assert_eq!(busy(at(0, 0), at(1_010, 1_000)), Some(1.0));
	assert_eq!(busy(at(5, 1_000), at(5, 1_000)), None, "no time passed");
	assert_eq!(busy(at(5, 1_000), at(4, 2_000)), None, "the counter restarted");
}
