use std::fmt;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use rind::aead;

use crate::credential::{Credential, append_bytes};
use crate::error::{Error, Result};
use crate::generation::Claims;
use crate::limits::{DATAGRAM_KEY_SHIFT, KEY_LABEL, check_u53};
use crate::protect::{open, seal};

/// Grouped-frame versus datagram key domain.
///
/// A stream track and a datagram track of one semantic name allocate group starts and datagram
/// timestamps independently, so the domain alone keeps a group and the datagram at the same
/// number from sharing a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Domain {
	Group = 0x00,
	Datagram = 0x01,
}

impl Domain {
	/// The key index of the object at `id`: a group's start, or a datagram timestamp's high bits.
	pub(crate) fn index(self, id: u64) -> u64 {
		match self {
			Self::Group => id,
			Self::Datagram => id >> DATAGRAM_KEY_SHIFT,
		}
	}
}

/// One semantic name's payload keys in one domain under a generation: the HKDF info they share,
/// completed by each key's index.
pub(crate) struct Keys {
	credential: Credential,
	semantic: String,
	domain: Domain,
	// `KEY_LABEL || scope || bytes(semantic) || domain`.
	info: Vec<u8>,
}

impl Keys {
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes.
	pub(crate) fn new(credential: Credential, scope: &[u8], semantic: &str, domain: Domain) -> Result<Self> {
		let mut info = Vec::with_capacity(KEY_LABEL.len() + scope.len() + 2 + semantic.len() + 1 + 8);
		info.extend_from_slice(KEY_LABEL);
		info.extend_from_slice(scope);
		append_bytes(&mut info, semantic.as_bytes())?;
		info.push(domain as u8);
		Ok(Self {
			credential,
			semantic: semantic.to_string(),
			domain,
			info,
		})
	}

	/// The semantic name these keys derive from.
	pub(crate) fn semantic(&self) -> &str {
		&self.semantic
	}

	/// The domain these keys protect.
	pub(crate) fn domain(&self) -> Domain {
		self.domain
	}

	/// `key_info` for the key at `index`.
	pub(crate) fn info(&self, index: u64) -> Result<Vec<u8>> {
		check_u53(index)?;
		let mut info = Vec::with_capacity(self.info.len() + 8);
		info.extend_from_slice(&self.info);
		info.extend_from_slice(&index.to_be_bytes());
		Ok(info)
	}

	/// The key that protects the object at `id`.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `id` exceeds `2^53-1`.
	pub(crate) fn key(&self, id: u64) -> Result<Key> {
		check_u53(id)?;
		let index = self.domain.index(id);
		Ok(Key {
			index,
			key: self.credential.derive(&self.info(index)?, &aead::AES_128_GCM),
		})
	}

	/// The key for `id`, reusing `cached` when it already covers it.
	pub(crate) fn key_in<'a>(&self, cached: &'a mut Option<Key>, id: u64) -> Result<&'a Key> {
		check_u53(id)?;
		let index = self.domain.index(id);
		if cached.as_ref().is_none_or(|key| key.index != index) {
			*cached = Some(self.key(id)?);
		}
		Ok(cached.as_ref().expect("just set"))
	}

	/// Open `payload` at `(id, 0)` with the key for `id`, reusing `cached` when it covers `id`
	/// and keeping a fresh key only once it opens something, so forgeries cannot evict it.
	pub(crate) fn open_in(
		&self,
		cached: &mut Option<Key>,
		id: u64,
		payload: &[u8],
		payload_limit: usize,
	) -> Result<Bytes> {
		check_u53(id)?;
		if let Some(key) = cached.as_ref().filter(|key| key.index == self.domain.index(id)) {
			return key.open(id, 0, payload, payload_limit);
		}
		let key = self.key(id)?;
		let opened = key.open(id, 0, payload, payload_limit)?;
		*cached = Some(key);
		Ok(opened)
	}
}

impl fmt::Debug for Keys {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Keys")
			.field("semantic", &self.semantic)
			.field("domain", &self.domain)
			.finish()
	}
}

/// One AES-128-GCM payload key: a group's, or a run of datagrams'.
pub(crate) struct Key {
	index: u64,
	key: aead::Key,
}

impl Key {
	/// Encrypt `plaintext` at `(group, frame)`, refusing identity, then size, the same order in
	/// every core.
	pub(crate) fn seal(&self, group: u64, frame: u64, plaintext: &[u8], payload_limit: usize) -> Result<Bytes> {
		seal(&self.key, group, frame, plaintext, payload_limit)
	}

	/// Decrypt `payload` at `(group, frame)`.
	///
	/// Every refusal means the object did not come from the publisher as addressed: a grouped
	/// track ends with it and a datagram is dropped, so no caller branches on which one.
	pub(crate) fn open(&self, group: u64, frame: u64, payload: &[u8], payload_limit: usize) -> Result<Bytes> {
		open(&self.key, group, frame, payload, payload_limit)
	}
}

impl fmt::Debug for Key {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Key")
			.field("index", &self.index)
			.field("key", &"<redacted>")
			.finish()
	}
}

/// The next unallocated group start or datagram timestamp of one semantic name in one domain.
///
/// Every producer of the name under a generation's scope shares it and it is never released, so
/// no identity repeats a nonce under its key. A handle holding one keeps every claim of its
/// scope alive, so a generation produced again for the scope while it can still encrypt resumes
/// above it.
#[derive(Clone)]
pub(crate) struct Claim {
	next: Arc<Mutex<u64>>,
	_scope: Arc<Claims>,
}

impl Claim {
	pub(crate) fn new(next: Arc<Mutex<u64>>, scope: Arc<Claims>) -> Self {
		Self { next, _scope: scope }
	}

	/// Allocate `id`, refusing one already allocated or one that cannot be represented. Locked
	/// across `body`, so a concurrent producer of this name cannot take the id, and committed only
	/// if `body` succeeds.
	pub(crate) fn allocate<T>(&self, id: u64, body: impl FnOnce() -> Result<T>) -> Result<T> {
		let mut next = self.next.lock().expect("claim");
		if id < *next {
			return Err(Error::Reuse);
		}
		check_u53(id)?;
		let value = body()?;
		*next = id + 1;
		Ok(value)
	}

	/// The next unallocated id.
	pub(crate) fn next(&self) -> u64 {
		*self.next.lock().expect("claim")
	}
}

impl fmt::Debug for Claim {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Claim").field("next", &self.next()).finish()
	}
}
