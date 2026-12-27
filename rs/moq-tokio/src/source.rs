//! Bounds the concurrent work peers can hold, in total and per network source.
//!
//! Public only for `moq-relay`, via the private `_relay` feature.

use std::{
	collections::{HashMap, hash_map::Entry},
	hash::Hash,
	net::{IpAddr, Ipv6Addr},
	sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// How many connections one stream listener holds before their handshakes end, as many as a
/// public QUIC listener's backlog holds.
const MAX_PRE_HANDSHAKE: usize = 1024;

/// How many of [`MAX_PRE_HANDSHAKE`] one source may hold.
const MAX_PRE_HANDSHAKE_PER_SOURCE: usize = 32;

/// How many of [`MAX_PRE_HANDSHAKE`] one IPv6 `/48` may hold.
const MAX_PRE_HANDSHAKE_PER_SITE: usize = 128;

/// Admits work until the total, or one source's or site's share of it, is in flight.
///
/// A source is an IPv4 address or an IPv6 `/64`. A site is an IPv6 `/48`, which one host may be
/// routed whole and so hold 65,536 sources; IPv4 has none. Clones share one budget.
#[derive(Clone, Debug)]
pub struct Limit(Arc<Inner>);

#[derive(Debug)]
struct Inner {
	total: Option<usize>,
	per_source: Option<usize>,
	per_site: Option<usize>,
	active: Mutex<Active>,
}

#[derive(Debug, Default)]
struct Active {
	total: usize,
	/// Only sources holding a [`Permit`], so this is bounded by the work in flight.
	sources: HashMap<IpAddr, usize>,
	/// Only sites holding a [`Permit`], and none unless [`Inner::per_site`] bounds them.
	sites: HashMap<Site, usize>,
}

/// The top 48 bits of an IPv6 address.
type Site = [u16; 3];

impl Limit {
	/// Admit `total` at once, `per_source` from any one source, and `per_site` from any one
	/// site, each `None` for any number.
	pub fn new(total: Option<usize>, per_source: Option<usize>, per_site: Option<usize>) -> Self {
		Self(Arc::new(Inner {
			total,
			per_source,
			per_site,
			active: Default::default(),
		}))
	}

	/// The bound on the connections one stream listener has accepted whose handshakes have
	/// not finished.
	pub fn pre_handshake() -> Self {
		Self::new(
			Some(MAX_PRE_HANDSHAKE),
			Some(MAX_PRE_HANDSHAKE_PER_SOURCE),
			Some(MAX_PRE_HANDSHAKE_PER_SITE),
		)
	}

	/// [`Self::pre_handshake`] without a share per source or site, for a listener whose clients may all
	/// reach it from one address.
	#[cfg(any(unix, feature = "_relay"))]
	pub fn pre_handshake_shared() -> Self {
		Self::new(Some(MAX_PRE_HANDSHAKE), None, None)
	}

	/// Hold a place until the returned permit drops. A peer with no address, as on a Unix
	/// socket, counts toward the total alone.
	pub fn enter(&self, source: Option<IpAddr>) -> Result<Permit, Full> {
		let source = source.map(source_key);
		let site = self.0.per_site.and(source).and_then(site_key);
		let mut active = self.0.lock();
		if let (Some(source), Some(per_source)) = (source, self.0.per_source)
			&& active.sources.get(&source).copied().unwrap_or_default() >= per_source
		{
			return Err(Full::Source);
		}
		if let (Some(site), Some(per_site)) = (site, self.0.per_site)
			&& active.sites.get(&site).copied().unwrap_or_default() >= per_site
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
		if let Some(site) = site {
			*active.sites.entry(site).or_default() += 1;
		}
		Ok(Permit {
			limit: self.clone(),
			source,
			site,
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
	/// This source, or the site it is in, holds its whole share.
	#[error("too many in flight from one source")]
	Source,
}

/// A place in a [`Limit`], released on drop.
#[derive(Debug)]
#[must_use = "dropping the permit releases its place"]
pub struct Permit {
	limit: Limit,
	source: Option<IpAddr>,
	site: Option<Site>,
}

impl Drop for Permit {
	fn drop(&mut self) {
		let mut active = self.limit.0.lock();
		active.total -= 1;
		if let Some(source) = self.source {
			release(&mut active.sources, source);
		}
		if let Some(site) = self.site {
			release(&mut active.sites, site);
		}
	}
}

/// Give back one of the places `key` holds, forgetting it with the last.
fn release<K: Eq + Hash>(held: &mut HashMap<K, usize>, key: K) {
	if let Entry::Occupied(mut count) = held.entry(key) {
		*count.get_mut() -= 1;
		if *count.get() == 0 {
			count.remove();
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

/// The site of a [`source_key`], or `None` for IPv4.
fn site_key(source: IpAddr) -> Option<Site> {
	match source {
		IpAddr::V4(_) => None,
		IpAddr::V6(ip) => {
			let [a, b, c, ..] = ip.segments();
			Some([a, b, c])
		}
	}
}

#[cfg(test)]
mod test;
