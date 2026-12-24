//! How far a master's includes have settled, counted for every request waiting on them at once.

use std::sync::{Arc, Mutex};
use std::task::{Poll, Wake, Waker};

use super::Current;

/// How many includes stand where.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counts {
	/// Still resolving, or its catalog or bindings are.
	pub pending: usize,
	/// Not announced now. A new identity can supply the only variant.
	pub offline: usize,
	/// Has a rendition a master can list.
	pub listable: usize,
}

/// Where one include stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
	Pending,
	Offline,
	/// Its answer is final unless its identity or renditions change.
	Settled {
		listable: bool,
	},
}

/// Each include's [`Standing`], checked again only once that include changes, however many
/// requests wait. Nothing is checked while none does.
#[derive(Default)]
pub(super) struct Settling {
	watches: Mutex<kio::Tasks<Watch>>,
	counts: Arc<Mutex<Counts>>,
	requests: Arc<Requests>,
}

/// The requests to wake when any include changes.
#[derive(Default)]
struct Requests(Mutex<kio::WaiterList>);

impl Wake for Requests {
	fn wake(self: Arc<Self>) {
		// Woken unlocked, since a waker may poll inline and register again.
		let mut waiting = self.0.lock().expect("requests lock poisoned").take();
		waiting.wake();
	}
}

struct Watch {
	current: kio::Producer<Current>,
	standing: Option<Standing>,
	counts: Arc<Mutex<Counts>>,
}

impl Settling {
	pub fn insert(&mut self, current: kio::Producer<Current>) -> kio::TaskKey {
		let watch = Watch {
			current,
			standing: None,
			counts: self.counts.clone(),
		};
		self.watches.get_mut().expect("watches lock poisoned").insert(watch)
	}

	pub fn remove(&mut self, watch: kio::TaskKey) {
		self.watches.get_mut().expect("watches lock poisoned").remove(watch);
	}

	/// The counts now, waking `waiter` once any include changes.
	pub fn poll(&self, waiter: &kio::Waiter) -> Counts {
		// Registered first, so a change this pass misses wakes the request again.
		waiter.register(&mut self.requests.0.lock().expect("requests lock poisoned"));
		let mut watches = self.watches.lock().expect("watches lock poisoned");
		let _ = watches.poll(&kio::Waiter::new(Waker::from(self.requests.clone())));
		*self.counts.lock().expect("counts lock poisoned")
	}
}

impl Watch {
	fn stand(&mut self, standing: Option<Standing>) {
		if standing == self.standing {
			return;
		}
		let mut counts = self.counts.lock().expect("counts lock poisoned");
		if let Some(count) = self.standing.and_then(|old| old.count(&mut counts)) {
			*count -= 1;
		}
		if let Some(count) = standing.and_then(|new| new.count(&mut counts)) {
			*count += 1;
		}
		self.standing = standing;
	}
}

impl Standing {
	fn count(self, counts: &mut Counts) -> Option<&mut usize> {
		match self {
			Self::Pending => Some(&mut counts.pending),
			Self::Offline => Some(&mut counts.offline),
			Self::Settled { listable: true } => Some(&mut counts.listable),
			Self::Settled { listable: false } => None,
		}
	}
}

impl kio::Task for Watch {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let mut standing = Standing::Pending;
		let _ = self.current.poll_ref(waiter, |current| {
			standing = match &**current {
				Current::Pending => Standing::Pending,
				Current::Unannounced | Current::Offline => Standing::Offline,
				Current::Failed(_) => Standing::Settled { listable: false },
				Current::Online(identity) => match identity.renditions.poll_included(waiter) {
					Poll::Pending => Standing::Pending,
					Poll::Ready(listable) => Standing::Settled { listable },
				},
			};
			// A new identity can replace this one, whatever it answered.
			Poll::<()>::Pending
		});
		self.stand(Some(standing));
		Poll::Pending
	}
}

impl Drop for Watch {
	fn drop(&mut self) {
		self.stand(None);
	}
}
