//! The periodic log line on an SRT connection's link, which tells a fault on the SRT leg from one
//! further up the contribution chain.

use std::net::SocketAddr;
use std::time::Duration;

use kodecs_srt::MediaDirection;
use kodecs_srt::statistics::SocketStatistics;

/// The least time between a connection's lines, so many connections don't flood the log.
const LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Logs one connection's link health, each count since the line before.
pub(crate) struct Health {
	peer: SocketAddr,
	path: moq_net::Path,
	media: MediaDirection,
	/// The negotiated latency of the direction media flows in.
	latency: Duration,
	logged: Sample,
	latest: Sample,
}

/// What a line draws on, from the end of the connection that is ours.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sample {
	/// How long the connection has been open.
	elapsed: Duration,
	/// `None` until the first measurement.
	rtt: Option<Duration>,
	/// Media packets, each counted once however often it was sent.
	packets: u64,
	lost: u64,
	retransmitted: u64,
	/// Packets given up on as too late, each a hole in the output.
	dropped: u64,
	/// The span of media the buffer holds.
	buffer: Duration,
}

impl Sample {
	fn new(media: MediaDirection, stats: &SocketStatistics) -> Self {
		let elapsed = stats.elapsed_time;
		match media {
			MediaDirection::Receive => Self {
				elapsed,
				rtt: stats.rx_average_rtt,
				packets: stats.rx_unique_data,
				lost: stats.rx_loss_data,
				retransmitted: stats.rx_retransmit_data,
				dropped: stats.rx_dropped_data,
				buffer: stats.rx_acknowledged_time,
			},
			MediaDirection::Send => Self {
				elapsed,
				rtt: stats.tx_average_rtt,
				packets: stats.tx_unique_data,
				lost: stats.tx_loss_data,
				retransmitted: stats.tx_retransmit_data,
				dropped: stats.tx_dropped_data,
				buffer: stats.tx_buffered_time,
			},
		}
	}

	/// The counts since `earlier`, with the round trip and buffer as they are now.
	fn since(self, earlier: Self) -> Self {
		Self {
			elapsed: self.elapsed.saturating_sub(earlier.elapsed),
			packets: self.packets.saturating_sub(earlier.packets),
			lost: self.lost.saturating_sub(earlier.lost),
			retransmitted: self.retransmitted.saturating_sub(earlier.retransmitted),
			dropped: self.dropped.saturating_sub(earlier.dropped),
			..self
		}
	}
}

impl Health {
	/// Follow the connection with `peer` that carries `path` in the `media` direction, under the
	/// `latency` negotiated for it.
	pub fn new(peer: SocketAddr, path: moq_net::Path, media: MediaDirection, latency: Duration) -> Self {
		Self {
			peer,
			path,
			media,
			latency,
			logged: Sample::default(),
			latest: Sample::default(),
		}
	}

	/// Take the connection's latest statistics, logging a line once one is due.
	pub fn update(&mut self, stats: &SocketStatistics) {
		self.latest = Sample::new(self.media, stats);
		if self.latest.since(self.logged).elapsed >= LOG_INTERVAL {
			self.log();
		}
	}

	/// The link feeding an import, for its broadcasts' reports.
	pub fn ingest(&self) -> hang::stats::Ingest {
		let mut ingest = hang::stats::Ingest::default();
		ingest.rtt = self.latest.rtt;
		ingest.lost_packets = Some(self.latest.lost);
		ingest.retransmitted_packets = Some(self.latest.retransmitted);
		ingest.dropped_packets = Some(self.latest.dropped);
		ingest.buffer = Some(self.latest.buffer);
		ingest
	}

	/// The connection ended: log what happened since the last line.
	pub fn finish(mut self) {
		if self.latest != self.logged {
			self.log();
		}
	}

	fn log(&mut self) {
		let Sample {
			elapsed,
			rtt,
			packets,
			lost,
			retransmitted,
			dropped,
			buffer,
		} = self.latest.since(self.logged);
		self.logged = self.latest;
		tracing::info!(
			peer = %self.peer,
			path = %self.path,
			interval = ?elapsed,
			rtt = rtt.map(tracing::field::debug),
			packets,
			lost,
			retransmitted,
			dropped,
			?buffer,
			latency = ?self.latency,
			"SRT link",
		);
	}
}

#[cfg(test)]
mod test;
