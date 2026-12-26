//! The connections [`Server`](super::Server) is still handshaking, shared fairly between sources.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::{IpAddr, Ipv6Addr};

use futures_util::StreamExt;
use futures_util::future::{AbortHandle, Abortable, BoxFuture};
use futures_util::stream::FuturesUnordered;

/// Maximum number of accepted sockets that can be handshaking or waiting for a
/// publish/play request at once.
const MAX_PENDING_REQUESTS: usize = 128;

/// The share of [`MAX_PENDING_REQUESTS`] one source can hold: well above the encoders one
/// site starts at the same moment, while it takes eight sources to fill the table.
const MAX_PENDING_PER_SOURCE: usize = 16;

/// The handshakes in flight, each resolving to a `T` or to nothing if it failed.
///
/// A push past a limit always succeeds, and aborts an older handshake instead: refusing the
/// newcomer would let a few idle sockets lock everyone out until they time out. The one aborted
/// belongs to the source holding the most, so a flood displaces itself.
pub(super) struct Pending<T> {
	/// Includes aborted handshakes until [`next`](Self::next) drains them.
	handshakes: FuturesUnordered<BoxFuture<'static, (u64, Option<T>)>>,

	/// The live handshakes, oldest first. The per-source counts are derived from this rather
	/// than stored, so they can't drift from it.
	slots: BTreeMap<u64, Slot>,

	next_id: u64,
}

struct Slot {
	source: IpAddr,
	abort: AbortHandle,
}

impl<T: 'static> Pending<T> {
	pub fn new() -> Self {
		Self {
			handshakes: FuturesUnordered::new(),
			slots: BTreeMap::new(),
			next_id: 0,
		}
	}

	/// Whether [`next`](Self::next) has nothing to wait for.
	pub fn is_empty(&self) -> bool {
		self.handshakes.is_empty()
	}

	/// Start a handshake with the peer at `ip`, aborting an older one if its source or the
	/// table is full.
	pub fn push(&mut self, ip: IpAddr, handshake: impl Future<Output = Option<T>> + Send + 'static) {
		let source = source_key(ip);
		if let Some(slot) = self.victim(source).and_then(|id| self.slots.remove(&id)) {
			slot.abort.abort();
		}

		let id = self.next_id;
		self.next_id += 1;
		let (abort, registration) = AbortHandle::new_pair();
		self.slots.insert(id, Slot { source, abort });
		self.handshakes.push(Box::pin(async move {
			let outcome = Abortable::new(handshake, registration).await;
			(id, outcome.ok().flatten())
		}));
	}

	/// Wait for the next handshake to end, successfully or not. `None` once there are none left.
	///
	/// Cancel safe.
	pub async fn next(&mut self) -> Option<Option<T>> {
		let (id, outcome) = self.handshakes.next().await?;
		self.slots.remove(&id);
		Some(outcome)
	}

	/// The handshake to abort before admitting another from `source`, if a limit is reached.
	///
	/// Linear in the table, which [`MAX_PENDING_REQUESTS`] keeps far cheaper than the accept.
	fn victim(&self, source: IpAddr) -> Option<u64> {
		let mut own = self.slots.iter().filter(|(_, slot)| slot.source == source);
		let oldest = own.next().map(|(id, _)| *id);
		if oldest.is_some() && 1 + own.count() >= MAX_PENDING_PER_SOURCE {
			return oldest;
		}
		if self.slots.len() < MAX_PENDING_REQUESTS {
			return None;
		}

		// How many each source would hold with the newcomer admitted, and its oldest. Counting
		// the newcomer makes a source that is tied for the most displace itself.
		let mut held: HashMap<IpAddr, (usize, u64)> = HashMap::new();
		for (id, slot) in &self.slots {
			let newcomer = usize::from(slot.source == source);
			held.entry(slot.source).or_insert((newcomer, *id)).0 += 1;
		}
		held.into_values()
			.max_by_key(|(count, oldest)| (*count, Reverse(*oldest)))
			.map(|(_, oldest)| oldest)
	}
}

/// What counts as one source: an IPv4 address, or the /64 an IPv6 host can roam freely.
fn source_key(ip: IpAddr) -> IpAddr {
	match ip.to_canonical() {
		IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() & (u128::MAX << 64)).into(),
		ip => ip,
	}
}

#[cfg(test)]
mod test;
