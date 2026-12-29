//! Relay refusal collection, shared with published stats when enabled.

use crate::auth;
pub(crate) use moq_net::stats::RefusalKind;
use moq_net::{
	Path,
	stats::{Registry, Tier},
};

/// The dialed path without its credential: LAN membership puts the proof in the path
/// itself, even on failed admission.
pub(crate) fn dialed(request: &moq_auth::Request) -> &str {
	if crate::cluster::Cluster::is_lan_path(&request.path) {
		"/.cluster"
	} else {
		&request.path
	}
}

pub(crate) fn endpoint(request: &moq_auth::Request) -> moq_net::stats::Endpoint {
	moq_net::stats::Endpoint::new(dialed(request), request.transport.as_str())
}

impl From<&auth::Error> for RefusalKind {
	// Exhaustive on purpose: a new `auth::Error` variant must pick its reason here.
	fn from(err: &auth::Error) -> Self {
		match err {
			auth::Error::Refused(refusal) => match refusal.reason {
				moq_auth::refusal::Reason::Forbidden => RefusalKind::Forbidden,
				moq_auth::refusal::Reason::Expired => RefusalKind::Expired,
				moq_auth::refusal::Reason::Limit => RefusalKind::Limit,
				_ => RefusalKind::Refused,
			},
			auth::Error::Unavailable(_) => RefusalKind::Unavailable,
			auth::Error::Forbidden(_) | auth::Error::Unenforced { .. } => RefusalKind::Forbidden,
			auth::Error::Request(_) => RefusalKind::Request,
		}
	}
}

/// The shared registry when collection is enabled, otherwise a private one that
/// keeps only the totals.
#[derive(Clone)]
pub(crate) struct Refusals {
	registry: Registry,
}

impl Default for Refusals {
	fn default() -> Self {
		Self {
			registry: Registry::aggregate(Default::default()),
		}
	}
}

impl Refusals {
	pub(crate) fn new(registry: &Registry) -> Self {
		if registry.is_enabled() {
			Self {
				registry: registry.clone(),
			}
		} else {
			Self::default()
		}
	}
	pub(crate) fn record(&self, reason: RefusalKind, request: &moq_auth::Request) {
		self.registry
			.tier(Tier::default())
			.refuse(moq_net::stats::Refusal::new(Path::empty(), reason).with_endpoint(endpoint(request)));
	}
	pub(crate) fn record_auth(&self, err: &auth::Error, request: &moq_auth::Request) {
		// The decider's root, or a refused grant's own label, names the stats entry.
		let (tier, label) = match err {
			auth::Error::Refused(refusal) => (&refusal.tier, &refusal.root),
			auth::Error::Unenforced { tier, label, .. } => (tier, label),
			_ => return self.record(err.into(), request),
		};
		// A refusal must not spend a slot needed for a later grant. An unknown tier
		// counts under the default, keeping the decider's label.
		let tier = crate::configured_tier(tier.clone()).unwrap_or_default();
		let label = label
			.as_deref()
			.and_then(|label| Path::new(label).ok())
			.unwrap_or_default();
		self.registry
			.refusal_tier(tier)
			.refuse(moq_net::stats::Refusal::new(label, err.into()).with_endpoint(endpoint(request)));
	}
	#[cfg(all(feature = "web", feature = "metrics"))]
	pub(crate) fn snapshot(&self) -> moq_net::stats::Refusals {
		let mut counts = moq_net::stats::Refusals::default();
		for (_, presence) in self.registry.snapshot().sessions() {
			counts.add(presence.sessions_refused);
		}
		counts
	}
	#[cfg(test)]
	pub(crate) fn count(&self, reason: RefusalKind) -> u64 {
		self.snapshot().count(reason)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn typed_refusals_keep_only_decider_attribution() {
		let registry = Registry::new(Default::default());
		registry.try_tier(Tier::new(Path::from_static("edge"))).unwrap();
		let refusals = Refusals::new(&registry);
		let request = moq_auth::Request::new("test", moq_auth::Transport::Quic, "/");
		for reason in [
			moq_auth::refusal::Reason::Refused,
			moq_auth::refusal::Reason::Forbidden,
			moq_auth::refusal::Reason::Expired,
			moq_auth::refusal::Reason::Limit,
		] {
			for root in [None, Some("tenant/a"), Some("tenant/b")] {
				for tier in [None, Some("edge")] {
					let mut refusal = moq_auth::Refusal::default();
					refusal.reason = reason;
					refusal.root = root.map(str::to_owned);
					refusal.tier = tier.map(str::to_owned);
					let error = auth::Error::Refused(refusal);
					refusals.record_auth(&error, &request);
					refusals.record_auth(&error, &request);
				}
			}
		}
		let mut report = moq_net::stats::Report::default();
		registry.report(&mut report, moq_net::clock::Instant::now());
		assert_eq!(report.sessions.len(), 6);
		for entry in &report.sessions {
			assert!(entry.closed);
			assert!(["", "tenant/a", "tenant/b"].contains(&entry.label.as_str()));
			assert!(["", "edge"].contains(&entry.tier.as_str()));
			let presence = &entry.presence;
			assert_eq!(presence.sessions_started, 0);
			assert_eq!(presence.sessions_refused.refused, 2);
			assert_eq!(presence.sessions_refused.forbidden, 2);
			assert_eq!(presence.sessions_refused.expired, 2);
			assert_eq!(presence.sessions_refused.limit, 2);
		}
		registry.report(&mut report, moq_net::clock::Instant::now());
		assert!(report.sessions.is_empty());
		assert_eq!(refusals.count(RefusalKind::Expired), 12);
		assert_eq!(refusals.count(RefusalKind::Limit), 12);
	}

	#[test]
	fn refusals_never_reserve_tiers() {
		let mut config = moq_net::stats::Config::new();
		config.max_tiers = 1;
		let registry = Registry::new(config);
		let refusals = Refusals::new(&registry);
		let request = moq_auth::Request::new("test", moq_auth::Transport::Quic, "/");
		for tier in ["before", "after", "edge"] {
			let mut refusal = moq_auth::Refusal::default();
			refusal.tier = Some(tier.into());
			refusals.record_auth(&auth::Error::Refused(refusal), &request);
			registry.try_tier(Tier::new(Path::from_static("edge"))).unwrap();
		}
		let rows = registry.snapshot().sessions();
		assert_eq!(rows.len(), 2);
		assert_eq!(rows[0].0.as_str(), "");
		assert_eq!(rows[0].1.sessions_refused.refused, 2);
		assert_eq!(rows[1].0.as_str(), "edge");
		assert_eq!(rows[1].1.sessions_refused.refused, 1);
	}

	/// Nothing prunes a private registry, so it keeps one entry whatever names
	/// the deciders send.
	#[test]
	fn private_refusals_stay_bounded() {
		let refusals = Refusals::default();
		for index in 0..64 {
			let mut refusal = moq_auth::Refusal::default();
			refusal.root = Some(format!("tenant-{index}"));
			refusal.tier = Some(format!("tier-{index}"));
			refusals.record_auth(
				&auth::Error::Refused(refusal),
				&moq_auth::Request::new("test", moq_auth::Transport::Quic, "/"),
			);
		}
		assert_eq!(refusals.registry.snapshot().sessions().len(), 1);
		assert_eq!(refusals.count(RefusalKind::Refused), 64);
	}
}
