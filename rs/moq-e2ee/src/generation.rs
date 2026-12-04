//! One credential bound to one broadcast and one publisher instance: the scope of every name and
//! key. Producing generations claim what they encrypt; consuming generations only read.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::credential::{Credential, append_bytes};
use crate::error::{Error, Result};
use crate::key::{Claim, Domain, Keys};
use crate::limits::{NAME_KEY_LABEL, NAME_MAC_LABEL};
use crate::name::{self, Name};
use crate::{datagram, track};
use rind::{aead, hmac};

struct Inner {
	credential: Credential,
	broadcast: String,
	instance: moq_net::Identity,
	// `bytes(context) || bytes(broadcast) || bytes(instance) || u64(kid)`.
	scope: Vec<u8>,
	names: name::Keys,
}

/// A consume-only generation: one broadcast's tracks as one publisher instance protects them.
///
/// A consuming generation cannot produce tracks:
///
/// ```compile_fail
/// fn encrypt(generation: moq_e2ee::generation::Consumer, broadcast: moq_net::broadcast::Producer) {
///     moq_e2ee::broadcast::Producer::new(broadcast, generation);
/// }
/// ```
#[derive(Clone)]
pub struct Consumer(Arc<Inner>);

impl fmt::Debug for Consumer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Consumer")
			.field("credential", &self.0.credential)
			.field("broadcast", &self.0.broadcast)
			.field("instance", &self.0.instance)
			.finish()
	}
}

impl Consumer {
	pub(crate) fn new(credential: Credential, broadcast: &str, instance: moq_net::Identity) -> Result<Self> {
		// A session mints an identity for a wire that carries none, so it names no publisher.
		if instance.is_minted() {
			return Err(Error::Identity);
		}
		let scope = scope(&credential, broadcast, &instance)?;
		let names = name::Keys::new(
			credential.derive(&name_mac_info(&scope), &hmac::HMAC_SHA256),
			credential.derive(&name_key_info(&scope), &aead::AES_128_GCM),
		);
		Ok(Self(Arc::new(Inner {
			credential,
			broadcast: broadcast.to_string(),
			instance,
			scope,
			names,
		})))
	}

	/// The credential this generation derives from.
	pub fn credential(&self) -> &Credential {
		&self.0.credential
	}

	/// The semantic broadcast name this generation is bound to.
	pub fn broadcast(&self) -> &str {
		&self.0.broadcast
	}

	/// The publisher instance this generation is bound to.
	pub fn instance(&self) -> &moq_net::Identity {
		&self.0.instance
	}

	/// The opaque physical track name for a semantic track name.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes.
	pub fn name(&self, semantic: &str) -> Result<Name> {
		self.0.names.seal(semantic)
	}

	/// Decrypt a net subscription whose groups were protected under the semantic name
	/// `semantic`, whatever the track is named on the wire.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes.
	pub fn consume(&self, track: moq_net::track::Subscriber, semantic: &str) -> Result<track::Subscriber> {
		Ok(track::Subscriber::new(track, self.keys(semantic, Domain::Group)?))
	}

	/// Decrypt a net datagram track protected under the semantic name `semantic`, whatever the
	/// track is named on the wire.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes.
	pub fn consume_datagrams(&self, track: moq_net::datagram::Consumer, semantic: &str) -> Result<datagram::Consumer> {
		Ok(datagram::Consumer::new(track, self.keys(semantic, Domain::Datagram)?))
	}

	/// The `domain` keys for `semantic`.
	pub(crate) fn keys(&self, semantic: &str, domain: Domain) -> Result<Keys> {
		Keys::new(self.0.credential.clone(), &self.0.scope, semantic, domain)
	}

	pub(crate) fn names(&self) -> &name::Keys {
		&self.0.names
	}

	#[cfg(test)]
	pub(crate) fn scope(&self) -> &[u8] {
		&self.0.scope
	}
}

/// `"moq-e2ee-01 name-mac" || scope`.
pub(crate) fn name_mac_info(scope: &[u8]) -> Vec<u8> {
	[NAME_MAC_LABEL, scope].concat()
}

/// `"moq-e2ee-01 name-key" || scope`.
pub(crate) fn name_key_info(scope: &[u8]) -> Vec<u8> {
	[NAME_KEY_LABEL, scope].concat()
}

/// The fields every generation-scoped derivation binds:
/// `bytes(context) || bytes(broadcast) || bytes(instance) || u64(kid)`.
fn scope(credential: &Credential, broadcast: &str, instance: &moq_net::Identity) -> Result<Vec<u8>> {
	let mut scope = Vec::with_capacity(2 + credential.context().len() + 2 + broadcast.len() + 2 + 256 + 8);
	append_bytes(&mut scope, credential.context())?;
	append_bytes(&mut scope, broadcast.as_bytes())?;
	// An identity is at most 256 bytes.
	append_bytes(&mut scope, instance.as_str().as_bytes())?;
	scope.extend_from_slice(&credential.kid().to_be_bytes());
	Ok(scope)
}

/// Each semantic name's next unallocated id per domain, never released.
#[derive(Default)]
pub(crate) struct Claims {
	groups: Mutex<HashMap<String, Arc<Mutex<u64>>>>,
	datagrams: Mutex<HashMap<String, Arc<Mutex<u64>>>>,
}

impl Claims {
	fn domain(&self, domain: Domain) -> &Mutex<HashMap<String, Arc<Mutex<u64>>>> {
		match domain {
			Domain::Group => &self.groups,
			Domain::Datagram => &self.datagrams,
		}
	}
}

/// A producing generation whose clones share permanent track claims.
///
/// A claim holds a semantic name's high-water mark in one domain (a group start or a datagram
/// timestamp), so a track created, reserved, served again, or wrapped again under the name
/// resumes above every id its kind allocated before, on any broadcast of the generation. Every
/// generation the credential produces for the same broadcast and instance shares them while any
/// is held. Claims grow with the semantic names the application produces, for as long as it
/// holds the generation.
#[derive(Clone)]
pub struct Producer {
	consumer: Consumer,
	claims: Arc<Claims>,
}

impl fmt::Debug for Producer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Producer").field("consumer", &self.consumer).finish()
	}
}

impl Producer {
	pub(crate) fn new(credential: Credential, broadcast: &str, instance: moq_net::Identity) -> Result<Self> {
		let consumer = Consumer::new(credential, broadcast, instance)?;
		let claims = consumer.credential().claims(broadcast, consumer.instance());
		Ok(Self { consumer, claims })
	}

	/// The credential this generation derives from.
	pub fn credential(&self) -> &Credential {
		self.consumer.credential()
	}

	/// The semantic broadcast name this generation is bound to.
	pub fn broadcast(&self) -> &str {
		self.consumer.broadcast()
	}

	/// The instance this generation encrypts under: announce it as the route's identity.
	pub fn instance(&self) -> &moq_net::Identity {
		self.consumer.instance()
	}

	/// The opaque physical track name for a semantic track name.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes.
	pub fn name(&self, semantic: &str) -> Result<Name> {
		self.consumer.name(semantic)
	}

	/// The consuming half, which reads what this generation protects.
	pub(crate) fn consumer(&self) -> &Consumer {
		&self.consumer
	}

	/// Recover the semantic name of a physical name this generation issued.
	///
	/// # Errors
	///
	/// [`Error::Authentication`] if this generation did not issue `name`.
	pub(crate) fn open(&self, name: &Name) -> Result<String> {
		self.consumer.names().open(name)
	}

	/// Protect a net track under the semantic name `semantic`, whatever the track is named on
	/// the wire, claiming the name for this generation.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes, and then `track` is aborted.
	pub fn produce(&self, track: moq_net::track::Producer, semantic: &str) -> Result<track::Producer> {
		match self.claim(semantic, Domain::Group) {
			Ok((keys, claim)) => Ok(track::Producer::new(track, keys, claim)),
			// Its subscribers should see the refusal, not the track vanish.
			Err(err) => {
				let _ = track.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
				Err(err)
			}
		}
	}

	/// Protect a net datagram track under the semantic name `semantic`, whatever the track is
	/// named on the wire, claiming the name's datagrams for this generation.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes, and then `track` is aborted.
	pub fn produce_datagrams(&self, track: moq_net::datagram::Producer, semantic: &str) -> Result<datagram::Producer> {
		match self.claim(semantic, Domain::Datagram) {
			Ok((keys, claim)) => Ok(datagram::Producer::new(track, keys, claim)),
			Err(err) => {
				track.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
				Err(err)
			}
		}
	}

	/// Claim `semantic` in `domain` for good, returning its keys and high-water mark. Claiming it
	/// again resumes the earlier claim.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes.
	pub(crate) fn claim(&self, semantic: &str, domain: Domain) -> Result<(Keys, Claim)> {
		let keys = self.consumer.keys(semantic, domain)?;
		let claim = self.mark(&keys);
		Ok((keys, claim))
	}

	/// The claim of the name `keys` derive from, made now if it has none.
	pub(crate) fn mark(&self, keys: &Keys) -> Claim {
		let next = self
			.claims
			.domain(keys.domain())
			.lock()
			.expect("generation claims")
			.entry(keys.semantic().to_string())
			.or_default()
			.clone();
		Claim::new(next, self.claims.clone())
	}

	/// The `domain` keys for `semantic` without claiming it.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes.
	pub(crate) fn keys(&self, semantic: &str, domain: Domain) -> Result<Keys> {
		self.consumer.keys(semantic, domain)
	}

	/// How many semantic names this generation holds claims for, across both domains.
	#[cfg(test)]
	pub(crate) fn claims(&self) -> usize {
		[Domain::Group, Domain::Datagram]
			.into_iter()
			.map(|domain| self.claims.domain(domain).lock().expect("generation claims").len())
			.sum()
	}
}
