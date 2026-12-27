//! A QUIC peer's address, shared between the connection driver and observers.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

/// A read-only view of the peer's UDP address. Clones follow the same migrations
/// without keeping the connection open.
#[derive(Clone, Debug)]
pub struct RemoteAddr(Arc<Mutex<SocketAddr>>);

impl RemoteAddr {
	/// The current address, or the last one the driver observed before close.
	pub fn get(&self) -> SocketAddr {
		*self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// A driver's side of a [`RemoteAddr`]. Allocate only when someone asks for a handle.
#[derive(Default, Debug)]
pub struct Tracker(Option<Box<Tracked>>);

#[derive(Debug)]
struct Tracked {
	last: SocketAddr,
	remote: RemoteAddr,
}

impl Tracker {
	/// Start observing at the peer's current address, or share an existing observation.
	pub fn observe(&mut self, current: SocketAddr) -> RemoteAddr {
		self.0
			.get_or_insert_with(|| {
				Box::new(Tracked {
					last: current,
					remote: RemoteAddr(Arc::new(Mutex::new(current))),
				})
			})
			.remote
			.clone()
	}

	/// Publish a migration or a failed path validation reverting to the previous address.
	/// The common unchanged path never takes the reader's lock.
	pub fn update(&mut self, current: impl FnOnce() -> SocketAddr) {
		if let Some(tracked) = &mut self.0 {
			let current = current();
			if tracked.last != current {
				tracked.last = current;
				*tracked.remote.0.lock().unwrap_or_else(PoisonError::into_inner) = current;
			}
		}
	}
}
