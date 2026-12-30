//! Maps the ambient kio clock onto the monotonic instants the sans-IO engine takes.
#![expect(
	clippy::disallowed_types,
	clippy::disallowed_methods,
	reason = "kodecs-mpegts accepts std::time::Instant at this adapter boundary"
)]

use kio::clock::Instant;

/// One moment read on both clocks, which every other is measured from. The engine only compares
/// the instants it is given with each other, so the host's own reading never matters.
#[derive(Clone, Copy)]
pub(super) struct Bridge {
	kio: Instant,
	std: std::time::Instant,
}

impl Default for Bridge {
	fn default() -> Self {
		Self {
			kio: Instant::now(),
			std: std::time::Instant::now(),
		}
	}
}

impl Bridge {
	pub fn to_std(self, at: Instant) -> std::time::Instant {
		self.std + at.saturating_duration_since(self.kio)
	}

	pub fn to_kio(self, at: std::time::Instant) -> Instant {
		self.kio.saturating_add(at.saturating_duration_since(self.std))
	}

	/// A chunk arriving now, and sent at `sent` when the transport says.
	pub fn arrival(self, sent: Option<kio::clock::Wall>) -> kodecs_mpegts::demux::Arrival {
		kodecs_mpegts::demux::Arrival::new(self.to_std(Instant::now()), sent.map(Into::into))
	}
}
