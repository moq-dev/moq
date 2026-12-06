//! The bitrate caps a grant puts on a session, and the transport that holds it to them.

use std::{num::NonZeroU64, sync::Arc};

use moq_auth::{Grant, Rate};
use moq_net::bandwidth::{Cap, Limit};

/// Why a capped grant is refused: nothing under the session would hold it to the cap.
pub(crate) const UNENFORCED: &str = "this transport cannot enforce bitrate caps";

/// What a session may publish and what it may receive for its subscriptions, each
/// uncapped when `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Caps {
	pub publish: Option<Rate>,
	pub subscribe: Option<Rate>,
}

impl Caps {
	/// The caps one grant names.
	pub fn of(grant: &Grant) -> Self {
		Self {
			publish: grant.publish.rate,
			subscribe: grant.subscribe.rate,
		}
	}

	/// The caps of a union of grants, matching the union's permissive meaning: each
	/// direction takes the highest cap among the grants that cap it, and a grant that
	/// gives the direction paths without a cap lifts it. A grant naming neither has no say.
	pub fn union<'a>(grants: impl IntoIterator<Item = &'a Grant> + Clone) -> Self {
		// Each role as its cap and whether it reaches any path.
		fn highest(roles: impl Iterator<Item = (Option<Rate>, bool)>) -> Option<Rate> {
			let mut highest = None;
			for (rate, reaches) in roles {
				match rate {
					Some(rate) => highest = highest.max(Some(rate)),
					None if reaches => return None,
					None => {}
				}
			}
			highest
		}
		Self {
			publish: highest(
				(grants.clone().into_iter()).map(|grant| (grant.publish.rate, !grant.publish.path.is_empty())),
			),
			subscribe: highest(
				(grants.into_iter()).map(|grant| (grant.subscribe.rate, !grant.subscribe.path.is_empty())),
			),
		}
	}

	/// Whether either direction is capped.
	pub fn is_capped(&self) -> bool {
		self.publish.is_some() || self.subscribe.is_some()
	}

	/// The QUIC limits that hold a connection to these caps: the relay receives what the
	/// session publishes and sends what it subscribes to, in bytes rather than bits.
	pub fn limits(&self) -> kuic::Limits {
		let rate = |cap: Option<Rate>| match cap {
			None => kuic::Rate::Unlimited,
			Some(rate) => {
				kuic::Rate::BytesPerSecond(NonZeroU64::new(rate.as_bps().div_ceil(8)).expect("a positive rate"))
			}
		};
		let mut limits = kuic::Limits::default();
		limits.receive_rate = Some(rate(self.publish));
		limits.send_rate = Some(rate(self.subscribe));
		limits
	}
}

impl std::fmt::Display for Caps {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let cap = |rate: Option<Rate>| rate.map_or_else(|| "uncapped".to_string(), |rate| rate.to_string());
		write!(f, "publish {}, subscribe {}", cap(self.publish), cap(self.subscribe))
	}
}

/// The bitrate limits a gateway enforces on a session.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Limits {
	/// The receive limit driven by an ingest gateway, or `None` if unsupported.
	pub publish: Option<Limit>,
	/// The send limit driven by an egress gateway, or `None` if unsupported.
	pub subscribe: Option<Limit>,
}

/// Applies a session's caps to the transport carrying it.
#[derive(Clone)]
pub(crate) enum Pacer {
	Native(Arc<dyn Fn(Caps) + Send + Sync>),
	Gateway(Limits),
}

impl Pacer {
	/// Pace a live connection by calling `apply` with each new set of caps.
	pub(crate) fn new(apply: impl Fn(Caps) + Send + Sync + 'static) -> Self {
		Self::Native(Arc::new(apply))
	}

	/// Whether every cap named by the grant has an enforcer.
	pub(crate) fn supports(pacer: Option<&Self>, caps: Caps) -> bool {
		match pacer {
			None => !caps.is_capped(),
			Some(Self::Native(_)) => true,
			Some(Self::Gateway(limits)) => {
				(caps.publish.is_none() || limits.publish.is_some())
					&& (caps.subscribe.is_none() || limits.subscribe.is_some())
			}
		}
	}

	/// Hold the connection to `caps` from now on.
	pub(crate) fn pace(&self, caps: Caps) {
		let cap = |rate: Rate| Cap::new(moq_net::bandwidth::Rate::from_bps(rate.as_bps()));
		match self {
			Self::Native(apply) => apply(caps),
			Self::Gateway(limits) => {
				if let Some(limit) = &limits.publish {
					limit.set(caps.publish.map(cap));
				}
				if let Some(limit) = &limits.subscribe {
					limit.set(caps.subscribe.map(cap));
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn rate(bps: u64) -> Option<Rate> {
		Some(Rate::from_bps(bps).unwrap())
	}

	fn grant(publish: &[&str], publish_rate: Option<Rate>, subscribe: &[&str], subscribe_rate: Option<Rate>) -> Grant {
		let prefixes = |texts: &[&str]| {
			texts
				.iter()
				.map(|text| text.parse().unwrap())
				.collect::<moq_auth::Prefixes>()
		};
		let mut grant = Grant::new(prefixes(publish), prefixes(subscribe));
		grant.publish.rate = publish_rate;
		grant.subscribe.rate = subscribe_rate;
		grant
	}

	#[test]
	fn a_union_takes_the_highest_cap_and_an_uncapped_grant_lifts_it() {
		let low = grant(&["a"], rate(1_000), &[""], rate(8_000));
		let high = grant(&["b"], rate(2_000), &[""], rate(4_000));
		let caps = Caps::union([&low, &high]);
		assert_eq!(
			caps,
			Caps {
				publish: rate(2_000),
				subscribe: rate(8_000)
			}
		);

		let uncapped = grant(&["c"], None, &[], None);
		let caps = Caps::union([&low, &high, &uncapped]);
		assert_eq!(
			caps,
			Caps {
				publish: None,
				subscribe: rate(8_000)
			},
			"only the direction it grants"
		);

		let silent = grant(&[], None, &["d"], rate(16_000));
		assert_eq!(
			Caps::union([&low, &silent]),
			Caps {
				publish: rate(1_000),
				subscribe: rate(16_000)
			}
		);
		assert_eq!(Caps::union([]), Caps::default());
	}

	#[test]
	fn limits_convert_bits_to_bytes_rounding_up() {
		let caps = Caps {
			publish: rate(8_000_001),
			subscribe: None,
		};
		let limits = caps.limits();
		assert_eq!(
			limits.receive_rate,
			Some(kuic::Rate::BytesPerSecond(NonZeroU64::new(1_000_001).unwrap()))
		);
		assert_eq!(limits.send_rate, Some(kuic::Rate::Unlimited));
		let one = Caps {
			publish: None,
			subscribe: rate(1),
		}
		.limits();
		assert_eq!(one.send_rate, Some(kuic::Rate::BytesPerSecond(NonZeroU64::MIN)));
	}
}
