//! The reference auth server: the policy a relay used to hold, answering the contract.
//!
//! [`Policy`] decides a [`Request`] the way `--auth-key`, `--auth-key-dir`, and
//! `--auth-public` did on the relay, plus an explicit grant for mTLS peers, rules
//! scoping particular certificates, and live session caps. Its anonymous and mTLS rules are rooted at `/`, like a token with an
//! empty root, and authorized at the dialed path the same way. [`Server`] serves it
//! on a TCP or unix listener as `POST /`. `moq auth serve` is the CLI; the relay's
//! tests run against it in process.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use kio::clock::Instant;

use crate::{Access, Event, Grant, KeyId, Link, Permissions, Prefixes, Request, Token, VerifyingKey, VerifyingSet};

/// Where the signing keys a `jwt` is verified against come from.
///
/// A file-backed source is parsed once and re-read when its modification time or
/// size changes, so a rotated file takes effect without a restart. [`Keys::Loaded`]
/// never touches the disk.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Keys {
	/// One key file; the token's `kid` must match the key.
	File(PathBuf),
	/// A directory of `{kid}.jwk`, selected by the token's `kid`.
	Dir(PathBuf),
	/// A JWK Set file, selected by the token's `kid`.
	Set(PathBuf),
	/// Keys the embedding process parsed itself, selected by the token's `kid` as a
	/// set's are. A process that also verifies tokens elsewhere checks them all against
	/// the same keys. Nothing is read from disk: to rotate them, pass a policy holding
	/// the new set to [`Server::update`], which replaces only this server's keys, and
	/// hand the new set to every other verifier too, since one still holding the old
	/// set accepts a removed key until it does. A [`VerifyingSet`] never repeats a `kid`, whether
	/// built with [`VerifyingSet::new`] or parsed, so the set a token verifies against is
	/// the one a file holding the same keys would give.
	Loaded(Arc<VerifyingSet>),
}

/// Caps on live sessions, counted from `connect` and `end` events.
///
/// A nuisance limit, not a security boundary, gating admission and never revoking:
/// a relay that dies without sending `end` holds its slots until they age out after
/// two cadences, a restart empties the table until the fleet's next cadence refills
/// it, and a session admitted while a live one's slot was missing stays over the cap.
/// The cadence is [`Policy::revalidate`]; without one, nothing ages out.
///
/// `#[non_exhaustive]`, so start from [`Limits::default`] and set the fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// The most live sessions presenting one token; `None` is unlimited.
	pub token: Option<usize>,
	/// The most live sessions from one remote address; `None` is unlimited.
	pub remote: Option<usize>,
}

/// The SHA-256 of a DER certificate, written as 64 hex digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Fingerprint([u8; 32]);

impl std::str::FromStr for Fingerprint {
	type Err = &'static str;
	fn from_str(text: &str) -> Result<Self, Self::Err> {
		const INVALID: &str = "expected a SHA-256 fingerprint: 64 hex digits";
		// Checked first: `from_str_radix` would also take a leading `+`.
		if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
			return Err(INVALID);
		}
		let mut bytes = [0; 32];
		for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
			let pair = std::str::from_utf8(pair).map_err(|_| INVALID)?;
			*byte = u8::from_str_radix(pair, 16).map_err(|_| INVALID)?;
		}
		Ok(Self(bytes))
	}
}

impl std::fmt::Display for Fingerprint {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
	}
}

impl serde::Serialize for Fingerprint {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.collect_str(self)
	}
}

impl<'de> serde::Deserialize<'de> for Fingerprint {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let text = <Cow<'de, str>>::deserialize(deserializer)?;
		text.parse().map_err(serde::de::Error::custom)
	}
}

/// A rule's cluster-link role: one of [`Link`], or `none` to grant no link where the
/// server-wide role would.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleLink {
	/// No cluster-link role.
	None,
	/// [`Link::Peer`].
	Peer,
	/// [`Link::Upstream`].
	Upstream,
}

impl From<RuleLink> for Option<Link> {
	fn from(link: RuleLink) -> Self {
		match link {
			RuleLink::None => None,
			RuleLink::Peer => Some(Link::Peer),
			RuleLink::Upstream => Some(Link::Upstream),
		}
	}
}

/// The grant a certificate rule may give in place of the server-wide mTLS grant.
/// Each field left `None` inherits the server-wide value; patterns that are set
/// replace the shared ones, never add to them.
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CertRule {
	/// What it may publish, rooted at `/`, with an optional bitrate cap.
	pub publish: Option<Access>,
	/// What it may subscribe to, rooted at `/`, with an optional bitrate cap.
	pub subscribe: Option<Access>,
	/// Where it may push tracks to a listener, rooted at `/`.
	pub push: Option<Prefixes>,
	/// Where it may listen for pushed tracks, rooted at `/`.
	pub listen: Option<Prefixes>,
	/// Its cluster-link role.
	pub link: Option<RuleLink>,
	/// The tier stamped on its grants.
	pub tier: Option<String>,
}

/// What sessions presenting one certificate, or any certificate issued under it, are
/// granted in place of the server-wide mTLS grant, or whether they are refused.
///
/// The TOML representation remains a flat table for compatibility. A table with
/// `revoked = true` is a [`Rule::Revoked`], while grant fields form a
/// [`Rule::Grant`]. Contradictory combinations are rejected while parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rule {
	/// Grant the certificate the listed permissions.
	Grant(CertRule),
	/// Refuse any chain containing this certificate.
	Revoked,
}

impl Default for Rule {
	fn default() -> Self {
		Self::Grant(CertRule::default())
	}
}

impl Rule {
	/// Revoke this certificate and every certificate issued under it.
	pub fn revoked() -> Self {
		Self::Revoked
	}
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleTable {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	publish: Option<Access>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	subscribe: Option<Access>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	push: Option<Prefixes>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	listen: Option<Prefixes>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	link: Option<RuleLink>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	tier: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	revoked: Option<bool>,
}

impl From<CertRule> for RuleTable {
	fn from(rule: CertRule) -> Self {
		Self {
			publish: rule.publish,
			subscribe: rule.subscribe,
			push: rule.push,
			listen: rule.listen,
			link: rule.link,
			tier: rule.tier,
			revoked: None,
		}
	}
}

impl serde::Serialize for Rule {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		let table = match self {
			Self::Grant(rule) => RuleTable::from(rule.clone()),
			Self::Revoked => RuleTable {
				publish: None,
				subscribe: None,
				push: None,
				listen: None,
				link: None,
				tier: None,
				revoked: Some(true),
			},
		};
		table.serialize(serializer)
	}
}

impl<'de> serde::Deserialize<'de> for Rule {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let table = RuleTable::deserialize(deserializer)?;
		let grant = CertRule {
			publish: table.publish,
			subscribe: table.subscribe,
			push: table.push,
			listen: table.listen,
			link: table.link,
			tier: table.tier,
		};
		match table.revoked {
			Some(true) if grant != CertRule::default() => Err(serde::de::Error::custom(
				"revoked = true cannot be combined with certificate grant fields; remove revoked or all grant fields",
			)),
			Some(true) => Ok(Self::Revoked),
			Some(false) => Err(serde::de::Error::custom("revoked = false is not allowed")),
			None => Ok(Self::Grant(grant)),
		}
	}
}

/// The decisions the server answers with, evaluated in order and stopping at the
/// first that applies: a JWT, then a verified certificate, then the anonymous rules.
/// A malformed or expired token is a refusal, never a fall through.
///
/// The anonymous and mTLS rules name what they grant from `/`, like a token with an
/// empty root: `anon` admits a session dialed at `/`, `/anon`, or `/anon/room`,
/// each scoped to `anon`, and refuses one dialed at `/other`.
///
/// The JWT is the `jwt` query parameter or a SETUP token of type 0
/// ([`Token::OUT_OF_BAND`]), verified alike. A credential attached in band is only the
/// event's `token`, since its `query` is the connection's. A session presenting both is verified
/// once when they are the same JWT and refused when they differ, as is a SETUP token
/// of any other type, and one presenting a JWT alongside a
/// certificate: neither can safely win, since a certificate would override a JWT
/// meant to narrow it, and a JWT would narrow or refuse a peer by accident.
///
/// `#[non_exhaustive]`, so start from [`Policy::default`] and set the fields.
#[derive(Clone, Debug)]
#[non_exhaustive]
#[derive(Default)]
pub struct Policy {
	/// The keys a `jwt` is verified against; `None` refuses every token.
	pub keys: Option<Keys>,
	/// What an anonymous session is granted, rooted at `/`; empty refuses it.
	pub public: Permissions,
	/// What a session presenting a verified certificate is granted, rooted at `/`;
	/// empty refuses it.
	pub mtls: Permissions,
	/// The cluster-link role granted only to sessions presenting a verified certificate.
	///
	/// It covers every certificate no rule names, and a link marks another relay: give a
	/// device that is not one its own rule with [`RuleLink::None`].
	pub mtls_link: Option<Link>,
	/// Rules for particular certificates, keyed by the fingerprint of a certificate in a
	/// session's [`chain`](crate::Peer::chain). Any revocation refuses the chain.
	/// Otherwise the rule nearest the leaf applies, or [`mtls`](Self::mtls) if none match.
	pub certificates: BTreeMap<Fingerprint, Rule>,

	/// The tier stamped on every grant.
	pub tier: Option<String>,
	/// How often the relay re-checks each grant; `None` never re-checks. The contract
	/// refuses a cadence without a bound, so set [`expires`](Self::expires) with it.
	pub revalidate: Option<Duration>,
	/// How long a grant with no bound of its own lasts: an anonymous session, a token
	/// without `exp`, a certificate without one. `None` leaves those unbounded.
	/// A bound past the system clock's range is refused by [`Server::new`], and by
	/// [`decide`](Self::decide) for each session it would bound.
	pub expires: Option<Duration>,
	/// Live session caps.
	pub limits: Limits,
	/// The key files as last parsed.
	cache: KeyCache,
}

/// Parsed key files, keyed by path and format, so a token costs a `stat` rather than a
/// read and parse.
#[derive(Clone, Default)]
struct KeyCache(Arc<Mutex<HashMap<(PathBuf, Format), Cached>>>);

/// How a key file is read.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Format {
	/// One key, as a set holding just it, which selects it by `kid` exactly as
	/// verifying with the key alone would.
	Key,
	/// A JWK Set.
	Set,
}

impl Format {
	fn parse(self, json: &str) -> crate::Result<VerifyingSet> {
		match self {
			Self::Key => {
				let key = json.parse::<VerifyingKey>()?;
				Ok(VerifyingSet::new([key]).expect("one key never repeats a kid"))
			}
			Self::Set => json.parse(),
		}
	}
}

fn key_file_error(path: &Path, error: impl std::fmt::Display) -> crate::Error {
	crate::KeyError::InvalidFile {
		path: path.display().to_string(),
		reason: error.to_string(),
	}
	.into()
}

fn validate_key_file(path: &Path, format: Format) -> crate::Result<()> {
	let json = std::fs::read_to_string(path).map_err(|error| key_file_error(path, error))?;
	format
		.parse(&json)
		.map(|_| ())
		.map_err(|error| key_file_error(path, error))
}

struct Cached {
	stamp: (kio::clock::Wall, u64),
	keys: Arc<VerifyingSet>,
}

impl std::fmt::Debug for KeyCache {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("KeyCache")
	}
}

impl KeyCache {
	/// The keys in `path`, parsed again only when its modification time or size changed
	/// since they were cached. A file that is gone forgets its keys.
	async fn load(&self, path: &Path, format: Format) -> Result<Arc<VerifyingSet>, Denial> {
		let lock = || self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		let entry = (path.to_owned(), format);
		let Ok(meta) = tokio::fs::metadata(path).await else {
			tracing::warn!(path = %path.display(), "configured auth key file is missing or unreadable during reload");
			lock().remove(&entry);
			return Err(Denial::UnknownKey);
		};
		// Stamped before reading, so a write racing the read is caught at the next token.
		let modified = meta.modified().ok().and_then(|modified| modified.try_into().ok());
		let stamp = modified.map(|modified| (modified, meta.len()));
		if let Some(cached) = lock().get(&entry)
			&& Some(cached.stamp) == stamp
		{
			return Ok(cached.keys.clone());
		}
		let json = tokio::fs::read_to_string(path).await.map_err(|error| {
			lock().remove(&entry);
			tracing::warn!(path = %path.display(), reason = %error, "failed to reload auth key file");
			Denial::UnknownKey
		})?;
		let keys = Arc::new(format.parse(&json).map_err(|error| {
			lock().remove(&entry);
			tracing::warn!(path = %path.display(), reason = %error, "failed to parse auth key file during reload");
			Denial::UnknownKey
		})?);
		// A file without a modification time this clock holds parses every time.
		if let Some(stamp) = stamp {
			lock().insert(
				entry,
				Cached {
					stamp,
					keys: keys.clone(),
				},
			);
		}
		Ok(keys)
	}
}

/// Why the policy denied a session, mapped to the typed [`Refusal`](crate::Refusal) in the 403 body.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Denial {
	/// No keys are configured, so no token can be verified.
	#[error("no keys are configured, so a token cannot be verified")]
	NoKeys,
	/// The token has no `kid`, and the configured keys need one to choose a key.
	#[error("the token names no key and the configured keys need one")]
	MissingKeyId,
	/// The token's key could not be found or loaded: its `kid` is malformed or matches no key, or the key source is unreadable.
	#[error("the token's key is unknown")]
	UnknownKey,
	/// The token does not parse as a JWT.
	#[error("the token is not a JWT: {0}")]
	MalformedToken(String),
	/// The token failed to verify or authorize.
	#[error("the token is invalid: {0}")]
	InvalidToken(String),
	/// The token's root does not overlap the dialed path.
	#[error("the token root {root:?} does not overlap the dialed path {path:?}")]
	RootMismatch {
		/// The token's root.
		root: String,
		/// The dialed path.
		path: String,
	},
	/// Nothing is granted at the dialed path.
	#[error("nothing is granted at {path:?}")]
	NoAccess {
		/// The dialed path.
		path: String,
		/// The verified token's root, absent without a token.
		root: Option<String>,
	},
	/// A client certificate was presented, but the policy grants it nothing.
	#[error("a certificate was presented but nothing is granted to it")]
	NoMtlsGrant,
	/// The certificate chain the relay reported holds something other than fingerprints.
	#[error("the certificate chain is not a list of SHA-256 fingerprints")]
	MalformedChain,
	/// Neither a token nor a certificate was presented, and anonymous access is not granted.
	#[error("anonymous access is not granted")]
	NoPublicGrant,
	/// The token already holds its limit of live sessions, or its session its limit of attached tokens.
	#[error("too many live sessions for this token, or tokens attached to this session")]
	TokenLimit {
		/// The verified token's root, absent without a token.
		root: Option<String>,
	},
	/// The remote address already holds its limit of live sessions.
	#[error("too many live sessions from this address")]
	RemoteLimit {
		/// The verified token's root, absent without a token.
		root: Option<String>,
	},
	/// A SETUP token and a different `jwt` query were both presented.
	#[error("a SETUP token and a different `jwt` query were presented; present one")]
	TwoTokens,
	/// The query carries more than one `jwt` parameter.
	#[error("the query carries more than one `jwt`; present one")]
	DuplicateJwt,
	/// The SETUP token type is not 0, a JWT.
	#[error("SETUP token type {0:#x} is not supported; only type 0 (a JWT) is")]
	UnsupportedToken(u64),
	/// Both a JWT and a client certificate were presented.
	#[error("both a JWT and a client certificate were presented; present one")]
	TokenAndCertificate,
	/// The policy's grant bound is beyond what the system clock can represent.
	#[error("the policy's grant bound reaches past the system clock's range")]
	ExpiresOutOfRange,
	/// The token's expiry has passed.
	#[error("the token has expired")]
	Expired {
		/// The token's root.
		root: String,
	},
	/// A certificate in the verified chain was revoked.
	#[error("a certificate in the verified chain was revoked")]
	Revoked,
}

impl Denial {
	/// The shared refusal contract, with attribution only from a verified token.
	fn body(&self, tier: Option<String>) -> crate::Refusal {
		use crate::refusal::Reason;
		let reason = match self {
			Self::Expired { .. } => Reason::Expired,
			Self::RootMismatch { .. } | Self::NoAccess { .. } => Reason::Forbidden,
			Self::MalformedToken(_) => Reason::Malformed,
			Self::TokenLimit { .. } | Self::RemoteLimit { .. } => Reason::Limit,
			_ => Reason::Refused,
		};
		let root = match self {
			Self::Expired { root } | Self::RootMismatch { root, .. } => Some(root.as_str()),
			Self::NoAccess { root, .. } | Self::TokenLimit { root } | Self::RemoteLimit { root } => root.as_deref(),
			_ => None,
		};
		// A token signed before roots were checked may spell its root with stray `/`s, which a
		// refusal refuses to parse: send it as it matched, and drop one no path can spell.
		let root = root
			.map(crate::path::normalize)
			.filter(|root| crate::path::validate(root).is_ok());
		crate::Refusal {
			reason,
			root,
			tier,
			detail: None,
		}
	}
}

impl Policy {
	/// Decide `request` by the policy alone, ignoring session limits.
	pub async fn decide(&self, request: &Request) -> Result<Grant, Denial> {
		Ok(self.decide_root(request).await?.0)
	}

	async fn decide_root(&self, request: &Request) -> Result<(Grant, Option<String>), Denial> {
		let jwt = jwt(request)?;
		if jwt.is_some() && request.tls.is_some() {
			return Err(Denial::TokenAndCertificate);
		}
		let mut tier = self.tier.clone();
		let mut link = None;
		let (permissions, rates, expires, root) = if let Some(jwt) = jwt {
			let claims = self.verify(&jwt).await?;
			let permissions = claims.authorize(&request.path).map_err(|err| match err {
				crate::Error::RootMismatch(path) => Denial::RootMismatch {
					root: claims.root.clone(),
					path,
				},
				crate::Error::NoAccess(path) => Denial::NoAccess {
					path,
					root: Some(claims.root.clone()),
				},
				other => Denial::InvalidToken(other.to_string()),
			})?;
			let rates = (claims.publish.rate, claims.subscribe.rate);
			(permissions, rates, claims.expires, Some(claims.root))
		} else if let Some(peer) = &request.tls {
			let rule = self.rule(peer)?.cloned().unwrap_or_default();
			let publish = rule.publish.unwrap_or_else(|| Access::new(self.mtls.publish.clone()));
			let subscribe = rule
				.subscribe
				.unwrap_or_else(|| Access::new(self.mtls.subscribe.clone()));
			let rules = Permissions::new(publish.path, subscribe.path)
				.with_push(rule.push.unwrap_or_else(|| self.mtls.push.clone()))
				.with_listen(rule.listen.unwrap_or_else(|| self.mtls.listen.clone()));
			if rules.is_empty() {
				return Err(Denial::NoMtlsGrant);
			}
			tier = rule.tier.or(tier);
			link = rule.link.map_or(self.mtls_link, Into::into);
			let rates = (publish.rate, subscribe.rate);
			(authorize(&rules, &request.path)?, rates, peer.expires, None)
		} else {
			if self.public.is_empty() {
				return Err(Denial::NoPublicGrant);
			}
			(authorize(&self.public, &request.path)?, (None, None), None, None)
		};

		let mut grant = Grant::new(permissions.publish, permissions.subscribe);
		(grant.publish.rate, grant.subscribe.rate) = rates;
		(grant.push, grant.listen) = (permissions.push, permissions.listen);
		grant.expires = match (expires, self.expires) {
			(Some(expires), _) => Some(expires),
			(None, Some(bound)) => Some(kio::clock::wall().checked_add(bound).ok_or(Denial::ExpiresOutOfRange)?),
			(None, None) => None,
		};
		grant.revalidate = self.revalidate;
		grant.tier = tier;
		grant.link = link;
		Ok((grant, root))
	}

	/// Keep the nearest rule while checking its issuers for revocation. A relay
	/// that predates [`chain`](crate::Peer::chain) reports only the leaf.
	fn rule(&self, peer: &crate::Peer) -> Result<Option<&CertRule>, Denial> {
		if self.certificates.is_empty() {
			return Ok(None);
		}
		let chain = match peer.chain.is_empty() {
			true => std::slice::from_ref(&peer.fingerprint),
			false => peer.chain.as_slice(),
		};
		let mut nearest = None;
		for hash in chain {
			let fingerprint = hash.parse::<Fingerprint>().map_err(|_| Denial::MalformedChain)?;
			if let Some(rule) = self.certificates.get(&fingerprint) {
				match rule {
					Rule::Revoked => return Err(Denial::Revoked),
					Rule::Grant(rule) => {
						nearest.get_or_insert(rule);
					}
				}
			}
		}
		Ok(nearest)
	}

	async fn verify(&self, jwt: &str) -> Result<crate::Claims, Denial> {
		let keys = self.keys.as_ref().ok_or(Denial::NoKeys)?;
		// Every key source reads the header first, so a token that is not a JWT fails here
		// whichever one is configured.
		let header = crate::key::header(jwt).map_err(|err| Denial::MalformedToken(err.to_string()))?;
		let set = match keys {
			Keys::File(path) => self.cache.load(path, Format::Key).await?,
			Keys::Dir(dir) => {
				let kid = header.kid.ok_or(Denial::MissingKeyId)?;
				let kid = KeyId::decode(&kid).map_err(|_| Denial::UnknownKey)?;
				self.cache.load(&dir.join(format!("{kid}.jwk")), Format::Key).await?
			}
			Keys::Set(path) => self.cache.load(path, Format::Set).await?,
			Keys::Loaded(set) => set.clone(),
		};
		let claims = set.key(jwt).and_then(|key| key.verify_claims(jwt));
		let claims = claims.map_err(|err| match err {
			crate::Error::Key(crate::KeyError::MissingKid) => Denial::MissingKeyId,
			crate::Error::Key(crate::KeyError::KeyNotFound(_)) => Denial::UnknownKey,
			other => Denial::InvalidToken(other.to_string()),
		})?;
		crate::key::validate_times(&claims, kio::clock::wall()).map_err(|err| match err {
			crate::Error::TokenExpired => Denial::Expired {
				root: claims.root.clone(),
			},
			other => Denial::InvalidToken(other.to_string()),
		})?;
		Ok(claims)
	}
}

/// Authorize rules rooted at `/` at the dialed `path`, exactly as a token with an
/// empty root would be.
fn authorize(rules: &Permissions, path: &str) -> Result<Permissions, Denial> {
	let claims = crate::Claims {
		publish: Access::new(rules.publish.clone()),
		subscribe: Access::new(rules.subscribe.clone()),
		push: rules.push.clone(),
		listen: rules.listen.clone(),
		..Default::default()
	};
	// An empty root overlaps every path, so the only refusal is reaching nothing.
	claims.authorize(path).map_err(|_| Denial::NoAccess {
		path: crate::path::normalize(path),
		root: None,
	})
}

/// The JWT the request presents: its SETUP token, or else its `jwt` query parameter.
/// Both at once count as one only when they are the same JWT.
///
/// An attached credential (an event with `auth`) is only its `token`: the `query` is the
/// connection's, still holding the first credential. An event with `auth` and no credential
/// is refused, never decided on the anonymous or mTLS rules.
fn jwt(request: &Request) -> Result<Option<Cow<'_, str>>, Denial> {
	let query = match (request.event.auth(), &request.token) {
		(Some(_), None) => return Err(Denial::MalformedToken("an attachment needs a token".into())),
		(Some(_), Some(_)) => None,
		(None, _) => query_jwt(request)?,
	};
	match (&request.token, query) {
		// A client that offers a version without in-band auth copies its SETUP token
		// into the URL too, so the same JWT arrives twice.
		(Some(token), Some(jwt)) if token.kind == Token::OUT_OF_BAND && token.value == jwt.as_bytes() => Ok(Some(jwt)),
		(Some(_), Some(_)) => Err(Denial::TwoTokens),
		(Some(token), None) if token.kind == Token::OUT_OF_BAND => std::str::from_utf8(&token.value)
			.map(|jwt| Some(jwt.into()))
			.map_err(|_| Denial::MalformedToken("the SETUP token is not UTF-8".into())),
		(Some(token), None) => Err(Denial::UnsupportedToken(token.kind)),
		(None, jwt) => Ok(jwt),
	}
}

/// The `jwt` query parameter, percent-decoded, when the request carries a non-empty
/// one. A second `jwt` key, even an empty or escaped one, is refused rather than
/// picking a winner. Decoding is a no-op on a well-formed JWT, which is base64url and dots.
fn query_jwt(request: &Request) -> Result<Option<Cow<'_, str>>, Denial> {
	let mut jwt = None;
	for (key, value) in url::form_urlencoded::parse(request.query.as_deref().unwrap_or_default().as_bytes()) {
		if key == "jwt" && jwt.replace(value).is_some() {
			return Err(Denial::DuplicateJwt);
		}
	}
	Ok(jwt.filter(|jwt| !jwt.is_empty()))
}

/// The remote address without its port, an IPv4-mapped IPv6 address folded to IPv4.
fn remote(request: &Request) -> Option<IpAddr> {
	request.remote.map(|addr| addr.ip().to_canonical())
}

/// The most credentials one session may hold attached at once, besides the connection's
/// own: the same 32 a relay caps a session at, well above the one or two a client renewing
/// its token holds. It counts a repeated JWT every time, since each ends on its own.
const MAX_ATTACHED: usize = 32;

/// How many live sessions share each key. A key nobody holds has no entry.
struct Counts<K>(HashMap<K, usize>);

impl<K> Default for Counts<K> {
	fn default() -> Self {
		Self(HashMap::new())
	}
}

impl<K: Eq + std::hash::Hash> Counts<K> {
	fn get(&self, key: &K) -> usize {
		self.0.get(key).copied().unwrap_or_default()
	}

	fn add(&mut self, key: K) {
		*self.0.entry(key).or_default() += 1;
	}

	fn remove(&mut self, key: K) {
		if let std::collections::hash_map::Entry::Occupied(mut entry) = self.0.entry(key) {
			*entry.get_mut() -= 1;
			if *entry.get() == 0 {
				entry.remove();
			}
		}
	}
}

/// One credential a session presented.
struct Credential {
	/// The [`hash`] of its JWT, `None` for a session admitted without one.
	token: Option<u64>,
	seen: Instant,
}

/// One live session's share of the limits.
struct Slot {
	/// Every credential presented for this session: its connect under `None`, plus each one
	/// attached in band, at most [`MAX_ATTACHED`].
	credentials: HashMap<Option<String>, Credential>,
	remote: Option<IpAddr>,
	seen: Instant,
}

impl Slot {
	fn holds(&self, token: u64) -> bool {
		self.credentials.values().any(|held| held.token == Some(token))
	}

	/// Hold `credential` as `auth`, or nothing there, counting its token once per session.
	fn set(&mut self, tokens: &mut Counts<u64>, auth: Option<String>, credential: Option<Credential>) {
		if let Some(token) = credential.as_ref().and_then(|credential| credential.token)
			&& !self.holds(token)
		{
			tokens.add(token);
		}
		let old = match credential {
			Some(credential) => self.credentials.insert(auth, credential),
			None => self.credentials.remove(&auth),
		};
		if let Some(token) = old.and_then(|old| old.token)
			&& !self.holds(token)
		{
			tokens.remove(token);
		}
	}
}

/// Whether something last `seen` then has missed two cadences by `now`.
fn lapsed(seen: Instant, now: Instant, cadence: Duration) -> bool {
	now.saturating_duration_since(seen) >= cadence.saturating_mul(2)
}

/// What the session table enforces, present only when a limit needs one.
#[derive(Clone, Copy)]
struct Caps {
	limits: Limits,
	/// How often each live credential is re-checked, which ages out the rest.
	cadence: Duration,
}

/// The live session table the limits count over, indexed so that no request scans it.
#[derive(Default)]
struct Sessions {
	slots: HashMap<Arc<str>, Slot>,
	/// Every slot by when it was last seen, oldest first. Ordered by that rather than by a
	/// deadline, so an updated cadence applies to the slots already here.
	seen: BTreeSet<(Instant, Arc<str>)>,
	/// Live sessions holding each token.
	tokens: Counts<u64>,
	/// Live sessions from each address.
	remotes: Counts<IpAddr>,
}

impl Sessions {
	/// Drop sessions that missed two cadences: their relay died without an `end`.
	fn sweep(&mut self, cadence: Duration) {
		let now = Instant::now();
		while let Some((seen, _)) = self.seen.first()
			&& lapsed(*seen, now, cadence)
			&& let Some((_, id)) = self.seen.pop_first()
		{
			self.remove(&id);
		}
	}

	/// Admit a `connect`, refusing over the cap. A known id is the same session
	/// attaching another credential: it holds no new remote slot, but a JWT new to
	/// it counts against that JWT's cap until its last credential ends.
	fn connect(
		&mut self,
		request: &Request,
		token: Option<u64>,
		caps: Caps,
		root: Option<String>,
	) -> Result<(), Denial> {
		let known = self.slots.get(request.id.as_str());
		if let (Some(cap), Some(token)) = (caps.limits.token, token)
			&& !known.is_some_and(|slot| slot.holds(token))
			&& self.tokens.get(&token) >= cap
		{
			return Err(Denial::TokenLimit { root });
		}
		if let (Some(cap), Some(remote), None) = (caps.limits.remote, remote(request), known)
			&& self.remotes.get(&remote) >= cap
		{
			return Err(Denial::RemoteLimit { root });
		}
		match self.record(request, token, caps.cadence) {
			true => Ok(()),
			false => Err(Denial::TokenLimit { root }),
		}
	}

	/// Mark the session live and hold the credential, returning whether it had room for it.
	///
	/// A `revalidate` calls this alone: it re-registers a slot that aged out or was lost to a
	/// restart. The limits are not enforced there: the session was admitted, and which
	/// survivor to revoke would be an accident of arrival order.
	fn record(&mut self, request: &Request, token: Option<u64>, cadence: Duration) -> bool {
		let now = Instant::now();
		let id: Arc<str> = request.id.as_str().into();
		let slot = self.slots.entry(id.clone()).or_insert_with(|| {
			let remote = remote(request);
			if let Some(remote) = remote {
				self.remotes.add(remote);
			}
			Slot {
				credentials: HashMap::new(),
				remote,
				seen: now,
			}
		});
		self.seen.remove(&(slot.seen, id.clone()));
		slot.seen = now;
		self.seen.insert((now, id));

		let auth = request.event.auth().map(str::to_owned);
		let full = |slot: &Slot| slot.credentials.keys().flatten().count() >= MAX_ATTACHED;
		if auth.is_some() && !slot.credentials.contains_key(&auth) && full(slot) {
			// One whose `end` was lost stops re-checking, so it must not hold its place for
			// the rest of the session.
			let stale: Vec<_> = slot
				.credentials
				.iter()
				.filter(|(auth, held)| auth.is_some() && lapsed(held.seen, now, cadence))
				.map(|(auth, _)| auth.clone())
				.collect();
			for auth in stale {
				slot.set(&mut self.tokens, auth, None);
			}
			if full(slot) {
				return false;
			}
		}
		slot.set(&mut self.tokens, auth, Some(Credential { token, seen: now }));
		true
	}

	fn end(&mut self, request: &Request) {
		match request.event.auth() {
			Some(auth) => {
				if let Some(slot) = self.slots.get_mut(request.id.as_str()) {
					slot.set(&mut self.tokens, Some(auth.to_owned()), None);
				}
			}
			None => self.remove(&request.id),
		}
	}

	/// Drop a session and everything it counts toward.
	fn remove(&mut self, id: &str) {
		let Some((id, slot)) = self.slots.remove_entry(id) else {
			return;
		};
		self.seen.remove(&(slot.seen, id));
		if let Some(remote) = slot.remote {
			self.remotes.remove(remote);
		}
		let tokens: HashSet<u64> = slot.credentials.into_values().filter_map(|held| held.token).collect();
		for token in tokens {
			self.tokens.remove(token);
		}
	}
}

/// A token's identity in the table, without holding the credential itself: its signing
/// input, so an ECDSA signature malleated into a second valid string counts as the same token.
fn hash(token: &str) -> u64 {
	use std::hash::{Hash, Hasher};
	let mut hasher = std::hash::DefaultHasher::new();
	token
		.rsplit_once('.')
		.map_or(token, |(input, _)| input)
		.hash(&mut hasher);
	hasher.finish()
}

/// The [`hash`] of the JWT a decided `request` presents, so already known to be at most one.
fn identity(request: &Request) -> Option<u64> {
	jwt(request).ok().flatten().as_deref().map(hash)
}

/// The policy behind `POST /`, with the session table the limits need.
#[derive(Clone)]
pub struct Server {
	policy: Arc<std::sync::RwLock<Arc<Policy>>>,
	sessions: Arc<Mutex<Sessions>>,
	secret: Option<Arc<str>>,
}

impl Server {
	/// A server answering with `policy`, refusing one that asks for a re-check without
	/// a bound, bounds grants past the clock's range, caps sessions without the
	/// re-check that ages out a dead relay's, or stamps an invalid tier.
	pub fn new(policy: Policy) -> crate::Result<Self> {
		Self::validate_keys(&policy)?;
		Ok(Self {
			policy: Arc::new(std::sync::RwLock::new(Arc::new(Self::validate(policy)?))),
			sessions: Default::default(),
			secret: None,
		})
	}

	/// Answer with `policy` from now on, refusing it as [`new`](Self::new) would and
	/// keeping the current one then. Live sessions take it at their next re-check, and
	/// the session table carries over.
	pub fn update(&self, policy: Policy) -> crate::Result<()> {
		if let Err(error) = Self::validate_keys(&policy) {
			tracing::warn!(reason = %error, "configured auth key source is invalid during policy update");
		}
		let policy = Arc::new(Self::validate(policy)?);
		*self.policy.write().unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
		Ok(())
	}

	fn policy(&self) -> Arc<Policy> {
		self.policy
			.read()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.clone()
	}

	fn validate_keys(policy: &Policy) -> crate::Result<()> {
		match &policy.keys {
			Some(Keys::File(path)) => validate_key_file(path, Format::Key)?,
			Some(Keys::Set(path)) => validate_key_file(path, Format::Set)?,
			Some(Keys::Dir(dir)) => {
				let entries = std::fs::read_dir(dir).map_err(|error| key_file_error(dir, error))?;
				for entry in entries {
					let entry = entry.map_err(|error| key_file_error(dir, error))?;
					let path = entry.path();
					// A key directory is a collection of `{kid}.jwk` files. Ignore
					// operator notes and other unrelated entries, while following symlinks.
					if path.extension().and_then(|ext| ext.to_str()) != Some("jwk") {
						continue;
					}
					if std::fs::metadata(&path)
						.map_err(|error| key_file_error(&path, error))?
						.is_file()
					{
						validate_key_file(&path, Format::Key)?;
					}
				}
			}
			Some(Keys::Loaded(_)) | None => {}
		}
		Ok(())
	}

	fn validate(policy: Policy) -> crate::Result<Policy> {
		let tiers = policy.certificates.values().filter_map(|rule| match rule {
			Rule::Grant(rule) => rule.tier.as_ref(),
			Rule::Revoked => None,
		});
		for tier in policy.tier.iter().chain(tiers) {
			crate::tier::validate(tier)?;
		}
		if policy.revalidate.is_some() && policy.expires.is_none() {
			return Err(crate::Error::UnboundedRevalidate);
		}
		if policy
			.revalidate
			.is_some_and(|cadence| cadence < crate::grant::MIN_REVALIDATE)
		{
			return Err(crate::Error::ShortRevalidate);
		}
		if policy
			.expires
			.is_some_and(|bound| kio::clock::wall().checked_add(bound).is_none())
		{
			return Err(crate::Error::ExpiresOutOfRange);
		}
		let limited = policy.limits.token.is_some() || policy.limits.remote.is_some();
		if limited && policy.revalidate.is_none() {
			return Err(crate::Error::LimitsWithoutRevalidate);
		}
		Ok(policy)
	}

	/// Refuse every request whose HTTP Basic password is not `secret`, so only the relays
	/// can drive the session table. A relay sends it from its URL's userinfo, as in
	/// `https://relay:<secret>@auth.example/`. The 401 carries `WWW-Authenticate: Basic`,
	/// which a relay reads as an outage rather than a refusal of its client.
	///
	/// Refuses an empty secret, which a relay without userinfo would present.
	pub fn with_secret(mut self, secret: impl Into<Arc<str>>) -> crate::Result<Self> {
		let secret = secret.into();
		if secret.is_empty() {
			return Err(crate::Error::EmptySecret);
		}
		self.secret = Some(secret);
		Ok(self)
	}

	/// The limits and the cadence their session table ages out by, or `None` when no limit
	/// needs a table.
	fn caps(policy: &Policy) -> Option<Caps> {
		let limits = policy.limits;
		(limits.token.is_some() || limits.remote.is_some())
			.then_some(policy.revalidate)
			.flatten()
			.map(|cadence| Caps { limits, cadence })
	}

	/// Answer one event: the grant, or why the session is refused.
	pub async fn answer(&self, request: &Request) -> Result<Option<Grant>, Denial> {
		let policy = self.policy();
		match request.event {
			Event::Connect | Event::Attach { .. } => {
				let (grant, root) = policy.decide_root(request).await?;
				if let Some(caps) = Self::caps(&policy) {
					let token = identity(request);
					let mut sessions = self.sessions.lock().unwrap();
					sessions.sweep(caps.cadence);
					sessions.connect(request, token, caps, root)?;
				}
				Ok(Some(grant))
			}
			Event::Revalidate { .. } => {
				let grant = policy.decide(request).await?;
				if let Some(caps) = Self::caps(&policy) {
					let token = identity(request);
					let mut sessions = self.sessions.lock().unwrap();
					sessions.sweep(caps.cadence);
					sessions.record(request, token, caps.cadence);
				}
				Ok(Some(grant))
			}
			Event::End { .. } => {
				self.sessions.lock().unwrap().end(request);
				Ok(None)
			}
		}
	}

	/// The router: `POST /` reading a [`Request`] and writing a [`Grant`], behind the
	/// [`secret`](Self::with_secret) when there is one.
	pub fn router(&self) -> Router {
		let router = Router::new().route("/", post(handle)).with_state(self.clone());
		match &self.secret {
			Some(secret) => router.layer(axum::middleware::from_fn_with_state(secret.clone(), guard)),
			None => router,
		}
	}

	/// Serve on a TCP listener until the task is dropped.
	#[deprecated(
		note = "never closes a stalled connection; serve `router()` on a listener that does, such as `moq_relay::listener::Server`"
	)]
	pub async fn serve(&self, listener: tokio::net::TcpListener) -> std::io::Result<()> {
		axum::serve(listener, self.router()).await
	}

	/// Serve on a unix listener until the task is dropped.
	#[cfg(unix)]
	#[deprecated(
		note = "never closes a stalled connection; serve `router()` on a listener that does, such as `moq_relay::listener::Server`"
	)]
	pub async fn serve_unix(&self, listener: tokio::net::UnixListener) -> std::io::Result<()> {
		axum::serve(listener, self.router()).await
	}
}

/// Pass only a request whose HTTP Basic password is `secret`; the user name is ignored.
async fn guard(
	State(secret): State<Arc<str>>,
	request: axum::extract::Request,
	next: axum::middleware::Next,
) -> Response {
	use base64::Engine;
	let password = request
		.headers()
		.get(axum::http::header::AUTHORIZATION)
		.and_then(|value| value.to_str().ok())
		// RFC 7235 auth schemes are case-insensitive.
		.and_then(|value| value.split_once(' '))
		.filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Basic"))
		.map(|(_, encoded)| encoded)
		.and_then(|encoded| base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok())
		.and_then(|decoded| {
			let colon = decoded.iter().position(|&byte| byte == b':')?;
			Some(decoded[colon + 1..].to_vec())
		});
	// Compare digests so the comparison does not end early on a length mismatch.
	let digest = |bytes: &[u8]| rind::digest::digest(&rind::digest::SHA256, bytes);
	match password {
		Some(password)
			if rind::constant_time::verify(digest(&password).as_ref(), digest(secret.as_bytes()).as_ref()).is_ok() =>
		{
			next.run(request).await
		}
		_ => {
			// The challenge tells a relay that its own secret is wrong, not its client's credential.
			tracing::warn!(
				presented = password.is_some(),
				"listen secret mismatch; check the secret in the relay's --auth-url"
			);
			(
				StatusCode::UNAUTHORIZED,
				[(axum::http::header::WWW_AUTHENTICATE, "Basic")],
			)
				.into_response()
		}
	}
}

async fn handle(State(server): State<Server>, Json(request): Json<Request>) -> Response {
	match server.answer(&request).await {
		Ok(Some(grant)) => Json(grant).into_response(),
		Ok(None) => StatusCode::NO_CONTENT.into_response(),
		// The reason rides in the body, so an operator reading the relay's log knows
		// which rule refused without the server saying anything to the client.
		Err(denial) => {
			tracing::info!(id = ?request.id, path = ?request.path, ?denial, "refused");
			(StatusCode::FORBIDDEN, Json(denial.body(server.policy().tier.clone()))).into_response()
		}
	}
}

#[cfg(test)]
mod test;
