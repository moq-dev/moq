//! The send estimate of a `--listen` publisher: the highest among its inbound sessions, so a
//! slow viewer affects only itself, as behind a relay. The encoders back off once every session
//! is slow, which is what a congested upload looks like.
//!
//! A session counts whatever it reads, but only while it carries media: a transport measures its
//! path with the data it sends, so a paused viewer's estimate stays at what it was before the
//! upload narrowed. While none carries any, there is no estimate and the encoders hold. They
//! never fall back to a paused one's: switching a rendition off for its only reader would then
//! switch it back on, over and over.
//!
//! Each such session adopts [`Inbound::allocator`]'s registry, so it probes for what the
//! encoders reserve and its subscriptions gate their claims.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use moq_net::bandwidth::{self, Rate};

/// How often a session is checked for media. Two checks in a row must agree to change whether it
/// counts, so the one catalog that a rendition switching off sends never makes a paused session
/// count, which would switch it back on.
const WINDOW: Duration = Duration::from_secs(1);
/// The least bytes a session carrying media sends in a [`WINDOW`]: below the packet overhead of
/// the lightest audio, above what keep-alives add up to.
const MEDIA: u64 = 1_000;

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
	/// Each followed session's latest estimate, `None` while it has none that counts.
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
	pub(crate) async fn follow(&self, session: moq_net::Session) -> std::convert::Infallible {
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
			rate: None,
			active: true,
			media: true,
			sent: None,
		};
		loop {
			let reading = follower.source.is_some();
			let changed = kio::wait(|waiter| follower.poll(&session, waiter, reading));
			if !reading {
				changed.await;
			} else if kio::clock::timeout(WINDOW, changed).await.is_err() {
				follower.measure(session.stats().bytes_sent);
			}
		}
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
	/// The latest estimate from `source`, `None` while it has none.
	rate: Option<Rate>,
	/// Whether the session counts, as one carrying media does. One that just joined counts too,
	/// as its handshake measured the path.
	active: bool,
	/// Whether the session carried media over the last [`WINDOW`].
	media: bool,
	/// What the session had sent when last checked, `None` on a transport that can't tell.
	sent: Option<u64>,
}

impl Follower {
	/// Follow the session, ready once whether it reads an estimate differs from `reading`.
	fn poll(&mut self, session: &moq_net::Session, waiter: &kio::Waiter, reading: bool) -> Poll<()> {
		// The estimate producer lives as long as the shared state does, so this drains to pending.
		while let Poll::Ready(Ok(wanted)) = self.demand.poll_wanted_changed(waiter) {
			self.wanted = wanted;
		}
		if !self.wanted {
			if self.source.is_some() {
				self.stop();
			}
		} else if self.source.is_none() {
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
				Poll::Ready(Err(_)) => self.stop(),
				Poll::Pending => break,
			}
		}
		match self.source.is_some() == reading {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}

	/// Stop reading the estimate, so a later read starts over as for a session that just joined.
	fn stop(&mut self) {
		self.source = None;
		self.active = true;
		self.media = true;
		self.sent = None;
		self.set(None);
	}

	fn set(&mut self, rate: Option<Rate>) {
		tracing::trace!(session = self.id, ?rate, "inbound send estimate");
		self.rate = rate;
		self.publish();
	}

	/// Check for media once a [`WINDOW`], given the session's total `sent`.
	fn measure(&mut self, sent: Option<u64>) {
		let media = match self.sent.zip(sent) {
			Some((before, sent)) => sent.saturating_sub(before) >= MEDIA,
			None => true,
		};
		self.sent = sent;
		let agreed = std::mem::replace(&mut self.media, media) == media;
		if agreed && self.active != media {
			tracing::debug!(session = self.id, active = media, "counting an inbound send estimate");
			self.active = media;
			self.publish();
		}
	}

	fn publish(&self) {
		let mut sessions = self.shared.sessions.lock().unwrap();
		sessions.rates.insert(self.id, self.rate.filter(|_| self.active));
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
	/// Publish the highest estimate that counts, or `None` while none does.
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
