//! One peer dial: connecting, redialing, and renewing its session.

use std::{collections::BTreeSet, pin::Pin, sync::Arc, time::Duration};

use anyhow::Context;
use futures_util::{FutureExt as _, StreamExt as _};
use tracing::Instrument as _;

#[cfg(doc)]
use super::Options;
use super::{
	Cluster,
	dial::{DialTarget, DialersPhase, Held, PeerTarget},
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
	pub(super) watch: moq_tokio::connection::Watch,
	pub(super) observation: moq_tokio::connection::Observation,
	/// The allowed sessions retained after pinning stopped an unpinned dial.
	pub(super) stopped: Option<Box<Stopped>>,
	/// The tokens it was dialed with, or the newest it was granted since.
	pub(super) granted: Vec<moq_net::auth::Token>,
	/// What dialed it, which outlives the session.
	pub(super) dialer: Dialer,
}

pub(super) struct Stopped {
	/// Holds the grants and snapshots for enforcing subsequent pin changes.
	hold: moq_tokio::connection::Drain,
	/// A peer GOAWAY can start the drain before replacement. Keep its future
	/// through failed dials, so a retry neither cuts tunnels nor resets grace.
	finishing: Option<futures_util::future::BoxFuture<'static, moq_tokio::Result<()>>>,
}

/// The peer's answer to tokens presented in band.
type Answer = futures_util::future::BoxFuture<'static, moq_net::Result<()>>;
type PeerClient = (moq_tokio::Client, Option<Held>, Option<moq_tokio::tls::LeafPins>);

impl Leg {
	/// A peer GOAWAY starts a graceful drain even when no replacement can
	/// connect. Keep reporting the leg only until its session actually ends.
	async fn serving_changed(&mut self, timeout: Duration) -> moq_tokio::Result<()> {
		let Some(stopped) = &mut self.stopped else {
			return self.changed().await;
		};
		if let Some(live) = stopped.hold.live_snapshot()
			&& kio::wait(|waiter| live.draining.poll(waiter)).await.is_ok()
		{
			let finishing = stopped
				.finishing
				.get_or_insert_with(|| self.connecting.start_drain(timeout).finish().boxed());
			let _ = finishing.await;
		}
		Err(moq_tokio::Error::Stopped)
	}

	/// Resolve once the observation changes, with an error once the connection ends.
	pub(super) async fn changed(&mut self) -> moq_tokio::Result<()> {
		if let Some(stopped) = &self.stopped {
			// The reconnect task no longer publishes observations. GOAWAY or close
			// hands the peer to its replacement, never back to this verifier.
			if let Some(live) = stopped.hold.live_snapshot() {
				let _ = kio::wait(|waiter| live.draining.poll(waiter)).await;
			}
			return Err(moq_tokio::Error::Stopped);
		}
		self.observation = self.watch.changed().await?;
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

	/// Whether every dial of this leg refuses a leaf outside `pins`, so a secret set on it reaches
	/// no other. A leg dialed without pins never does: its verifier cannot be narrowed.
	fn honours(&self, pins: &BTreeSet<[u8; 32]>) -> bool {
		pins.is_empty() || self.dialer.leaf_pins.is_some() || self.dialer.target.fingerprints == *pins
	}

	/// Hold later dials and the sessions already up to `pins`, which revoke nothing when empty.
	///
	/// The verifier comes first: a dial that passed it before then has a session to abort here, or
	/// one still to be observed.
	fn enforce(&mut self, pins: &BTreeSet<[u8; 32]>, timeout: Duration) {
		if !pins.is_empty() {
			self.set_pins(pins);
			self.abort_revoked(pins, timeout);
		}
	}

	fn set_pins(&mut self, pins: &BTreeSet<[u8; 32]>) {
		if let Some(handle) = &self.dialer.leaf_pins {
			let _ = handle.set(pins.iter().copied());
			self.dialer.target.fingerprints = pins.clone();
		}
	}

	fn abort_revoked(&mut self, pins: &BTreeSet<[u8; 32]>, timeout: Duration) {
		if !self.honours(pins) {
			// Stop before inspecting either snapshot. A disconnect or GOAWAY can
			// race the pin change even while the current leaf is still allowed.
			let stopped = self.stopped.get_or_insert_with(|| {
				Box::new(Stopped {
					hold: self.connecting.start_drain(timeout),
					finishing: None,
				})
			});
			let drain = &stopped.hold;
			abort_snapshots(drain.live_snapshot(), drain.predecessor_snapshot(), pins);
			return;
		}
		abort_snapshots(
			self.connecting.live().as_ref(),
			self.connecting.predecessor().as_ref(),
			pins,
		);
	}

	/// Drain a replaced session with an empty-URI GOAWAY, then clear it from `/nodes`.
	///
	/// It serves on until `successor`, if any, has heard all the peer claims, so nothing carried
	/// here loses its way in between.
	///
	/// Its reconnect loop runs until then, on a verifier that may be its own, so it follows the pins
	/// of `peer` and answers for each session it hands over to.
	pub(super) async fn retire(
		mut self,
		successor: Option<moq_tokio::connection::Monitor>,
		mut peer: PeerTarget,
		dial: &crate::nodes::Dial,
		timeout: Duration,
	) {
		let deadline = kio::clock::now().saturating_add(timeout);
		if let Some(successor) = successor {
			enum Event {
				/// The leg may serve another session, or the peer allow other leaves.
				Changed,
				Done,
			}
			loop {
				// Read anew each turn: the live leg may share the verifier, which an older set would widen.
				let pins = peer.borrow_and_update().fingerprints.clone();
				self.enforce(&pins, deadline.saturating_duration_since(kio::clock::now()));
				if !self.serving() {
					break;
				}
				let events = vec![
					successor.synced().map(|_| Event::Done).boxed(),
					self.changed()
						.map(|changed| changed.map_or(Event::Done, |()| Event::Changed))
						.boxed(),
					peer.changed()
						.map(|changed| changed.map_or(Event::Done, |()| Event::Changed))
						.boxed(),
					kio::clock::sleep_until(deadline).map(|()| Event::Done).boxed(),
				];
				// The events that lost are dropped here, along with their borrows.
				let event = futures_util::future::select_all(events).await.0;
				if let Event::Done = event {
					break;
				}
			}
		}
		let timeout = deadline.saturating_duration_since(kio::clock::now());
		// The pin change may precede takeover by an arbitrarily long time.
		// Capture the same stopped sessions with the actual retirement deadline
		// before releasing the hold that kept their grants alive.
		let drain = self.connecting.start_drain(timeout);
		let pins = peer.borrow_and_update().fingerprints.clone();
		let snapshots = (drain.live_snapshot().cloned(), drain.predecessor_snapshot().cloned());
		let finishing = self
			.stopped
			.take()
			.and_then(|stopped| stopped.finishing)
			.unwrap_or_else(|| drain.finish().boxed());
		abort_snapshots(snapshots.0.as_ref(), snapshots.1.as_ref(), &pins);
		let mut peer = peer;
		let abort_updates = async move {
			loop {
				if peer.changed().await.is_err() {
					std::future::pending::<()>().await;
				}
				let pins = peer.borrow_and_update().fingerprints.clone();
				abort_snapshots(snapshots.0.as_ref(), snapshots.1.as_ref(), &pins);
			}
		};
		let result = match futures_util::future::select(finishing, abort_updates.boxed()).await {
			futures_util::future::Either::Left((result, _)) => result,
			futures_util::future::Either::Right(((), _)) => unreachable!("pin update watcher never returns"),
		};
		if let Err(err) = result {
			tracing::debug!(%err, "replaced session did not leave before its drain deadline");
		}
		dial.observe(self.id, &self.connecting.monitor().state());
		dial.retired(self.id);
	}
}

/// A live snapshot is revoked when it has no authenticated identity or its leaf is outside the
/// currently allowed set.
fn revoked(snapshot: &moq_tokio::connection::Live, pins: &BTreeSet<[u8; 32]>) -> bool {
	let Some(identity) = &snapshot.peer_identity else {
		return true;
	};
	let Some(fingerprint) = identity.fingerprint() else {
		return true;
	};
	moq_tokio::tls::parse_fingerprint(&fingerprint).map_or(true, |fingerprint| !pins.contains(&fingerprint))
}

fn abort_snapshots(
	live: Option<&moq_tokio::connection::Live>,
	predecessor: Option<&moq_tokio::connection::Live>,
	pins: &BTreeSet<[u8; 32]>,
) {
	if pins.is_empty() {
		return;
	}
	for snapshot in [live, predecessor].into_iter().flatten() {
		if revoked(snapshot, pins) {
			snapshot.abort(moq_net::SessionError::Internal.into());
		}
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
							() = peer.moved(&target), if self.shared.kixel.is_none() => {}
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
		let tunnels = self.shared.kixel.is_some();
		let granted = target.granted()?;
		if !tunnels && granted.publish.path.is_empty() && granted.subscribe.path.is_empty() {
			tracing::warn!(peer = %target.key, "cluster peer carries only tunnels or pushes, which need --kixel; skipping it");
			return Ok(());
		}
		let mut redial = Redial::default();
		let mut shutdown = self.shared.shutdown.clone();

		loop {
			target = credential.target();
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
		let tunnels = self.shared.kixel.is_some();
		let mut target = target.clone();
		let link = self.dialed();
		// One node for every session this attempt dials, so a replacement is the same peer
		// reconnecting: routes learned on either stay off both.
		let node = moq_net::NodeId::random();
		let Some(mut dialer) = self.dialer(&target, &link, node)? else {
			return Ok(());
		};

		let mut presented = credential.current();
		// `current` marks the peer target as seen. Read it again before opening the
		// session so an update that landed during client construction is enforced by
		// this attempt rather than waiting for the next watch notification.
		let latest = credential.target();
		if latest != target {
			target = latest;
			if !dialer.target.same_dial(&target) {
				let Some(next) = self.dialer(&target, &link, node)? else {
					return Ok(());
				};
				dialer = next;
			} else {
				if !target.fingerprints.is_empty()
					&& let Some(pins) = &dialer.leaf_pins
				{
					let _ = pins.set(target.fingerprints.iter().copied());
				}
				dialer.target = target.clone();
			}
		}
		let mut live = dialer.connect(id, presented.clone());
		let mut renewal = Renewal::Settled;
		// Spaces out replacements that keep failing, while the live session serves.
		let mut retry = Redial::default();
		let mut retiring = futures_util::stream::FuturesUnordered::new();
		let mut shutdown = self.shared.shutdown.clone();
		loop {
			if !target.fingerprints.is_empty() {
				let timeout = shutdown.clients().drain_timeout;
				live.abort_revoked(&target.fingerprints, timeout);
				if let Renewal::Replacing(next) = &mut renewal {
					next.abort_revoked(&target.fingerprints, timeout);
				}
			}
			dial.serving(live.id, &live.observation);
			*connected |= live.observation.connects > 0;
			// Whether the live session needs a replacement, dialed at the end of this turn.
			let timeout = shutdown.clients().drain_timeout;
			let replace = tokio::select! {
				biased;
				() = shutdown.started() => break,
				changed = live.serving_changed(timeout) => {
					if let Err(err) = changed {
						if live.stopped.is_some() {
							dial.serving_drained(live.id);
						}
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
								let successor = tunnels.then(|| live.connecting.monitor());
								retiring.push(old.retire(
									successor,
									credential.peer.clone(),
									dial,
									shutdown.clients().drain_timeout,
								));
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
					Renewed::Retry => match tunnels && live.stopped.is_none() && live.dialer.target.same_dial(&target) {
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
					let next_target = credential.target();
					let previous_target = target.clone();
					let pins_changed = next_target.fingerprints != previous_target.fingerprints;
					let mut force_replace = false;
					if pins_changed {
						target = next_target.clone();
						if !next_target.fingerprints.is_empty() {
							// Keep every existing pinned verifier current even when
							// another dial field also requires a replacement.
							live.set_pins(&next_target.fingerprints);
							if let Renewal::Replacing(next) = &mut renewal {
								next.set_pins(&next_target.fingerprints);
							}
						}
						let can_update = !previous_target.fingerprints.is_empty()
							&& !next_target.fingerprints.is_empty()
							&& live.dialer.target.same_dial(&next_target);
						if can_update {
							live.dialer.target = next_target.clone();
							if let Renewal::Replacing(next) = &mut renewal {
								next.dialer.target = next_target.clone();
							}
						} else {
							force_replace = true;
						}
						if !next_target.fingerprints.is_empty() {
							let timeout = shutdown.clients().drain_timeout;
							live.abort_revoked(&next_target.fingerprints, timeout);
							if let Renewal::Replacing(next) = &mut renewal {
								next.abort_revoked(&next_target.fingerprints, timeout);
							}
						}
					}
					let rotated = tokens != presented;
					presented = tokens;
					// Without tunnels, this session is dropped for another.
					let next = tunnels.then(|| next_target.clone()).filter(|next| !next.same_dial(&previous_target));
					if !rotated && next.is_none() && !force_replace {
						continue;
					}
					target = next.unwrap_or(target);
					retry = Redial::default();
					// Every later dial presents them, and the live session tries them in band.
					// Not one whose dials may reach a leaf the peer does not allow: only its pinned
					// replacement presents them.
					let answer = (rotated && !force_replace && live.stopped.is_none() && live.honours(&target.fingerprints))
						.then(|| live.present(&presented, tunnels))
						.flatten();
					let stays = !force_replace && live.stopped.is_none() && live.dialer.target.same_dial(&target);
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
			retiring.push(leg.retire(None, credential.peer.clone(), dial, shutdown.clients().drain_timeout));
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
	pub(super) fn dialer(
		&self,
		target: &DialTarget,
		link: &Dialed,
		node: moq_net::NodeId,
	) -> anyhow::Result<Option<Dialer>> {
		let addrs = moq_tokio::Addrs::collect(target.addrs()).context("peer advertised no reachable address")?;
		let Some((client, held, leaf_pins)) = self.peer_client(&addrs, target)? else {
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
		if let Some(kixel) = &self.shared.kixel {
			client = client.with_link(kixel.dialed(&granted));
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
			leaf_pins,
			_held: held.map(Arc::new),
		}))
	}

	/// The client to dial `target` with, and its hold on a client of its own. `None` once the
	/// cluster closes, or when the client can never reach it.
	fn peer_client(&self, addrs: &moq_tokio::Addrs, target: &DialTarget) -> anyhow::Result<Option<PeerClient>> {
		// LAN peers need their own fingerprint, even on a shared listener.
		let unpinned = !target.lan && target.fingerprints.is_empty();
		let shared_client = if unpinned && self.shared.config.api.url.is_some() {
			let Some(client) = self
				.shared
				.dialers
				.shared_client(|| Ok(self.peer_config(false, None)?.init()?))?
			else {
				return Ok(None);
			};
			Some(client)
		} else {
			match &*self.shared.dialers.lock() {
				DialersPhase::Open(state) if unpinned => state.shared_client.clone(),
				DialersPhase::Open(_) => None,
				DialersPhase::Closing(_) => return Ok(None),
			}
		};
		let (client, held, leaf_pins) = match shared_client {
			Some(shared) => (shared, None, None),
			None => {
				let config = self.peer_config(true, Some(target))?;
				let leaf_pins = config.tls.as_ref().and_then(|tls| tls.leaf_pins.clone());
				let client = config.init()?;
				let held = self.shared.dialers.hold(&client, &target.key)?;
				(client, Some(held), leaf_pins)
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
		Ok(Some((client, held, leaf_pins)))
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
	/// pinned on a clean TLS policy, which presents no client certificate.
	pub(super) fn peer_config(
		&self,
		ephemeral: bool,
		target: Option<&DialTarget>,
	) -> anyhow::Result<moq_tokio::client::Config> {
		let mut config = self
			.shared
			.connect
			.as_deref()
			.cloned()
			.context("cluster dial without a dial template (call Cluster::with_connect)")?;
		let connect = &mut config.connect;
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
		if let Some(target) = target.filter(|target| !target.lan && !target.fingerprints.is_empty()) {
			let mut pinned = config.resolve_tls()?;
			anyhow::ensure!(
				!matches!(pinned.trust, moq_tokio::tls::Trust::Insecure),
				"a configured fingerprint cannot be combined with tls.insecure"
			);
			pinned.leaf_pins = Some(moq_tokio::tls::LeafPins::new(target.fingerprints.iter().copied())?);
			config.connect.tls = Default::default();
			config.tls = Some(pinned);
		} else if let Some(target) = target.filter(|target| target.lan && !target.fingerprints.is_empty()) {
			let mut pinned = moq_tokio::tls::Connect::default();
			pinned.provider = config.resolve_tls()?.provider;
			pinned.trust = moq_tokio::tls::Trust::Fingerprints(target.fingerprints.iter().copied().collect());
			config.connect.tls = Default::default();
			config.tls = Some(pinned);
		}
		self.shared.peer_quic.dial(&mut config.quic);
		config.dialer = self.shared.dialer.clone();
		#[cfg(feature = "_test")]
		{
			config.sim = self.shared.sim.clone();
		}
		Ok(config)
	}
}
