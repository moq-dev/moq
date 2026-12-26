//! Helpers shared by the `sync` tests here and the private ones in `src/sync/test.rs`.

use moq_net::Timestamp;
use std::time::Duration;

pub(crate) const DELAY: Duration = Duration::from_millis(100);

pub(crate) fn ms(millis: u64) -> Timestamp {
	Timestamp::from_millis(millis).unwrap()
}
