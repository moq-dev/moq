/// HKDF info prefix for opaque broadcast paths.
pub(crate) const PATH_LABEL: &[u8] = b"moq-e2ee-01 path";

/// HKDF info prefix for the HMAC-SHA-256 key that derives physical name nonces.
pub(crate) const NAME_MAC_LABEL: &[u8] = b"moq-e2ee-01 name-mac";

/// HKDF info prefix for the AES-128-GCM key that seals physical names.
pub(crate) const NAME_KEY_LABEL: &[u8] = b"moq-e2ee-01 name-key";

/// HKDF info prefix for payload keys.
pub(crate) const KEY_LABEL: &[u8] = b"moq-e2ee-01 key";

/// AES-GCM tag length in bytes.
pub(crate) const TAG_LEN: usize = 16;

/// Opaque path material length in bytes.
pub(crate) const PATH_LEN: usize = 16;

/// Leading HMAC bytes a physical name uses as its AES-GCM nonce.
pub(crate) const NAME_NONCE_LEN: usize = 12;

/// Padded semantic names are a multiple of this many bytes.
pub(crate) const NAME_BLOCK: usize = 16;

/// Broadcast secret length in bytes.
pub const SECRET_LEN: usize = 32;

/// `Number.MAX_SAFE_INTEGER`: the group, timestamp, and kid bound.
pub(crate) const MAX_U53: u64 = 9_007_199_254_740_991;

/// A datagram's key index is its timestamp shifted right by this many bits, so one key covers
/// at most `2^16` datagrams (each timestamp is used once) and an HKDF-Expand is amortized over a
/// run of them.
pub(crate) const DATAGRAM_KEY_SHIFT: u32 = 16;

/// Interoperable grouped-frame payload cap matching moq-net: 32 MiB.
pub(crate) const MAX_GROUPED_PAYLOAD: usize = 32 * 1024 * 1024;

/// Largest plaintext a grouped frame can carry: 32 MiB minus the tag.
pub const MAX_GROUPED_PLAINTEXT: usize = MAX_GROUPED_PAYLOAD - TAG_LEN;

/// moq-lite datagram body cap, including its header.
pub(crate) const MAX_DATAGRAM_BODY: usize = 1200;

/// The header bytes a datagram's cap reserves: a fixed 28, more than any version's widest
/// header, so a hop's choice never changes the cap.
pub(crate) const MAX_DATAGRAM_HEADER: usize = 28;

/// Largest protected datagram payload: the body cap minus the widest header.
pub(crate) const MAX_DATAGRAM_PAYLOAD: usize = MAX_DATAGRAM_BODY - MAX_DATAGRAM_HEADER;

/// Largest plaintext a datagram can carry: 1156 bytes.
pub const MAX_DATAGRAM_PLAINTEXT: usize = MAX_DATAGRAM_PAYLOAD - TAG_LEN;

/// Datagram duplicate suppression window: how many of the greatest opened timestamps are held.
pub(crate) const DATAGRAM_WINDOW: u64 = 1024;

/// Maximum length of a `bytes` field: context, broadcast name, instance, or semantic name.
pub(crate) const MAX_BYTES: usize = 0xffff;

pub(crate) fn check_u53(value: u64) -> crate::Result<()> {
	if value > MAX_U53 {
		Err(crate::Error::Identity)
	} else {
		Ok(())
	}
}

pub(crate) fn check_bytes(len: usize) -> crate::Result<()> {
	if len > MAX_BYTES {
		Err(crate::Error::Identity)
	} else {
		Ok(())
	}
}
