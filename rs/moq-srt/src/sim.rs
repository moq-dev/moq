//! Runs the gateway on kuic's seeded UDP network under `kio::clock::sim`, as the benches do,
//! with what its connections did. Private to the `_sim` feature: any release may change it.

use std::cell::Cell;
use std::io;
use std::net::SocketAddr;

use bytes::Bytes;

use crate::dial::Mode;
use crate::{Client, Result};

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

/// An encoder or a decoder: a caller moving MPEG-TS bytes with no muxer of its own.
///
/// Dropping it closes the connection once what was sent has been delivered or given up on.
pub struct Caller(crate::srt::Connection);

impl Caller {
	/// Make `client`'s call to publish into the listener.
	pub async fn publish(client: &Client) -> Result<Self> {
		Ok(Self(client.call(Mode::Publish, None).await?))
	}

	/// Make `client`'s call to play from the listener.
	pub async fn request(client: &Client) -> Result<Self> {
		Ok(Self(client.call(Mode::Request, None).await?))
	}

	/// Send one payload, stamped now.
	pub async fn send(&mut self, payload: Bytes) -> io::Result<()> {
		self.0.send(kio::clock::Instant::now(), payload).await
	}

	/// The next payload, once its latency is up, or `None` once the connection ends.
	pub async fn recv(&mut self) -> Option<Bytes> {
		self.0.recv().await.map(|(_, payload)| payload)
	}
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
