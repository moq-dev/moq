//! The sessions a `--listen` publisher publishes to, whose best send estimate its encoders follow,
//! so a slow viewer affects only itself, as behind a relay. The encoders back off once every
//! viewer is slow, which is what a congested upload looks like. A `--connect` dial shares the
//! allocator too, and outranks them while the relay reads.
//!
//! Each session shares [`Inbound::allocator`], which counts one only while it reads a track the
//! encoders reserved. A paused viewer's estimate is what its path carried before the upload
//! narrowed, so it says nothing of the path now.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use moq_net::bandwidth::{Allocator, Rate};

#[derive(Clone, Default)]
pub(crate) struct Inbound {
	allocator: Allocator,
	sessions: Arc<Mutex<Sessions>>,
}

#[derive(Default)]
struct Sessions {
	next: u64,
	live: BTreeMap<u64, moq_net::Session>,
}

impl Inbound {
	/// What the publisher's encoders reserve on, and each session shares.
	pub(crate) fn allocator(&self) -> Allocator {
		self.allocator.clone()
	}

	/// The highest estimate the encoders follow now. A session samples its estimate only while
	/// the allocator counts it and clears it after, so the others read `None`.
	pub(crate) fn highest(&self) -> Option<Rate> {
		let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
		let estimates = sessions
			.live
			.values()
			.filter_map(|session| session.send_bandwidth()?.peek());
		estimates.max()
	}

	/// Count `session` in [`highest`](Self::highest) until the guard drops.
	pub(crate) fn join(&self, session: moq_net::Session) -> Joined {
		let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
		let id = sessions.next;
		sessions.next += 1;
		sessions.live.insert(id, session);
		Joined {
			sessions: self.sessions.clone(),
			id,
		}
	}
}

/// One session's place in an [`Inbound`].
#[must_use = "the session leaves when this drops"]
pub(crate) struct Joined {
	sessions: Arc<Mutex<Sessions>>,
	id: u64,
}

impl Drop for Joined {
	fn drop(&mut self) {
		let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
		let session = sessions.live.remove(&self.id);
		// The last handle closes the session, which needs no lock of ours.
		drop(sessions);
		drop(session);
	}
}
