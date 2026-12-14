//! HTTP-client side: dial a remote WHIP/WHEP endpoint over an SDP exchange.
//!
//! Counterpart to [`crate::server`]. Whereas the server accepts POSTed
//! offers, the client mints the offer with `str0m::Rtc::sdp_api` and POSTs
//! it to the remote URL. Once the answer arrives the same internal session
//! driver takes over, so the per-codec bridges and UDP socket loop are shared.

mod whep;
mod whip;

use url::Url;

/// Outbound WHIP/WHEP dialer.
///
/// Owns a [`reqwest::Client`] reused across calls so connection pooling and
/// rustls config survive between resources.
#[derive(Clone)]
pub struct Client {
	http: reqwest::Client,
}

impl Client {
	/// Build a dialer. The underlying [`reqwest::Client`] (with its connection pool and rustls
	/// config) is created once here and reused across every [`pull`](Self::pull) /
	/// [`publish`](Self::publish) call.
	pub fn new() -> crate::Result<Self> {
		// reqwest reads rustls's process default and panics without one, so install rind's
		// unless the host already chose a provider.
		moq_crypto::provider::install_default();
		Ok(Self {
			// A redirect's Referer would expose the dialed query token to the next origin.
			http: reqwest::Client::builder()
				.referer(false)
				.build()
				.map_err(crate::Error::http)?,
		})
	}

	pub(crate) fn http(&self) -> &reqwest::Client {
		&self.http
	}

	/// `client pull`: ingest a remote WHEP feed into `broadcast`, publishing its renditions
	/// on `catalog`, until the session ends.
	///
	/// The catalog gets its first update once the session negotiates a track. A clean peer close
	/// finishes the media tracks and catalog so readers can drain them. The caller owns
	/// the broadcast and its announcement. A lost connection drops the tracks unfinished.
	pub async fn pull(
		&self,
		url: Url,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> crate::Result<()> {
		whep::dial(self, url, broadcast.clone(), catalog.clone()).await
	}

	/// `client publish`: push the broadcast `source` resolved to a remote WHIP endpoint,
	/// until the session ends.
	///
	/// It stays on that publisher identity, and fails once the identity's route dies. A
	/// broadcast that ends cleanly closes the peer connection once its last frames are sent,
	/// then sends a `DELETE` if the WHIP server supplied a resource on its origin.
	/// The source's origin resolves a rendition whose catalog `broadcast` field references
	/// a sibling broadcast.
	pub async fn publish(&self, url: Url, source: moq_mux::Source) -> crate::Result<()> {
		whip::dial(self, url, source).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn http_error_redacts_url() {
		kio::clock::host_time(); // real sockets
		// A bound, unlistening socket keeps the port reserved while refusing dials with ECONNREFUSED,
		// so reqwest fails with the dialed URL attached without racing parallel tests.
		let socket = tokio::net::TcpSocket::new_v4().expect("socket");
		socket.bind("127.0.0.1:0".parse().expect("address")).expect("bind");
		let address = socket.local_addr().expect("local address");

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let url = format!("http://user:pass@{address}/whep/test?jwt=secret")
			.parse()
			.expect("WHEP URL");
		let err = Client::new()
			.unwrap()
			.pull(url, &broadcast, &catalog)
			.await
			.expect_err("dial a closed port");
		drop(socket);

		assert!(matches!(err, crate::Error::Http(_)), "unexpected error: {err}");
		let printed = format!("{err} {err:?}");
		for secret in ["jwt", "secret", "user:pass"] {
			assert!(!printed.contains(secret), "error leaked {secret}: {printed}");
		}
	}
}
