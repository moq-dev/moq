//! The link between a relay and the one replacing it, for as long as both serve; see
//! [`crate::handoff`].
//!
//! A cluster peer moves to the new relay as soon as the old one drains, while a client
//! that ignores GOAWAY stays on the old one. The two relays are routing nodes of their
//! own, each under its own random Relay ID, so linking them as cluster peers carries
//! routes between such a client and the rest of the cluster, and its tunnels where both
//! relays take them.

use futures::{FutureExt as _, future::BoxFuture};
use kixel_net::transport::poll;
use moq_net::clock::Instant;
use tokio::{net::UnixStream, sync::oneshot};
use tracing::Instrument as _;

use super::{Cluster, PeerLink, peer::PeerScope};
use crate::connection::Session;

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
	///
	/// Drops `linking` once this relay holds every route the other one had, or once the link
	/// ends without them.
	pub(crate) async fn link_beside(self, stream: UnixStream, beside: Beside, linking: Option<oneshot::Sender<()>>) {
		let id = self.next_connection_id();
		let span = tracing::info_span!("conn", id, handoff = ?beside);
		async {
			match self.run_beside(stream, beside, linking).await {
				Ok(()) => tracing::info!("handoff link closed"),
				Err(err) => tracing::warn!(err = %format!("{err:#}"), "handoff link failed"),
			}
		}
		.instrument(span)
		.await
	}

	async fn run_beside(
		&self,
		stream: UnixStream,
		beside: Beside,
		linking: Option<oneshot::Sender<()>>,
	) -> anyhow::Result<()> {
		// Counted from here, so a drain starting during the handshake waits for it.
		let mut link = self.peer_link(moq_auth::Link::Peer);
		if let (Beside::Successor, Some(stats)) = (beside, &self.shared.stats_paths) {
			// The successor keeps the node's stats to itself, and a collector that never
			// stops reading them through it would hold this drain to its deadline.
			link.publisher = link.publisher.exclude(&stats.prefix)?;
		}

		// A link carries tunnels too, where both generations run them. Else whatever moq-lite
		// both speak; an opt-in draft is never offered.
		let granted = PeerScope::default().granted(moq_auth::Link::Peer)?;
		let tunnels = self.shared.tunnels.as_ref();
		let services = tunnels.map(|tunnels| tunnels.dialed(&granted)).unwrap_or_default();
		let (tunnels, datagrams) = (services.tunnels, services.datagrams);
		let versions: Vec<moq_net::Version> = moq_net::Versions::default()
			.iter()
			.filter(|version| version.is_lite())
			.copied()
			.collect();
		let versions = moq_net::Versions::from(versions);
		let links = tunnels.iter().map(|_| kixel_net::ALPN);
		let protocols = links.chain(versions.alpns()).map(str::to_owned).collect();
		// Nothing negotiates the wire version of a bare stream: changing it needs a new
		// field in the handoff's hello.
		let mut config = qmux::Config::new(qmux::Version::QMux02);
		config.limits = self.shared.peer_quic.limits();
		if let Some(tunnels) = &tunnels {
			let window = self.shared.peer_quic.receive_window;
			config.limits.initial_bidi_window = Some(tunnels.config.limits.initial_window(window));
		}
		config.protocol = qmux::Protocol::Negotiate(protocols);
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
			let handshake = match tunnels {
				Some(tunnels) if transport.protocol() == Some(kixel_net::ALPN) => {
					link.kixel(beside, transport, tunnels, datagrams).boxed()
				}
				_ => link.session(beside, transport, versions).boxed(),
			};
			let Some(handshake) = shutdown.until_deadline(handshake).await else {
				anyhow::bail!("still negotiating at the drain deadline");
			};
			let (session, driver) = handshake?;
			tracing::info!(version = %session.protocol(), "linked the relay beside this one");
			let synced = async {
				tokio::select! {
					_ = session.closed() => {}
					() = kio::wait(|waiter| session.poll_synced(waiter)) => {}
				}
				drop(linking);
			};
			tokio::join!(link.hold(&session), driver, synced);
			Ok(())
		};
		// The carrier ends with the session, once it has flushed the close.
		let (result, _) = tokio::join!(session, carrier);
		result
	}
}

/// A session with the relay beside this one, and what runs it until it closes.
type Running = (Session, BoxFuture<'static, ()>);

impl PeerLink {
	/// A moq-lite session with the relay `beside` this one, which has `transport` to itself.
	async fn session(
		&self,
		beside: Beside,
		transport: qmux::Session,
		versions: moq_net::Versions,
	) -> anyhow::Result<Running> {
		let (session, driver) = match beside {
			Beside::Predecessor => {
				moq_net::Client::new()
					.with_versions(versions)
					.with_publisher(self.publisher.clone())
					.with_subscriber(self.subscriber.clone())
					.with_limits(self.limits)
					.with_stats(self.stats.clone())
					.connect(Instant::now(), transport)
					.await?
			}
			Beside::Successor => {
				moq_net::Server::new()
					.with_versions(versions)
					.handshake(Instant::now(), transport)
					.await?
					.with_publisher(self.publisher.clone())
					.with_subscriber(self.subscriber.clone())
					.with_limits(self.limits)
					.with_stats(self.stats.clone())
					.ok()
					.await?
			}
		};
		Ok((session.into(), moq_net::clock::run(driver).map(drop).boxed()))
	}

	/// A MoQ session with the relay `beside` this one, sharing a kixel link over `transport`
	/// with `tunnels` and `datagrams`.
	async fn kixel(
		&self,
		beside: Beside,
		transport: qmux::Session,
		tunnels: moq_tokio::link::Tunnels,
		datagrams: Option<moq_tokio::link::Datagrams>,
	) -> anyhow::Result<Running> {
		let moq = moq_net::link::Service::new()
			.with_publisher(self.publisher.clone())
			.with_subscriber(self.subscriber.clone())
			.with_limits(self.limits)
			.with_stats(self.stats.clone());
		let datagrams = datagrams.filter(|_| poll::Session::max_datagram_size(&transport) > 0);
		let mut config = tunnels.attach(moq.config()?);
		if let Some(datagrams) = &datagrams {
			config = datagrams.attach(config);
		}
		let grant = config.grant.get_or_insert_default();
		grant.dial = tunnels.dial.clone();
		grant.accept = tunnels.accept.clone();

		let (link, driver) = match beside {
			Beside::Predecessor => kixel_net::link::connect(transport, config, Instant::now())?,
			Beside::Successor => {
				let request = kixel_net::link::Accept::new(transport).request().await?;
				request.ok(config, Instant::now())?
			}
		};
		// Both are there before the peer is heard, whose claims are used at once.
		let tunnels = tunnels.start(&link, Instant::now())?;
		let datagrams = datagrams.map(|datagrams| datagrams.start(&link)).transpose()?;
		let (session, moq) = moq.start(&link, Instant::now())?;
		let running = async move {
			let datagrams = async {
				if let Some(datagrams) = datagrams {
					datagrams.run().await;
				}
			};
			tokio::join!(driver.run(), tunnels.run(), datagrams, moq_net::clock::run(moq));
		};
		Ok((session.into(), running.boxed()))
	}

	/// Hold `session` until it closes, draining it with the cluster.
	async fn hold(self, session: &Session) {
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
