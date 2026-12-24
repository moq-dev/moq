//! i915's perf counters: how long each video engine (VCS) was busy.
//!
//! They count for every process, so the kernel asks for `CAP_PERFMON` or a
//! `perf_event_paranoid` of 0 or less.

use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};

use super::{Reading, Utilization};

#[cfg(test)]
mod test;

pub(super) struct Device {
	engines: Vec<Engine>,
}

struct Engine {
	counter: File,
	last: Sample,
}

/// A busy counter and how long it has counted, both in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
	busy: u64,
	elapsed: u64,
}

impl Device {
	/// `None` when this kernel or this process's permissions do not provide the counters.
	pub(super) fn open(device: &Path) -> Option<Self> {
		let pmu = pmu(device, Path::new("/sys/bus/event_source/devices"))?;
		let events = Events::read(&pmu)?;
		let engines = events
			.busy
			.iter()
			.map(|config| {
				let mut counter = open(events.pmu, *config, events.cpu)?;
				let last = sample(&mut counter)?;
				Ok(Engine { counter, last })
			})
			.collect::<std::io::Result<Vec<_>>>();
		match engines {
			Ok(engines) if !engines.is_empty() => Some(Self { engines }),
			Ok(_) => None,
			Err(err) => {
				tracing::debug!(%err, pmu = %pmu.display(), "no video engine counters");
				None
			}
		}
	}

	pub(super) fn read(&mut self) -> Reading {
		let mut total = Some(0.0);
		for engine in &mut self.engines {
			// Read every engine even past a failure, so all cover the same interval next time.
			let busy = sample(&mut engine.counter)
				.ok()
				.and_then(|now| busy(std::mem::replace(&mut engine.last, now), now));
			total = total.zip(busy).map(|(total, busy)| total + busy);
		}
		Reading {
			// Every VCS decodes and encodes, and the driver balances sessions across them.
			utilization: Utilization::shared(total.map(|total| total / self.engines.len() as f32)),
			..Reading::default()
		}
	}
}

/// The busy share between two samples, or `None` when no time passed.
fn busy(from: Sample, to: Sample) -> Option<f32> {
	let elapsed = to.elapsed.checked_sub(from.elapsed).filter(|elapsed| *elapsed != 0)?;
	let busy = to.busy.checked_sub(from.busy)?;
	Some((busy as f64 / elapsed as f64).min(1.0) as f32)
}

/// The perf device of the GPU at sysfs path `device`: named by PCI address for a discrete
/// GPU, and plain `i915` for the integrated one, which always sits at 00:02.0.
fn pmu(device: &Path, sources: &Path) -> Option<PathBuf> {
	let slot = device.file_name()?.to_str()?;
	let named = sources.join(format!("i915_{}", slot.replace(':', "_")));
	if named.exists() {
		return Some(named);
	}
	Some(sources.join("i915")).filter(|pmu| slot == "0000:00:02.0" && pmu.exists())
}

/// What a perf device's sysfs directory says to open.
#[derive(Debug, PartialEq)]
struct Events {
	/// The perf type.
	pmu: u32,
	/// The CPU that reads it.
	cpu: i32,
	/// The `config` of each VCS engine's busy counter.
	busy: Vec<u64>,
}

impl Events {
	fn read(pmu: &Path) -> Option<Self> {
		let text = |file: &str| std::fs::read_to_string(pmu.join(file)).ok();
		let mut busy = Vec::new();
		for event in std::fs::read_dir(pmu.join("events")).ok()? {
			let event = event.ok()?;
			let name = event.file_name();
			let engine = name
				.to_str()
				.and_then(|name| name.strip_prefix("vcs")?.strip_suffix("-busy"));
			if engine.is_some_and(|engine| engine.parse::<u8>().is_ok()) {
				let text = std::fs::read_to_string(event.path()).ok()?;
				let config = text.trim().strip_prefix("config=0x")?;
				busy.push(u64::from_str_radix(config, 16).ok()?);
			}
		}
		busy.sort_unstable();
		Some(Self {
			pmu: text("type")?.trim().parse().ok()?,
			// A list such as `0-3,8`, of which any one reads the counter.
			cpu: text("cpumask")?.split([',', '-']).next()?.trim().parse().ok()?,
			busy,
		})
	}
}

/// The first published layout of `struct perf_event_attr`, which every kernel accepts.
#[repr(C)]
#[derive(Default)]
struct Attr {
	kind: u32,
	size: u32,
	config: u64,
	sample_period: u64,
	sample_type: u64,
	read_format: u64,
	flags: u64,
	wakeup_events: u32,
	bp_type: u32,
	config1: u64,
}

fn open(pmu: u32, config: u64, cpu: i32) -> std::io::Result<File> {
	const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1;
	const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
	let attr = Attr {
		kind: pmu,
		size: size_of::<Attr>() as u32,
		config,
		read_format: PERF_FORMAT_TOTAL_TIME_ENABLED,
		..Attr::default()
	};
	// SAFETY: `attr` is live and declares its own size. Every process (-1), no group (-1).
	let fd = unsafe {
		libc::syscall(
			libc::SYS_perf_event_open,
			&raw const attr,
			-1 as libc::pid_t,
			cpu,
			-1 as libc::c_int,
			PERF_FLAG_FD_CLOEXEC,
		)
	};
	if fd < 0 {
		return Err(std::io::Error::last_os_error());
	}
	// SAFETY: the kernel just returned this descriptor, which nothing else owns.
	Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn sample(counter: &mut File) -> std::io::Result<Sample> {
	let mut value = [0; 16];
	counter.read_exact(&mut value)?;
	let (busy, elapsed) = value.split_at(8);
	let word = |bytes: &[u8]| u64::from_ne_bytes(bytes.try_into().expect("half of 16 bytes"));
	Ok(Sample {
		busy: word(busy),
		elapsed: word(elapsed),
	})
}
