//! Passive, process-local inspection of an embedded [`Relay`](crate::Relay).
//!
//! Take [`Relay::activity`](crate::Relay::activity) before starting the relay. Read a
//! [`Handle::snapshot`], then wait for [`Handle::changed`] before reading again.
//! A slow reader retains one revision, never an event history. Only [`Handle::stats`]
//! asks a transport for a sample.

use super::Phase;
use std::sync::{Arc, PoisonError, Weak};
use std::task::Poll;

use kixel_net::route::prefix;
use moq_net::{NodeId, Path, Session, origin};

/// An established connection, unique within this process even across relays and reconnects.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Id(u64);

/// One advertisement in this origin. Compare the incarnation too for in-place changes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RouteId(u64);

/// An established inbound session. Dialed and LAN peers appear only on routes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Connection {
	/// Key for [`Handle::stats`] and [`Snapshot::publications`].
	pub id: Id,
	/// Absolute admission root, after any alias.
	pub root: Path,
	/// Direction declared at SETUP, if any.
	pub role: Option<moq_auth::Role>,
	/// Cluster link kind, absent for clients.
	pub link: Option<moq_auth::Link>,
	/// When the relay admitted the session.
	pub started: kio::clock::Wall,
	/// Current session-wide permissions relative to the root, including in-band changes.
	pub grant: Grant,
	/// Absolute broadcast paths with active track subscriptions, once per path.
	#[deprecated(note = "use streams to distinguish serving incarnations")]
	pub subscriptions: Vec<Path>,
	/// Active subscriptions, once per absolute path and serving incarnation.
	pub streams: Vec<Stream>,
}

/// A distinct broadcast stream serving active subscriptions on one connection.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stream {
	/// Absolute broadcast path requested by the reader.
	pub path: Path,
	/// Route at resolution, if known. A new winner does not relabel existing readers.
	pub incarnation: Option<origin::Incarnation>,
}

/// The live permissions issued to a session. Individual credentials can expire independently.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Grant {
	/// Prefixes the session can publish.
	pub publish: moq_net::Prefixes,
	/// Prefixes the session can read.
	pub subscribe: moq_net::Prefixes,
}

/// Routes serving one absolute path.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Routes {
	/// What a fresh unpinned request selects, if anything.
	pub selected: Option<Route>,
	/// Other live candidates, in no particular order.
	pub standby: Vec<Route>,
}

/// A live advertisement. A claim can cover many paths without any media flowing.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Route {
	/// Local advertisement key, independent of stream identity.
	pub id: RouteId,
	/// Absolute prefix at which this route is filed.
	pub prefix: Path,
	/// Stream carried by this route.
	pub identity: moq_net::Identity,
	/// Stream and epoch, including restarts that keep the identity.
	pub incarnation: origin::Incarnation,
	/// Whether the route reports a reachable source.
	pub available: bool,
	/// Local, peer or upstream ingress, independent of the advertised hop chain.
	pub link: origin::Link,
	/// Locally assigned announcing node, including for links dialed by the relay.
	pub node: Option<NodeId>,
	/// Inbound connection that announced the route. An unavailable claim can outlive it.
	pub connection: Option<Id>,
}

/// Current activity, read across independently changing sessions and the route table.
/// Changes concurrent with the read leave [`Handle::changed`] ready.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Snapshot {
	/// Established inbound sessions.
	pub connections: Vec<Connection>,
	/// Live advertisements. Use [`Handle::routes`] to evaluate selection at a path.
	pub routes: Vec<Route>,
}

impl Snapshot {
	/// Every advertisement from this connection, including standbys.
	pub fn publications(&self, id: Id) -> impl Iterator<Item = &Route> {
		self.routes.iter().filter(move |route| route.connection == Some(id))
	}
}

/// Read-only activity cursor. Clones advance independently.
#[derive(Clone)]
pub struct Handle {
	sessions: super::Registry,
	origin: origin::Inspection,
	changes: kio::Consumer<u64>,
	seen: u64,
}

impl Handle {
	pub(crate) fn new(sessions: &super::Registry, origin: &origin::Inspection) -> Self {
		let signal = origin.changes();
		let changes = signal.subscribe();
		sessions.inner.lock().unwrap_or_else(PoisonError::into_inner).changes = Some(signal);
		let seen = *changes.read();
		Self {
			sessions: sessions.clone(),
			origin: origin.clone(),
			changes,
			seen,
		}
	}

	/// Read current state and acknowledge preceding changes. Never requests media or samples.
	pub fn snapshot(&mut self) -> Snapshot {
		self.snapshot_prefix(&Path::empty())
	}

	/// Read connections whose admission roots and routes whose advertised prefixes
	/// are at, above or below this absolute prefix. Grants and subscriptions are
	/// returned whole, including activity outside the prefix. Only matching routes
	/// appear in [`Snapshot::publications`].
	///
	/// Like [`Self::snapshot`], acknowledges preceding changes across the entire relay.
	pub fn snapshot_prefix(&mut self, prefix: &Path) -> Snapshot {
		self.seen = *self.changes.read();
		// Copy weak handles first. Reading grants and subscriptions takes each session's
		// own locks and must not stall admission or disconnect on the registry lock.
		let live: Vec<_> = {
			let sessions = self.sessions.inner.lock().unwrap_or_else(PoisonError::into_inner);
			let established = |key, entry: &super::Entry| {
				let Phase::Established {
					observed: Some(live), ..
				} = &entry.phase
				else {
					return None;
				};
				Some((Id(key), entry.request.role, entry.started, live.clone()))
			};
			if prefix.is_empty() {
				// For the full inventory avoid a second lookup per registration.
				sessions
					.entries
					.iter()
					.filter_map(|(&key, entry)| established(key, entry))
					.collect()
			} else {
				// Grants are relative to the admission root. Even a mounted read is
				// recorded under the absolute name the reader requested.
				let roots = &sessions.roots;
				prefix::heads(prefix)
					.filter_map(|head| roots.get(head))
					.chain(prefix::below(roots, prefix).map(|(_, keys)| keys))
					.flatten()
					.filter_map(|&key| established(key, &sessions.entries[&key]))
					.collect()
			}
		};
		let connections = live
			.into_iter()
			.filter_map(|(id, role, started, live)| {
				let session = live.session.upgrade()?;
				// A direct supervisor can scope the origins without issuing a session
				// limit. An explicit empty limit, however, really does grant nothing.
				let grant = match session.scope() {
					Some(grant) => Grant {
						publish: grant.publish,
						subscribe: grant.subscribe,
					},
					None => live.admission.clone(),
				};
				let streams: Vec<_> = session
					.streams()
					.into_iter()
					.map(|(path, incarnation)| Stream { path, incarnation })
					.collect();
				let mut seen = std::collections::HashSet::new();
				let subscriptions = streams
					.iter()
					.filter(|stream| streams.len() == 1 || seen.insert(&stream.path))
					.map(|stream| stream.path.clone())
					.collect();
				#[expect(deprecated, reason = "derive both views from the same session snapshot")]
				Some(Connection {
					id,
					role,
					started,
					root: live.root.clone(),
					link: live.link,
					grant,
					subscriptions,
					streams,
				})
			})
			.collect();
		let routes = self
			.origin
			.inventory_prefix(prefix)
			.into_iter()
			.map(Route::new)
			.collect();
		Snapshot { connections, routes }
	}

	/// Rank covering advertisements for an absolute path, without opening a reader.
	pub fn routes(&self, path: &Path) -> Routes {
		let (winner, routes) = self.origin.routes(path);
		let mut selected = None;
		let mut standby = Vec::new();
		for route in routes {
			if Some(route.id) == winner {
				selected = Some(Route::new(route));
			} else {
				standby.push(Route::new(route));
			}
		}
		Routes { selected, standby }
	}

	/// Wait for a change since the last snapshot or wait. Returns false when the origin stops.
	pub async fn changed(&mut self) -> bool {
		let next = self
			.changes
			.wait(|revision| {
				if **revision == self.seen {
					Poll::Pending
				} else {
					Poll::Ready(**revision)
				}
			})
			.await;
		let Ok(next) = next else { return false };
		self.seen = next;
		true
	}

	/// Request one fresh sending-side sample. Returns `None` for a cluster link, an
	/// unknown id or a disconnect. A pending sample holds no session handle.
	pub async fn stats(&self, id: Id) -> Option<moq_net::session::Stats> {
		let sample = {
			let sessions = self.sessions.inner.lock().unwrap_or_else(PoisonError::into_inner);
			let Phase::Established {
				observed: Some(live), ..
			} = &sessions.entries.get(&id.0)?.phase
			else {
				return None;
			};
			if live.link.is_some() {
				return None;
			}
			live.session.upgrade()?.sample()
		};
		sample.await
	}
}

impl Route {
	fn new(route: origin::Provenance) -> Self {
		Self {
			id: RouteId(route.id),
			prefix: route.prefix,
			identity: route.identity,
			incarnation: route.incarnation,
			available: route.available,
			link: route.link,
			node: route.session,
			connection: route.registration.map(Id),
		}
	}
}

pub(super) struct Live {
	session: Weak<Session>,
	admission: Grant,
	pub(super) root: Path,
	link: Option<moq_auth::Link>,
}

impl super::Registration {
	pub(crate) fn established(&self, session: &crate::connection::Session, lease: &crate::auth::Lease) {
		let sessions = self.registry.inner.lock().unwrap_or_else(PoisonError::into_inner);
		let changes = sessions.changes.clone();
		drop(sessions);
		let observed = changes.as_ref().map(|changes| {
			session.observe(self.key, changes.clone());
			Arc::new(Live {
				session: session.downgrade(),
				admission: Grant {
					publish: lease.granted().publish.path.clone(),
					subscribe: lease.granted().subscribe.path.clone(),
				},
				root: lease.granted().root.clone(),
				link: lease.granted().link,
			})
		});
		let mut sessions = self.registry.inner.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(live) = &observed {
			sessions.roots.entry(live.root.clone()).or_default().insert(self.key);
		}
		let entry = sessions.entries.get_mut(&self.key).expect("registered until drop");
		entry.phase = Phase::Established {
			session: session.downgrade(),
			observed,
		};
		drop(sessions);
		if let Some(changes) = changes {
			changes.notify();
		}
	}
}
