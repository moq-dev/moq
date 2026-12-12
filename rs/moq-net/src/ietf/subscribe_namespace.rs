//! IETF moq-transport subscribe namespace messages

use crate::{Path, coding::*, ietf::RequestId};

use super::Message;
use super::hidden::HIDDEN_PARAM;
use super::namespace::{decode_namespace, encode_namespace};
use super::publish_namespace::{AdvertParams, Negotiated};

use super::Version;

/// SUBSCRIBE_NAMESPACE message (type 0x50).
#[derive(Clone, Debug)]
pub struct SubscribeNamespace {
	/// The credential authorizing this request alone.
	pub authorization_token: Option<super::token::RequestToken>,
	pub request_id: RequestId,
	pub namespace: Path,
	/// MoQ Hidden: also advertise hidden namespaces. Only sent to a peer that declared
	/// the extension; absent means false.
	pub hidden: bool,
}

/// The HIDDEN parameter value to write: absent unless opted in.
fn hidden_param(hidden: bool) -> Option<u64> {
	hidden.then_some(1)
}

/// Read the HIDDEN parameter value. 0 and absent both mean not opted in.
fn hidden_from_param(value: Option<u64>) -> Result<bool, DecodeError> {
	match value {
		None | Some(0) => Ok(false),
		Some(1) => Ok(true),
		Some(_) => Err(DecodeError::InvalidValue),
	}
}

impl<'a> Message<'a> for SubscribeNamespace {
	const ID: u64 = 0x50;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		self.request_id.encode(w, version)?;
		encode_namespace(w, &self.namespace)?;
		encode_params!(w, version, 0x03 => self.authorization_token.clone(), HIDDEN_PARAM => hidden_param(self.hidden));
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let request_id = RequestId::decode(r, version)?;
		let namespace = decode_namespace(r)?;
		decode_params!(r, version,
			0x03 => authorization_token: Vec<super::token::RequestToken>,
			HIDDEN_PARAM => hidden: Option<u64>,
		);
		let hidden = hidden_from_param(hidden)?;
		// Last, so a malformed field closes the session before a token refusal.
		let authorization_token = super::token::single(authorization_token)?;

		Ok(Self {
			authorization_token,
			request_id,
			namespace,
			hidden,
		})
	}
}

/// NAMESPACE message (0x08), sent on the SUBSCRIBE_NAMESPACE bidi stream.
/// Indicates a namespace suffix matching the subscribed prefix is active.
///
/// Through draft-22 the base message carries only the suffix, and a session that negotiated
/// the MoQ Cluster extension appends a Parameters field carrying HOP_PATH and ROUTE_COST
/// (see [`super::cluster`]). Draft-23 (section 9.15) gives every NAMESPACE that field, and
/// defines no parameter for it: without an extension it is an empty block.
#[derive(Clone, Debug)]
pub struct Namespace {
	pub suffix: Path,

	/// The extension parameters. `Some` selects the extended form; `None` the base one.
	/// An endpoint must not append them on a session without MoQ Cluster.
	pub params: Option<AdvertParams>,
}

impl Namespace {
	/// Whether every NAMESPACE carries a Parameters field (draft-23 section 9.15), not only
	/// one on a session whose extension defines it.
	fn has_params(version: Version) -> bool {
		!matches!(version, Version::Draft18 | Version::Draft20 | Version::Draft22)
	}

	/// Decode the message body, expecting the extended form when the session negotiated
	/// an extension that defines it. See [`super::PublishNamespace::decode_body`].
	pub fn decode_body(r: &mut Decoder<'_>, version: Version, negotiated: Negotiated) -> Result<Self, DecodeError> {
		let suffix = decode_namespace(r)?;

		let params = match negotiated.extended() {
			true => Some(super::publish_namespace::decode_advert_params(r, version, negotiated)?),
			// The draft defines no parameter for NAMESPACE and an unknown one cannot be
			// skipped (section 9.19), so without an extension the block must be empty.
			false if Self::has_params(version) => {
				decode_params!(r, version,);
				None
			}
			// Through draft-22 the base form has no Parameters field at all, so there is
			// nothing to read (and nothing to reject).
			false => None,
		};

		Ok(Self { suffix, params })
	}
}

impl<'a> Message<'a> for Namespace {
	const ID: u64 = 0x08;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		encode_namespace(w, &self.suffix)?;
		match &self.params {
			Some(params) => super::publish_namespace::encode_advert_params(w, version, params),
			None if Self::has_params(version) => {
				encode_params!(w, version,);
				Ok(())
			}
			None => Ok(()),
		}
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		Self::decode_body(r, version, Negotiated::default())
	}
}

/// NAMESPACE_DONE message (0x0E), sent on the SUBSCRIBE_NAMESPACE bidi stream.
/// Indicates a namespace suffix matching the subscribed prefix is no longer active.
#[derive(Clone, Debug)]
pub struct NamespaceDone {
	pub suffix: Path,
}

impl<'a> Message<'a> for NamespaceDone {
	const ID: u64 = 0x0E;

	fn encode_msg(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		encode_namespace(w, &self.suffix)?;
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		let suffix = decode_namespace(r)?;
		Ok(Self { suffix })
	}
}

#[cfg(test)]
mod tests;
