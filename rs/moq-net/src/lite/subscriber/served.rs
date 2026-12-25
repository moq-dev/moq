//! The claims the origin's route node serves through a session, put into the origin with a
//! source minted per request.

use std::{collections::HashMap, task::Poll};

use crate::{
	Identity, Path,
	route::{
		NodeName,
		node::{self, Broadcast},
	},
	stats::RouteRefusal,
	util::shrink,
};

use super::{AnnouncedRoute, Subscriber};

/// A claim the node serves through this session.
pub(super) struct ServedClaim {
	/// The node every request names, or `None` when the peer selects.
	named: Option<NodeName>,
	pub(super) route: AnnouncedRoute<ServedKey>,
}

/// A served claim's claimant, its path, and the identity it serves.
pub(super) type ServedKey = (NodeName, Path, Identity);

/// What a closed session leaves in the origin of a claim it served.
struct Left(crate::origin::Claim);

impl node::Orphan for Left {
	fn release(self: Box<Self>, gone: node::Gone) {
		release(self.0, gone);
	}
}

/// Let go of a copy of a claim the origin holds, for the reason `gone` gives.
fn release(claim: crate::origin::Claim, gone: node::Gone) {
	match gone {
		// Dropped, it goes offline, while another copy serves.
		node::Gone::Moved => drop(claim),
		node::Gone::Lost => claim.retire(false),
		node::Gone::Ended => claim.retire(true),
		node::Gone::Withdrawn => claim.withdrawn(),
	}
}

/// What the node serves through a session.
pub(super) struct Served {
	/// The session's half this feeds.
	subscriber: Subscriber,
	/// How the origin's node names itself.
	me: NodeName,
	pub(super) claims: HashMap<ServedKey, ServedClaim>,
	/// Claims whose request queue woke since the last pass.
	ready: kio::Queue<ServedKey>,
}

impl Served {
	pub(super) fn new(subscriber: &Subscriber) -> Self {
		Self {
			me: subscriber.origin.route_node().me(),
			subscriber: subscriber.clone(),
			claims: HashMap::new(),
			ready: Default::default(),
		}
	}

	/// Act on a change to what the node serves, telling it through `confirm` whether the session
	/// serves a claim, as it may only within `limit`. `confirm` returns whether that newly
	/// refuses it.
	pub(super) fn output(
		&mut self,
		output: node::Output,
		limit: &crate::auth::Members,
		confirm: impl FnOnce(NodeName, &Broadcast, bool) -> bool,
	) {
		match output {
			node::Output::Serve {
				origin,
				path,
				identity,
				served,
				..
			} => {
				let key = (origin, path, identity);
				let served = self.serve(&key, served, limit);
				// Dropped, a claim this session may no longer carry goes offline rather
				// than ending: its publisher never withdrew it.
				if served.is_err() {
					self.claims.remove(&key);
				}
				let (origin, path, identity) = key;
				let refused = confirm(origin, &(path, identity), served.is_ok());
				// Counted as the claim's slot turns refused, not on each update behind it.
				if refused && let Err(Some(kind)) = served {
					self.subscriber.origin.stats().refuse_route(kind);
				}
			}
			node::Output::Unserve {
				origin,
				path,
				identity,
				gone,
				..
			} => {
				if let Some(served) = self.claims.remove(&(origin, path, identity)) {
					release(served.route.dynamic, gone);
				}
			}
		}
	}

	/// Give back the room a burst of claims took.
	pub(super) fn trim(&mut self) {
		shrink(&mut self.claims);
	}

	/// Leave every claim in the origin, serving nothing, as `leave` files it with the node.
	pub(super) fn orphan(&mut self, leave: impl Fn(NodeName, &Broadcast, Box<dyn node::Orphan>)) {
		// Taken rather than drained, so the table's room goes with it.
		for ((origin, path, identity), mut served) in std::mem::take(&mut self.claims) {
			// No longer any showing's closest way, so it never holds back a live one.
			let lane = crate::origin::Lane {
				primary: false,
				..served.route.route.lane.clone()
			};
			let unavailable = served.route.route.clone().with_available(false).with_lane(lane);
			served.route.update(unavailable);
			served.route.dynamic.disown();
			let left = Left(served.route.dynamic.clone());
			leave(origin, &(path, identity), Box::new(left));
		}
	}

	/// Serve a claim through this session, or update how it is served. Fails when the
	/// session may not carry it, with the reason its stats count the refusal under.
	///
	/// The root and limit checks count nothing: a claim the peer sent outside them was
	/// refused as it arrived, and the node may hand this session another session's claim.
	fn serve(
		&mut self,
		key: &ServedKey,
		served: node::Served,
		limit: &crate::auth::Members,
	) -> Result<(), Option<RouteRefusal>> {
		let subscriber = &self.subscriber;
		let (origin, claim, identity) = key;
		let Some(path) = claim.strip_prefix(subscriber.origin.root()) else {
			// Outside the session's root, so nothing a request could name here.
			return Err(None);
		};
		// The node may hand over a claim another session of the same peer carries, which
		// is served here only if this session may carry it too.
		if !limit.matches(path.as_str()) {
			return Err(None);
		}
		// The chain a claim travels to a lite-06 peer: the relays it entered or left a
		// routing domain by, then the node claiming it, last wherever the chain names it, so
		// a relay it reaches back through recognizes it. A chain already naming this node
		// looped back across lite-06, and the hop limit bounds the whole path across both
		// versions.
		let claimant = std::iter::once(origin.relay);
		let relays = (served.chain.iter().copied().filter(|relay| *relay != origin.relay))
			.chain(claimant)
			.filter(|relay| *relay != self.me.relay);
		let mut hops = crate::Hops::new();
		for relay in relays {
			if hops.push(relay.into()).is_err() {
				return Err(Some(RouteRefusal::Looped));
			}
		}
		if subscriber.names_self(&hops) || hops.len() > subscriber.origin.max_hops().get() {
			tracing::debug!(route = %subscriber.log_path(&path), node = ?origin, "dropping looped claim");
			return Err(Some(RouteRefusal::Looped));
		}
		let lane = crate::origin::Lane {
			primary: served.primary,
			turn: served.turn,
			exported: served.exported,
			priority: Some(served.priority),
			// A receiver refuses a claim above its path by more than the path's segments.
			above: u8::try_from(served.attr.above).unwrap_or(u8::MAX),
			lifecycle: served.lifecycle,
		};
		// The publisher excludes the same identity when it serves this peer, on this session or
		// a sibling. Routes are exchanged only after SETUP. A scoped peer's claim may beat its
		// SETUP, but a peer with an identity to declare already ends that claim's chain.
		let declared = match subscriber.peer_setup.poll_hop(&kio::Waiter::noop()) {
			Poll::Ready(declared) => declared,
			Poll::Pending => None,
		};
		// A claim no route reaches is unavailable: it stays shown, and serves nothing.
		let route = crate::origin::RouteInfo::new()
			.with_identity(identity.clone(), served.attr.epoch)
			.with_hops(hops)
			.with_cost(served.cost)
			.with_via(subscriber.via(declared))
			.with_peer_node(subscriber.peer_node)
			.with_node(Some(*origin))
			.with_lane(lane)
			.with_draining(served.draining)
			.with_available(served.available)
			.with_marked(served.marked);
		if let Some(entry) = self.claims.get_mut(key)
			&& entry.route.route.epoch == route.epoch
		{
			entry.named = served.named;
			entry.route.update(route);
			return Ok(());
		}
		// A new epoch replaces the old route, attached before it goes.
		tracing::debug!(route = %subscriber.log_path(&path), node = ?origin, "announce");
		match subscriber.origin.forward(&path, route.clone()) {
			Ok(dynamic) => {
				let wake = crate::util::QueueWake::new(key.clone(), self.ready.clone());
				let entry = AnnouncedRoute::new(route, dynamic, wake);
				entry.waker.wake_by_ref();
				let served = ServedClaim {
					named: served.named,
					route: entry,
				};
				self.claims.insert(key.clone(), served);
				Ok(())
			}
			// Outside our origin's scope.
			Err(_) => Err(Some(RouteRefusal::Scope)),
		}
	}

	/// Serve requests on every claim whose queue woke.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) {
		while let Poll::Ready(Ok(key)) = self.ready.poll_pop(waiter) {
			let Some(entry) = self.claims.get_mut(&key) else {
				continue;
			};
			super::mint_sources(&self.subscriber, &mut entry.route, entry.named);
		}
	}
}
