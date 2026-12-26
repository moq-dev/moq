//! Prefix-scoped authorization grants and opaque credential tokens.

use crate::Prefixes;

/// What a peer lets this side do, in this side's own paths.
///
/// The paths are relative to the session's root, the same paths the session
/// announces and subscribes with. Each is a set of prefixes, each covering its whole
/// subtree: the empty prefix grants everything. Every verb stands alone and implies no other.
/// `Grant::default()` grants nothing; set the fields on it, or chain the `with_*` builders, to
/// grant more.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Grant {
	/// The paths this side may publish to the peer.
	pub publish: Prefixes,
	/// The paths this side may subscribe to from the peer.
	pub subscribe: Prefixes,
	/// The paths this side may dial a 1:1 tunnel to through the peer. A MoQ session neither
	/// carries nor enforces it.
	pub dial: Prefixes,
	/// The paths this side may accept 1:1 tunnels at from the peer. A MoQ session neither
	/// carries nor enforces it.
	pub accept: Prefixes,
	/// The paths this side may push tracks to through the peer, and hear who listens at. A MoQ
	/// session neither carries nor enforces it.
	pub push: Prefixes,
	/// The paths this side may listen at for tracks pushed through the peer. A MoQ session neither
	/// carries nor enforces it.
	pub listen: Prefixes,
	/// The wall-clock time the grant ends at, or `None` for never. Holding the grant does not
	/// enforce it: whoever issued it revokes it at this time, unless the protocol carrying it
	/// lapses it on its own (as a moq-transport route token's grant does).
	pub expires: Option<kio::clock::Wall>,
}

impl Grant {
	/// A grant of every verb on every path that never expires.
	pub fn all() -> Self {
		Self {
			publish: Prefixes::all(),
			subscribe: Prefixes::all(),
			dial: Prefixes::all(),
			accept: Prefixes::all(),
			push: Prefixes::all(),
			listen: Prefixes::all(),
			expires: None,
		}
	}

	/// A grant to publish and subscribe on every path, with no tunnel or push rights, that never expires.
	pub fn moq() -> Self {
		Self::default()
			.with_publish(Prefixes::all())
			.with_subscribe(Prefixes::all())
	}

	/// A grant to dial and accept tunnels on every path, with no MoQ rights, that never expires.
	pub fn tunnel() -> Self {
		Self::default().with_dial(Prefixes::all()).with_accept(Prefixes::all())
	}

	/// Replace the paths this side may publish.
	pub fn with_publish(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.publish = prefixes.into();
		self
	}

	/// Replace the paths this side may subscribe to.
	pub fn with_subscribe(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.subscribe = prefixes.into();
		self
	}

	/// Replace the paths this side may dial a tunnel to.
	pub fn with_dial(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.dial = prefixes.into();
		self
	}

	/// Replace the paths this side may accept tunnels at.
	pub fn with_accept(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.accept = prefixes.into();
		self
	}

	/// Replace the paths this side may push tracks to.
	pub fn with_push(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.push = prefixes.into();
		self
	}

	/// Replace the paths this side may listen at for pushed tracks.
	pub fn with_listen(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.listen = prefixes.into();
		self
	}

	/// End the grant at `expires`; `None` lifts the expiry.
	pub fn with_expires(mut self, expires: impl Into<Option<kio::clock::Wall>>) -> Self {
		self.expires = expires.into();
		self
	}

	/// The paths any of `grants` allows, each verb on its own, lapsing at the earliest expiry,
	/// which is when the union next shrinks. Reduced once over all of them, not pairwise.
	pub fn union<'a>(grants: impl IntoIterator<Item = &'a Self>) -> Self {
		let mut publish = Vec::new();
		let mut subscribe = Vec::new();
		let mut dial = Vec::new();
		let mut accept = Vec::new();
		let mut push = Vec::new();
		let mut listen = Vec::new();
		let mut expires = None;
		for grant in grants {
			publish.extend(grant.publish.iter().cloned());
			subscribe.extend(grant.subscribe.iter().cloned());
			dial.extend(grant.dial.iter().cloned());
			accept.extend(grant.accept.iter().cloned());
			push.extend(grant.push.iter().cloned());
			listen.extend(grant.listen.iter().cloned());
			expires = earliest(expires, grant.expires);
		}
		Self {
			publish: publish.into_iter().collect(),
			subscribe: subscribe.into_iter().collect(),
			dial: dial.into_iter().collect(),
			accept: accept.into_iter().collect(),
			push: push.into_iter().collect(),
			listen: listen.into_iter().collect(),
			expires,
		}
	}

	/// The paths both grants allow, each verb on its own, lapsing at the earlier expiry.
	pub fn intersect(&self, other: &Self) -> Self {
		Self {
			publish: self.publish.intersect(&other.publish),
			subscribe: self.subscribe.intersect(&other.subscribe),
			dial: self.dial.intersect(&other.dial),
			accept: self.accept.intersect(&other.accept),
			push: self.push.intersect(&other.push),
			listen: self.listen.intersect(&other.listen),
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

#[cfg(test)]
mod tests;
