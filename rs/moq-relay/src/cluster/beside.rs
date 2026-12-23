//! The link between a relay and the one replacing it, for as long as both serve; see
//! [`crate::handoff`].
//!
//! A cluster peer moves to the new relay as soon as the old one drains, while a client
//! that ignores GOAWAY stays on the old one. The two relays are routing nodes of their
//! own, each under its own random Relay ID, so linking them as cluster peers carries
//! routes between such a client and the rest of the cluster.

use moq_net::clock::Instant;
use tokio::net::UnixStream;
use tracing::Instrument as _;

use super::{Cluster, PeerLink};

/// The relay at the far end of the link.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Beside {
	/// The one this relay replaces.
	Predecessor,
	/// The one replacing this relay.
	Successor,
}

impl Cluster {
	/// Link the relay `beside` this one over `stream` until either exits, or until this
	/// one drains and no longer needs it.
	pub(crate) async fn link_beside(self, stream: UnixStream, beside: Beside) {
		let id = self.next_connection_id();
		let span = tracing::info_span!("conn", id, handoff = ?beside);
		async {
			match self.run_beside(stream, beside).await {
				Ok(()) => tracing::info!("handoff link closed"),
				Err(err) => tracing::warn!(err = %format!("{err:#}"), "handoff link failed"),
			}
		}
		.instrument(span)
		.await
	}

	async fn run_beside(&self, stream: UnixStream, beside: Beside) -> anyhow::Result<()> {
		// Counted from here, so a drain starting during the handshake waits for it.
		let mut link = self.peer_link(moq_auth::Link::Peer);
		if let (Beside::Successor, Some(stats)) = (beside, &self.shared.stats_paths) {
			// The successor keeps the node's stats to itself, and a collector that never
			// stops reading them through it would hold this drain to its deadline.
			link.publisher = link.publisher.exclude(&stats.prefix)?;
		}

		// Whatever moq-lite both generations speak; an opt-in draft is never offered.
		let versions: Vec<moq_net::Version> = moq_net::Versions::default()
			.iter()
			.filter(|version| version.is_lite())
			.copied()
			.collect();
		let versions = moq_net::Versions::from(versions);
		// Nothing negotiates the wire version of a bare stream: changing it needs a new
		// field in the handoff's hello.
		let mut config = qmux::Config::new(qmux::Version::QMux02);
		config.limits = self.shared.peer_quic.limits();
		config.protocol = qmux::Protocol::Negotiate(versions.alpns().into_iter().map(str::to_owned).collect());
		if let Beside::Successor = beside {
			// The successor answers once it runs, however long it takes to start. Its exit
			// ends the socket, and this relay's drain bounds the wait.
			config.handshake_timeout = None;
		}

		let shutdown = link.serving.shutdown.clone();
		let stream = qmux::transport::Stream::new(stream);
		let handshake = async {
			match beside {
				Beside::Predecessor => qmux::Session::connect(stream, config).await,
				Beside::Successor => qmux::Session::accept(stream, config).await,
			}
		};
		let Some(handshake) = shutdown.until_deadline(handshake).await else {
			anyhow::bail!("still connecting at the drain deadline");
		};
		let (transport, carrier) = handshake?;

		let session = async {
			let handshake = async {
				match beside {
					Beside::Predecessor => {
						moq_net::Client::new()
							.with_versions(versions)
							.with_publisher(link.publisher.clone())
							.with_subscriber(link.subscriber.clone())
							.with_limits(link.limits)
							.with_stats(link.stats.clone())
							.connect(Instant::now(), transport)
							.await
					}
					Beside::Successor => {
						moq_net::Server::new()
							.with_versions(versions)
							.handshake(Instant::now(), transport)
							.await?
							.with_publisher(link.publisher.clone())
							.with_subscriber(link.subscriber.clone())
							.with_limits(link.limits)
							.with_stats(link.stats.clone())
							.ok()
							.await
					}
				}
			};
			let Some(handshake) = shutdown.until_deadline(handshake).await else {
				anyhow::bail!("still negotiating at the drain deadline");
			};
			let (session, driver) = handshake?;
			tracing::info!(version = %session.version(), "linked the relay beside this one");
			tokio::join!(link.hold(&session), moq_net::clock::run(driver));
			Ok(())
		};
		// The carrier ends with the session, once it has flushed the close.
		let (result, _) = tokio::join!(session, carrier);
		result
	}
}

impl PeerLink {
	/// Hold `session` until it closes, draining it with the cluster.
	async fn hold(self, session: &moq_net::Session) {
		let mut shutdown = self.serving.shutdown.clone();
		tokio::select! {
			biased;
			_ = session.closed() => return,
			() = shutdown.started() => {}
		}
		self.serving.drain_beside(session).await;
	}
}

#[cfg(test)]
mod test;
