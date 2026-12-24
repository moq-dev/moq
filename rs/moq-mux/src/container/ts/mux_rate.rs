//! Measuring a transport stream's multiplex rate from its PCR clock.
//!
//! A constant-rate multiplexer paces its packets on the PCR clock, so the packets
//! between two PCRs over the ticks between them is the rate of the whole
//! multiplex, stuffing included. [`Meter`] takes every PCR on the clock PID, with
//! the input's packet count at it. A window publishes a rate only if the samples
//! agree and bursts or dips outside the sample pace do not recur. Frame-paced VBR
//! can have identical sample averages despite bursts and dips between PCRs.
//! A window that holds no constant rate records the multiplex as variable-rate.
//! A clock break restarts measurement but keeps the verdict until the next window
//! confirms or replaces it.

/// The PCR clock, in Hz.
const PCR_HZ: u64 = 27_000_000;
/// Bits per transport packet.
pub(super) const PACKET_BITS: u64 = 188 * 8;
/// The 33-bit base times 300 plus the 9-bit extension: the PCR wraps here.
pub(super) const PCR_WRAP: u64 = (1 << 33) * 300;
/// How much PCR time one window spans before it is judged.
const WINDOW: u64 = 2 * PCR_HZ;
/// Intervals are pooled into samples this long before they are compared. One
/// packet of rounding, or a clock a hardware muxer stamps at half-millisecond
/// granularity, is a few percent of one 25 ms interval but well inside the
/// tolerance over half a second.
const SAMPLE: u64 = WINDOW / 4;
/// A hardware clock may round each PCR to the nearest half millisecond.
const PCR_ROUNDING: u64 = PCR_HZ / 2_000;
/// A PCR interval longer than this is a gap or a wrap gone wrong, not a sample:
/// TR 101 290 already flags anything over 100 ms.
pub(super) const MAX_INTERVAL: u64 = PCR_HZ;
/// How far one sample may sit from a rate and still agree with it, in thousandths.
/// A hardware multiplexer's rate wanders more than a percent between half-second
/// samples while its whole-window average holds far tighter.
const AGREEMENT: u64 = 20;
/// How far a stable window must fall before the published rate follows it, in
/// thousandths, so packet loss does not keep lowering the catalog.
const DRIFT: u64 = 10;

/// Packets over the PCR ticks they were paced across.
#[derive(Clone, Copy, Default)]
struct Interval {
	packets: u64,
	ticks: u64,
	/// Bounds on the rate that can carry every PCR interval in this sample.
	floor: u64,
	ceil: Option<u64>,
}

impl Interval {
	fn add(&mut self, other: Interval) {
		self.packets += other.packets;
		self.ticks += other.ticks;
		self.floor = self.floor.max(other.floor);
		self.ceil = self.ceil.into_iter().chain(other.ceil).min();
	}

	fn rate(&self) -> u64 {
		rate(self.packets, self.ticks)
	}

	fn agrees(&self, rate: u64) -> bool {
		// Hardware muxes drift between samples. Judge every interval against the
		// pace of its own sample, then check that pace against the window.
		let sample = self.rate();
		self.floor.saturating_sub(sample) * 1000 <= sample * AGREEMENT
			&& sample.abs_diff(rate) * 1000 <= rate * AGREEMENT
	}

	/// Whether an interval carried fewer packets than the sample's pace.
	fn dips(&self) -> bool {
		self.ceil.is_some_and(|ceil| self.rate() > ceil)
	}
}

/// Bits per second for `packets` spread over `ticks` of the 27 MHz clock.
fn rate(packets: u64, ticks: u64) -> u64 {
	(u128::from(packets) * u128::from(PACKET_BITS) * u128::from(PCR_HZ) / u128::from(ticks)) as u64
}

/// What the windows judged so far say of the multiplex's rate.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Verdict {
	/// No window has completed.
	#[default]
	Unmeasured,
	/// The last window to settle it held no constant rate.
	Variable,
	/// Constant, at this many bits per second.
	Constant(u64),
}

/// Tracks the multiplex rate and the verdict currently recorded for it.
#[derive(Clone, Default)]
pub(super) struct Meter {
	/// The last PCR seen, in 27 MHz ticks.
	last: Option<u64>,
	/// The input's packet count at `last`.
	mark: u64,
	/// The sample being pooled from PCR intervals.
	sample: Interval,
	/// The completed samples of the window being collected.
	window: Vec<Interval>,
	verdict: Verdict,
}

impl Meter {
	/// A meter whose catalog already records `published`, measured on this multiplex before,
	/// which the next windows confirm or replace.
	pub fn measured(published: Option<u64>) -> Self {
		Self {
			verdict: match published {
				None => Verdict::Unmeasured,
				Some(0) => Verdict::Variable,
				Some(rate) => Verdict::Constant(rate),
			},
			..Default::default()
		}
	}

	/// The catalog's `muxRate`: absent until a window completes, zero for a variable rate.
	pub fn published(&self) -> Option<u64> {
		match self.verdict {
			Verdict::Unmeasured => None,
			Verdict::Variable => Some(0),
			Verdict::Constant(rate) => Some(rate),
		}
	}

	/// The rate the packets are paced at, `None` unless measured as constant.
	pub fn constant(&self) -> Option<u64> {
		match self.verdict {
			Verdict::Constant(rate) => Some(rate),
			Verdict::Unmeasured | Verdict::Variable => None,
		}
	}

	/// Whether a PCR has started measurement on this import's clock.
	#[cfg(test)]
	pub fn started(&self) -> bool {
		self.last.is_some()
	}

	/// A PCR arrived on the clock PID, carried by packet number `packets` of the input,
	/// counting every PID and null stuffing. Returns whether [`published`](Self::published)
	/// changed.
	pub fn pcr(&mut self, pcr: u64, packets: u64) -> bool {
		let packets = packets - std::mem::replace(&mut self.mark, packets);
		let Some(last) = self.last.replace(pcr) else {
			return false;
		};
		// The clock wraps at 2^33 * 300 ticks, so a small forward step past the wrap
		// reads as a huge one here and is caught by the interval cap below.
		let ticks = (pcr + PCR_WRAP - last) % PCR_WRAP;
		if ticks == 0 || ticks > MAX_INTERVAL {
			// A stalled or backwards clock with no discontinuity flag is a break all the same.
			self.discontinuity();
			self.last = Some(pcr);
			return false;
		}
		// Frame-paced VBR can average the same packet count every half second.
		// A constant rate must also fit the bursts between PCRs, allowing for
		// a PAT/PMT pair before the PCR or packet and hardware clock rounding.
		let floor = rate(packets.saturating_sub(2), ticks).min(rate(packets.saturating_sub(1), ticks + PCR_ROUNDING));
		// Tables add packets, never remove them. Only rounding can explain
		// a dip. An interval within the clock resolution gives no upper bound.
		let ceil = (ticks > PCR_ROUNDING).then(|| rate(packets + 1, ticks - PCR_ROUNDING));
		self.sample.add(Interval {
			packets,
			ticks,
			floor,
			ceil,
		});
		if self.sample.ticks < SAMPLE && self.sample.ticks + self.window.iter().map(|s| s.ticks).sum::<u64>() < WINDOW {
			return false;
		}
		self.window.push(std::mem::take(&mut self.sample));
		if self.window.iter().map(|s| s.ticks).sum::<u64>() < WINDOW {
			return false;
		}
		self.judge()
	}

	/// The clock PID declared a system time-base discontinuity, or the clock PID
	/// itself changed. No interval spans it, so the window starts over, but the verdict
	/// stands until a window after it judges it: the multiplex's packets keep their pace across a
	/// break of the clock stamping them.
	pub fn discontinuity(&mut self) {
		self.last = None;
		self.sample = Interval::default();
		self.window.clear();
	}

	/// Judge the full window and discard it.
	fn judge(&mut self) -> bool {
		let window = std::mem::take(&mut self.window);
		let mut whole = Interval::default();
		window.iter().for_each(|s| whole.add(*s));
		let packet = (PACKET_BITS * PCR_HZ).div_ceil(whole.ticks);
		let rate = whole.rate();
		// A hardware clock can wander enough for an isolated burst to need
		// the drift allowance. Recurring bursts rule out a constant pace.
		let bursts = window.iter().filter(|s| s.floor > s.rate()).count();
		// So can an isolated dip, which is what a lost datagram leaves.
		let dips = window.iter().filter(|s| s.dips()).count();
		let stable = bursts <= 1 && dips <= 1 && window.iter().all(|s| s.agrees(rate));
		let verdict = match self.verdict {
			// Loss only lowers a measurement. Recover after one good window, while
			// tolerating one packet of rounding and retaining downward hysteresis.
			Verdict::Constant(published) if stable => {
				let drifted = if rate > published {
					rate - published > packet
				} else {
					(published - rate) * 1000 > published * DRIFT
				};
				Verdict::Constant(if drifted { rate } else { published })
			}
			_ if stable => Verdict::Constant(rate),
			// An unstable window still holding samples at the published rate is a
			// glitch in a source that is otherwise the same; one holding none is a
			// source that stopped being constant-rate.
			Verdict::Constant(published) if bursts <= 1 && window.iter().any(|s| !s.dips() && s.agrees(published)) => {
				self.verdict
			}
			_ => Verdict::Variable,
		};
		std::mem::replace(&mut self.verdict, verdict) != verdict
	}
}

#[cfg(test)]
mod test;
