//! Prefix-scoped authorization grants and opaque credential tokens.

use crate::Prefixes;

/// What a peer lets this side do, in this side's own paths.
///
/// The paths are relative to the session's root, the same paths the session
/// announces and subscribes with. Each is a set of prefixes, each covering its whole
/// subtree: the empty prefix grants everything. `Grant::default()` grants nothing; set
/// the fields on it to grant more.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Grant {
	/// The paths this side may publish to the peer.
	pub publish: Prefixes,
	/// The paths this side may subscribe to from the peer.
	pub subscribe: Prefixes,
	/// The wall-clock time the grant ends at, or `None` for never. Holding the grant does not
	/// enforce it: whoever issued it revokes it at this time, unless the protocol carrying it
	/// lapses it on its own (as a moq-transport route token's grant does).
	pub expires: Option<kio::clock::Wall>,
}

impl Grant {
	/// A grant of everything that never expires.
	pub fn all() -> Self {
		Self {
			publish: Prefixes::all(),
			subscribe: Prefixes::all(),
			expires: None,
		}
	}

	/// The paths any of `grants` allows, lapsing at the earliest expiry, which is when
	/// the union next shrinks. Reduced once over all of them, not pairwise.
	pub fn union<'a>(grants: impl IntoIterator<Item = &'a Self>) -> Self {
		let mut publish = Vec::new();
		let mut subscribe = Vec::new();
		let mut expires = None;
		for grant in grants {
			publish.extend(grant.publish.iter().cloned());
			subscribe.extend(grant.subscribe.iter().cloned());
			expires = earliest(expires, grant.expires);
		}
		Self {
			publish: publish.into_iter().collect(),
			subscribe: subscribe.into_iter().collect(),
			expires,
		}
	}

	/// The paths both grants allow, lapsing at the earlier expiry.
	pub fn intersect(&self, other: &Self) -> Self {
		Self {
			publish: self.publish.intersect(&other.publish),
			subscribe: self.subscribe.intersect(&other.subscribe),
			expires: earliest(self.expires, other.expires),
		}
	}
}

/// The earlier of two optional expiries, where `None` is never.
fn earliest(a: Option<kio::clock::Wall>, b: Option<kio::clock::Wall>) -> Option<kio::clock::Wall> {
	match (a, b) {
		(Some(a), Some(b)) => Some(a.min(b)),
		(a, b) => a.or(b),
	}
}

/// A credential to present when dialing, such as a JWT.
///
/// Its `Debug` shows only the length, so a dumped config never leaks it.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Token(String);

impl Token {
	/// The credential itself.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl std::fmt::Debug for Token {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Token(<{} bytes>)", self.0.len())
	}
}

impl std::str::FromStr for Token {
	type Err = EmptyToken;

	fn from_str(token: &str) -> Result<Self, Self::Err> {
		Self::try_from(token.to_string())
	}
}

impl TryFrom<String> for Token {
	type Error = EmptyToken;

	fn try_from(token: String) -> Result<Self, Self::Error> {
		match token.is_empty() {
			true => Err(EmptyToken),
			false => Ok(Self(token)),
		}
	}
}

impl From<Token> for String {
	fn from(token: Token) -> Self {
		token.0
	}
}

/// An empty token, which presents no credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a token cannot be empty")]
#[non_exhaustive]
pub struct EmptyToken;
