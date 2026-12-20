#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(verus_keep_ghost)]
verus! {
    impl MaxFilter {
        pub(crate) open spec fn uninitialized(&self) -> bool {
            self.samples[0].value.is_none() && self.samples[1].value.is_none() && self.samples[2].value.is_none()
        }
        pub(crate) open spec fn inv(&self) -> bool {
            self.samples[0].value.is_some() && self.samples[1].value.is_some() && self.samples[2].value.is_some()
                && self.samples[0].value.unwrap() >= self.samples[1].value.unwrap()
                && self.samples[1].value.unwrap() >= self.samples[2].value.unwrap()
                && self.samples[0].round <= self.samples[1].round && self.samples[1].round <= self.samples[2].round
        }
    }
}

use std::fmt::Debug;

#[cfg_attr(verus_keep_ghost, verus_verify)]
const MAX_FILTER_LEN: usize = 3;

/// Tracks the maximum value of a data stream over a fixed time window
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Debug)]
pub(crate) struct MaxFilter {
    pub(crate) window: u64,
    // sample on index 0 has the maximum value followed in descending order
    // by samples on index 1 and then 2
    pub(crate) samples: [MaxSample; MAX_FILTER_LEN],
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl MaxFilter {
    pub(super) fn new(window: u64) -> Self {
        Self {
            window,
            samples: [Default::default(); MAX_FILTER_LEN],
        }
    }
    pub(super) fn get_max(&self) -> u64 {
        self.samples[0].value.unwrap_or(0)
    }

    /// Update the tracked maximum with a new `measurement` at `current_round`
    ///
    /// `current_round` represents a sequence number counting upwards from 0 monotonically
    /// `measurement` is what is tracked as the max values over time
    #[cfg_attr(verus_keep_ghost, verus_verify)]
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            self.uninitialized() || (self.inv() && current_round >= self.samples[2].round),
        ensures
            final(self).inv(),
            final(self).window == old(self).window,
            final(self).samples[2].round <= current_round,
            current_round - final(self).samples[0].round <= final(self).window,
    ))]
    pub(super) fn update_max(&mut self, current_round: u64, measurement: u64) {
        let sample = MaxSample {
            round: current_round,
            value: Some(measurement),
        };

        if self.samples[0].value.is_none()  // uninitialised
            ||  sample.value >= self.samples[0].value // found new max?
            ||  sample.round.saturating_sub(self.samples[2].round) > self.window
        // nothing left in window?
        {
            self.samples = [sample, sample, sample];
            return;
        }

        if sample.value >= self.samples[1].value {
            self.samples = [self.samples[0], sample, sample];
        } else if sample.value >= self.samples[2].value {
            self.samples = [self.samples[0], self.samples[1], sample];
        }

        self.subwin_update(sample);
    }

    /// As time advances, update the 1st, 2nd, and 3rd choices
    #[cfg_attr(verus_keep_ghost, verus_verify)]
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            self.inv()
                && sample.value.is_some()
                && self.samples[2].value.unwrap() >= sample.value.unwrap()
                && sample.round >= self.samples[2].round
                && sample.round - self.samples[2].round <= self.window,
        ensures
            final(self).inv(),
            final(self).window == old(self).window,
            final(self).samples[2].round <= sample.round,
            sample.round - final(self).samples[0].round <= final(self).window,
    ))]
    fn subwin_update(&mut self, sample: MaxSample) {
        let dt = sample.round.saturating_sub(self.samples[0].round);
        if dt > self.window {
            /*
             * Passed entire window without a new sample so make 2nd
             * choice the new sample & 3rd choice the new 2nd choice.
             * we may have to iterate this since our 2nd choice
             * may also be outside the window (we checked on entry
             * that the third choice was in the window).
             */
            self.samples = [self.samples[1], self.samples[2], sample];
            if sample.round.saturating_sub(self.samples[0].round) > self.window {
                self.samples = [self.samples[1], self.samples[2], sample];
            }
        } else if self.samples[1].round == self.samples[0].round && dt > self.window / 4 {
            /*
             * We've passed a quarter of the window without a new sample
             * so take a 2nd choice from the 2nd quarter of the window.
             */
            self.samples = [self.samples[0], sample, sample];
        } else if self.samples[2].round == self.samples[1].round && dt > self.window / 2 {
            /*
             * We've passed half the window without finding a new sample
             * so take a 3rd choice from the last half of the window
             */
            self.samples = [self.samples[0], self.samples[1], sample];
        }
    }
}

impl Default for MaxFilter {
    fn default() -> Self {
        Self {
            window: 10,
            samples: [Default::default(); MAX_FILTER_LEN],
        }
    }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Copy, Clone, Default)]
pub(crate) struct MaxSample {
    /// `round` count, not a timestamp as per <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.1>
    /// can also be a count of cycle as per <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-5.5.6>
    pub(crate) round: u64,
    pub(crate) value: Option<u64>,
}

// Based on Linux kernel code released here
// <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/commit/?id=f672258391b42a5c7cc2732c9c063e56a85c8dbe>
//
// Kathleen Nichols' algorithm for tracking the maximum
// value of a data stream over some fixed time interval.  (E.g.,
// the maximum Bandwidth achieved over the past 3 rounds.) It uses constant
// space and constant time per update yet almost always delivers
// the same maximum as an implementation that has to keep all the
// data in the window.
//
// The algorithm keeps track of the best, 2nd best & 3rd highest max
// values, maintaining an invariant that the measurement time of
// the n'th best >= n-1'th best. It also makes sure that the three
// values are widely separated in the time window since that bounds
// the worst case error when that data is monotonically increasing
// over the window.
//
// Upon getting a new max, we can forget everything earlier because
// it has no value - the new max is >= everything else in the window
// by definition, and it samples the most recent one. So we restart fresh on
// every new max and overwrites 2nd & 3rd choices. The same property
// holds for 2nd & 3rd best.

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test() {
        let round = 25;
        let mut max_filter = MaxFilter::default();
        max_filter.update_max(round + 1, 100);
        assert_eq!(100, max_filter.get_max());
        max_filter.update_max(round + 3, 120);
        assert_eq!(120, max_filter.get_max());
        max_filter.update_max(round + 5, 160);
        assert_eq!(160, max_filter.get_max());
        max_filter.update_max(round + 7, 100);
        assert_eq!(160, max_filter.get_max());
        max_filter.update_max(round + 10, 100);
        assert_eq!(160, max_filter.get_max());
        max_filter.update_max(round + 14, 100);
        assert_eq!(160, max_filter.get_max());
        max_filter.update_max(round + 16, 100);
        assert_eq!(100, max_filter.get_max());
        max_filter.update_max(round + 18, 130);
        assert_eq!(130, max_filter.get_max());
    }
}
