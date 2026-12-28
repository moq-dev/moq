use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

use rand::{Rng, RngExt};

use crate::Duration;
use crate::MAX_CID_SIZE;
use crate::shared::ConnectionId;

/// Generates the connection IDs an endpoint issues
///
/// Shared by reference, so one generator can serve several endpoints, and a wrapper can observe
/// every ID an inner generator issues.
pub trait CidGenerator: Send + Sync {
	/// Generates a new CID
	///
	/// Connection IDs MUST NOT contain any information that can be used by
	/// an external observer (that is, one that does not cooperate with the
	/// issuer) to correlate them with other connection IDs for the same
	/// connection. They MUST have high entropy, e.g. due to encrypted data
	/// or cryptographic-grade random data.
	fn generate_cid(&self) -> ConnectionId;

	/// Whether this endpoint may send a stateless reset for an unknown `cid`
	///
	/// When sharing a reset key, reject every ID another live endpoint owns. Other false
	/// positives are permitted, but increase the cost of handling invalid packets.
	fn validate(&self, _cid: ConnectionId) -> bool {
		true
	}

	/// Returns the length of a CID for connections created by this generator
	fn cid_len(&self) -> usize;
	/// How many bits of a generated CID differ between CIDs, which bounds how many the endpoint
	/// can hold at once before [`generate_cid`](Self::generate_cid) cannot find a free one
	///
	/// Defaults to every bit of the CID. A generator that spends some on a checksum or a shard
	/// names the rest.
	fn entropy_bits(&self) -> u32 {
		(self.cid_len() * 8) as u32
	}
	/// Returns the lifetime of generated Connection IDs
	///
	/// Connection IDs will be retired after the returned `Duration`, if any (the default is none).
	/// Assumed to be constant.
	fn cid_lifetime(&self) -> Option<Duration> {
		None
	}
}

/// Generates purely random connection IDs of a specified length
///
/// Random CIDs can be smaller than the default authenticated CIDs, but cannot be
/// usefully [`validate`](CidGenerator::validate)d unless they name a shard.
#[derive(Debug, Clone)]
pub struct RandomConnectionIdGenerator {
	cid_len: usize,
	lifetime: Option<Duration>,
	shard: Option<Shard>,
}

impl Default for RandomConnectionIdGenerator {
	fn default() -> Self {
		Self {
			cid_len: 8,
			lifetime: None,
			shard: None,
		}
	}
}

/// One endpoint's slot in a group sharing a port, which its connection IDs name.
#[derive(Debug, Clone)]
struct Shard {
	index: u16,
	count: u16,
	/// Members per generation and whether this process serves the group alone.
	handoff: Option<(u16, Arc<AtomicBool>)>,
}

impl Shard {
	/// A first byte congruent to `index` modulo `count`, keeping as much of the byte random as
	/// the group size leaves: `256 / count` values.
	fn prefix(&self) -> u8 {
		let count = u32::from(self.count);
		let stride = crate::entropy::rng().random_range(0..256 / count);
		(stride * count + u32::from(self.index)) as u8
	}

	fn owns(&self, cid: &[u8]) -> bool {
		if cid[SHARD_MARKER_BYTE] & SHARD_MARKER != SHARD_MARKER {
			return false;
		}
		let index = u16::from(cid[0]) % self.count;
		index == self.index
			|| self.handoff.as_ref().is_some_and(|(members, alone)| {
				index % members == self.index % members && alone.load(Ordering::Acquire)
			})
	}
}

/// The byte of a sharded CID that carries [`SHARD_MARKER`].
const SHARD_MARKER_BYTE: usize = 3;
/// Both bits overlay the reserved key-encryption pattern of an SRT data header; see
/// [`RandomConnectionIdGenerator::set_shard`].
const SHARD_MARKER: u8 = 0x18;

impl RandomConnectionIdGenerator {
	/// Initialize Random CID generator with a fixed CID length
	///
	/// The given length must be less than or equal to MAX_CID_SIZE.
	pub fn new(cid_len: usize) -> Self {
		debug_assert!(cid_len <= MAX_CID_SIZE);
		Self {
			cid_len,
			..Self::default()
		}
	}

	/// Set the lifetime of CIDs created by this generator.
	#[cfg(any(test, feature = "_fuzz"))]
	#[cfg_attr(
		all(feature = "_fuzz", not(test)),
		expect(dead_code, reason = "used by CID lifetime tests")
	)]
	pub(crate) fn set_lifetime(&mut self, d: Duration) -> &mut Self {
		self.lifetime = Some(d);
		self
	}

	/// Name shard `index` of a `count`-endpoint group in every CID
	///
	/// The first byte is congruent to `index` modulo `count`, so a `SO_REUSEPORT` steering filter
	/// that reduces a packet's first destination CID byte modulo the group size delivers it to the
	/// endpoint that issued the CID. The fourth byte also sets both bits of `0x18`, which overlay
	/// the reserved key-encryption pattern of an SRT data header, so the filter can tell a short
	/// header from another protocol sharing the port. Every other bit stays random: a client
	/// chooses the Initial's destination CID, so it can steer every connection to one shard, and
	/// that shard alone has to have IDs to spare. [`validate`](CidGenerator::validate)
	/// then refuses a CID without this shard's prefix and the marker, so a stray packet is dropped
	/// rather than answered with a stateless reset for a connection a sibling owns.
	///
	/// Pass `None` for a single generation. For handoff, pass the number of equal generations
	/// and a flag shared by this process's workers (`kuic_sock::shard::Shard::handoff`).
	/// While the flag is true, this endpoint also resets stale IDs of its position in other
	/// generations. Clear it before handing sockets over, start successors with it clear,
	/// and set it only once this generation steers alone.
	///
	/// Panics unless `index < count <= 256`, the CID can carry the marker, and the number
	/// of generations is nonzero and divides `count`.
	pub fn set_shard(&mut self, index: u16, count: u16, handoff: Option<(u16, Arc<AtomicBool>)>) -> &mut Self {
		assert!(
			index < count && count <= 256,
			"shard {index} of {count} cannot be named by one byte"
		);
		assert!(
			self.cid_len > SHARD_MARKER_BYTE,
			"a {}-byte CID cannot carry the shard marker",
			self.cid_len
		);
		let handoff = handoff.map(|(generations, alone)| {
			assert!(
				generations > 0 && count.is_multiple_of(generations),
				"{count} shards cannot split into {generations} generations"
			);
			(count / generations, alone)
		});
		self.shard = Some(Shard { index, count, handoff });
		self
	}
}

impl CidGenerator for RandomConnectionIdGenerator {
	fn generate_cid(&self) -> ConnectionId {
		let mut bytes_arr = [0; MAX_CID_SIZE];
		crate::entropy::rng().fill_bytes(&mut bytes_arr[..self.cid_len]);
		if let Some(shard) = &self.shard {
			bytes_arr[0] = shard.prefix();
			bytes_arr[SHARD_MARKER_BYTE] |= SHARD_MARKER;
		}

		ConnectionId::new(&bytes_arr[..self.cid_len])
	}

	fn validate(&self, cid: ConnectionId) -> bool {
		cid.len() == self.cid_len && self.shard.as_ref().is_none_or(|shard| shard.owns(&cid))
	}

	/// Provide the length of dst_cid in short header packet
	fn cid_len(&self) -> usize {
		self.cid_len
	}

	fn cid_lifetime(&self) -> Option<Duration> {
		self.lifetime
	}

	fn entropy_bits(&self) -> u32 {
		let spent = self.shard.as_ref().map_or(0, |shard| {
			// The prefix byte keeps `256 / count` values, and the marker fixes two bits.
			8 - (256 / u32::from(shard.count)).ilog2() + 2
		});
		(self.cid_len * 8) as u32 - spent
	}
}

/// Generates 8-byte connection IDs that can be efficiently
/// [`validate`](CidGenerator::validate)d
///
/// The current layout uses SipHash-2-4 for a keyed 24-bit tag. During the 0.22 rollout, generators
/// derived from a reset secret also accept the legacy 3+5 FxHasher layout.
pub struct HashedConnectionIdGenerator {
	key: (u64, u64),
	legacy_key: Option<u64>,
	lifetime: Option<Duration>,
}

impl HashedConnectionIdGenerator {
	/// Create a generator with a random key
	pub fn new() -> Self {
		let mut key = [0; 16];
		crate::entropy::rng().fill_bytes(&mut key);
		Self::from_sip_key(key, None)
	}

	/// Create a generator with a specific key
	///
	/// Allows [`validate`](CidGenerator::validate) to recognize a consistent set of
	/// connection IDs across restarts
	#[cfg(test)]
	pub fn from_key(key: u64) -> Self {
		let mut sip_key = [0; 16];
		sip_key[..8].copy_from_slice(&key.to_le_bytes());
		sip_key[8..].copy_from_slice(&key.rotate_left(32).to_le_bytes());
		Self::from_sip_key(sip_key, Some(key))
	}

	/// Create a generator from reset-secret-derived keys.
	pub(crate) fn from_reset_keys(sip_key: [u8; 16], legacy_key: u64) -> Self {
		Self::from_sip_key(sip_key, Some(legacy_key))
	}

	fn from_sip_key(key: [u8; 16], legacy_key: Option<u64>) -> Self {
		Self {
			key: (
				u64::from_le_bytes(key[..8].try_into().unwrap()),
				u64::from_le_bytes(key[8..].try_into().unwrap()),
			),
			legacy_key,
			lifetime: None,
		}
	}
}

impl Default for HashedConnectionIdGenerator {
	fn default() -> Self {
		Self::new()
	}
}

impl CidGenerator for HashedConnectionIdGenerator {
	fn generate_cid(&self) -> ConnectionId {
		let mut bytes_arr = [0; NONCE_LEN + SIGNATURE_LEN];
		let (nonce, tag) = bytes_arr.split_at_mut(NONCE_LEN);
		crate::entropy::rng().fill_bytes(nonce);
		tag.copy_from_slice(&sip_signature(self.key, nonce));
		ConnectionId::new(&bytes_arr)
	}

	fn validate(&self, cid: ConnectionId) -> bool {
		if cid.len() != NONCE_LEN + SIGNATURE_LEN {
			return false;
		}

		let (nonce, tag) = cid.split_at(NONCE_LEN);
		if sip_signature(self.key, nonce) == tag[..] {
			return true;
		}

		// Temporary rolling-upgrade shim. Delete the legacy 3+5 layout on the next version bump.
		if let Some(key) = self.legacy_key {
			let (nonce, tag) = cid.split_at(LEGACY_NONCE_LEN);
			if legacy_signature(key, nonce) == tag[..] {
				return true;
			}
		}
		false
	}

	fn cid_len(&self) -> usize {
		NONCE_LEN + SIGNATURE_LEN
	}

	fn entropy_bits(&self) -> u32 {
		(NONCE_LEN * 8) as u32
	}

	fn cid_lifetime(&self) -> Option<Duration> {
		self.lifetime
	}
}

fn sip_signature(key: (u64, u64), nonce: &[u8]) -> [u8; SIGNATURE_LEN] {
	use siphasher::sip::SipHasher24;
	use std::hash::Hasher;

	let mut hasher = SipHasher24::new_with_keys(key.0, key.1);
	hasher.write(nonce);
	hasher.finish().to_le_bytes()[..SIGNATURE_LEN].try_into().unwrap()
}

fn legacy_signature(key: u64, nonce: &[u8]) -> [u8; LEGACY_SIGNATURE_LEN] {
	use std::hash::Hasher;

	let mut hasher = rustc_hash::FxHasher::default();
	hasher.write_u64(key);
	hasher.write(nonce);
	hasher.finish().to_le_bytes()[..LEGACY_SIGNATURE_LEN]
		.try_into()
		.unwrap()
}

// The random part bounds the CIDs held at once to about 1 trillion.
const NONCE_LEN: usize = 5;
const SIGNATURE_LEN: usize = 3;
// Temporary rolling-upgrade shim. Delete these constants and its validator branch next bump.
const LEGACY_NONCE_LEN: usize = 3;
const LEGACY_SIGNATURE_LEN: usize = 5;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn validate_keyed_cid() {
		let generator = HashedConnectionIdGenerator::from_key(42);
		let cid = generator.generate_cid();
		assert_eq!(cid.len(), 5 + 3);
		assert!(generator.validate(cid));
		assert!(!HashedConnectionIdGenerator::from_key(43).validate(cid));
		assert_eq!(generator.entropy_bits(), 40);
	}

	#[test]
	fn validate_legacy_keyed_cid_during_rollout() {
		let key = 42;
		let generator = HashedConnectionIdGenerator::from_key(key);
		let nonce = [1, 2, 3];
		let mut cid = [0; 8];
		cid[..3].copy_from_slice(&nonce);
		cid[3..].copy_from_slice(&legacy_signature(key, &nonce));
		assert!(generator.validate(ConnectionId::new(&cid)));
		assert!(!HashedConnectionIdGenerator::from_key(key + 1).validate(ConnectionId::new(&cid)));
	}

	fn sharded(index: u16, count: u16) -> RandomConnectionIdGenerator {
		let mut generator = RandomConnectionIdGenerator::default();
		generator.set_shard(index, count, None);
		generator
	}

	/// Bits that vary across `cids`: a fixed bit is entropy the generator lost.
	fn varying_bits(cids: &[ConnectionId]) -> u32 {
		let (mut ones, mut zeros) = ([0u8; 8], [0u8; 8]);
		for cid in cids {
			for (i, byte) in cid.iter().enumerate() {
				ones[i] |= byte;
				zeros[i] |= !byte;
			}
		}
		(0..8).map(|i| (ones[i] & zeros[i]).count_ones()).sum()
	}

	/// The steering filter's only requirement: whatever first byte a shard issues reduces back
	/// to that shard, at every group size including the one-value-per-shard ceiling.
	#[test]
	fn a_shard_cid_names_its_shard() {
		for count in [1u16, 2, 3, 7, 8, 64, 255, 256] {
			for index in 0..count {
				let generator = sharded(index, count);
				for _ in 0..32 {
					let cid = generator.generate_cid();
					assert_eq!(cid.len(), generator.cid_len());
					assert_eq!(u16::from(cid[0]) % count, index);
					assert_eq!(cid[3] & 0x18, 0x18, "CID lacks the non-SRT marker");
					assert!(generator.validate(cid));
				}
			}
		}
	}

	/// A client picks the Initial's destination CID, so it can steer every connection to one
	/// shard, and that shard alone has to keep a wide space: only the prefix byte and the two
	/// marker bits are spent on the encoding. When the prefix took a byte of a 3-byte nonce, a
	/// 256-way shard had 65,536 CIDs, and the endpoint spins looking for a free one once they are
	/// taken.
	#[test]
	fn a_full_size_shard_keeps_its_entropy() {
		let generator = sharded(0, 256);
		let cids: Vec<_> = (0..1024).map(|_| generator.generate_cid()).collect();
		assert_eq!(varying_bits(&cids), 64 - 8 - 2);
	}

	/// The unsharded path spends nothing on the encoding.
	#[test]
	fn an_unsharded_cid_keeps_its_entropy() {
		let generator = RandomConnectionIdGenerator::default();
		let cids: Vec<_> = (0..1024).map(|_| generator.generate_cid()).collect();
		assert_eq!(varying_bits(&cids), 64);
	}

	/// What a generator reports is what its CIDs vary in, so the endpoint's exhaustion check
	/// matches the space `generate_cid` draws from.
	#[test]
	fn entropy_bits_counts_the_varying_bits() {
		let hashed = HashedConnectionIdGenerator::new();
		let cids: Vec<_> = (0..4096).map(|_| hashed.generate_cid()).collect();
		// The signature follows the nonce, so every bit of the CID varies but only the nonce's are free.
		assert_eq!(hashed.entropy_bits(), 40);
		assert!(varying_bits(&cids) >= 56);

		for count in [1u16, 4, 64, 256] {
			let generator = sharded(0, count);
			let cids: Vec<_> = (0..8192).map(|_| generator.generate_cid()).collect();
			assert_eq!(generator.entropy_bits(), varying_bits(&cids), "{count} shards");
		}
		assert_eq!(RandomConnectionIdGenerator::new(4).entropy_bits(), 32);
	}

	/// A CID of another length cannot have come from this generator, and is refused rather than split.
	#[test]
	fn hashed_validate_refuses_other_lengths() {
		let generator = HashedConnectionIdGenerator::new();
		for len in [0, 1, 2, 3, 7, 9, 20] {
			assert!(!generator.validate(ConnectionId::new(&vec![0; len])), "{len} bytes");
		}
	}

	/// A shard refuses a sibling's CIDs and CIDs without the marker, so a misrouted or foreign
	/// packet is dropped rather than reset.
	#[test]
	fn a_shard_refuses_what_it_did_not_issue() {
		let first = sharded(0, 4);
		let cid = sharded(1, 4).generate_cid();
		assert!(!first.validate(cid), "took a sibling's CID");

		let mut unmarked = sharded(0, 4).generate_cid();
		unmarked[3] &= !0x18;
		assert!(!first.validate(unmarked), "took a CID without the marker");
	}

	/// A handoff changes which stale IDs we can reset, never which IDs we issue.
	#[test]
	fn only_a_lone_generation_takes_the_others_position() {
		let alone = Arc::new(AtomicBool::new(false));
		let mut generator = RandomConnectionIdGenerator::default();
		generator.set_shard(5, 8, Some((2, alone.clone())));
		let worker = generator.clone();
		for serving_alone in [true, false, true] {
			alone.store(serving_alone, Ordering::Release);
			assert_eq!(worker.generate_cid()[0] % 8, 5);
			for prefix in 0..=u8::MAX {
				let mut cid = [0; 8];
				cid[0] = prefix;
				cid[3] = SHARD_MARKER;
				let owned = prefix % 8 == 5 || (serving_alone && prefix % 8 == 1);
				assert_eq!(worker.validate(ConnectionId::new(&cid)), owned);
				assert!(!worker.validate(ConnectionId::new(&cid[..7])));
			}
		}
		assert!(!sharded(5, 8).validate(sharded(1, 8).generate_cid()));
	}

	#[test]
	#[should_panic]
	fn generations_must_split_the_group_evenly() {
		RandomConnectionIdGenerator::default().set_shard(0, 6, Some((4, Arc::default())));
	}

	#[test]
	#[should_panic]
	fn a_shard_past_the_group_is_refused() {
		RandomConnectionIdGenerator::default().set_shard(4, 4, None);
	}

	#[test]
	#[should_panic]
	fn a_group_past_one_byte_is_refused() {
		RandomConnectionIdGenerator::default().set_shard(0, 257, None);
	}

	#[test]
	#[should_panic]
	fn a_cid_too_short_for_the_marker_is_refused() {
		RandomConnectionIdGenerator::new(3).set_shard(0, 2, None);
	}
}
