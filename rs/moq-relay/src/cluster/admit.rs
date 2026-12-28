//! Admitting sessions: what each may publish and subscribe to.

use std::sync::PoisonError;

use moq_net::{Path, origin};

#[cfg(doc)]
use super::Options;
use super::{CLUSTER_PATH, Cluster, dial::DialTarget};
use crate::auth;

/// An accepted session admitted with its lease, scoped origins, stats, and limits,
/// from [`Cluster::scope`]. Run the session with [`serve`](Self::serve).
pub struct Admitted {
	// Only serve may use these origins: it installs the live grant before SETUP OK.
	session: Scoped,
	pub(super) shutdown: crate::shutdown::Observer,
	own_node: moq_net::NodeId,
}

pub(crate) struct Scoped {
	transport: moq_auth::Transport,
	/// The live authorization that must be held for the session's lifetime.
	pub(crate) lease: auth::Lease,
	/// Where an admitted publisher writes its broadcasts.
	pub(crate) publisher: Option<origin::Producer>,
	/// Where an admitted subscriber reads broadcasts.
	pub(crate) subscriber: Option<origin::Consumer>,
	/// The session's root and tier attribution.
	pub(crate) stats: moq_net::stats::Session,
	/// The session limits: [`Options::peer`]'s for a grant that names a cluster
	/// link, [`Options::client`]'s otherwise.
	pub(crate) limits: moq_net::session::Limits,
	/// What carries its tunnels, where it shares a link with them.
	pub(crate) tunnels: Option<crate::kixel::Tunnels>,
}

impl Admitted {
	/// The session limits: [`Options::peer`]'s for a grant that names a cluster
	/// link, [`Options::client`]'s otherwise.
	pub fn limits(&self) -> moq_net::session::Limits {
		self.session.limits
	}

	/// Answers `handshake` and runs the session until it closes, as the relay runs
	/// the sessions it accepts itself.
	///
	/// Refuses a session declaring this relay's own identity, a dial of itself. Serves
	/// the session within both the admission and SETUP roles, clearing any default
	/// origins on the [`moq_net::Server`]. Each request is checked against the live
	/// grant, so lease updates and in-band AUTH can widen or narrow publish and
	/// subscribe prefixes without reconnecting. Counts the session before the SETUP
	/// reply in the external drain, or the [cluster drain](crate::Builder::with_cluster_shutdown)
	/// for a link grant. Abandons a reply pending at that drain's deadline, then holds
	/// the session with [`supervise`](crate::supervise), which brings re-checks,
	/// revocation, and the drain's GOAWAY. Pass the `registration` from
	/// [`Registry::register`](crate::session::Registry::register) to have a push on the
	/// internal listener re-check it, or `None` for a session not in that table.
	pub async fn serve(
		self,
		handshake: moq_net::server::Handshake,
		registration: Option<crate::session::Registration>,
	) -> anyhow::Result<()> {
		let Self {
			mut session,
			shutdown,
			own_node,
		} = self;
		if let Some(id) = handshake.declared_node().filter(|id| *id == own_node) {
			handshake.close(moq_net::SessionError::Internal.into());
			anyhow::bail!("refused a session declaring this relay's own identity {id}");
		}

		// An embedder may have called scope before it read the SETUP.
		match handshake.role() {
			Some(moq_net::setup::Role::Publisher) => session.subscriber = None,
			Some(moq_net::setup::Role::Subscriber) => session.publisher = None,
			_ => {}
		}
		let request = crate::incoming::Accepted::new(handshake, session.transport);
		crate::connection::answer(request, session, registration, None, &shutdown)
			.await?
			.await
	}
}

impl std::fmt::Debug for Admitted {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Admitted")
			.field("root", &self.session.lease.granted().root)
			.field("limits", &self.session.limits)
			.finish_non_exhaustive()
	}
}

impl Cluster {
	/// Admit a gateway session and scope both origin directions from its grant.
	///
	/// Waits on the decider for as long as the caller does; the caller owns the
	/// deadline, as for [`auth::Auth::admit`].
	#[cfg(test)]
	pub(crate) async fn admit(&self, auth: &auth::Auth, request: moq_auth::Request) -> Result<Scoped, auth::Error> {
		let result = async {
			if !matches!(request.event, moq_auth::Event::Connect) {
				return Err(auth::Error::Request("admission requires a connect event".into()));
			}
			let lease = auth.admit(request.clone()).await?;
			self.scope_fixed(lease, &request)
		}
		.await;
		result.inspect_err(|err| self.shared.refusals.record_auth(err, &request))
	}

	/// Network sessions enforce changing grants in AUTH, within a fixed root and SETUP role.
	pub(crate) async fn admit_session(
		&self,
		auth: &auth::Auth,
		request: moq_auth::Request,
		pacer: Option<auth::Pacer>,
	) -> Result<Scoped, auth::Error> {
		let result = async {
			let lease = auth.admit_paced(request.clone(), pacer).await?;
			self.scope_session(lease, &request)
		}
		.await;
		result.inspect_err(|err| self.shared.refusals.record_auth(err, &request))
	}

	pub(super) fn scope_session(&self, lease: auth::Lease, request: &moq_auth::Request) -> Result<Scoped, auth::Error> {
		let mut admitted = self.scope_fixed(lease, request)?;
		let mut bound = admitted.lease.granted().clone();
		bound.publish.path = moq_net::Prefixes::all();
		bound.subscribe.path = moq_net::Prefixes::all();
		if request.role != Some(moq_auth::Role::Subscriber) {
			admitted.publisher = self
				.publisher(&bound)
				.map(|origin| origin.with_stats(admitted.stats.clone()));
		}
		if request.role != Some(moq_auth::Role::Publisher) {
			admitted.subscriber = self.subscriber(&bound).map(|origin| {
				let consumer = origin
					.consume()
					.with_hidden(bound.link.is_some())
					.with_stats(admitted.stats.clone());
				if bound.link.is_none()
					&& let Some(handler) = self
						.shared
						.unlisted
						.lock()
						.unwrap_or_else(PoisonError::into_inner)
						.as_ref()
				{
					let handler = handler.clone();
					return consumer.with_unlisted(move |request| handler(request));
				}
				consumer
			});
		}
		Ok(admitted)
	}

	/// Returns the origin handles, stats, and limits for a session accepted under
	/// `lease`, scoped to its grant and to the SETUP role in `request`.
	///
	/// For a session the embedder accepts itself, such as one on a transport the
	/// relay has no listener for: take the lease from [`auth::Auth::admit`], or from
	/// [`auth::Lease::new`] for a grant the embedder decided, such as a `peer` grant
	/// for a cluster peer it authenticated, then run the session with
	/// [`Admitted::serve`].
	///
	/// Admission fixes the root, mounts, hidden exclusions, link and requested role.
	/// [`Admitted::serve`] enforces the current grant within those bounds, including
	/// prefixes added by a lease re-check or, with [`auth::Auth::admit`], in-band AUTH.
	///
	/// Fails with [`auth::Error::Forbidden`] when the grant does not allow the role
	/// `request` asks for or, without one, either direction, a tunnel, or a push,
	/// or if a new tier would exceed the registry's tier limit.
	pub fn scope(&self, lease: auth::Lease, request: &moq_auth::Request) -> Result<Admitted, auth::Error> {
		let shutdown = match lease.granted().link {
			Some(_) => &self.shared.shutdown,
			None => self.shared.shutdown.clients(),
		};
		Ok(Admitted {
			session: self.scope_session(lease, request)?,
			shutdown: shutdown.clone(),
			own_node: self.origin.node(),
		})
	}

	/// Returns where a session accepted under `lease` reads and where it publishes, on an
	/// endpoint that serves only `serves`, relative to the session's root. `None` is a
	/// direction the grant and the endpoint do not both allow.
	///
	/// For an endpoint that answers the SETUP itself and serves less than the relay does, such
	/// as `moq --listen`, which may only publish or only subscribe. Hand the first to the
	/// request's `with_publisher` and the second to its `with_subscriber`, and hold the
	/// session with [`supervise`](crate::supervise). Call it before answering the SETUP, with
	/// the request's auth `handle`, so the peer hears what it can use rather than what its
	/// credential allows elsewhere. `lease` stays within `serves` through every re-check.
	///
	/// Use [`scope`](Self::scope) to serve everything the grant allows. It also answers
	/// in-band AUTH, which `serves` does not restrict.
	pub fn scope_within(
		&self,
		lease: &mut auth::Lease,
		handle: &moq_net::auth::Handle,
		serves: moq_net::auth::Grant,
	) -> (Option<origin::Consumer>, Option<origin::Producer>) {
		lease.restrict(serves.clone());
		let token = lease.granted();
		let subscriber = self
			.subscriber(token)
			.map(|origin| origin.consume().with_hidden(token.link.is_some()));
		let publisher = self.publisher(token);
		// An attached origin bounds what the peer is told it may publish, but a session with
		// none reads as allowed anywhere, on a re-check that adds publishing too. Only that needs
		// the limit: under one, a moq-transport announce repeating the connection's token is
		// refused, since nothing here verifies it.
		if publisher.is_none() {
			lease.restrict(serves.with_publish(moq_net::Prefixes::default()));
			handle.authorize(&lease.granted().wire());
		}
		(subscriber, publisher)
	}

	/// Callers without per-request authorization stay within the initial grant.
	pub(super) fn scope_fixed(&self, lease: auth::Lease, request: &moq_auth::Request) -> Result<Scoped, auth::Error> {
		let token = lease.granted();
		let publisher = self.publisher(token);
		let subscriber = self.subscriber(token);
		let allowed = match request.role {
			Some(moq_auth::Role::Publisher) => publisher.is_some(),
			Some(moq_auth::Role::Subscriber) => subscriber.is_some(),
			// A direction this relay does not know admits nothing.
			Some(_) => false,
			// Tunnel rights alone admit too, as do push rights where links carry pushes, unless the
			// origin refused the grant's mounts. Such a session that is no link is refused once its
			// lease is prepared.
			None => {
				let beside = token.tunnels() || (token.pushes() && self.shared.tunnels.is_some());
				publisher.is_some() || subscriber.is_some() || (beside && self.mounted(token).is_some())
			}
		};
		if !allowed {
			let wanted = match request.role {
				Some(moq_auth::Role::Publisher) => "publisher",
				Some(moq_auth::Role::Subscriber) => "subscriber",
				Some(_) => "an unknown kind of",
				None => "any",
			};
			return Err(auth::Error::Forbidden(format!(
				"grant does not allow {wanted} access to {}",
				token.root
			)));
		}

		let stats = token.stats(&self.stats)?.session(
			moq_net::stats::SessionInfo::new(&token.label)
				.with_root(token.root.clone())
				.with_endpoint(crate::refusals::endpoint(request)),
		);
		tracing::info!(transport = %request.transport, ?request.role, tier = %token.tier, root = ?token.root,
			publish = ?publisher.as_ref().map(origin::Producer::allowed),
			subscribe = ?subscriber.as_ref().map(origin::Producer::allowed),
			dial = ?token.dial, accept = ?token.accept, push = ?token.push, listen = ?token.listen,
			"session accepted");
		let publisher = match request.role {
			Some(moq_auth::Role::Subscriber) => None,
			_ => publisher.map(|origin| origin.with_stats(stats.clone())),
		};
		// A cluster peer (a `peer` grant, which the LAN credential also gets) discovers
		// hidden routes whether or not it asks. A peer that predates the hidden opt-in
		// (below moq-lite-07, or moq-transport without MoQ Hidden) would otherwise
		// lose every dot path during a rolling upgrade. A client certificate alone is a
		// fact for the auth server, never this exemption.
		// TODO: drop the exemption once deployed peers all opt in.
		let subscriber = match request.role {
			Some(moq_auth::Role::Publisher) => None,
			_ => subscriber.map(|origin| {
				origin
					.consume()
					.with_hidden(token.link.is_some())
					.with_stats(stats.clone())
			}),
		};
		Ok(Scoped {
			transport: request.transport,
			limits: self.limits(&lease),
			lease: lease.with_stats(stats.clone()),
			publisher,
			subscriber,
			stats,
			tunnels: self.shared.tunnels.clone(),
		})
	}

	/// The origin marked with the grant's link and with its mounts applied,
	/// before it is scoped to the session. A mount the origin refuses
	/// (overlapping another) admits nothing.
	pub(super) fn mounted(&self, token: &auth::Granted) -> Option<origin::Producer> {
		let mut origin = match token.link {
			Some(moq_auth::Link::Upstream) => self.origin.clone().with_link(origin::Link::Upstream),
			Some(moq_auth::Link::Peer) => self.origin.clone().with_link(origin::Link::Peer),
			None => self.origin.clone(),
		};
		for (at, target) in &token.mounts {
			let mounted = token.root.join(at).map_err(moq_net::Error::from);
			origin = match mounted.and_then(|at| origin.mount(at, target)) {
				Ok(origin) => origin,
				Err(err) => {
					tracing::warn!(root = ?token.root, ?at, ?target, ?err, "grant mount refused");
					return None;
				}
			};
		}
		if let Some(stats) = self.shared.stats_paths.as_ref().filter(|stats| stats.roots)
			&& !token.root.is_empty()
		{
			origin = Self::mount_stats(origin, &token.root, &stats.prefix)?;
		}
		Some(origin)
	}

	/// Present `root`'s own stats at `<root>/<prefix>`, read-only, so nothing a session
	/// under the root publishes there is mistaken for them or read unmetered. When the
	/// mount is refused, such as when a grant's mount overlaps it or the root is too
	/// long to nest, the subtree is excluded instead. `None` if that fails too.
	fn mount_stats(origin: origin::Producer, root: &Path, prefix: &Path) -> Option<origin::Producer> {
		let at = root.join(prefix).ok()?;
		let mounted = moq_stats::root_prefix(prefix, root)
			.map_err(moq_net::Error::from)
			.and_then(|target| origin.mount(&at, target));
		match mounted {
			Ok(origin) => Some(origin),
			Err(err) => {
				tracing::debug!(?root, ?err, "root stats mount refused, excluding it");
				origin.exclude(at).ok()
			}
		}
	}

	/// Whether `--cluster-lan` asked this relay to discover peers over mDNS.
	pub(super) fn lan(&self) -> bool {
		self.shared.config.lan.enabled()
	}

	/// The credential a LAN path carries, if `path` is `/.cluster/<credential>`.
	///
	/// `/.cluster` and `/.cluster/` with no credential, and a path that merely
	/// starts with those letters (`/.clusterish`), yield `None`.
	pub(crate) fn lan_credential(path: &str) -> Option<&str> {
		let rest = path.strip_prefix(CLUSTER_PATH)?;
		match rest.strip_prefix('/') {
			Some(credential) if !credential.is_empty() => Some(credential),
			_ => None,
		}
	}

	/// Whether `path` is the LAN mesh marker, with or without a credential.
	pub fn is_lan_path(path: &str) -> bool {
		path == CLUSTER_PATH || path.starts_with(concat!("/.cluster", "/"))
	}

	/// Verify a presented `/.cluster/<credential>` against the live advertisement.
	///
	/// `None` means this cluster has no LAN discovery, so the path must be
	/// refused rather than routed through JWT or public prefixes.
	pub(crate) fn verify_lan_credential(&self, presented: &str) -> Option<bool> {
		self.shared
			.lan_auth
			.get()
			// Constant time, so the comparison leaks nothing of the credential through timing.
			.map(|auth| rind::constant_time::verify(auth.credential.as_bytes(), presented.as_bytes()).is_ok())
	}

	/// The grant a LAN peer gets once its membership proof checks out: everything,
	/// billed under `--cluster-tier`. The proof is a secret this relay minted for
	/// itself, so no auth server is asked.
	///
	/// It is advertised to whoever is on the network, unless a shared secret keeps it from hosts
	/// that are not relays. Without one, none is believed about who dials, so none carries tunnels
	/// or pushed tracks.
	pub(crate) fn lan_peer_grant(&self) -> moq_auth::Grant {
		let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		if self.shared.tunnels.is_some() && self.shared.config.lan.secret.is_some() {
			grant.dial = moq_net::Prefixes::all();
			grant.accept = moq_net::Prefixes::all();
			grant.push = moq_net::Prefixes::all();
			grant.listen = moq_net::Prefixes::all();
		}
		grant.tier = self.shared.config.tier.clone().filter(|tier| !tier.is_empty());
		grant.link = Some(moq_auth::Link::Peer);
		grant
	}

	/// Check that the origin accepts `target`'s scope, such as mounts that do not
	/// overlap, without starting a link.
	pub(super) fn scoped(&self, target: &DialTarget) -> anyhow::Result<()> {
		self.handles(&target.granted()?, target.priority).map(drop)
	}

	/// Scope an accepted LAN peer, its routes ranked at `--cluster-lan-priority` as a dialed
	/// one's are.
	pub(crate) fn scope_lan(&self, lease: auth::Lease, request: &moq_auth::Request) -> Result<Scoped, auth::Error> {
		let mut admitted = self.scope_fixed(lease, request)?;
		let priority = self.shared.config.lan.priority();
		admitted.publisher = admitted.publisher.map(|origin| origin.with_priority(priority));
		Ok(admitted)
	}
}
