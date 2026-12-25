use crate::{Access, path};
use moq_net::{Prefix, Prefixes};
use serde::{Deserialize, Serialize};

/// The immutable ceiling on what a key may grant, embedded in its JWK.
///
/// Prefixes in `publish` and `subscribe` are relative to `root`, matching token claim
/// semantics. A key signs a token only when every prefix the token grants lies at or
/// beneath one the scope allows, in the same role; see [`allows`](Self::allows).
///
/// The scope is fixed at key generation. Widening it means minting a new key, which
/// is the point: a leaked scoped key can never be talked into signing more than it
/// already could. A key with no scope at all is unrestricted, so keys minted before
/// scopes existed keep working.
///
/// Legacy `put`/`get` scopes load as the same prefixes; a scope is always written as
/// `publish` and `subscribe`, spelled as [`Claims`] are.
#[derive(Debug, Serialize, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(try_from = "crate::wire::Object<crate::wire::Scope>", into = "crate::wire::Scope")]
#[non_exhaustive]
pub struct Scope {
	/// The root for the publish/subscribe prefixes below.
	pub root: String,

	/// Prefixes this key may grant to publishers.
	pub publish: Prefixes,

	/// Prefixes this key may grant to subscribers.
	pub subscribe: Prefixes,
}

impl Scope {
	/// A scope granting `publish` and `subscribe` beneath `root`.
	pub fn new(root: impl Into<String>, publish: impl Into<Prefixes>, subscribe: impl Into<Prefixes>) -> Self {
		Self {
			root: root.into(),
			publish: publish.into(),
			subscribe: subscribe.into(),
		}
	}

	/// Returns an error when the scope permits nothing, making the key unusable, or names
	/// a malformed root. [`Key::with_scope`](crate::Key::with_scope) also refuses a root
	/// [`Key::sign`](crate::Key::sign) would.
	pub fn validate(&self) -> crate::Result<()> {
		path::validate(&self.root)?;
		if self.publish.is_empty() && self.subscribe.is_empty() {
			return Err(crate::Error::UselessScope);
		}

		Ok(())
	}

	/// Whether every prefix `claims` grants is covered by this scope, per role.
	///
	/// Both sides are placed beneath their own root before comparing, so the same
	/// grant expressed as `root: "demo"` + `publish: ["room"]` or as
	/// `publish: ["demo/room"]` is treated identically. Coverage is by segment, so a
	/// scope of `live` does not cover `lively`, and the roles are checked
	/// independently: a publish-only scope never authorizes a subscribe grant.
	///
	/// The empty prefix covers everything beneath the scope root, so a scope of
	/// `root: "demo"` + `publish: [""]` grants publish anywhere under `demo`.
	pub fn allows(&self, claims: &Claims) -> bool {
		let covers = |granted: &Prefixes, requested: &Prefixes| {
			match (granted.rooted(&self.root), requested.rooted(&claims.root)) {
				(Ok(granted), Ok(requested)) => granted.covers(&requested),
				// A root too deep to place the prefixes beneath cannot be granted either way.
				_ => false,
			}
		};

		covers(&self.publish, &claims.publish.path) && covers(&self.subscribe, &claims.subscribe.path)
	}
}

/// The access a [`Claims`] grants at a specific path, with every prefix rebased so it
/// is relative to that path.
///
/// Produced by [`Claims::authorize`]. The empty prefix grants the path itself and
/// everything beneath it. The reference server's policy holds its anonymous and mTLS
/// rules as this pair too, authorized at `/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Permissions {
	/// Prefixes the holder may subscribe to, relative to the authorized path.
	pub subscribe: Prefixes,

	/// Prefixes the holder may publish to, relative to the authorized path.
	pub publish: Prefixes,
}

impl Permissions {
	/// Access granted as these prefix sets.
	pub fn new(publish: impl Into<Prefixes>, subscribe: impl Into<Prefixes>) -> Self {
		Self {
			publish: publish.into(),
			subscribe: subscribe.into(),
		}
	}

	/// Whether nothing is granted, which is a refusal.
	pub fn is_empty(&self) -> bool {
		self.publish.is_empty() && self.subscribe.is_empty()
	}
}

/// The payload of a token: a root, plus the publish/subscribe prefixes granted beneath it.
///
/// Build one from [`Default`] with the `with_*` setters, sign it with
/// [`Key::sign`](crate::Key::sign), and scope it to a connection with
/// [`authorize`](Self::authorize). A prefix covers its path and everything beneath it:
/// `alice` is `alice` and every broadcast under it, and the empty prefix is everything
/// under the root. A [`Prefix`] holds no wildcard: `alice/**` or `*` fails to parse.
///
/// ```no_run
/// let claims = moq_auth::Claims::default()
///     .with_root("room/123")
///     .with_publish(["alice".parse().unwrap()])
///     .with_subscribe([moq_auth::Prefix::all()]);
/// ```
///
/// Grants are written as `publish` and `subscribe`, each prefix spelled as the subtree
/// pattern a release before 0.22 reads (`alice/**`, `**`), and read back alike; any
/// other wildcard fails verification. Legacy `moq-token` claims are read too: each
/// `put`/`get` entry is the same prefix. A capped role is written as
/// `{"path": [...], "rate": bps}`, which every older verifier refuses rather than drop
/// the cap. The registered `iss` and `sub` claims are read and ignored; any other field
/// fails verification, since it might narrow the grant, and a misspelled `root` would
/// otherwise widen it.
#[derive(Debug, Serialize, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(try_from = "crate::wire::Object<crate::wire::Claims>", into = "crate::wire::Claims")]
#[non_exhaustive]
pub struct Claims {
	/// The root for the publish/subscribe prefixes below.
	/// It's mostly for compression and is optional, defaulting to the empty string.
	pub root: String,

	/// What the holder may publish, relative to the root.
	pub publish: Access,

	/// What the holder may subscribe to, relative to the root. A cap bounds what it
	/// receives from its subscriptions.
	pub subscribe: Access,

	/// The expiration time of the token as a unix timestamp (`exp`).
	pub expires: Option<kio::clock::Wall>,

	/// The issued time of the token as a unix timestamp (`iat`).
	pub issued: Option<kio::clock::Wall>,

	/// The time before which the token is refused, as a unix timestamp (`nbf`).
	/// Enforced by [`Key::verify`](crate::Key::verify).
	pub not_before: Option<kio::clock::Wall>,

	/// The token's identifier (`jti`), which its issuer may record to revoke it.
	pub id: Option<crate::TokenId>,
}

impl Claims {
	/// Set the root that the publish/subscribe prefixes are relative to.
	pub fn with_root(mut self, root: impl Into<String>) -> Self {
		self.root = root.into();
		self
	}

	/// Grant publish access to these prefixes, relative to the root, keeping any cap.
	pub fn with_publish(mut self, prefixes: impl IntoIterator<Item = Prefix>) -> Self {
		self.publish.path = prefixes.into_iter().collect();
		self
	}

	/// Grant subscribe access to these prefixes, relative to the root, keeping any cap.
	pub fn with_subscribe(mut self, prefixes: impl IntoIterator<Item = Prefix>) -> Self {
		self.subscribe.path = prefixes.into_iter().collect();
		self
	}

	/// Cap what the holder may publish, in bits per second; `None` lifts the cap.
	pub fn with_publish_rate(mut self, rate: impl Into<Option<crate::Rate>>) -> Self {
		self.publish.rate = rate.into();
		self
	}

	/// Cap what the holder may receive from its subscriptions, in bits per second; `None`
	/// lifts the cap.
	pub fn with_subscribe_rate(mut self, rate: impl Into<Option<crate::Rate>>) -> Self {
		self.subscribe.rate = rate.into();
		self
	}

	/// Expire the token at this time. Enforced by [`Key::verify`](crate::Key::verify).
	///
	/// Accepts an `Option` so a caller can pass one through without unwrapping it.
	pub fn with_expires(mut self, at: impl Into<Option<kio::clock::Wall>>) -> Self {
		self.expires = at.into();
		self
	}

	/// Record when the token was issued. Purely informational; nothing enforces it.
	///
	/// Accepts an `Option` so a caller can pass one through without unwrapping it.
	pub fn with_issued(mut self, at: impl Into<Option<kio::clock::Wall>>) -> Self {
		self.issued = at.into();
		self
	}

	/// Refuse the token before this time. Enforced by [`Key::verify`](crate::Key::verify).
	///
	/// Accepts an `Option` so a caller can pass one through without unwrapping it.
	pub fn with_not_before(mut self, at: impl Into<Option<kio::clock::Wall>>) -> Self {
		self.not_before = at.into();
		self
	}

	/// Identify the token, such as for its issuer to revoke it. Nothing invents one.
	///
	/// Accepts an `Option` so a caller can pass one through without unwrapping it.
	pub fn with_id(mut self, id: impl Into<Option<crate::TokenId>>) -> Self {
		self.id = id.into();
		self
	}

	/// Returns an error when the token grants nothing at all, making it useless.
	pub fn validate(&self) -> crate::Result<()> {
		if self.publish.path.is_empty() && self.subscribe.path.is_empty() {
			return Err(crate::Error::UselessToken);
		}

		Ok(())
	}

	/// The access these claims grant at `path`, rebased so each returned prefix is
	/// relative to `path`.
	///
	/// `path` and [`root`](Self::root) must overlap, in either direction:
	///
	/// - `path` extends the root (root `demo`, path `demo/room`), so the extra
	///   `room` narrows each prefix and drops the ones outside it.
	/// - `path` is a parent of the root (root `demo`, path ``), so `demo` is
	///   prepended to each prefix to keep it anchored where the token points.
	///
	/// Matching is segment-aware, so a root of `foo` does not cover `foobar`.
	/// Slashes at the boundaries are implicit: `/demo/` and `demo` are the same path.
	///
	/// Returns [`Error::RootMismatch`](crate::Error::RootMismatch) when the two don't
	/// overlap, and [`Error::NoAccess`](crate::Error::NoAccess) when they do but every
	/// prefix falls outside `path`.
	///
	/// This is authorization only. Verify the signature first with
	/// [`Key::verify`](crate::Key::verify), which is where expiry is enforced.
	pub fn authorize(&self, path: &str) -> crate::Result<Permissions> {
		let path = path::normalize(path);
		let root = path::normalize(&self.root);

		// Exactly one of these is non-empty: `suffix` is how far the path reaches
		// past the root, `prefix` is how far the root reaches past the path.
		let (suffix, prefix) = if let Some(suffix) = path::strip_prefix(&path, &root) {
			(suffix, "")
		} else if let Some(prefix) = path::strip_prefix(&root, &path) {
			("", prefix)
		} else {
			return Err(crate::Error::RootMismatch(path));
		};

		let scope = |prefixes: &Prefixes| -> crate::Result<Prefixes> {
			if prefix.is_empty() {
				// The path reaches into the grant; keep what each prefix covers below it.
				Ok(prefixes.rebase(suffix))
			} else {
				// The grant sits below the path; name it from there.
				Ok(prefixes.rooted(prefix)?)
			}
		};

		let permissions = Permissions {
			subscribe: scope(&self.subscribe.path)?,
			publish: scope(&self.publish.path)?,
		};

		if permissions.subscribe.is_empty() && permissions.publish.is_empty() {
			return Err(crate::Error::NoAccess(path));
		}

		Ok(permissions)
	}
}

#[cfg(test)]
mod algebra;

#[cfg(test)]
mod tests;
