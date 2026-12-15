//! The refusal an auth server or embedded decider answers.

use serde::{Deserialize, Serialize};

/// A bounded reason an admission decider refuses a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
// Explicit discriminants keep existing `as` values: `#[serde(other)]` must stay last.
pub enum Reason {
	/// The credential does not allow the requested access.
	Forbidden = 0,
	/// The verified credential has expired.
	Expired = 1,
	/// The credential could not be parsed, so presenting it again fails the same way.
	Malformed = 3,
	/// The decider refused the credential or session.
	#[default]
	#[serde(other)]
	Refused = 2,
}

impl std::fmt::Display for Reason {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Refused => "refused",
			Self::Forbidden => "forbidden",
			Self::Expired => "expired",
			Self::Malformed => "malformed",
		})
	}
}

#[cfg(feature = "client")]
impl Reason {
	/// The reason a lease ends with when a re-check answers this refusal.
	pub(crate) fn lease(self) -> crate::lease::Reason {
		match self {
			Self::Forbidden => crate::lease::Reason::Forbidden,
			Self::Expired => crate::lease::Reason::Expired,
			Self::Malformed | Self::Refused => crate::lease::Reason::Refused,
		}
	}
}

/// A refusal's reason and optional attribution, returned as JSON with HTTP 403.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("the admission decider refused the session: {reason}")]
#[non_exhaustive]
pub struct Refusal {
	/// Why admission was refused; unknown JSON reasons read as `refused`.
	pub reason: Reason,
	/// A root named by a verified credential, never an unverified request path. A body's root
	/// reads normalized (`/rooms/123/` as `rooms/123`), and one no path can spell reads as
	/// absent, keeping the reason and tier.
	#[serde(default, deserialize_with = "root")]
	pub root: Option<String>,
	/// The tier resolved by the decider; absent uses the default tier. A body naming a
	/// tier that [`tier::validate`](crate::tier::validate) refuses does not parse.
	#[serde(default, deserialize_with = "tier")]
	pub tier: Option<String>,
}

fn root<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
	let root = Option::<String>::deserialize(deserializer)?;
	// Attribution only: a server may copy a legacy token's root as the token spelled it, and
	// refusing the whole body for it would lose the reason the relay acts on.
	Ok(root
		.map(|root| crate::path::normalize(&root))
		.filter(|root| crate::path::validate(root).is_ok()))
}

fn tier<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
	let tier = Option::<String>::deserialize(deserializer)?;
	if let Some(tier) = &tier {
		crate::tier::validate(tier).map_err(serde::de::Error::custom)?;
	}
	Ok(tier)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parsing_refuses_a_tier_a_metrics_label_would_escape() {
		for tier in ["a\"b", "a\\b", "a\nb"] {
			let body = serde_json::json!({"reason": "expired", "tier": tier});
			assert!(serde_json::from_value::<Refusal>(body).is_err(), "{tier:?}");
		}
		let parsed: Refusal = serde_json::from_value(serde_json::json!({"reason": "expired"})).unwrap();
		assert_eq!(parsed.tier, None);
		let parsed: Refusal =
			serde_json::from_value(serde_json::json!({"reason": "expired", "tier": "region/sjc"})).unwrap();
		assert_eq!(parsed.tier.as_deref(), Some("region/sjc"));
	}

	#[test]
	fn parsing_normalizes_a_root_and_drops_one_no_path_can_spell() {
		let parse = |root: &str| {
			let body = serde_json::json!({"reason": "expired", "root": root, "tier": "edge"});
			let parsed: Refusal = serde_json::from_value(body).unwrap();
			assert_eq!(parsed.reason, Reason::Expired, "{root:?}");
			assert_eq!(parsed.tier.as_deref(), Some("edge"), "{root:?}");
			parsed.root
		};
		assert_eq!(parse("tenant/room").as_deref(), Some("tenant/room"));
		for root in ["/tenant/room/", "tenant//room"] {
			assert_eq!(parse(root).as_deref(), Some("tenant/room"), "{root:?}");
		}
		assert_eq!(parse("a\\b"), None);
		assert_eq!(parse(&"a".repeat(4097)), None);
	}
}
