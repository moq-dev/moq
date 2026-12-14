use moq_net::{Timestamp, track};

/// A millisecond track: the frames written here carry timestamps.
pub(super) fn timed() -> track::Info {
	track::Info::default()
		.with_max_age(None)
		.with_timescale(moq_net::Timescale::MILLI)
}

/// Where the group at `key` starts on a [`timed`] track: groups start strictly in key order.
pub(super) fn at(key: u64) -> Timestamp {
	Timestamp::from_millis(key).unwrap()
}

/// Small shared payload so the benchmark measures model overhead, not allocation.
pub(super) const PAYLOAD: usize = 64;

/// Small enough to reach steady-state eviction while warming up.
pub(super) const CACHE_CAPACITY: u64 = 64 * 1024;
