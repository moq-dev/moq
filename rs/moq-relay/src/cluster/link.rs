//! A peer link the embedder dials itself.

use std::{pin::Pin, sync::Arc, time::Duration};

use moq_net::origin;

use super::{Cluster, peer::PeerScope};
#[cfg(doc)]
use super::{Options, Peer};

/// A cluster peer link this process dials itself, from [`Cluster::peer_link`].
///
/// Use [`run`](Self::run) to manage reconnects and shutdown automatically.
/// To drive the link manually, hand clones of [`publisher`](Self::publisher) to each session's
/// `with_publisher`, of [`subscriber`](Self::subscriber) to its `with_subscriber`,
/// and of the [`limits`](Self::limits) and [`stats`](Self::stats) likewise, on the
/// [`moq_net::Client`] the embedder dials with.
///
/// It counts in the relay's drain from the moment it is taken, as the relay's own
/// dialed links do, and the drain waits for that count with no deadline: one never
/// drained or dropped keeps [`Relay::run`](crate::Relay::run) from returning. Once
/// the [cluster drain](crate::Builder::with_cluster_shutdown) starts (by default,
/// [`Relay::shutdown`](crate::Relay::shutdown)), stop redialing the link, then
/// pass the live session to [`drain`](Self::drain), or drop the link if no session is
/// up; a session redialed after that runs uncounted and is cut off when the relay
/// exits. When the peer drains, [`Session::draining`](moq_net::Session::draining)
/// signals its GOAWAY: dial a replacement and close the old session, or the peer's
/// drain holds it to its deadline and counts it as forced.
///
/// Keep the link whole and clone its fields: destructuring it, as in
/// `let PeerLink { publisher, .. } = cluster.peer_link(kind)`, drops the drain count
/// with the fields left behind, and the link can no longer be drained, so the drain
/// stops waiting for it and its session is cut off when the relay exits.
///
/// Never count a dialed link with
/// [`Observer::serve`](crate::shutdown::Observer::serve): the drain waits for such a
/// session to leave, and a neighbour never leaves a link, so every drain would run
/// to its deadline.
#[must_use = "the relay's drain waits until this is drained or dropped"]
#[non_exhaustive]
pub struct PeerLink {
	/// Every route this relay offers the peer, hidden ones included.
	pub(super) publisher: origin::Consumer,
	/// Where the peer's routes enter the cluster, marked as learned on a peer link.
	pub(super) subscriber: origin::Producer,
	/// The [`Options::peer`] session limits.
	pub(super) limits: moq_net::session::Limits,
	/// The link's presence in the cluster's stats tier.
	pub(super) stats: moq_net::stats::Session,
	/// The link's count in the relay's drain.
	pub(super) serving: crate::shutdown::Serving,
}

#[derive(Clone, Debug, thiserror::Error)]
enum PeerError {
	#[error(transparent)]
	Dial(Arc<anyhow::Error>),
	#[error(transparent)]
	Session(#[from] moq_net::Error),
	#[error(transparent)]
	Policy(#[from] moq_net::reconnect::Failure),
}

/// Reconnection settings for [`PeerLink::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PeerLinkConfig {
	/// Retry pacing and the limit on persistent failures, including at startup.
	pub backoff: moq_net::reconnect::Backoff,
	/// How long a draining peer can serve beside its replacement once that connects.
	pub handover: Duration,
	/// How to handle every GOAWAY. Defaults to [`moq_net::reconnect::Restart::Handoff`].
	pub restart: moq_net::reconnect::Restart,
	/// How long a session must stay up to count as healthy. Defaults to 1 s.
	pub healthy: Duration,
	/// Deadline for each dial and handshake. `None` waits indefinitely.
	pub timeout: Option<Duration>,
}

impl Default for PeerLinkConfig {
	fn default() -> Self {
		let config = moq_net::reconnect::Config::default();
		let moq_net::reconnect::Mode::Redial { backoff, goaway, .. } = config.mode else {
			unreachable!()
		};
		Self {
			backoff,
			handover: goaway.handover,
			restart: moq_net::reconnect::Restart::Handoff,
			healthy: config.healthy,
			timeout: config.timeout,
		}
	}
}

impl PeerLink {
	/// Borrow the routes this relay offers the peer.
	pub fn publisher(&self) -> &origin::Consumer {
		&self.publisher
	}
	/// Borrow the routes imported from the peer.
	pub fn subscriber(&self) -> &origin::Producer {
		&self.subscriber
	}
	/// Return the session limits for this link.
	pub fn limits(&self) -> moq_net::session::Limits {
		self.limits
	}
	/// Borrow the stats session for this link.
	pub fn stats(&self) -> &moq_net::stats::Session {
		&self.stats
	}
	/// Run this link until the [cluster drain](crate::Builder::with_cluster_shutdown) or a terminal reconnect result.
	///
	/// Each dial receives the link's origins, limits, stats and a stable random peer ID.
	/// Override it with [`moq_net::Client::with_peer_node`] when the peer identity is known.
	/// Return a session with its driver already running. Timeout or shutdown may drop the dial.
	/// GOAWAY always refers to the same peer, even when it names a redirect URI.
	///
	/// Dial failures retry from startup so peers can start in either order. Set
	/// `config.backoff.timeout` to surface persistent errors. Returns an error for
	/// invalid configuration or exhaustion of the retry window.
	pub async fn run<F>(self, config: PeerLinkConfig, mut dial: impl FnMut(moq_net::Client) -> F) -> anyhow::Result<()>
	where
		F: Future<Output = anyhow::Result<moq_net::Session>>,
	{
		use moq_net::reconnect::{Action, Verdict};

		let mut shutdown = self.serving.shutdown.clone();
		let mut reconnect = moq_net::reconnect::Config::default();
		let mut goaway = moq_net::reconnect::Handover::default();
		goaway.handover = config.handover;
		reconnect.mode = moq_net::reconnect::Mode::Redial {
			backoff: config.backoff,
			goaway,
			restart: config.restart,
		};
		reconnect.timeout = config.timeout;
		reconnect.healthy = config.healthy;
		let mut policy = moq_net::Reconnect::<_, PeerError>::direct(reconnect, vec![()], kio::clock::now())?
			.with_retry_from_startup(true);
		let mut established = false;
		// The embedder's dial alone knows who the peer is, so the link's own ID names it in logs.
		let peer = moq_net::NodeId::random();
		let client = moq_net::Client::new()
			.with_peer_node(peer)
			.with_publisher(self.publisher)
			.with_subscriber(self.subscriber)
			.with_limits(self.limits)
			.with_stats(self.stats);
		let mut dialing: Option<Pin<Box<F>>> = None;
		loop {
			let action = tokio::select! {
				biased;
				() = shutdown.started() => break,
				action = kio::clock::drive(|now, waiter| match policy.poll(now, waiter) {
					Action::Wait(at) => Ok(at),
					action => Err(action),
				}) => action,
				Some(result) = futures_util::future::OptionFuture::from(dialing.as_mut()) => {
					dialing = None;
					let now = kio::clock::now();
					match result {
						Ok(session) => {
							established = false;
							policy.connected(now, session);
						}
						Err(err) => policy.failed(now, PeerError::Dial(Arc::new(err)), Verdict::Retry),
					}
					continue;
				}
			};
			match action {
				Action::Dial(_) => dialing = Some(Box::pin(dial(client.clone()))),
				Action::Abandon => dialing = None,
				Action::Done(result) => return Ok(result?),
				Action::Established(_) => established = true,
				Action::Retired => {}
				Action::Retrying(_) | Action::Offline(_) | Action::Migrating => {
					if let Action::Retrying(err) | Action::Offline(Some(err)) = action {
						tracing::warn!(%err, %peer, "retrying peer link");
					}
					// An immediately failed dial, closed session or GOAWAY can redial
					// without ever parking, starving the task that initiates shutdown.
					tokio::task::yield_now().await;
				}
				Action::Probe(_) => unreachable!("peer links never report a fallback"),
				Action::Wait(_) => unreachable!("handled by the clock"),
			}
		}

		drop(dialing);
		// Shutdown can win the same wake as acceptance. Process that answer
		// before deciding whether the live handshake still needs cancellation.
		while !established && policy.session().is_some() {
			match policy.poll(kio::clock::now(), &kio::Waiter::noop()) {
				Action::Established(_) => established = true,
				Action::Retired | Action::Offline(None) => {}
				_ => break,
			}
		}
		let live = match policy.session() {
			Some(session) if !established => {
				session.abort(moq_net::Error::Closed);
				None
			}
			live => live,
		};
		let live = live.cloned().map(crate::connection::Session::from);
		let old = (policy.predecessor()).map(|(old, until)| (crate::connection::Session::from(old.clone()), until));
		let old = old.as_ref().map(|(old, until)| (old, *until));
		self.serving.drain_dialed(live.as_ref(), old).await;
		Ok(())
	}

	/// Drains `session`, the link's live session, as the relay drains the links it
	/// dials itself.
	///
	/// Sends the peer a GOAWAY, then closes the session once every accepted session
	/// has left the relay and nothing reads through the link, so a neighbour whose
	/// only route is this link keeps the broadcasts of publishers still moving off
	/// this relay. Aborts the session at the drain's deadline. Returns once the
	/// session has closed.
	pub async fn drain(self, session: &moq_net::Session) {
		self.serving.drain_dialed(Some(&session.clone().into()), None).await;
	}
}

/// What every session of a dialed link runs with; see [`Cluster::dialed`].
pub(super) struct Dialed {
	pub(super) limits: moq_net::session::Limits,
	pub(super) stats: moq_net::stats::Session,
	pub(super) serving: crate::shutdown::Serving,
}

impl std::fmt::Debug for PeerLink {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PeerLink")
			.field("limits", &self.limits)
			.finish_non_exhaustive()
	}
}

impl Cluster {
	/// Returns the origin handles, limits, stats, and drain count of a cluster peer
	/// link this process dials itself, as the relay's own dials run with.
	///
	/// For a link over a session the embedder dials on a transport the relay has no
	/// dialer for. The embedder decides that the remote end is a cluster peer: the
	/// link reads every broadcast, hidden ones included, and publishes anywhere. A
	/// [`Link::Upstream`](moq_auth::Link::Upstream) link is never offered a route
	/// learned on another upstream link, as with [`Peer::with_upstream`]. A session
	/// the embedder accepts goes through [`scope`](Self::scope) instead, under a
	/// grant naming the link.
	///
	/// Each call starts a new presence in the stats and a new count in the drain;
	/// take one per link and keep it across the link's reconnects.
	///
	/// Pin the session's peer node with
	/// [`Client::with_peer_node`](moq_net::Client::with_peer_node), derived from the
	/// identity the transport authenticated, so reconnects and redundant links to the
	/// same relay count as one peer and routes never loop between them.
	pub fn peer_link(&self, link: moq_auth::Link) -> PeerLink {
		let granted = PeerScope::default()
			.granted(link)
			.expect("an unscoped link is a valid grant");
		let (import, export) = self
			.handles(&granted, origin::Priority::default())
			.expect("an unscoped link exchanges both ways");
		let Dialed { limits, stats, serving } = self.dialed(&granted);
		PeerLink {
			publisher: export.expect("an unscoped link exports"),
			subscriber: import.expect("an unscoped link imports"),
			limits,
			stats,
			serving,
		}
	}
}
