//! The path IDs and statuses that [RFC 10069]'s frames and transport parameter carry
//!
//! [RFC 10069]: https://www.rfc-editor.org/rfc/rfc10069

use crate::VarInt;

/// Identifies a path within its connection: 32 bits, since RFC 10069 section 2.4 folds it into
/// the AEAD nonce
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Id(pub(crate) u32);

impl Id {
	/// The path the handshake ran on, which every connection has
	pub(crate) const ZERO: Self = Self(0);

	/// The ID a peer sent, or `None` past the 32 bits RFC 10069 section 2.1 allows
	pub(crate) fn from_varint(x: VarInt) -> Option<Self> {
		u32::try_from(x.into_inner()).ok().map(Self)
	}
}

impl From<Id> for VarInt {
	fn from(id: Id) -> Self {
		Self::from_u32(id.0)
	}
}

/// How an endpoint wants a path used, which it tells its peer
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
	/// Carries traffic as the scheduler sees fit
	Available,
	/// Carries traffic only while no available path is answering
	Backup,
}
