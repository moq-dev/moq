//! The live peer dials and the sources that feed them.

use std::{sync::Arc, task::Poll};

use anyhow::Context;

#[cfg(doc)]
use super::Started;
use super::{
	Cluster,
	dial::{DialCommand, DialCommands, DialMap, DialSource, DialTarget, Held, PeerTarget, Registrations},
	key::PeerKey,
	remote::Leg,
	start::Work,
	token::{ClusterTokens, Credential},
};
use crate::critical::Child;

/// The peer dials and the sources feeding them, all polled on the task running
/// [`Started::run`] rather than spawned.
pub(super) struct Mesh {
	pub(super) peers: kio::Watch<Registrations>,
	pub(super) cluster: Cluster,
	/// The shared cluster token, for non-LAN dials with no token of their own.
	pub(super) token: ClusterTokens,
	/// Every peer dial, however many sources want it.
	pub(super) dialed: DialMap<Child<()>>,
	/// The `api.url` reconciler and LAN discovery, which feed `commands`.
	pub(super) sources: kio::Tasks<Child<anyhow::Result<()>>>,
	pub(super) commands: DialCommands,
}

impl Mesh {
	/// Drive the dials and their sources.
	///
	/// Resolves `Ok` once nothing is left to run: every dial ended and no source
	/// can add another. Resolves with an error once a source fails or any of it
	/// panics.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<anyhow::Result<()>> {
		let mut failed = None;
		// Sources first, so whatever a finishing source queued is applied below.
		let sources = self.sources.poll_each(waiter, |_, res| {
			if let Err(err) = res.and_then(|res| res) {
				failed.get_or_insert(err);
			}
		});
		while let Poll::Ready(Ok(command)) = self.commands.poll_pop(waiter) {
			self.apply(command);
		}
		let listening = self.cluster.shared.connect.is_some() && self.poll_handles(waiter).is_pending();
		// Each dial attempt contains its own panic, so one here is in the dial loop itself.
		let dials = self.dialed.tasks.poll_each(waiter, |_, res| {
			if let Err(err) = res {
				failed.get_or_insert(err);
			}
		});
		self.cluster.shared.dialers.poll_closing(waiter);

		if let Some(err) = failed {
			return Poll::Ready(Err(err));
		}
		match (sources, dials) {
			(Poll::Ready(()), Poll::Ready(())) if !listening => Poll::Ready(Ok(())),
			_ => Poll::Pending,
		}
	}

	/// Snapshot only on change and release the registry lock before touching dials.
	/// Registrations dropped before startup leave no queued work.
	pub(super) fn poll_handles(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let mut desired = None;
		let closed = self
			.peers
			.poll(waiter, |peers| {
				if !peers.is_closed() {
					desired = Some(
						peers
							.iter()
							.filter_map(|(key, live)| Some((key.clone(), live.last()?.as_ref().clone())))
							.collect(),
					);
				}
				Poll::<()>::Pending
			})
			.map(drop);
		if let Some(desired) = desired {
			self.apply(DialCommand::Handles(desired));
		}
		closed
	}

	/// Apply one source's change to the dial set.
	pub(super) fn apply(&mut self, command: DialCommand) {
		// Once the relay drains, the dial set is frozen: replacing or releasing a dial
		// would drop its link mid-drain, and a new one would only return at once.
		if self.cluster.shared.shutdown.deadline().is_some() {
			return;
		}
		let mut dial = dialer(&self.cluster, &self.token);
		match command {
			DialCommand::Api(desired) => {
				// A scope only the origin can refuse, such as overlapping mounts, rejects the
				// whole list like any other invalid entry.
				if let Some(err) = desired.values().find_map(|target| self.cluster.scoped(target).err()) {
					tracing::warn!(%err, "invalid cluster.api.url peer list; keeping current peers");
					return;
				}
				self.dialed.reconcile(DialSource::Api, &desired, &mut dial)
			}
			DialCommand::Handles(desired) => self.dialed.reconcile(DialSource::Handle, &desired, &mut dial),
			DialCommand::Found(target) => self.dialed.upsert(*target, DialSource::Mdns, &mut dial),
			DialCommand::Lost(peer) => self.dialed.release(&peer, DialSource::Mdns, &mut dial),
		}
		// A replaced dial keeps its peer's `/nodes` history; a peer that left the
		// dial set takes it along.
		self.cluster.shared.nodes.retain(|peer| self.dialed.contains(peer));
	}
}

impl Drop for Mesh {
	fn drop(&mut self) {
		self.cluster.shared.nodes.retain(|_| false);
	}
}

/// Dials a peer's sessions as one target says.
#[derive(Clone)]
pub(super) struct Dialer {
	pub(super) target: DialTarget,
	pub(super) addrs: moq_tokio::Addrs,
	pub(super) client: moq_tokio::Client,
	/// Shared mutable leaf pins for this target's client, when configured.
	pub(super) leaf_pins: Option<moq_tokio::tls::LeafPins>,
	/// Keeps a client of the target's own until the last session it dialed closes.
	pub(super) _held: Option<Arc<Held>>,
}

impl Dialer {
	/// Dial a session, listed as `conn` `id`, presenting `tokens`.
	pub(super) fn connect(self, id: u64, tokens: Vec<moq_net::auth::Token>) -> Leg {
		let client = self.client.clone().with_credentials(tokens.clone());
		let connecting = client.connect(self.addrs.clone());
		let mut watch = connecting.monitor().watch();
		let observation = watch.current();
		Leg {
			id,
			connecting,
			watch,
			observation,
			stopped: None,
			granted: tokens,
			dialer: self,
		}
	}
}

/// Build the task that dials and redials one peer.
pub(super) fn dialer<'a>(cluster: &'a Cluster, token: &'a ClusterTokens) -> impl FnMut(PeerTarget) -> Child<()> + 'a {
	move |peer| {
		let credential = Credential::new(peer, token);
		let target = credential.target();
		// Logged by key, never by the target's URL, so an inline query stays out of the logs.
		tracing::info!(peer = %target.key, lan = target.lan, "dialing cluster peer");
		// Registered now, so `/nodes` lists the peer before its first attempt.
		let dial = cluster.shared.nodes.dial(&target.key);
		Child::new("cluster dial", cluster.clone().supervise_remote(credential, dial))
	}
}

impl Cluster {
	/// The dials and peer sources for the work [`start`](Self::start) resolved:
	/// the static peers dialed at once, and the `api.url` reconciler and LAN
	/// discovery queued to feed the same dial set.
	pub(super) fn mesh(self, work: Work) -> anyhow::Result<Mesh> {
		let Work {
			shared_client: _,
			http,
			node,
			token,
			rotation,
			discovery,
		} = work;

		let (rotated, current) = tokio::sync::watch::channel(token.read()?);
		let commands = DialCommands::default();
		let mut mesh = Mesh {
			peers: self.shared.dialers.peers.consume().into(),
			cluster: self.clone(),
			token: current,
			dialed: DialMap::new(node.as_deref().map(PeerKey::canonicalize)),
			sources: kio::Tasks::new(),
			commands: commands.clone(),
		};

		for peer in &self.shared.config.connect {
			let target = DialTarget::from_peer(peer).context("invalid --cluster-connect peer URL")?;
			if !mesh.dialed.contains(&target.key) {
				let mut dial = dialer(&mesh.cluster, &mesh.token);
				mesh.dialed.upsert(target, DialSource::Static, &mut dial);
			}
		}

		if let Some(rotation) = rotation {
			// Ends once the relay drains, when the dial set is frozen.
			let shutdown = self.shared.shutdown.clone();
			mesh.sources.push(Child::new("cluster token watch", async move {
				Self::run_token_rotation(token, rotation, rotated, shutdown).await;
				Ok(())
			}));
		}

		if let Some(source) = self.shared.config.api.url.clone() {
			let commands = commands.clone();
			// Its ending is ordinary: it only stops when updates are disabled.
			mesh.sources.push(Child::new("cluster.api.url reconciler", async move {
				Self::run_connect_api(source, node, commands, http).await;
				Ok(())
			}));
		}

		if let Some(discovery) = discovery {
			// A dial ending is ordinary (that peer went away), but discovery ending is
			// the relay going blind, so `run_mdns` only returns an error.
			let lan = self.shared.config.lan.clone();
			mesh.sources
				.push(Child::new("LAN discovery", Self::run_mdns(commands, discovery, lan)));
		}

		Ok(mesh)
	}
}
