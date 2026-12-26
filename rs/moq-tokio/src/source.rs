//! Bounds the concurrent work peers can hold, in total and per network source.
//!
//! Public only for `moq-relay`, via the private `_relay` feature.

use std::{
	collections::HashMap,
	net::{IpAddr, Ipv6Addr},
	sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// How many connections one stream listener holds before their handshakes end, as many as a
/// public QUIC listener's backlog holds.
const MAX_PRE_HANDSHAKE: usize = 1024;

/// How many of [`MAX_PRE_HANDSHAKE`] one source may hold.
const MAX_PRE_HANDSHAKE_PER_SOURCE: usize = 32;

/// Admits work until the total, or one source's share of it, is in flight.
///
/// A source is an IPv4 address or an IPv6 `/64`. Clones share one budget.
#[derive(Clone, Debug)]
pub struct Limit(Arc<Inner>);

#[derive(Debug)]
struct Inner {
	total: Option<usize>,
	per_source: Option<usize>,
	active: Mutex<Active>,
}

#[derive(Debug, Default)]
struct Active {
	total: usize,
	/// Only sources holding a [`Permit`], so this is bounded by the work in flight.
	sources: HashMap<IpAddr, usize>,
}

impl Limit {
	/// Admit `total` at once and `per_source` from any one source, each `None` for any number.
	pub fn new(total: Option<usize>, per_source: Option<usize>) -> Self {
		Self(Arc::new(Inner {
			total,
			per_source,
			active: Default::default(),
		}))
	}

	/// The bound on the connections one stream listener has accepted whose handshakes have
	/// not finished.
	pub fn pre_handshake() -> Self {
		Self::new(Some(MAX_PRE_HANDSHAKE), Some(MAX_PRE_HANDSHAKE_PER_SOURCE))
	}

	/// [`Self::pre_handshake`] without a share per source, for a listener whose clients may all
	/// reach it from one address.
	pub fn pre_handshake_shared() -> Self {
		Self::new(Some(MAX_PRE_HANDSHAKE), None)
	}

	/// Hold a place until the returned permit drops. A peer with no address, as on a Unix
	/// socket, counts toward the total alone.
	pub fn enter(&self, source: Option<IpAddr>) -> Result<Permit, Full> {
		let source = source.map(source_key);
		let mut active = self.0.lock();
		if let (Some(source), Some(per_source)) = (source, self.0.per_source)
			&& active.sources.get(&source).copied().unwrap_or_default() >= per_source
		{
			return Err(Full::Source);
		}
		if self.0.total.is_some_and(|total| active.total >= total) {
			return Err(Full::Total);
		}
		active.total += 1;
		if let Some(source) = source {
			*active.sources.entry(source).or_default() += 1;
		}
		Ok(Permit {
			limit: self.clone(),
			source,
		})
	}
}

impl Inner {
	fn lock(&self) -> MutexGuard<'_, Active> {
		self.active.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// Which bound of a [`Limit`] refused new work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Full {
	/// Every place is taken.
	#[error("too many in flight")]
	Total,
	/// This source holds its whole share.
	#[error("too many in flight from one source")]
	Source,
}

/// A place in a [`Limit`], released on drop.
#[derive(Debug)]
#[must_use = "dropping the permit releases its place"]
pub struct Permit {
	limit: Limit,
	source: Option<IpAddr>,
}

impl Drop for Permit {
	fn drop(&mut self) {
		let mut active = self.limit.0.lock();
		active.total -= 1;
		if let Some(source) = self.source
			&& let Some(count) = active.sources.get_mut(&source)
		{
			*count -= 1;
			if *count == 0 {
				active.sources.remove(&source);
			}
		}
	}
}

/// Group IPv6 sources by routed `/64` while keeping IPv4 addresses canonical.
fn source_key(ip: IpAddr) -> IpAddr {
	match ip.to_canonical() {
		IpAddr::V4(ip) => IpAddr::V4(ip),
		IpAddr::V6(ip) => {
			let [a, b, c, d, ..] = ip.segments();
			IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
		}
	}
}

#[cfg(test)]
mod test;
