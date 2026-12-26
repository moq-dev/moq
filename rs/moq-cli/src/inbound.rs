//! The send estimate of a `--listen` publisher: the lowest among the inbound sessions reading
//! from it, so its encoders back off for the most congested subscriber, as a `--connect`
//! publisher's do for its one uplink. A session carrying no subscription sets no floor.
//!
//! Each such session adopts [`Inbound::allocator`]'s registry, so it probes for what the
//! encoders reserve and its subscriptions gate their claims.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use moq_net::bandwidth::{self, Rate};

/// Mirrors the live inbound sessions' send estimates into one allocator.
#[derive(Clone)]
pub(crate) struct Inbound {
	shared: Arc<Shared>,
	allocator: bandwidth::Allocator,
}

struct Shared {
	estimate: bandwidth::Producer,
	sessions: Mutex<Sessions>,
}

#[derive(Default)]
struct Sessions {
	next: u64,
	/// Each followed session's latest estimate, `None` while it has none.
	rates: BTreeMap<u64, Option<Rate>>,
}

impl Sessions {
	/// The lowest estimate any followed session has, or `None` while none has one.
	fn lowest(&self) -> Option<Rate> {
		self.rates.values().flatten().min().copied()
	}
}

impl Inbound {
	pub(crate) fn new() -> Self {
		let estimate = bandwidth::Producer::new();
		// Held passively: only the reservations request it, which is what starts the sessions
		// sampling.
		let allocator = bandwidth::Allocator::new(estimate.weak().consume());
		Self {
			shared: Arc::new(Shared {
				estimate,
				sessions: Mutex::default(),
			}),
			allocator,
		}
	}

	/// What the publisher's encoders reserve on, and each followed session adopts.
	pub(crate) fn allocator(&self) -> bandwidth::Allocator {
		self.allocator.clone()
	}

	/// The lowest estimate among the followed sessions now. Reading it requests nothing, so
	/// it is `None` until an encoder's reservation has the sessions sample one.
	pub(crate) fn lowest(&self) -> Option<Rate> {
		self.shared.sessions.lock().unwrap().lowest()
	}

	/// Follow `session`'s send estimate until dropped, which forgets it.
	pub(crate) async fn follow(&self, session: moq_net::Session) {
		let id = {
			let mut sessions = self.shared.sessions.lock().unwrap();
			let id = sessions.next;
			sessions.next += 1;
			sessions.rates.insert(id, None);
			id
		};
		let mut follower = Follower {
			shared: self.shared.clone(),
			id,
			demand: self.shared.estimate.demand(),
			wanted: false,
			idle: true,
			source: None,
		};
		kio::wait(|waiter| follower.poll(&session, waiter)).await
	}
}

/// One session's place in the minimum, removed on drop.
struct Follower {
	shared: Arc<Shared>,
	id: u64,
	demand: bandwidth::Demand,
	wanted: bool,
	/// Whether the session carries no subscription, so reads nothing the encoders send.
	idle: bool,
	/// The session's estimate, held only while a reservation wants the minimum: holding it is
	/// what keeps the session sampling its transport.
	source: Option<bandwidth::Consumer>,
}

impl Follower {
	/// Never ready: follows until dropped.
	fn poll(&mut self, session: &moq_net::Session, waiter: &kio::Waiter) -> Poll<()> {
		// The estimate producer lives as long as the shared state does, so this drains to pending.
		while let Poll::Ready(Ok(wanted)) = self.demand.poll_wanted_changed(waiter) {
			self.wanted = wanted;
		}
		while let Poll::Ready(idle) = session.poll_idle_changed(waiter, self.idle) {
			self.idle = idle;
		}
		if !self.wanted || self.idle {
			if self.source.take().is_some() {
				self.set(None);
			}
			return Poll::Pending;
		}
		if self.source.is_none() {
			self.source = session.send_bandwidth();
			tracing::debug!(
				session = self.id,
				estimated = self.source.is_some(),
				"following a send estimate"
			);
		}
		while let Some(source) = &mut self.source {
			match source.poll_changed(waiter) {
				Poll::Ready(Ok(rate)) => self.set(rate),
				// The session closed: its estimate is gone, and its supervisor ends this soon.
				Poll::Ready(Err(_)) => {
					self.source = None;
					self.set(None);
				}
				Poll::Pending => break,
			}
		}
		Poll::Pending
	}

	fn set(&self, rate: Option<Rate>) {
		tracing::trace!(session = self.id, ?rate, "inbound send estimate");
		let mut sessions = self.shared.sessions.lock().unwrap();
		sessions.rates.insert(self.id, rate);
		self.shared.publish(&sessions);
	}
}

impl Drop for Follower {
	fn drop(&mut self) {
		let mut sessions = self.shared.sessions.lock().unwrap();
		sessions.rates.remove(&self.id);
		self.shared.publish(&sessions);
	}
}

impl Shared {
	/// Publish the [`lowest`](Sessions::lowest) estimate.
	///
	/// Called under the sessions lock, so concurrent updates publish in the order they land.
	fn publish(&self, sessions: &Sessions) {
		// Nothing closes the producer while `self` holds it.
		let _ = self.estimate.set(sessions.lowest());
	}
}

#[cfg(test)]
mod test;
