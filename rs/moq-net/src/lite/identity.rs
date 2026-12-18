use crate::{
	Identity,
	coding::{DecodeError, Decoder, EncodeError, Encoder},
	route::NodeName,
};

use super::Version;

/// Encode the identity a request pins as its UTF-8 bytes and minted flag, or empty and
/// unminted for none. Older versions carry nothing, so the peer resolves whichever identity
/// wins the path.
pub(super) fn encode_pin(
	w: &mut Encoder<'_>,
	version: Version,
	identity: Option<&Identity>,
) -> Result<(), EncodeError> {
	if !version.has_identity() {
		return Ok(());
	}
	match identity {
		Some(identity) => encode(w, identity),
		None => {
			w.bytes(&[])?;
			w.bool(false);
			Ok(())
		}
	}
}

/// Decode the identity a request pins: empty is none, and anything but UTF-8 of at most 256
/// bytes, or an empty one flagged minted, is refused.
pub(super) fn decode_pin(r: &mut Decoder<'_>, version: Version) -> Result<Option<Identity>, DecodeError> {
	if !version.has_identity() {
		return Ok(None);
	}
	match (r.bytes()?, r.bool()?) {
		([], false) => Ok(None),
		(bytes, minted) => decode(bytes, minted).map(Some),
	}
}

/// Encode the forwarding node a request names, or none to let the receiver select one,
/// as Node ID 0. Only lite-07 carries it, so an older peer always selects, and what is
/// set here is dropped.
pub(super) fn encode_node(w: &mut Encoder<'_>, version: Version, node: Option<NodeName>) -> Result<(), EncodeError> {
	if !version.has_routes() {
		return Ok(());
	}
	match node {
		Some(node) => super::announce::encode_node(w, node),
		None => w.varint(0),
	}
}

/// Decode the forwarding node a request names; see [`encode_node`].
pub(super) fn decode_node(r: &mut Decoder<'_>, version: Version) -> Result<Option<NodeName>, DecodeError> {
	if !version.has_routes() {
		return Ok(None);
	}
	Ok(match crate::NodeId::new(r.varint()?) {
		None => None,
		Some(relay) => Some(NodeName {
			relay,
			marked: r.bool()?,
		}),
	})
}

/// Encode the identity, its minted flag, and the epoch an announcement serves. Every route
/// carries an identity, so lite-07 refuses to announce one without. Older versions carry
/// neither, so the receiving session mints an identity of its own.
pub(super) fn encode_route(
	w: &mut Encoder<'_>,
	version: Version,
	identity: Option<&Identity>,
	epoch: u64,
) -> Result<(), EncodeError> {
	if !version.has_identity() {
		return Ok(());
	}
	encode(w, identity.ok_or(EncodeError::InvalidState)?)?;
	w.varint(epoch)
}

/// Decode lite-07's identity and epoch, refusing an identity that is empty, not UTF-8, or
/// longer than 256 bytes; see [`encode_route`].
pub(super) fn decode_forwarded(r: &mut Decoder<'_>) -> Result<(Identity, u64), DecodeError> {
	let identity = decode(r.bytes()?, r.bool()?)?;
	let epoch = r.varint()?;
	Ok((identity, epoch))
}

fn encode(w: &mut Encoder<'_>, identity: &Identity) -> Result<(), EncodeError> {
	w.bytes(identity.as_str().as_bytes())?;
	w.bool(identity.is_minted());
	Ok(())
}

fn decode(bytes: &[u8], minted: bool) -> Result<Identity, DecodeError> {
	// Checked before the UTF-8 scan, so an oversized one costs nothing to refuse.
	if bytes.len() > kixel_net::identity::MAX_LEN {
		return Err(DecodeError::InvalidValue);
	}
	let text = std::str::from_utf8(bytes).map_err(|_| DecodeError::InvalidValue)?;
	crate::identity::decoded(text, minted).map_err(|_| DecodeError::InvalidValue)
}

#[cfg(test)]
mod test;
