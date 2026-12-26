//! A hint for a relay whose packaged `[auth] url` has no server behind it yet.

use std::net::SocketAddr;
use std::sync::Once;
use std::time::Duration;

use moq_net::loopback;
use url::{Host, Url};

/// Where `moq auth serve` listens by default, and so the packaged relay.toml asks.
const PORT: u16 = 4440;

/// Bounds the probe where a full backlog drops it; loopback otherwise answers at once.
const PROBE: Duration = Duration::from_secs(1);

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
		let connect = tokio::net::TcpStream::connect(self.addrs.as_slice());
		// A server that accepts, or is too busy to, is running: its own error says more.
		if !matches!(kio::clock::timeout(PROBE, connect).await, Ok(Err(_))) {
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
