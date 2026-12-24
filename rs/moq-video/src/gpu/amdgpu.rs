//! amdgpu's sysfs counters: dedicated memory and the VCN video engine's load.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use super::{Memory, Reading, Utilization};

#[cfg(test)]
mod test;

pub(super) struct Device {
	/// The PCI device's sysfs directory.
	path: PathBuf,
}

impl Device {
	pub(super) fn new(path: &Path) -> Self {
		Self { path: path.to_owned() }
	}

	pub(super) fn read(&self) -> Reading {
		let memory = self
			.number("mem_info_vram_used")
			.zip(self.number("mem_info_vram_total"))
			.map(|(used, total)| Memory { used, total });
		Reading {
			memory,
			// Every VCN encodes and decodes on the same instance.
			utilization: Utilization::shared(self.video()),
			..Reading::default()
		}
	}

	/// Fails with `EBUSY` while the GPU is suspended, which leaves the load unknown rather
	/// than waking it.
	fn video(&self) -> Option<f32> {
		let percent = match std::fs::read_to_string(self.path.join("vcn_busy_percent")) {
			Ok(text) => text.trim().parse().ok(),
			// Kernels before 6.14 report it only in the metrics table.
			Err(err) if err.kind() == ErrorKind::NotFound => {
				metrics(&std::fs::read(self.path.join("gpu_metrics")).ok()?)
			}
			Err(_) => None,
		};
		percent
			.filter(|percent| *percent <= 100)
			.map(|percent| f32::from(percent) / 100.0)
	}

	fn number<T: FromStr>(&self, file: &str) -> Option<T> {
		std::fs::read_to_string(self.path.join(file)).ok()?.trim().parse().ok()
	}
}

/// `average_mm_activity`, the video engine's percentage, from a `gpu_metrics` table.
///
/// Only the discrete VCN layouts, 1.1 to 1.3, which share a prefix. Integrated GPUs (2.x and
/// 3.x) scale it differently per chip, and a chip that measures nothing leaves it all ones.
fn metrics(table: &[u8]) -> Option<u16> {
	const ACTIVITY: usize = 20;
	match table.get(2..4)? {
		[1, 1..=3] => {}
		_ => return None,
	}
	let value = table.get(ACTIVITY..ACTIVITY + 2)?;
	Some(u16::from_ne_bytes(value.try_into().ok()?)).filter(|value| *value != u16::MAX)
}
