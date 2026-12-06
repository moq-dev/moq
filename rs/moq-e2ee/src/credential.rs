//! The out-of-band broadcast credential and the derivations scoped to it alone.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, Weak};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use rind::hkdf;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::Profile;
use crate::error::Result;
use crate::generation;
use crate::limits::{PATH_LABEL, PATH_LEN, SECRET_LEN, check_bytes, check_u53};

/// What the application distributes over its own authenticated channel.
#[non_exhaustive]
pub struct Config {
	/// The format both ends protect under, named beside the credential.
	pub profile: Profile,
	/// Opaque bytes both ends agree on as the broadcast's end-to-end identity.
	pub context: Bytes,
	/// The key identifier and secret that rotate together.
	pub key: Key,
}

/// A credential key and its rotation identifier.
pub struct Key {
	/// Selects among the credentials the application retains; rotating the secret is a new kid.
	pub kid: u64,
	/// 32 bytes from a cryptographically secure random generator.
	pub secret: [u8; SECRET_LEN],
}

impl Config {
	/// Build a config with the given profile, context, and key.
	pub fn new(profile: Profile, context: impl Into<Bytes>, key: Key) -> Self {
		Self {
			profile,
			context: context.into(),
			key,
		}
	}
}

#[derive(Zeroize, ZeroizeOnDrop)]
struct Secret([u8; SECRET_LEN]);

struct Inner {
	profile: Profile,
	context: Bytes,
	kid: u64,
	// Retained only so it is zeroized with the credential; every derivation uses the PRK.
	_secret: Secret,
	prk: hkdf::Prk,
	// The claims of every live producing generation, by broadcast and instance, so two
	// generations of one scope never allocate the same ids. Weak: once the last one drops, the
	// next rests on the instance's promise, as after a restart.
	claims: Mutex<HashMap<(String, moq_net::Identity), Weak<generation::Claims>>>,
}

/// An immutable broadcast credential: cheap to clone, never serialized, redacted from `Debug`.
#[derive(Clone)]
pub struct Credential(Arc<Inner>);

impl fmt::Debug for Credential {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Credential")
			.field("profile", &self.0.profile)
			.field("context_len", &self.0.context.len())
			.field("kid", &self.0.kid)
			.field("secret", &"<redacted>")
			.finish()
	}
}

impl Credential {
	/// Check the bounds, then extract the HKDF PRK.
	///
	/// # Errors
	///
	/// [`Error::Identity`](crate::Error::Identity) if `context` exceeds 65535 bytes or `kid` exceeds `2^53-1`.
	pub fn new(config: Config) -> Result<Self> {
		check_bytes(config.context.len())?;
		let Key { kid, secret } = config.key;
		check_u53(kid)?;
		let secret = Secret(secret);
		let prk = hkdf::Salt::new(&hkdf::HKDF_SHA256, config.profile.as_str().as_bytes())
			.extract(&secret.0)
			.expect("rind's HKDF never fails");
		Ok(Self(Arc::new(Inner {
			profile: config.profile,
			context: config.context,
			kid,
			_secret: secret,
			prk,
			claims: Mutex::default(),
		})))
	}

	/// The profile this credential protects under.
	pub fn profile(&self) -> Profile {
		self.0.profile
	}

	/// Broadcast context bytes.
	pub fn context(&self) -> &[u8] {
		&self.0.context
	}

	/// Key identifier.
	pub fn kid(&self) -> u64 {
		self.0.kid
	}

	/// The opaque path of the semantic broadcast name `broadcast`, the same for every instance.
	///
	/// # Errors
	///
	/// [`Error::Identity`](crate::Error::Identity) if `broadcast` exceeds 65535 bytes.
	pub fn path(&self, broadcast: &str) -> Result<moq_net::Path> {
		let material: [u8; PATH_LEN] = self.expand(&self.path_info(broadcast)?);
		// A fixed-length encoding, far under the path limit.
		Ok(moq_net::Path::new(&URL_SAFE_NO_PAD.encode(material)).expect("a fixed-length path fits"))
	}

	/// A producing generation for the semantic broadcast name `broadcast` under `instance`, or a
	/// fresh random one when `None`. Every generation this credential produces for the same
	/// broadcast and instance shares track claims while any of them is held.
	///
	/// Announce the route at [`Self::path`] with the generation's
	/// [`instance`](generation::Producer::instance) as its identity
	/// ([`RouteOptions::with_identity`](moq_net::origin::RouteOptions::with_identity)). A stable
	/// instance promises that its group starts and its datagram timestamps never go back, across
	/// restarts too, since each names a key and nonce: a restart that goes back repeats nonces.
	/// A cloned process image (a `fork` without `exec`, a restored snapshot or checkpoint) copies
	/// the generation's claims, and its copies would allocate the same ids, so each must produce
	/// under a fresh instance before it encrypts.
	///
	/// # Errors
	///
	/// [`Error::Identity`](crate::Error::Identity) if `broadcast` exceeds 65535 bytes or a
	/// session minted `instance`.
	pub fn produce(
		&self,
		broadcast: &str,
		instance: impl Into<Option<moq_net::Identity>>,
	) -> Result<generation::Producer> {
		let instance = instance.into().unwrap_or_else(moq_net::Identity::random);
		generation::Producer::new(self.clone(), broadcast, instance)
	}

	/// A consume-only generation for the semantic broadcast name `broadcast` under the
	/// publisher's `instance`: the identity of the route the subscriber resolved, or the one
	/// the application delivers itself on a wire that carries none.
	///
	/// # Errors
	///
	/// [`Error::Identity`](crate::Error::Identity) if `broadcast` exceeds 65535 bytes or a
	/// session minted `instance`, which names no publisher.
	pub fn consume(&self, broadcast: &str, instance: moq_net::Identity) -> Result<generation::Consumer> {
		generation::Consumer::new(self.clone(), broadcast, instance)
	}

	/// The claims every live producing generation of `broadcast` under `instance` shares.
	pub(crate) fn claims(&self, broadcast: &str, instance: &moq_net::Identity) -> Arc<generation::Claims> {
		let mut live = self.0.claims.lock().expect("credential claims");
		live.retain(|_, claims| claims.strong_count() > 0);
		let scope = (broadcast.to_string(), instance.clone());
		if let Some(claims) = live.get(&scope).and_then(Weak::upgrade) {
			return claims;
		}
		let claims = Arc::new(generation::Claims::default());
		live.insert(scope, Arc::downgrade(&claims));
		claims
	}

	pub(crate) fn path_info(&self, broadcast: &str) -> Result<Vec<u8>> {
		let mut info = Vec::with_capacity(PATH_LABEL.len() + 2 + self.0.context.len() + 8 + 2 + broadcast.len());
		info.extend_from_slice(PATH_LABEL);
		append_bytes(&mut info, &self.0.context)?;
		info.extend_from_slice(&self.0.kid.to_be_bytes());
		append_bytes(&mut info, broadcast.as_bytes())?;
		Ok(info)
	}

	/// HKDF-Expand `N` bytes of output for `info`.
	pub(crate) fn expand<const N: usize>(&self, info: &[u8]) -> [u8; N] {
		const { assert!(N <= 255 * 32, "HKDF-SHA-256 output limit") };
		let mut out = [0u8; N];
		self.0
			.prk
			.fill(&[info], &mut out)
			.expect("HKDF length within the limit");
		out
	}

	/// HKDF-Expand `info` into the key `algorithm` names.
	pub(crate) fn derive<A: hkdf::KeyType, K: for<'a> From<hkdf::Okm<'a, A>>>(&self, info: &[u8], algorithm: A) -> K {
		self.0
			.prk
			.expand(&[info], algorithm)
			.expect("rind's HKDF never fails")
			.into()
	}

	#[cfg(test)]
	pub(crate) fn prk_bytes(&self) -> [u8; 32] {
		use rind::hmac;
		let key = hmac::Key::new(&hmac::HMAC_SHA256, self.0.profile.as_str().as_bytes());
		let tag = hmac::sign(&key, &self.0._secret.0);
		let mut out = [0u8; 32];
		out.copy_from_slice(tag.as_ref());
		out
	}
}

/// Append a `bytes` field: `u16(length) || data`.
pub(crate) fn append_bytes(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
	check_bytes(data.len())?;
	out.extend_from_slice(&(data.len() as u16).to_be_bytes());
	out.extend_from_slice(data);
	Ok(())
}
