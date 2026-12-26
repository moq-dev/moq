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
	/// The credential or address is at its limit of live sessions, so a later attempt may be admitted.
	Limit = 4,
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
			Self::Limit => "limit",
		})
	}
}

impl Reason {
	/// The reason a lease ends with when a re-check answers this refusal.
	pub(crate) fn lease(self) -> crate::lease::Reason {
		match self {
			Self::Forbidden => crate::lease::Reason::Forbidden,
			Self::Expired => crate::lease::Reason::Expired,
			Self::Malformed | Self::Limit | Self::Refused => crate::lease::Reason::Refused,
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
	/// The application's name for the refusal. An invalid detail is ignored,
	/// preserving the reason.
	#[serde(default, deserialize_with = "detail")]
	pub detail: Option<Detail>,
}

/// An application's name for why it refused: 1 to 32 of `a-z`, `0-9`, `_`, and `-`.
///
/// Bounded so it can never carry prose or a credential, only a key an embedder recognizes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Detail(String);

impl Detail {
	/// The longest detail, in bytes.
	pub const MAX: usize = 32;

	/// Refuse a detail that is empty, longer than [`Self::MAX`], or spells anything but
	/// `a-z`, `0-9`, `_`, and `-`.
	pub fn new(detail: impl Into<String>) -> crate::Result<Self> {
		let detail = detail.into();
		let valid = (1..=Self::MAX).contains(&detail.len())
			&& detail
				.bytes()
				.all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'));
		match valid {
			true => Ok(Self(detail)),
			false => Err(crate::Error::InvalidDetail(detail)),
		}
	}

	/// The detail as spelled.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl std::fmt::Display for Detail {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.0)
	}
}

impl std::str::FromStr for Detail {
	type Err = crate::Error;

	fn from_str(detail: &str) -> crate::Result<Self> {
		Self::new(detail)
	}
}

impl TryFrom<String> for Detail {
	type Error = crate::Error;

	fn try_from(detail: String) -> crate::Result<Self> {
		Self::new(detail)
	}
}

impl From<Detail> for String {
	fn from(detail: Detail) -> Self {
		detail.0
	}
}

fn root<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
	let root = Option::<String>::deserialize(deserializer)?;
	// Attribution only: a server may copy a legacy token's root as the token spelled it, and
	// refusing the whole body for it would lose the reason the relay acts on.
	Ok(root
		.map(|root| crate::path::normalize(&root))
		.filter(|root| crate::path::validate(root).is_ok()))
}

fn detail<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Detail>, D::Error> {
	// Attribution only, like the root: a detail this reader refuses costs the detail, never
	// the reason the relay acts on.
	let detail = Option::<serde_json::Value>::deserialize(deserializer)?;
	Ok(detail.and_then(|detail| serde_json::from_value(detail).ok()))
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

	#[test]
	fn parsing_drops_an_invalid_detail_and_keeps_the_reason() {
		let parse = |detail: serde_json::Value| {
			let body = serde_json::json!({"reason": "forbidden", "detail": detail, "tier": "edge"});
			let parsed: Refusal = serde_json::from_value(body).unwrap();
			assert_eq!(parsed.reason, Reason::Forbidden, "{detail}");
			assert_eq!(parsed.tier.as_deref(), Some("edge"), "{detail}");
			parsed.detail.map(String::from)
		};
		assert_eq!(parse("quota_exceeded".into()).as_deref(), Some("quota_exceeded"));
		assert_eq!(parse(serde_json::Value::Null), None);
		for detail in [serde_json::json!("Quota"), serde_json::json!(""), serde_json::json!(42)] {
			assert_eq!(parse(detail.clone()), None, "{detail}");
		}
		let parsed: Refusal = serde_json::from_value(serde_json::json!({"reason": "forbidden"})).unwrap();
		assert_eq!(parsed.detail, None);
	}

	#[test]
	fn a_limit_round_trips_and_an_unknown_reason_reads_as_refused() {
		let refusal = Refusal {
			reason: Reason::Limit,
			..Default::default()
		};
		let body = serde_json::to_value(&refusal).unwrap();
		assert_eq!(body, serde_json::json!({"reason": "limit"}));
		assert_eq!(serde_json::from_value::<Refusal>(body).unwrap(), refusal);
		assert_eq!(Reason::Limit.to_string(), "limit");

		let future: Refusal = serde_json::from_value(serde_json::json!({"reason": "future"})).unwrap();
		assert_eq!(future.reason, Reason::Refused);
	}

	#[test]
	fn a_refusal_round_trips_its_detail() {
		let refusal = Refusal {
			reason: Reason::Forbidden,
			detail: Some(Detail::new("plan-limit").unwrap()),
			..Default::default()
		};
		let body = serde_json::to_value(&refusal).unwrap();
		assert_eq!(body, serde_json::json!({"reason": "forbidden", "detail": "plan-limit"}));
		assert_eq!(serde_json::from_value::<Refusal>(body).unwrap(), refusal);
	}
}
