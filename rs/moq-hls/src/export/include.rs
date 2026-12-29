//! Catalog-only include discovery for the HTTP HLS master.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use hang::catalog::Include;
use moq_mux::catalog::hang::Catalog;

#[cfg(feature = "server")]
use super::Kind;
use super::{Rendition, driver, limit, master, renditions, route};

mod settling;
use settling::Settling;

#[derive(Clone)]
pub(super) struct Producer {
	state: kio::Producer<State>,
	context: Context,
}

/// Where includes resolve, and which identities they accept.
pub(crate) struct Sources {
	/// The origin every include resolves through.
	pub origin: moq_net::origin::Consumer,
	/// Refuse an include whose identity its session minted, as a fleet behind one name does.
	pub named: bool,
}

/// Outcome of resolving an include rendition by identity token, kind, and name.
#[cfg(feature = "server")]
pub(crate) enum Lookup {
	Found(Arc<Rendition>),
	/// The include's identity is offline or has been replaced.
	Ended,
	/// No such include entry, or the live include lists no such rendition.
	Unknown,
}

/// The include a listed rendition belongs to.
pub(crate) struct Listed {
	/// Its ID in the root catalog, for display.
	pub id: String,
	/// How its URLs name it.
	pub at: route::Include,
}

#[derive(Clone)]
struct Context {
	origin: moq_net::origin::Consumer,
	/// Refuse a minted include identity before watching its catalog (see
	/// [`Sources::named`]).
	named: bool,
	window: Duration,
	/// The catalog every include is read from, else the one its name picks (see
	/// [`Config::catalog_format`](super::Config::catalog_format)).
	catalog_format: Option<moq_mux::catalog::CatalogFormat>,
	/// The root's grid, which an include's renditions are numbered on too.
	grid: super::Grid,
	spawner: driver::Spawner,
	root: kio::Producer<Root>,
}

/// What every include takes from the root catalog.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Root {
	/// An include is part of the root broadcast, so its renditions share the root's timeline and
	/// segment on the root's grid.
	pub sync: hang::catalog::Timeline,
	/// The most each include may cost: one over it is left out.
	pub share: limit::Cost,
}

#[derive(Default)]
struct State {
	entries: BTreeMap<String, Entry>,
	/// Each broadcast some entry names, by path, or `None` for the references that name none. So
	/// including one again costs only its lines in a playlist.
	broadcasts: BTreeMap<Option<moq_net::Path>, Followed>,
	settling: Settling,
}

struct Entry {
	/// The [`route::Include::hash`] its URLs carry.
	hash: String,
	reference: Include,
	/// Its key in [`State::broadcasts`].
	path: Option<moq_net::Path>,
}

struct Followed {
	current: kio::Producer<Current>,
	settling: kio::TaskKey,
	_owner: Option<driver::Owner>,
}

enum Current {
	Pending,
	/// Discovery synced without a route. A direct lookup still waits for its first identity.
	Unannounced,
	Offline,
	Online(Arc<Identity>),
	Failed(
		#[cfg_attr(
			not(feature = "server"),
			expect(dead_code, reason = "only the `server` feature answers a lookup")
		)]
		crate::Error,
	),
}

struct Identity {
	/// The [`token`](super::token) its URLs carry.
	id: Arc<str>,
	renditions: renditions::Producer,
	_owner: driver::Owner,
}

impl Drop for Identity {
	fn drop(&mut self) {
		self.renditions.cut();
		self.renditions.clear();
	}
}

impl Producer {
	pub fn new(
		sources: Sources,
		window: Duration,
		grid: super::Grid,
		catalog_format: Option<moq_mux::catalog::CatalogFormat>,
		spawner: driver::Spawner,
	) -> Self {
		Self {
			state: kio::Producer::default(),
			context: Context {
				origin: sources.origin,
				named: sources.named,
				window,
				grid,
				catalog_format,
				spawner,
				root: kio::Producer::default(),
			},
		}
	}

	pub fn sync(&self, source: &moq_mux::Source, catalog: &Catalog) {
		let Ok(mut state) = self.state.write() else { return };
		// A catalog edit that leaves these as they are wakes no children.
		let current = Root {
			sync: catalog.sync,
			share: limit::Cost::share(catalog.include.len()),
		};
		if *self.context.root.read() != current
			&& let Ok(mut root) = self.context.root.write()
		{
			*root = current;
		}
		let State {
			entries,
			broadcasts,
			settling,
		} = &mut *state;
		entries.retain(|id, entry| catalog.include.get(id) == Some(&entry.reference));
		for (id, reference) in &catalog.include {
			if entries.contains_key(id) || !master::is_path_segment(id) {
				continue;
			}
			let path = source.resolve_reference(Some(&reference.broadcast));
			broadcasts.entry(path.clone()).or_insert_with(|| {
				let (current, owner) = (self.context)
					.follow(source, reference, path.clone())
					.unwrap_or_else(|err| (kio::Producer::new(Current::Failed(err)), None));
				Followed {
					settling: settling.insert(current.clone()),
					current,
					_owner: owner,
				}
			});
			let reference = reference.clone();
			let hash = route::Include::hash(id);
			entries.insert(id.clone(), Entry { hash, reference, path });
		}
		let named: BTreeSet<_> = entries.values().map(|entry| &entry.path).collect();
		broadcasts.retain(|path, followed| {
			let kept = named.contains(path);
			if !kept {
				settling.remove(followed.settling);
			}
			kept
		});
	}

	/// Stop following every include for good. Closing the state under the same lock
	/// makes this terminal: a [`sync`](Self::sync) racing past its catalog await finds the
	/// state closed and cannot re-add entries or spawn follow tasks.
	pub fn clear(&self) {
		if let Ok(mut state) = self.state.write() {
			*state = State::default();
			state.close();
		}
		let _ = self.context.root.close();
	}

	/// Whether the root declares any includes, once all of them have settled.
	pub fn poll_advertised(&self, waiter: &kio::Waiter, listable: bool) -> Poll<bool> {
		self.state
			.poll_ref(waiter, |state| {
				let settled = state.settling.poll(waiter);
				if settled.pending > 0 || (settled.offline > 0 && !listable && settled.listable == 0) {
					Poll::Pending
				} else {
					Poll::Ready(!state.entries.is_empty())
				}
			})
			.map(|result| result.unwrap_or(false))
	}

	/// Every rendition a master lists, with the include it belongs to.
	pub fn listed(&self, recorded: bool) -> Vec<(Arc<Rendition>, Arc<Listed>)> {
		let mut listed = Vec::new();
		let share = self.context.root.read().share;
		let state = self.state.read();
		for (id, entry) in &state.entries {
			let current = state.broadcasts[&entry.path].current.read();
			let Current::Online(identity) = &*current else { continue };
			let at = Arc::new(Listed {
				id: id.clone(),
				at: route::Include {
					hash: entry.hash.clone(),
					token: identity.id.to_string(),
				},
			});
			let renditions = identity.renditions.snapshot();
			// An ended catalog keeps its renditions under a share that shrank since.
			if renditions.len() > share.renditions {
				continue;
			}
			for rendition in renditions {
				// A rendition whose binding is still resolving may yet be denied, so it waits; one
				// whose binding failed has no media to serve.
				let noop = kio::Waiter::noop();
				let refused = rendition.poll_refused(&noop).is_ready() && !(recorded && rendition.is_recorded());
				if !(rendition.is_enabled() || recorded)
					|| rendition.poll_resolved(&noop) != Poll::Ready(true)
					|| refused
				{
					continue;
				}
				listed.push((rendition, at.clone()));
			}
		}
		listed
	}

	#[cfg(feature = "server")]
	#[kio::wrapper]
	pub fn poll_rendition(
		&self,
		waiter: &kio::Waiter,
		at: &super::route::Include,
		kind: Kind,
		name: &str,
	) -> Poll<crate::Result<Lookup>> {
		let state = self.state.read();
		// hang caps how many includes a catalog names, so a scan is cheap.
		let Some(entry) = state.entries.values().find(|entry| entry.hash == at.hash) else {
			drop(state);
			return Poll::Ready(Ok(if self.state.is_closed() {
				Lookup::Ended
			} else {
				Lookup::Unknown
			}));
		};
		match state.broadcasts[&entry.path].current.poll_ref(waiter, |current| {
			let identity = match &**current {
				Current::Pending | Current::Unannounced => return Poll::Pending,
				Current::Failed(err) => return Poll::Ready(Err(err.clone())),
				Current::Offline => return Poll::Ready(Ok(Lookup::Ended)),
				Current::Online(identity) if *identity.id != *at.token => return Poll::Ready(Ok(Lookup::Ended)),
				Current::Online(identity) => identity,
			};
			let lookup = match std::task::ready!(identity.renditions.poll_get(waiter, kind, name)) {
				Some(rendition) => Lookup::Found(rendition),
				None => Lookup::Unknown,
			};
			Poll::Ready(Ok(lookup))
		}) {
			Poll::Ready(Ok(result)) => Poll::Ready(result),
			Poll::Ready(Err(_)) => Poll::Ready(Ok(Lookup::Ended)),
			Poll::Pending => Poll::Pending,
		}
	}
}

impl Context {
	/// Only a sibling needs discovery. A self-reference stays on the parent's pinned identity.
	fn follow(
		&self,
		source: &moq_mux::Source,
		reference: &Include,
		path: Option<moq_net::Path>,
	) -> crate::Result<(kio::Producer<Current>, Option<driver::Owner>)> {
		let parent = source.broadcast();
		let path = path.ok_or_else(|| {
			let rel = reference.broadcast.as_str();
			tracing::error!(rel, catalog = %parent.info().path, "broadcast reference escapes the root");
			moq_mux::Error::EscapingBroadcast(rel.into())
		})?;
		if path == parent.info().path {
			return Ok((kio::Producer::new(self.online(parent)), None));
		}
		let current = kio::Producer::new(Current::Pending);
		let identities =
			(self.origin.follow(&path, None)).inspect_err(|err| tracing::warn!(%err, %path, "include refused"))?;
		let owner = self.spawner.spawn(FollowIdentities {
			identities,
			path,
			current: current.clone(),
			context: self.clone(),
		});
		Ok((current, Some(owner)))
	}

	fn online(&self, broadcast: moq_net::broadcast::Consumer) -> Current {
		// Another edge would list a session-minted identity under other URLs.
		let identity = broadcast.info().identity.as_ref();
		if self.named && identity.is_none_or(|id| id.is_minted()) {
			tracing::debug!("include refused: its identity is minted, not named");
			return Current::Offline;
		}
		let id = identity.map_or_else(|| super::token(&moq_net::Identity::random()), super::token);
		let source = moq_mux::Source::pinned(self.origin.clone(), broadcast.clone());
		let renditions = renditions::Producer::lazy(self.window, self.spawner.clone(), self.named);
		let format = super::catalog_format(self.catalog_format, &broadcast);
		let owner = self.spawner.lead(super::WatchCatalog::new(
			source,
			broadcast,
			renditions.clone(),
			super::Role::Include {
				root: self.root.consume(),
				grid: self.grid.clone(),
			},
			format,
			None,
		));
		Current::Online(Arc::new(Identity {
			id,
			renditions,
			_owner: owner,
		}))
	}
}

/// Follows an include's identities into its [`Current`], watching each one's catalog.
struct FollowIdentities {
	identities: moq_net::origin::Following,
	path: moq_net::Path,
	current: kio::Producer<Current>,
	context: Context,
}

impl kio::Task for FollowIdentities {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let next = match self.identities.poll_available(waiter) {
				// A never-announced path has no offline event. Discovery sync distinguishes it
				// from a claim still answering its first request.
				Poll::Pending => match (&*self.current.read(), self.identities.poll_synced(waiter)) {
					(Current::Pending, Poll::Ready(())) => {
						// A relay leaves what the session may not read unannounced.
						tracing::warn!(path = %self.path, "include is not announced, or this session may not read it");
						Current::Unannounced
					}
					(Current::Unannounced, Poll::Pending) => Current::Pending,
					_ => return Poll::Pending,
				},
				Poll::Ready(Ok(Some(broadcast))) => self.context.online(broadcast),
				Poll::Ready(Ok(None)) => Current::Offline,
				// An authorization refusal is final: the include stays out and its URLs answer 403.
				Poll::Ready(Err(err @ moq_net::Error::Stream(moq_net::StreamError::Unauthorized))) => {
					tracing::warn!(%err, path = %self.path, "include refused");
					if let Ok(mut state) = self.current.write() {
						*state = Current::Failed(err.into());
					}
					return Poll::Ready(());
				}
				Poll::Ready(Err(moq_net::Error::Closed)) => {
					if let Ok(mut state) = self.current.write() {
						*state = Current::Offline;
					}
					return Poll::Ready(());
				}
				// Not routed yet, or refused otherwise: wait for the path's next announcement, which
				// the follower hands out, however long it takes. Until then nothing is listed.
				Poll::Ready(Err(err)) => {
					tracing::debug!(%err, path = %self.path, "include not routed; waiting for its next announcement");
					match &*self.current.read() {
						Current::Pending | Current::Unannounced => Current::Offline,
						_ => continue,
					}
				}
			};
			let Ok(mut state) = self.current.write() else {
				return Poll::Ready(());
			};
			*state = next;
		}
	}
}

#[cfg(all(test, feature = "server"))]
mod tests {
	use super::*;

	#[tokio::test(start_paused = true)]
	async fn a_sync_after_clear_adds_nothing() {
		let origin = moq_tokio::origin::spawn();
		let _parent = origin.route("room/live", Default::default()).unwrap();
		let source = crate::resolved(&origin, "room/live").await;
		let mut catalog = Catalog::default();
		catalog.include.insert(
			"child".into(),
			Include::new(moq_net::path::Relative::new("./child").unwrap()),
		);
		let (spawner, _driver) = driver::Spawner::new();
		let include = Producer::new(
			Sources {
				origin: origin.consume(),
				named: false,
			},
			Duration::from_secs(16),
			super::super::Grid::new(None),
			None,
			spawner,
		);
		include.clear();
		// A watcher already past its catalog await syncs after the clear.
		include.sync(&source, &catalog);
		assert!(include.state.read().entries.is_empty());
	}

	#[tokio::test(start_paused = true)]
	async fn a_cold_lookup_waits_for_the_first_follow_event() {
		let origin = moq_tokio::origin::spawn();
		let _parent = origin.route("room/live", Default::default()).unwrap();
		let child_id = moq_net::Identity::random();
		let child = origin
			.route(
				"room/child",
				moq_net::origin::RouteOptions::default().with_identity(child_id.clone(), 0),
			)
			.unwrap();
		let source = crate::resolved(&origin, "room/live").await;
		let mut catalog = Catalog::default();
		catalog.sync.interval = Some(Duration::from_secs(2));
		let mut video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		video.coded_width = Some(320);
		video.coded_height = Some(240);
		catalog.video.renditions.insert("v".into(), video);
		let track = child
			.broadcast()
			.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		let mut json =
			moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default().with_deltas(false));
		json.update(&catalog, moq_net::Timestamp::ZERO).unwrap();
		catalog.video.renditions.clear();
		catalog.include.insert(
			"child".into(),
			Include::new(moq_net::path::Relative::new("./child").unwrap()),
		);
		let (spawner, driver) = driver::Spawner::new();
		let include = Producer::new(
			Sources {
				origin: origin.consume(),
				named: false,
			},
			Duration::from_secs(16),
			super::super::Grid::new(None),
			None,
			spawner,
		);
		include.sync(&source, &catalog);
		let at = super::super::Include {
			hash: route::Include::hash("child"),
			token: super::super::token(&child_id).to_string(),
		};
		let mut lookup = Box::pin(include.rendition(&at, Kind::Video, "v"));
		// The catalog has been read, but the driver has not yet polled its follow task.
		assert!(futures_util::poll!(lookup.as_mut()).is_pending());
		let running = tokio::spawn(driver.run());
		let Lookup::Found(rendition) = lookup.await.unwrap() else {
			panic!("expected include rendition to be found");
		};
		assert_eq!(rendition.name, "v");
		drop((rendition, include));
		running.await.unwrap();
	}
}
