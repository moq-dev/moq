//! The relays a track comes through, which each relay tells the next.
//!
//! Routes alone cannot rule a loop out: relays that move onto each other at once each read a
//! copy nothing feeds. A relay finding itself among the relays its copy comes through gives
//! that copy up.
//!
//! A session keeps what its peer says on the copy it feeds. A front keeps which copy its track
//! comes from. A session serving the track on follows both with [`Via`].

use std::sync::{Arc, OnceLock};

use crate::{NodeId, util::SendCell};

use super::resume;

/// The relays a copy came through, its source's first.
pub(crate) type Relays = Arc<[NodeId]>;

/// How many fronts a track may be read through in one process, each another origin's.
const MAX_FRONTS: usize = kixel_net::route::MAX_HOPS;

/// What one copy's upstream says, which only a session over a link asks or tells.
#[derive(Default)]
pub(super) struct Slot(
	// The cell proves it `Send + Sync` once here, so a downstream future holding a track stays
	// within the default recursion limit.
	SendCell<OnceLock<Told>>,
);

impl Slot {
	pub(super) fn told(&self) -> Told {
		self.0.get_or_init(Told::default).clone()
	}
}

/// What a copy's upstream says on each stream asking for it.
#[derive(Clone, Default)]
pub(crate) struct Told(kio::Shared<Streams>);

#[derive(Default)]
struct Streams {
	next: u64,
	/// Each stream that said, the latest last. All speak of the one copy, though at any moment
	/// some have yet to hear what others did.
	said: Vec<(u64, Relays)>,
}

impl Told {
	/// One more stream asking for the copy.
	pub(crate) fn stream(&self) -> Stream {
		let mut streams = self.0.lock();
		let id = streams.next;
		streams.next += 1;
		Stream { told: self.clone(), id }
	}

	fn read(&self, waiter: &kio::Waiter) -> Option<Relays> {
		let mut last = None;
		let _ = self.0.poll(waiter, |streams| {
			last = streams.said.last().map(|(_, relays)| relays.clone());
			std::task::Poll::Pending
		});
		last
	}
}

/// A stream asking for a copy, which stops counting as it drops.
pub(crate) struct Stream {
	told: Told,
	id: u64,
}

impl Stream {
	pub(crate) fn say(&self, relays: Relays) {
		let mut streams = self.told.0.lock();
		streams.said.retain(|(id, _)| *id != self.id);
		streams.said.push((self.id, relays));
	}
}

impl Drop for Stream {
	fn drop(&mut self) {
		let mut streams = self.told.0.lock();
		if streams.said.iter().any(|(id, _)| *id == self.id) {
			streams.said.retain(|(id, _)| *id != self.id);
		}
	}
}

/// Follows the relays a track comes through, whichever copy serves it.
#[derive(Clone)]
pub(crate) struct Via(Source);

#[derive(Clone)]
enum Source {
	Copy(Told),
	Front(resume::Consumer),
	#[cfg(feature = "async")]
	Datagrams(super::datagram::Reading),
}

impl Via {
	pub(crate) fn copy(told: Told) -> Self {
		Self(Source::Copy(told))
	}

	pub(super) fn front(routes: resume::Consumer) -> Self {
		Self(Source::Front(routes))
	}

	/// Follows a datagram track's reader across the sources its front moves it between.
	#[cfg(feature = "async")]
	pub(super) fn datagrams(reading: super::datagram::Reading) -> Self {
		Self(Source::Datagrams(reading))
	}

	/// The relays the track comes through now, none while its upstream has yet to say, waking
	/// `waiter` once that may have changed.
	pub(crate) fn read(&self, waiter: &kio::Waiter) -> Option<Relays> {
		let mut via = self.clone();
		for _ in 0..MAX_FRONTS {
			via = match via.0 {
				Source::Copy(told) => return told.read(waiter),
				Source::Front(routes) => routes.via(waiter)?.via()?,
				#[cfg(feature = "async")]
				Source::Datagrams(reading) => reading.via(waiter)?,
			};
		}
		None
	}
}
