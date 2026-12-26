//! A session as the MoQ service of a Kixel link, which runs what a session's own SETUP, AUTH,
//! GOAWAY, PROBE, and Announce Streams would.

use std::{
	collections::{BTreeMap, BTreeSet},
	sync::{Arc, Mutex, PoisonError},
	task::Poll,
};

use kixel_net::{
	auth::Grant,
	goaway,
	link::{self, Error, Peer, Presented, Report, Verdict},
	route::{
		NodeName,
		node::{Broadcast, Orphan, Output},
		relay,
	},
	transport::poll,
};

use super::{PeerSetup, ProbeLevel, Setup};
use crate::{NodeId, Path, SessionError, bandwidth};

/// The link a session runs over, whatever its transport.
pub(crate) trait Link: Send + Sync {
	/// Whether this end dialed it.
	fn dialed(&self) -> bool;
	/// The node this end forwards as.
	fn node(&self) -> Option<NodeId>;
	/// The link's tag on the route node.
	fn tag(&self) -> u64;
	/// What the peer's SETUP says of it.
	fn poll_peer(&self, waiter: &kio::Waiter) -> Poll<Result<Peer, Error>>;

	/// What the peer may do, once that differs from `last`.
	fn poll_issued(&self, waiter: &kio::Waiter, last: &Grant) -> Poll<Result<Grant, Error>>;
	/// What this end may do, once the peer said and it differs from `last`.
	fn poll_granted(&self, waiter: &kio::Waiter, last: Option<&Grant>) -> Poll<Result<Grant, Error>>;
	/// Present one more credential.
	fn present(&self, credential: link::Credential) -> Presented;

	fn goaway(&self, goaway: goaway::Goaway) -> Result<(), Error>;
	fn leave(&self);
	fn draining(&self) -> goaway::Consumer;

	/// Ask the peer to measure what it can send, up to `target`, or no longer.
	fn probe(&self, target: Option<bandwidth::Rate>);
	fn poll_report(&self, waiter: &kio::Waiter, last: Option<Report>) -> Poll<Result<Report, Error>>;

	/// The next change to what the route node serves through the link.
	fn poll_serve(&self, waiter: &kio::Waiter) -> Poll<Result<Output, Error>>;
	fn serving(&self, origin: NodeName, broadcast: &Broadcast, ok: bool) -> bool;
	fn watch(&self, edit: relay::Edit) -> Result<(), Error>;
	/// Ready once the peer sent every claim it held at first of the link's other services.
	fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()>;
	/// The prefixes the peer has yet to send all it claims within, once they differ from `last`.
	fn poll_unsynced(&self, waiter: &kio::Waiter, last: Option<&BTreeSet<Path>>)
	-> Poll<Result<BTreeSet<Path>, Error>>;
}

/// Holds what a link serves in the origin past the link's end, until it drops.
pub(crate) trait Keep: Send {
	/// Leave a claim behind, for the node to release.
	fn orphan(&self, origin: NodeName, broadcast: &Broadcast, orphan: Box<dyn Orphan>);
}

impl<S: poll::Boxable> Keep for link::Keeper<S> {
	fn orphan(&self, origin: NodeName, broadcast: &Broadcast, orphan: Box<dyn Orphan>) {
		link::Keeper::orphan(self, origin, broadcast, orphan);
	}
}

/// What a session takes of the link it runs over.
pub(crate) struct Linking {
	pub link: Arc<dyn Link>,
	pub keeper: Box<dyn Keep>,
}

/// A link and its MoQ service.
pub(crate) struct Linked<S: poll::Session> {
	pub link: link::Link<S>,
	pub service: link::Attached<S>,
}

impl<S: poll::Boxable> Link for Linked<S> {
	fn dialed(&self) -> bool {
		self.link.dialed()
	}

	fn node(&self) -> Option<NodeId> {
		self.link.node()
	}

	fn tag(&self) -> u64 {
		self.service.tag()
	}

	fn poll_peer(&self, waiter: &kio::Waiter) -> Poll<Result<Peer, Error>> {
		self.link.poll_peer(waiter)
	}

	fn poll_issued(&self, waiter: &kio::Waiter, last: &Grant) -> Poll<Result<Grant, Error>> {
		self.link.poll_issued_changed(waiter, last)
	}

	fn poll_granted(&self, waiter: &kio::Waiter, last: Option<&Grant>) -> Poll<Result<Grant, Error>> {
		self.link.poll_granted_changed(waiter, last)
	}

	fn present(&self, credential: link::Credential) -> Presented {
		self.link.present(credential)
	}

	fn goaway(&self, goaway: goaway::Goaway) -> Result<(), Error> {
		self.link.goaway(goaway)
	}

	fn leave(&self) {
		self.link.leave();
	}

	fn draining(&self) -> goaway::Consumer {
		self.link.draining()
	}

	fn probe(&self, target: Option<bandwidth::Rate>) {
		self.link.probe(target);
	}

	fn poll_report(&self, waiter: &kio::Waiter, last: Option<Report>) -> Poll<Result<Report, Error>> {
		self.link.poll_report(waiter, last)
	}

	fn poll_serve(&self, waiter: &kio::Waiter) -> Poll<Result<Output, Error>> {
		self.service.poll_serve(waiter)
	}

	fn serving(&self, origin: NodeName, broadcast: &Broadcast, ok: bool) -> bool {
		self.service.serving(origin, broadcast, ok)
	}

	fn watch(&self, edit: relay::Edit) -> Result<(), Error> {
		self.service.watch(edit)
	}

	fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		let others = link::Service::ALL
			.into_iter()
			.filter(|service| *service != self.service.service());
		let mut waiting = others.filter_map(|service| {
			self.link
				.service(service)?
				.poll_synced(waiter)
				.is_pending()
				.then_some(())
		});
		match waiting.next() {
			Some(()) => Poll::Pending,
			None => Poll::Ready(()),
		}
	}

	fn poll_unsynced(
		&self,
		waiter: &kio::Waiter,
		last: Option<&BTreeSet<Path>>,
	) -> Poll<Result<BTreeSet<Path>, Error>> {
		self.service.poll_unsynced(waiter, last)
	}
}

/// Keeps the session's auth handle at what the two ends of its link grant each other.
///
/// The link reads grants on its own task, so whoever acts on something the link let through
/// polls this first.
pub(crate) struct Rights {
	pub link: Arc<dyn Link>,
	auth: crate::auth::Link,
	/// The credential in the link's own SETUP, held for the life of the session.
	setup: crate::auth::Credential,
	applied: Mutex<Applied>,
}

/// What the auth handle was last told.
struct Applied {
	granted: Option<Grant>,
	issued: Grant,
}

impl Rights {
	pub fn new(link: Arc<dyn Link>, auth: crate::auth::Link, setup: crate::auth::Credential) -> Self {
		// Before the link decides, the peer may do nothing.
		let issued = Grant::default();
		auth.authorize(&issued);
		Self {
			link,
			auth,
			setup,
			applied: Mutex::new(Applied { granted: None, issued }),
		}
	}

	pub fn poll(&self, waiter: &kio::Waiter) {
		// Held across both, so no older grant is applied over a newer.
		let mut applied = self.applied.lock().unwrap_or_else(PoisonError::into_inner);
		while let Poll::Ready(Ok(grant)) = self.link.poll_issued(waiter, &applied.issued) {
			self.auth.authorize(&grant);
			applied.issued = grant;
		}
		// The union of every token's, which the link's own credential stands for.
		while let Poll::Ready(Ok(grant)) = self.link.poll_granted(waiter, applied.granted.as_ref()) {
			self.auth.granted(self.setup.id(), grant.clone());
			applied.granted = Some(grant);
		}
	}
}

/// A token this side presented beyond the link's own credential, and the last word on it.
struct Token {
	presented: Presented,
	verdict: Option<Verdict>,
}

/// Carries what the link hears to the session, and what the session's handles ask to the link.
pub(super) struct Bridge {
	rights: Arc<Rights>,
	/// Until the peer's SETUP arrives.
	peer_setup: Option<PeerSetup>,
	tokens: BTreeMap<u64, Token>,
	goaway: crate::goaway::Protocol,
	/// The link knows this side leaves.
	left: bool,
	/// Until the peer's GOAWAY arrives.
	draining: Option<goaway::Consumer>,
}

impl Bridge {
	pub fn new(rights: Arc<Rights>, peer_setup: PeerSetup, goaway: crate::goaway::Protocol) -> Self {
		Self {
			draining: Some(rights.link.draining()),
			rights,
			peer_setup: Some(peer_setup),
			tokens: BTreeMap::new(),
			goaway,
			left: false,
		}
	}

	/// The link's close ends the session through its transport.
	pub fn poll(&mut self, waiter: &kio::Waiter) {
		if let Some(peer_setup) = &self.peer_setup
			&& let Poll::Ready(Ok(peer)) = self.rights.link.poll_peer(waiter)
		{
			// Nothing else records one.
			let _ = peer_setup.set(setup(&peer));
			self.peer_setup = None;
		}
		self.poll_tokens(waiter);
		self.poll_goaway(waiter);
	}

	fn poll_tokens(&mut self, waiter: &kio::Waiter) {
		let Rights { link, auth, setup, .. } = &*self.rights;
		while let Poll::Ready(Some((id, token))) = auth.poll_opening(waiter) {
			// The link's SETUP carried the connection's own.
			if id == setup.id() {
				continue;
			}
			match link::Credential::new(token) {
				Ok(credential) => {
					let presented = link.present(credential);
					let token = Token {
						presented,
						verdict: None,
					};
					self.tokens.insert(id, token);
				}
				Err(err) => {
					tracing::warn!(%err, "a token no link carries");
					auth.ended(id, crate::StreamError::NotSupported.into());
				}
			}
		}
		self.rights.poll(waiter);
		self.tokens.retain(|id, token| {
			if auth.poll_withdrawn(*id, waiter).is_ready() {
				auth.ended(*id, crate::StreamError::Cancel.into());
				return false;
			}
			while let Poll::Ready(Ok(verdict)) = token.presented.poll_verdict(waiter, token.verdict.as_ref()) {
				match &verdict {
					Verdict::Granted(grant) => auth.granted(*id, grant.clone()),
					Verdict::Refused(refusal) => {
						auth.refused(*id, false);
						auth.ended(*id, SessionError::from_code(refusal.code.0).into());
						return false;
					}
				}
				token.verdict = Some(verdict);
			}
			true
		});
	}

	fn poll_goaway(&mut self, waiter: &kio::Waiter) {
		if !self.left {
			if let Poll::Ready(goaway) = self.goaway.poll_triggered(waiter) {
				self.left = true;
				match goaway {
					// Refused once the link already said so, or closed.
					Some(goaway) => _ = self.rights.link.goaway(goaway),
					None => self.rights.link.leave(),
				}
			} else if self.goaway.going_away().poll_sent(waiter).is_ready() {
				// Leaving without a GOAWAY, which a close that drains does first.
				self.left = true;
				self.rights.link.leave();
			}
		}
		if let Some(draining) = &self.draining
			&& let Poll::Ready(goaway) = draining.poll(waiter)
		{
			self.draining = None;
			if let Ok(goaway) = goaway {
				let _ = self.goaway.record(goaway);
			}
		}
	}
}

/// What a session's own SETUP would say of `peer`.
fn setup(peer: &Peer) -> Setup {
	Setup {
		probe: match peer.probe {
			link::ProbeLevel::None => ProbeLevel::None,
			link::ProbeLevel::Report => ProbeLevel::Report,
			_ => ProbeLevel::Increase,
		},
		path: None,
		role: None,
		cost: Some(peer.cost),
		hop: None,
		node: peer.node.map(NodeName::new),
		token: None,
		// Two nodes carry it between them, as the peer of every link between two does.
		ietf: peer.node.is_some(),
		track_resync: true,
		handover: true,
		implementation: peer.implementation.clone(),
	}
}
