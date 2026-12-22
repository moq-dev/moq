//! Runs the gateway on kuic's seeded UDP network under `kio::clock::sim`, as the benches do,
//! with what its connections did. Private to the `_sim` feature: any release may change it.

use std::cell::Cell;
use std::net::SocketAddr;

/// A host on kuic's seeded UDP network, which a [`Config`](crate::Config) binds on in place of
/// real sockets.
#[derive(Clone, Debug)]
pub struct Host {
	/// The network every socket binds on.
	pub network: kuic::sim::udp::Network,
	/// The address a [`Client`](crate::Client) calls from, where port 0 picks an ephemeral one.
	/// A [`Server`](crate::Server) binds the address it is given.
	pub bind: SocketAddr,
}

std::thread_local! {
	static TOTALS: Cell<Totals> = const { Cell::new(Totals { retransmitted: 0, dropped: 0 }) };
}

/// What every SRT connection that ended on this thread did, summed. A simulated run drives every
/// connection on one thread, so a difference of two readings is the whole run's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Totals {
	/// Data packets sent again after loss.
	pub retransmitted: u64,
	/// Data packets given up on as too late, by either side.
	pub dropped: u64,
}

/// The totals so far.
pub fn totals() -> Totals {
	TOTALS.get()
}

/// Count a connection's final statistics.
pub(crate) fn ended(stats: &kodecs_srt::statistics::SocketStatistics) {
	TOTALS.set(Totals {
		retransmitted: TOTALS.get().retransmitted + stats.tx_retransmit_data,
		dropped: TOTALS.get().dropped + stats.tx_dropped_data + stats.rx_dropped_data,
	});
}
