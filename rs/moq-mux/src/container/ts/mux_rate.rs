//! Map the catalog's zero sentinel to and from a measured variable rate.

use kodecs_mpegts::mux_rate::{self, Verdict};
pub(super) use mux_rate::{MAX_INTERVAL, PCR_WRAP};

/// What a catalog's recorded `rate` says was measured before.
pub(super) fn verdict(rate: Option<u64>) -> Verdict {
	match rate {
		None => Verdict::Unmeasured,
		Some(0) => Verdict::Variable,
		Some(rate) => Verdict::Constant(rate),
	}
}

/// The rate a catalog records for `verdict`.
pub(super) fn published(verdict: Verdict) -> Option<u64> {
	match verdict {
		Verdict::Unmeasured => None,
		Verdict::Variable => Some(0),
		Verdict::Constant(rate) => Some(rate),
	}
}

#[derive(Clone, Default)]
pub(super) struct Meter(mux_rate::Meter);

impl Meter {
	pub(super) fn measured(rate: Option<u64>) -> Self {
		Self(mux_rate::Meter::judged(verdict(rate)))
	}

	pub(super) fn published(&self) -> Option<u64> {
		published(self.0.verdict())
	}

	#[cfg(test)]
	pub(super) fn constant(&self) -> Option<u64> {
		self.0.published()
	}

	#[cfg(test)]
	pub(super) fn started(&self) -> bool {
		self.0.started()
	}

	pub(super) fn pcr(&mut self, pcr: u64, packets: u64) -> bool {
		// The engine reports changes to the constant rate only. The first
		// completed variable window also needs a catalog update.
		let before = self.0.verdict();
		self.0.pcr(pcr, packets);
		self.0.verdict() != before
	}

	pub(super) fn discontinuity(&mut self) {
		self.0.discontinuity();
	}
}

#[cfg(test)]
mod test;
