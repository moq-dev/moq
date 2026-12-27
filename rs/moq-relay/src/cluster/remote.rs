//! One peer dial: connecting, redialing, and renewing its session.

use std::{pin::Pin, sync::Arc, time::Duration};

use anyhow::Context;
use futures_util::{FutureExt as _, StreamExt as _};
use tracing::Instrument as _;

#[cfg(doc)]
use super::Options;
use super::{
	Cluster,
	dial::{DialTarget, DialersPhase, Held},
	link::Dialed,
	mesh::Dialer,
	token::Credential,
};

/// How long a peer client's reconnect loop retries before the redial loop takes over,
/// resolving the peer's addresses again.
const PEER_RETRY: Duration = Duration::from_secs(10);

/// One session a peer dial runs, with its latest observation.
pub(super) struct Leg {
	/// The `conn` id `/nodes` lists it under.
	pub(super) id: u64,
	pub(super) connecting: moq_tokio::Connecting,
	pub(super) monitor: moq_tokio::connection::Monitor,
	pub(super) observation: moq_tokio::connection::Observation,
	/// The tokens it was dialed with, or the newest it was granted since.
	pub(super) granted: Vec<moq_net::auth::Token>,
	/// What dialed it, which outlives the session.
	pub(super) dialer: Dialer,
}

/// The peer's answer to tokens presented in band.
type Answer = futures_util::future::BoxFuture<'static, moq_net::Result<()>>;

impl Leg {
	/// Resolve once the observation changes, with an error once the connection ends.
	pub(super) async fn changed(&mut self) -> moq_tokio::Result<()> {
		self.observation = self.monitor.state_changed(self.observation.revision).await?;
		Ok(())
	}

	/// Whether a session serves now, as opposed to having connected once.
	fn serving(&self) -> bool {
		use moq_tokio::connection::Phase;
		matches!(
			self.observation.phase,
			Phase::Connected { .. } | Phase::Migrating { .. }
		)
	}

	/// Present `tokens` on the live session and every redial of it, returning the peer's answer.
	/// `None` when only a new session can tell.
	///
	/// One that carries `tunnels` keeps what it was granted until the peer grants these. Tunnels
	/// last only as long as a token that covers them, and a refusal would leave them just the one
	/// the session was dialed with.
	fn present(&self, tokens: &[moq_net::auth::Token], tunnels: bool) -> Option<Answer> {
		let set = self.connecting.tokens();
		if tunnels {
			// A token the peer refused is presented anew only once the set let go of it.
			set.set(self.granted.clone());
			set.set([tokens, &self.granted].concat());
		} else {
			set.set(tokens.to_vec());
		}
		let token = tokens.first()?;
		// Only a session with an in-band grant can confirm a replacement.
		// Requests may succeed under the old grant indefinitely.
		set.handle().grant().peek()?;
		if !tunnels {
			return Some(async move { set.answered().await }.boxed());
		}
		// Of the new token alone: the ones kept may end at any time.
		let mut watch = set.watch(token);
		let answer = async move {
			loop {
				match watch.read().verdict {
					Some(verdict) => return verdict,
					None => watch.changed().await?,
				};
			}
		};
		Some(answer.boxed())
	}

	/// The peer granted `tokens`, so the ones before them may go.
	pub(super) fn granted(&mut self, tokens: &[moq_net::auth::Token]) {
		self.granted = tokens.to_vec();
		self.connecting.tokens().set(self.granted.clone());
	}

	/// Drain a replaced session with an empty-URI GOAWAY, then clear it from `/nodes`.
	///
	/// It serves on until `successor`, if any, has heard all the peer claims, so nothing carried
	/// here loses its way in between.
	async fn retire(
		mut self,
		successor: Option<moq_tokio::connection::Monitor>,
		dial: &crate::nodes::Dial,
		timeout: Duration,
	) {
		let deadline = kio::clock::now().saturating_add(timeout);
		if let Some(successor) = successor {
			tokio::select! {
				biased;
				// Its successor may end first, which leaves nothing to wait for.
				_ = successor.synced() => {}
				() = async { while self.serving() && self.changed().await.is_ok() {} } => {}
				() = kio::clock::sleep_until(deadline) => {}
			}
		}
		let timeout = deadline.saturating_duration_since(kio::clock::now());
		if let Err(err) = self.connecting.drain(timeout).await {
			tracing::debug!(%err, "replaced session did not leave before its drain deadline");
		}
		dial.observe(self.id, &self.monitor.state());
		dial.retired(self.id);
	}
}

/// Where a peer dial stands in having its session present the newest tokens, dialed as the newest
/// target says.
enum Renewal {
	/// The live session is and does, or nothing has changed.
	Settled,
	/// The tokens are set on the live session, awaiting its first answer.
	Answering(Answer),
	/// A session dialed anew, which replaces the live one once it serves.
	Replacing(Box<Leg>),
	/// The last replacement failed; the next is tried when this sleep ends.
	Waiting(std::pin::Pin<Box<kio::clock::Sleep>>),
}

/// What moved a [`Renewal`] along.
enum Renewed {
	/// The replacement has a new observation, or ended with an error.
	Replacement(moq_tokio::Result<()>),
	/// The live session's answer to the tokens set on it.
	Answered(moq_net::Result<()>),
	/// A failed replacement may be tried again.
	Retry,
}

impl Renewal {
	/// The next event of the current phase; pending while settled.
	pub(super) async fn next(&mut self) -> Renewed {
		match self {
			Self::Settled => std::future::pending().await,
			Self::Answering(answer) => Renewed::Answered(answer.await),
			Self::Replacing(next) => Renewed::Replacement(next.changed().await),
			Self::Waiting(sleep) => {
				sleep.await;
				Renewed::Retry
			}
		}
	}
}

/// The wait between dials of one cluster peer: exponential with full jitter, so a
/// mesh recovering from one outage spreads its redials instead of sending them in
/// lockstep, and capped low enough that a peer back from a long outage is picked
/// up within tens of seconds.
pub(super) struct Redial {
	/// The longest the next wait may be.
	pub(super) ceiling: std::time::Duration,
}

impl Redial {
	pub(super) const FIRST: std::time::Duration = std::time::Duration::from_secs(1);
	pub(super) const CAP: std::time::Duration = std::time::Duration::from_secs(30);

	/// A wait drawn uniformly below the ceiling, which then doubles up to [`Self::CAP`].
	/// An attempt that `connected` starts over at [`Self::FIRST`]: the peer was reachable,
	/// so what ended it is new, not the outage the ceiling grew through.
	pub(super) fn next(&mut self, connected: bool, rng: &mut impl rand::RngExt) -> std::time::Duration {
		if connected {
			*self = Self::default();
		}
		let wait = self.ceiling.mul_f64(rng.random());
		self.ceiling = (self.ceiling * 2).min(Self::CAP);
		wait
	}
}

impl Default for Redial {
	fn default() -> Self {
		Self { ceiling: Self::FIRST }
	}
}

impl Cluster {
	/// Keeps a session with a peer. A change to how the peer is dialed drops the session for another,
	/// whose readers resubscribe. A tunnel cannot, so with them on [`Self::run_remote_session`]
	/// replaces the session itself, once another serves.
	///
	/// Boxed as `dyn Send`, as is each session in [`Self::run_remote_once`]: proving
	/// the nested dial futures `Send` in one piece exceeds rustc's recursion limit.
	pub(super) fn supervise_remote(
		self,
		credential: Credential,
		mut dial: crate::nodes::Dial,
	) -> Pin<Box<dyn Future<Output = ()> + Send>> {
		Box::pin(async move {
			let dialers = self.shared.dialers.clone();
			dialers
				.supervise(async move {
					let mut peer = credential.clone();
					loop {
						let target = peer.target();
						let session = async {
							if let Err(err) = self.clone().run_remote(target.clone(), credential.clone(), &dial).await {
								tracing::warn!(%err, peer = %target.key, "cluster peer connection ended");
							}
						};
						tokio::select! {
							biased;
							() = peer.moved(&target), if self.shared.tunnels.is_none() => {}
							() = session => return,
						}
						tracing::info!(peer = %target.key, "dialing cluster peer anew");
						dial = self.shared.nodes.dial(&target.key);
					}
				})
				.await;
		})
	}

	#[tracing::instrument("remote", skip_all, err, fields(remote = %target.key))]
	pub(super) async fn run_remote(
		self,
		mut target: DialTarget,
		mut credential: Credential,
		dial: &crate::nodes::Dial,
	) -> anyhow::Result<()> {
		let tunnels = self.shared.tunnels.is_some();
		let granted = target.granted()?;
		if !tunnels && granted.publish.path.is_empty() && granted.subscribe.path.is_empty() {
			tracing::warn!(peer = %target.key, "cluster peer carries only tunnels or pushes, which need --kixel; skipping it");
			return Ok(());
		}
		let mut redial = Redial::default();
		let mut shutdown = self.shared.shutdown.clone();

		loop {
			// A draining relay dials nothing new: its peers would only be drained again.
			if shutdown.deadline().is_some() {
				return Ok(());
			}
			let mut connected = false;
			let result = self
				.run_remote_once(&target, &mut credential, dial, &mut connected)
				.await;
			dial.disconnected();

			// An attempt ends in an error, its own reconnects having given up, or drained or undialable.
			let err = match result {
				Ok(()) => return Ok(()),
				Err(err) => err,
			};
			tracing::warn!(%err, peer = %target.key, "cluster peer error; will retry");

			let wait = redial.next(connected, &mut kio::clock::rng());
			tokio::select! {
				biased;
				() = shutdown.started() => return Ok(()),
				// Without tunnels, this dial is dropped for another.
				() = credential.moved(&target), if tunnels => {
					target = credential.target();
					redial = Redial::default();
				}
				() = kio::clock::sleep(wait) => {}
			}
		}
	}

	/// One session to the peer, dialed as `target` says and presenting `credential` as it changes.
	/// It runs until the session gives up, or until the relay's drain has drained it, and
	/// sets `connected` once the peer has accepted it.
	async fn run_remote_once(
		&self,
		target: &DialTarget,
		credential: &mut Credential,
		dial: &crate::nodes::Dial,
		connected: &mut bool,
	) -> anyhow::Result<()> {
		// Each attempt is its own session, so it gets its own id. Matches the span an
		// accepted connection runs under, so both directions log the same way.
		let id = self.next_connection_id();
		// A panic fails this attempt like any other error, so the peer is redialed.
		let session: Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>> =
			Box::pin(self.run_remote_session(id, target, credential, dial, connected));
		moq_tokio::panic::isolate(session)
			.instrument(tracing::info_span!("conn", id, peer = %target.key))
			.await
			.context("cluster peer session panicked")?
	}

	/// With tunnels on, a change to how the peer is dialed is followed here, by a session that
	/// replaces the live one as it does for a token the live one cannot take.
	async fn run_remote_session(
		&self,
		id: u64,
		target: &DialTarget,
		credential: &mut Credential,
		dial: &crate::nodes::Dial,
		connected: &mut bool,
	) -> anyhow::Result<()> {
		let tunnels = self.shared.tunnels.is_some();
		let mut target = target.clone();
		let link = self.dialed(&target.granted()?);
		// One node for every session this attempt dials, so a replacement is the same peer
		// reconnecting: routes learned on either stay off both.
		let node = moq_net::NodeId::random();
		let Some(dialer) = self.dialer(&target, &link, node)? else {
			return Ok(());
		};

		let mut presented = credential.current();
		let mut live = dialer.connect(id, presented.clone());
		let mut renewal = Renewal::Settled;
		// Spaces out replacements that keep failing, while the live session serves.
		let mut retry = Redial::default();
		let mut retiring = futures_util::stream::FuturesUnordered::new();
		let mut shutdown = self.shared.shutdown.clone();
		loop {
			dial.serving(live.id, &live.observation);
			*connected |= live.observation.connects > 0;
			// Whether the live session needs a replacement, dialed at the end of this turn.
			let replace = tokio::select! {
				biased;
				() = shutdown.started() => break,
				changed = live.changed() => {
					if let Err(err) = changed {
						// The live session gave up: a replacement already dialed carries on.
						let Renewal::Replacing(next) = std::mem::replace(&mut renewal, Renewal::Settled) else {
							return Err(err.into());
						};
						live = *next;
					}
					false
				}
				renewed = renewal.next() => match renewed {
					Renewed::Replacement(changed) => {
						let Renewal::Replacing(next) = &renewal else { unreachable!("only a replacement changes") };
						match changed {
							Ok(()) if next.serving() => {
								let Renewal::Replacing(next) = std::mem::replace(&mut renewal, Renewal::Settled) else {
									unreachable!("checked above");
								};
								let old = std::mem::replace(&mut live, *next);
								tracing::info!("a session replacing the live one connected; draining the old one");
								let successor = tunnels.then(|| live.monitor.clone());
								retiring.push(old.retire(successor, dial, shutdown.clients().drain_timeout));
								retry = Redial::default();
							}
							Ok(()) => dial.observe(next.id, &next.observation),
							Err(err) => {
								let wait = retry.next(false, &mut kio::clock::rng());
								tracing::warn!(%err, ?wait, "the peer refused a session replacing the live one, which serves until a retry");
								renewal = Renewal::Waiting(Box::pin(kio::clock::sleep(wait)));
							}
						}
						false
					}
					Renewed::Answered(Ok(())) => {
						tracing::info!("the peer accepted the new token on the live session");
						live.granted(&presented);
						renewal = Renewal::Settled;
						false
					}
					// Refused, or a session that carries no token in band (before lite-07):
					// either way, a new session presenting it is the only way to renew it.
					Renewed::Answered(Err(err)) => {
						tracing::info!(%err, "the live session did not take the new token; dialing a replacement");
						true
					}
					// The peer may take by now what it refused, and tunnels would rather stay.
					Renewed::Retry => match tunnels && live.dialer.target.same_dial(&target) {
						true => match live.present(&presented, tunnels) {
							Some(answer) => {
								renewal = Renewal::Answering(answer);
								false
							}
							None => true,
						},
						false => true,
					},
				},
				() = credential.changed() => {
					let tokens = credential.current();
					let rotated = tokens != presented;
					presented = tokens;
					// Without tunnels, this session is dropped for another.
					let next = tunnels.then(|| credential.target()).filter(|next| !next.same_dial(&target));
					if !rotated && next.is_none() {
						continue;
					}
					target = next.unwrap_or(target);
					retry = Redial::default();
					// Every later dial presents them, and the live session tries them in band.
					let answer = rotated.then(|| live.present(&presented, tunnels)).flatten();
					let stays = live.dialer.target.same_dial(&target);
					match (answer, &renewal) {
						// Back to what the live session is and has.
						_ if tunnels && stays && live.granted == presented => {
							renewal = Renewal::Settled;
							false
						}
						// In band only adds a token: a session's connection credential lasts as long
						// as it does, so dropping every token takes a session dialed without one. So
						// does a replacement under way, which presents what it was dialed with.
						(Some(answer), Renewal::Settled | Renewal::Answering(_)) if stays => {
							renewal = Renewal::Answering(answer);
							false
						}
						_ => true,
					}
				}
				() = async { retiring.next().await; }, if !retiring.is_empty() => false,
			};
			if replace {
				let dialer = match live.dialer.target.same_dial(&target) {
					true => Ok(Some(live.dialer.clone())),
					false => self.dialer(&target, &link, node),
				};
				renewal = match dialer {
					Ok(Some(dialer)) => {
						Renewal::Replacing(Box::new(dialer.connect(self.next_connection_id(), presented.clone())))
					}
					Ok(None) => return Ok(()),
					Err(err) => {
						let wait = retry.next(false, &mut kio::clock::rng());
						tracing::warn!(%err, ?wait, "no way to dial a session replacing the live one, which serves until a retry");
						Renewal::Waiting(Box::pin(kio::clock::sleep(wait)))
					}
				};
			}
		}
		// A replacement that published its session before the drain decides gets a GOAWAY
		// too; one still connecting just stops.
		if let Renewal::Replacing(leg) = renewal {
			retiring.push(leg.retire(None, dial, shutdown.clients().drain_timeout));
		}
		// Drained like an accepted session, so the peer hears GOAWAY and moves its
		// routes before this relay goes, rather than seeing the link drop as a crash.
		tokio::join!(
			// A first dial still running just stops, and a session published before the
			// drain's stop decision gets the GOAWAY too.
			async {
				link.serving.drain_link(live.connecting).await;
				// The monitor may still be live until the aborted reconnect task exits.
				dial.serving_drained(live.id);
			},
			// Rotation uses the normal grace, bounded by the final shutdown deadline.
			shutdown.until_deadline(async { while retiring.next().await.is_some() {} })
		);
		Ok(())
	}

	/// How to dial `target` for sessions of `link`, whose peer is `node`. `None` once the cluster
	/// closes, or when its client can never reach it.
	fn dialer(&self, target: &DialTarget, link: &Dialed, node: moq_net::NodeId) -> anyhow::Result<Option<Dialer>> {
		let addrs = moq_tokio::Addrs::collect(target.addrs()).context("peer advertised no reachable address")?;
		let Some((client, held)) = self.peer_client(&addrs, target)? else {
			return Ok(None);
		};
		let granted = target.granted()?;
		let (import, export) = self.handles(&granted, target.priority)?;
		let mut client = client
			.with_stats(link.stats.clone())
			.with_limits(link.limits)
			.with_peer_node(node);
		if let Some(export) = export {
			client = client.with_publisher(export);
		}
		if let Some(import) = import {
			client = client.with_subscriber(import);
		}
		if let Some(cost) = target.cost {
			client = client.with_cost(cost);
		}
		if let Some(tunnels) = &self.shared.tunnels {
			client = client.with_link(tunnels.dialed(&granted));
		}
		// The GOAWAY lifecycle lives in the reconnect loop: on an upstream GOAWAY it
		// dials the replacement while the old session keeps serving, so the old
		// routes stay attached and the origin hands live tracks over at a group
		// boundary. A peer that redirects us straight after the handshake counts as
		// a failed attempt, so an A-redirects-to-B-redirects-to-A loop escalates
		// through backoff and eventually gives up instead of migrating forever.
		// Downstream sessions never see a GOAWAY of their own.
		//
		// Forced on, whatever the template client says: a cluster peer link that
		// stopped following GOAWAY would break rolling handoff, redialing the drained
		// URL after the old session finally closed instead of migrating to the
		// replacement.
		//
		// A GOAWAY naming no URI is a relay draining to restart. A peer URL names
		// that one node, so the loop redials it once: a node that hands its port to
		// a replacement serving beside it (see `handoff`) is reached that way, and
		// the drained session leaves within its handover. A redial that reaches the
		// draining process again is drained at once, and serves on until the node
		// closes it rather than redialing for the rest of its window; its routes
		// already rank as draining, below the replacement's once those are eligible in the
		// same claim, and the redial after that close finds the replacement.
		let client = client.with_reconnect(true).with_restart(moq_tokio::Restart::Handoff);
		Ok(Some(Dialer {
			target: target.clone(),
			addrs,
			client,
			_held: held.map(Arc::new),
		}))
	}

	/// The client to dial `target` with, and its hold on a client of its own. `None` once the
	/// cluster closes, or when the client can never reach it.
	fn peer_client(
		&self,
		addrs: &moq_tokio::Addrs,
		target: &DialTarget,
	) -> anyhow::Result<Option<(moq_tokio::Client, Option<Held>)>> {
		// LAN peers need their own fingerprint, even on a shared listener.
		let shared_client = match &*self.shared.dialers.lock() {
			DialersPhase::Open(state) if !target.lan => state.shared_client.clone(),
			DialersPhase::Open(_) => None,
			DialersPhase::Closing(_) => return Ok(None),
		};
		let (client, held) = match shared_client {
			Some(shared) => (shared, None),
			None => {
				let client = self.peer_config(true, Some(target))?.init()?;
				let held = self.shared.dialers.hold(&client, &target.key)?;
				(client, Some(held))
			}
		};

		// Startup refuses such a static peer. One from `api.url` or the LAN arrives later and
		// would fail every redial alike, so it is logged once and left undialed.
		let dialable = addrs
			.as_slice()
			.iter()
			.map(|addr| client.dialable(addr.url()))
			.reduce(Result::or);
		if let Some(Err(err)) = dialable {
			tracing::warn!(%err, "cluster peer can't be dialed; skipping it");
			return Ok(None);
		}
		Ok(Some((client, held)))
	}

	/// Peer settings from the dial template, with the [`Options::peer`] QUIC
	/// limits, since every dial is a peer. It dials from the [`dialer`](Cluster::with_dialer)
	/// when there is one.
	///
	/// Every peer client's reconnect loop gives up eventually: an unset or `none`
	/// backoff timeout, which would retry forever, takes [`PEER_RETRY`] instead. The
	/// redial loop already retries forever, resolving the peer's addresses again.
	///
	/// A LAN `target` keeps only request-path versions, and without a dialer binds an
	/// ephemeral port beside the static peers' socket. A `target` fingerprint is
	/// pinned on a clean TLS config, so the relay's CA roots cannot combine with it.
	pub(super) fn peer_config(
		&self,
		ephemeral: bool,
		target: Option<&DialTarget>,
	) -> anyhow::Result<moq_tokio::client::Config> {
		let mut connect = self
			.shared
			.connect
			.as_deref()
			.cloned()
			.context("cluster dial without a dial template (call Cluster::with_connect)")?;
		let lan = target.is_some_and(|target| target.lan);
		// LAN-only startup validates the template on the same kind of ephemeral
		// socket as the actual LAN dials, leaving a configured fixed port alone.
		if self.shared.dialer.is_none()
			&& ephemeral
			&& let Some(bind) = &mut connect.bind
		{
			bind.set_port(0);
		}
		if connect.backoff.timeout().is_none() {
			connect.backoff.timeout = Some(PEER_RETRY.into());
		}
		if lan {
			connect.version = connect
				.versions()
				.iter()
				.filter(|version| version.has_request_path())
				.copied()
				.collect();
		}
		if let Some(fingerprint) = target.and_then(|target| target.fingerprint.as_deref()) {
			let mut pinned = moq_tokio::tls::Connect::default();
			pinned.provider = connect.tls.provider;
			pinned.fingerprint = vec![fingerprint.to_string()];
			connect.tls = pinned;
		}
		let mut quic = self.shared.quic.as_deref().cloned().unwrap_or_default();
		self.shared.peer_quic.dial(&mut quic);
		let mut config = moq_tokio::client::Config::default();
		config.connect = connect;
		config.quic = quic;
		config.dialer = self.shared.dialer.clone();
		#[cfg(feature = "test-support")]
		{
			config.sim = self.shared.sim.clone();
		}
		Ok(config)
	}
}
