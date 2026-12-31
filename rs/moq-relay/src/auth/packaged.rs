//! A hint for a relay whose packaged `[auth] url` has no server behind it yet.

use std::net::SocketAddr;
use std::sync::Once;
use std::time::Duration;

use moq_net::loopback;
use url::{Host, Url};

/// Where `moq auth serve` listens by default, and so the packaged relay.toml asks.
const PORT: u16 = 4440;

/// Bound a probe dropped by a full backlog. Windows retries SYNs for about two
/// seconds even on a closed loopback port (Nightly 52120015508), so allow those
/// retries in addition to the usual second for the probe.
const PROBE: Duration = if cfg!(windows) {
	Duration::from_secs(3)
} else {
	Duration::from_secs(1)
};

/// The packaged auth server's address, and whether its absence was reported.
pub(super) struct Server {
	addrs: Vec<SocketAddr>,
	told: Once,
}

impl Server {
	/// `None` when `url` names any other server.
	pub(super) fn new(url: &Url) -> Option<Self> {
		if !loopback::contains(url) || url.port_or_known_default() != Some(PORT) {
			return None;
		}
		Some(Self::at(match url.host()? {
			Host::Ipv4(ip) => vec![(ip, PORT).into()],
			Host::Ipv6(ip) => vec![(ip, PORT).into()],
			Host::Domain(_) => loopback::ADDRS.map(|addr| (addr.ip(), PORT).into()).to_vec(),
		}))
	}

	pub(super) fn at(addrs: Vec<SocketAddr>) -> Self {
		Self {
			addrs,
			told: Once::new(),
		}
	}

	/// After a request got no answer, say once how to start the server if nothing listens.
	pub(super) async fn hint(&self) {
		if self.told.is_completed() {
			return;
		}
		// Probe both localhost addresses concurrently so each gets the full budget.
		let connect = futures_util::future::select_ok(
			self.addrs
				.iter()
				.map(|addr| Box::pin(tokio::net::TcpStream::connect(addr))),
		);
		// A server that accepts, or is too busy to, is running: its own error says more.
		if !matches!(kio::clock::timeout(PROBE, connect).await, Ok(Err(_))) {
			// A listener is present. Mark the hint complete so every subsequent
			// admission failure avoids another TCP probe.
			self.told.call_once(|| {});
			return;
		}
		self.told.call_once(|| {
			tracing::warn!(
				addrs = ?self.addrs,
				"no auth server is listening at [auth] url, so every session is refused; start one with `systemctl enable --now moq-auth` (installed by the moq package) or `moq auth serve`"
			);
		});
	}
}
