//! The send estimate of a `--listen` publisher: the highest among its inbound sessions, so a
//! slow viewer affects only itself, as behind a relay. The encoders back off once every session
//! is slow, which is what a congested upload looks like.
//!
//! Every session counts, whatever it reads. Counting only those reading a rendition would flap
//! it: switching it off for a slow reader removes that reader, which switches it back on.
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
			source: None,
		};
		kio::wait(|waiter| follower.poll(&session, waiter)).await
	}
}

/// One session's place in the maximum, removed on drop.
struct Follower {
	shared: Arc<Shared>,
	id: u64,
	demand: bandwidth::Demand,
	wanted: bool,
	/// The session's estimate, held only while a reservation wants the maximum: holding it is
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
		if !self.wanted {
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
	/// Publish the highest estimate any followed session has, or `None` while none has one.
	///
	/// Called under the sessions lock, so concurrent updates publish in the order they land.
	fn publish(&self, sessions: &Sessions) {
		let highest = sessions.rates.values().flatten().max().copied();
		// Nothing closes the producer while `self` holds it.
		let _ = self.estimate.set(highest);
	}
}

#[cfg(test)]
mod test;
