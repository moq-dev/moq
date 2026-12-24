//! Dials the links that carry tunnels to cluster peers, each beside the peer's MoQ session.

use std::{pin::Pin, time::Duration};

use anyhow::Context as _;
use futures::{
	StreamExt as _,
	future::{BoxFuture, OptionFuture},
	stream::FuturesUnordered,
};
use kio::clock::Sleep;
use kixel_net::link::{self, Presented, Verdict};
use moq_net::{
	SessionError,
	auth::{Grant, Token},
};
use tokio::sync::watch;
use tracing::Instrument as _;

use super::{Cluster, Credential, DialTarget, Held, PeerKey, Redial};
use crate::{
	auth,
	connection::{Link, Session},
	incoming::{Incoming as _, Linking, Tunneling},
	kixel::Tunnels,
};

/// Keep a link that carries tunnels to `credential`'s peer until the relay drains. Returns at once
/// for a peer that may not dial or accept any.
///
/// A change to how the peer is dialed replaces the link, whose tunnels have the drain grace to end.
/// One to the peer's rights drops this instead, and every tunnel with it.
pub(super) async fn run(cluster: &Cluster, credential: Credential) {
	let Some(tunnels) = cluster.tunnels() else { return };
	let target = credential.target();
	// An invalid scope is refused before the peer is dialed.
	let Some(granted) = target.granted().ok().filter(auth::Granted::tunnels) else {
		return;
	};
	let peer = Peer {
		cluster,
		key: target.key,
		tunnels,
		granted,
	};
	// Boxed: every peer's dial would be this much larger, whether or not it carries tunnels.
	Box::pin(peer.run(credential)).await;
}

/// The cluster peer a link is for.
struct Peer<'a> {
	cluster: &'a Cluster,
	key: PeerKey,
	tunnels: &'a Tunnels,
	/// Where the peer may dial and accept.
	granted: auth::Granted,
}

/// A link the peer answered, whose tunnels have yet to run.
struct Reached {
	id: u64,
	link: Link,
	tunnels: Tunneling,
	/// A client of the link's own, which closes once the link has.
	client: Option<Held>,
	/// What it was dialed as, and with.
	target: DialTarget,
	tokens: Vec<Token>,
}

/// How the next link is coming along.
enum Next<'a> {
	/// The live one will do.
	Settled,
	Waiting(Pin<Box<Sleep>>),
	/// `None` for a peer that is not to be dialed.
	Dialing(BoxFuture<'a, anyhow::Result<Option<Box<Reached>>>>),
}

/// What moved a [`Next`] along.
enum Step {
	Dial,
	Reached(anyhow::Result<Option<Box<Reached>>>),
}

impl Next<'_> {
	/// Dial after a wait, which starts over once a peer was `connected`.
	fn after(redial: &mut Redial, connected: bool) -> Self {
		Self::Waiting(Box::pin(kio::clock::sleep(
			redial.next(connected, &mut kio::clock::rng()),
		)))
	}

	/// The next step; pending while settled.
	async fn step(&mut self) -> Step {
		match self {
			Self::Settled => std::future::pending().await,
			Self::Waiting(sleep) => {
				sleep.await;
				Step::Dial
			}
			Self::Dialing(dial) => Step::Reached(dial.await),
		}
	}
}

/// The link tunnels go over.
struct Live {
	link: Link,
	target: DialTarget,
	/// Whether it took over from one whose peer was draining.
	successor: bool,
	/// Whether its own peer is.
	draining: bool,
	/// The newest token it was granted since it was dialed.
	granted: Option<Presented>,
	/// A newer one, until the peer answers it.
	asked: Option<Presented>,
}

/// What happened to a [`Live`] link.
enum Event {
	Closed(link::Error),
	Draining,
	/// What the peer says of the token [asked](Live::asked) about.
	Answered(Verdict),
}

impl Live {
	fn new(link: Link, target: DialTarget, successor: bool) -> Self {
		Self {
			link,
			target,
			successor,
			draining: false,
			granted: None,
			asked: None,
		}
	}

	/// Whether it will do for `target`, rather than serve only until another does.
	fn stays(&self, target: &DialTarget) -> bool {
		!self.draining && self.target.same_dial(target)
	}

	async fn next(&mut self) -> Event {
		let goaway = self.link.control.draining();
		tokio::select! {
			biased;
			err = self.link.control.closed() => Event::Closed(err),
			Ok(_) = kio::wait(|waiter| goaway.poll(waiter)), if !self.draining => {
				self.draining = true;
				Event::Draining
			}
			// An error is the link closing, which it says itself.
			Some(Ok(verdict)) = OptionFuture::from(self.asked.as_ref().map(|asked| asked.verdict(None))) => {
				Event::Answered(verdict)
			}
		}
	}

	/// Present the first of `tokens`. Without one the link keeps what it has until it closes: the
	/// token it was dialed with cannot be taken back.
	fn present(&mut self, tokens: &[Token]) {
		self.asked = credential(tokens).map(|credential| self.link.control.present(credential));
	}
}

/// The credential a link presents for `tokens`, which a peer reads as it does a MoQ session's.
fn credential(tokens: &[Token]) -> Option<link::Credential> {
	let token = tokens.first()?;
	link::Credential::new(token.as_str().to_owned())
		.inspect_err(|err| tracing::warn!(%err, "a link for tunnels cannot present the cluster token"))
		.ok()
}

impl Peer<'_> {
	async fn run(&self, mut credential: Credential) {
		let mut shutdown = self.cluster.shared.shutdown.clone();
		// Counted before the first dial, as the peer's MoQ session is.
		let serving = shutdown.serve_link();
		let mut tokens = credential.current();
		let mut target = credential.target();
		let mut live: Option<Live> = None;
		let mut next = Next::Dialing(self.dial(target.clone(), tokens.clone()));
		let mut redial = Redial::default();
		// Whether the last dial failed, as every one to a peer that carries no tunnels does.
		let mut failing = false;
		let mut retiring = FuturesUnordered::new();
		// Each link's tunnels run on a task of their own, so none waits for another peer's. They end
		// with this loop, at once if it is dropped: the peer may have lost the right to them.
		let (_running, ended) = watch::channel(());

		loop {
			tokio::select! {
				biased;
				// A draining relay dials nothing new.
				() = shutdown.started() => break,
				Some(event) = OptionFuture::from(live.as_mut().map(Live::next)) => {
					let link = live.as_mut().expect("it has events");
					match event {
						Event::Closed(err) => {
							tracing::warn!(%err, peer = %self.key, "cluster link for tunnels closed; will redial");
							if let Next::Settled = next {
								next = Next::after(&mut redial, true);
							}
							live = None;
						}
						// It serves until its successor does. A successor that is drained too reached
						// the relay that is leaving, so the wait grows. A URI is not followed: the
						// peer is whoever this relay was told to dial.
						Event::Draining => {
							tracing::info!(peer = %self.key, "cluster peer is draining its link for tunnels; dialing another");
							if let Next::Settled = next {
								next = Next::after(&mut redial, !link.successor);
							}
						}
						Event::Answered(Verdict::Granted(_)) => {
							tracing::info!(peer = %self.key, "the peer accepted the new token on the link for tunnels");
							link.granted = link.asked.take();
							redial = Redial::default();
						}
						// Its grant may differ in what only a new link can change. One already on the
						// way presents the token too.
						Event::Answered(Verdict::Refused(refusal)) => {
							tracing::info!(reason = %refusal.reason, peer = %self.key, "the link for tunnels did not take the new token; dialing a replacement");
							link.asked = None;
							if link.stays(&target) {
								next = Next::Dialing(self.dial(target.clone(), tokens.clone()));
							}
						}
					}
				}
				step = next.step() => match step {
					// The live link would rather keep its tunnels under a token it once refused.
					Step::Dial => next = match live.as_mut().filter(|live| live.stays(&target)) {
						Some(live) => {
							live.present(&tokens);
							Next::Settled
						}
						None => Next::Dialing(self.dial(target.clone(), tokens.clone())),
					},
					Step::Reached(Ok(None)) => return,
					Step::Reached(Ok(Some(reached))) => {
						(next, failing) = (Next::Settled, false);
						let successor = live.as_ref().is_some_and(|old| old.draining);
						let mut link = Live::new(reached.link.clone(), reached.target.clone(), successor);
						if reached.tokens != tokens {
							link.present(&tokens);
						}
						if let Some(old) = live.replace(link) {
							let port = reached.link.port.clone();
							let synced = async move { port.synced().await };
							retiring.push(retire(old, synced, shutdown.clients().drain_timeout));
						}
						spawn(self.serve(*reached, ended.clone()));
					}
					Step::Reached(Err(err)) => {
						match failing {
							false => tracing::warn!(%err, peer = %self.key, "no link for tunnels to a cluster peer; will retry"),
							true => tracing::debug!(%err, peer = %self.key, "still no link for tunnels to a cluster peer"),
						}
						failing = true;
						next = Next::after(&mut redial, false);
					}
				},
				() = credential.changed() => {
					let was = (std::mem::replace(&mut tokens, credential.current()), target);
					target = credential.target();
					let moved = !target.same_dial(&was.1);
					if tokens != was.0 && let Some(live) = &mut live {
						live.present(&tokens);
					}
					match &live {
						_ if tokens == was.0 && !moved => {}
						// A replacement under way was only for what it was dialed as, or with, before.
						Some(live) if live.stays(&target) => (next, redial) = (Next::Settled, Redial::default()),
						_ if moved => {
							redial = Redial::default();
							next = Next::Dialing(self.dial(target.clone(), tokens.clone()));
						}
						// Whichever link comes next presents them.
						_ => {}
					}
				}
				Some(()) = retiring.next() => {}
			}
		}
		drop(next);
		let session = live.as_ref().map(|live| Session::Link(live.link.clone()));
		tokio::join!(
			serving.drain_dialed(session.as_ref(), None),
			// Rotation uses the normal grace, bounded by the final shutdown deadline.
			shutdown.until_deadline(async { while retiring.next().await.is_some() {} }),
		);
	}

	/// Reach the peer and wait for it to answer.
	fn dial(&self, target: DialTarget, tokens: Vec<Token>) -> BoxFuture<'_, anyhow::Result<Option<Box<Reached>>>> {
		let id = self.cluster.next_connection_id();
		let dial = async move {
			let addrs = moq_tokio::Addrs::collect(target.addrs()).context("peer advertised no reachable address")?;
			let Some((client, held)) = self.cluster.peer_client(&addrs, &target)? else {
				return Ok(None);
			};
			let window = self.cluster.shared.peer_quic.receive_window;
			let dialed = client.link(addrs, self.tunnels.dial_config(window)).await?;

			let terms = self.tunnels.dialed(&self.granted, self.cluster.shared.peer_limits);
			let mut config = terms.link().with_priority(target.priority.value()).with_grant(
				Grant::default()
					.with_dial(self.granted.dial.clone())
					.with_accept(self.granted.accept.clone()),
			);
			if let Some(cost) = target.cost {
				config = config.with_cost(cost);
			}
			if let Some(credential) = credential(&tokens) {
				config = config.with_credential(credential);
			}
			let transport = dialed.transport();
			let running = dialed.start(config)?;
			let (link, tunnels) = terms.carry(&running)?;
			let peer = running.peer().await?;
			tracing::info!(%transport, node = ?peer.node, "negotiated a link for tunnels");
			Ok(Some(Box::new(Reached {
				id,
				link,
				tunnels: Tunneling { link: running, tunnels },
				client: held,
				target,
				tokens,
			})))
		};
		Box::pin(dial.instrument(tracing::info_span!("conn", id)))
	}

	/// Run a link's tunnels until it closes, or whoever dialed it `ended`.
	fn serve(&self, reached: Reached, mut ended: watch::Receiver<()>) -> impl Future<Output = ()> + Send + 'static {
		let Reached {
			id, tunnels, client, ..
		} = reached;
		let peer = self.key.clone();
		// `Cluster::close` waits for the link to drop.
		let closing = self.cluster.shared.dialers.stop.subscribe();
		async move {
			tokio::select! {
				biased;
				_ = ended.changed() => {}
				driven = moq_tokio::panic::isolate(Linking::drive(tunnels)) => {
					if driven.is_none() {
						tracing::error!(%peer, "a cluster link's tunnels panicked");
					}
				}
			}
			drop((client, closing));
		}
		.instrument(tracing::info_span!("conn", id))
	}
}

/// Run a link's tunnels off the cluster's own task, which every peer shares.
fn spawn(tunnels: impl Future<Output = ()> + Send + 'static) {
	let tunnels = crate::task::boxed(tunnels);
	#[cfg(feature = "test-support")]
	if kio::clock::sim::is_running() {
		drop(kio::clock::sim::spawn(tunnels));
		return;
	}
	tokio::spawn(tunnels);
}

/// Close a link once another `took` over from it and its tunnels end, or `grace` does. It keeps the
/// tokens presented since it was dialed, which may be all that holds it open.
async fn retire(live: Live, took: impl Future<Output = ()>, grace: Duration) {
	let control = live.link.control.clone();
	let session = Session::Link(live.link.clone());
	tokio::select! {
		biased;
		_ = session.closed() => {}
		() = kio::clock::sleep(grace) => session.abort(moq_net::Error::Session(SessionError::GoawayTimeout)),
		() = async {
			took.await;
			// Not a GOAWAY, which would ask the peer to leave too.
			control.leave();
			kio::wait(|waiter| session.poll_idle(waiter)).await;
		} => session.abort(moq_net::Error::Session(SessionError::Cancel)),
	}
}

#[cfg(all(test, feature = "test-support"))]
mod tests;
