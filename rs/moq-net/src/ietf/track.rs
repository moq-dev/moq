//! IETF moq-transport TRACK_STATUS and its answer.

use std::borrow::Cow;

use num_enum::{IntoPrimitive, TryFromPrimitive};

use crate::{
	Path,
	coding::*,
	ietf::{Filter, Location, Properties, RequestId, Subscribe},
};

use super::Message;
use super::namespace::encode_track;

use super::Version;

/// TrackStatus message (0x0d), with the same wire format as SUBSCRIBE. The response is
/// REQUEST_OK.
#[derive(Clone, Debug)]
pub struct TrackStatus<'a> {
	/// The credential authorizing this request alone.
	pub authorization_token: Option<super::token::RequestToken>,
	pub request_id: RequestId,
	pub track_namespace: Path,
	pub track_name: Cow<'a, str>,
	/// Whether the requester wants Track Properties on the answer (INCLUDE_PROPERTIES,
	/// draft-22).
	pub properties_wanted: bool,
}

impl TrackStatus<'_> {
	/// Copy the borrowed track name, so the request outlives the bytes it came from.
	pub fn into_owned(self) -> TrackStatus<'static> {
		TrackStatus {
			request_id: self.request_id,
			authorization_token: self.authorization_token,
			track_namespace: self.track_namespace,
			track_name: Cow::Owned(self.track_name.into_owned()),
			properties_wanted: self.properties_wanted,
		}
	}
}

impl<'a> Message<'a> for TrackStatus<'a> {
	const ID: u64 = 0x0d;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		self.request_id.encode(w, version)?;
		encode_track(w, &self.track_namespace, &self.track_name)?;

		// Only the opt-out is worth bytes, and an older peer would read the
		// parameter as unknown, which is a protocol violation.
		let include_properties = (!self.properties_wanted && Filter::is_draft20(version)).then_some(false);
		encode_params!(w, version,
			0x03 => self.authorization_token.clone(),
			0x35 => include_properties,
		);
		Ok(())
	}

	/// Every draft defines TRACK_STATUS as identical to SUBSCRIBE, so it decodes as one and
	/// keeps what names the track and shapes the answer. The rest goes unread: there is no
	/// subscription for it to configure.
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let subscribe = Subscribe::decode_msg(r, version)?;
		Ok(Self {
			request_id: subscribe.request_id,
			authorization_token: subscribe.authorization_token,
			track_namespace: subscribe.track_namespace,
			track_name: subscribe.track_name,
			properties_wanted: subscribe.properties_wanted,
		})
	}
}

/// TRACK_STATUS_OK: what a SUBSCRIBE_OK would say about the track, with no subscription,
/// sent as a REQUEST_OK with Track Properties.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackStatusOk {
	/// The largest Location in the track (LARGEST_OBJECT), absent while it has no content.
	pub largest: Option<Location>,

	/// The Track Properties.
	pub properties: Properties,
}

impl<'a> Message<'a> for TrackStatusOk {
	/// REQUEST_OK.
	const ID: u64 = 0x07;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		// The parameters SUBSCRIBE_OK carries.
		encode_params!(w, version,
			0x09 => self.largest,
		);

		// Track Properties are the final field, so nothing may follow.
		self.properties.encode(w, version)?;
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		// Read as SUBSCRIBE_OK's are: EXPIRES is ignored.
		decode_params!(r, version,
			0x08 => _expires: Option<u64>,
			0x09 => largest: Option<Location>,
		);
		let properties = Properties::decode(r, version)?;

		Ok(Self { largest, properties })
	}
}

#[derive(Clone, Copy, Debug, TryFromPrimitive, IntoPrimitive)]
#[repr(u64)]
pub enum TrackStatusCode {
	InProgress = 0x00,
	NotFound = 0x01,
	NotAuthorized = 0x02,
	Ended = 0x03,
}

impl Encode<Version> for TrackStatusCode {
	fn encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.varint(u64::from(*self))?;
		Ok(())
	}
}

impl<'a> Decode<'a, Version> for TrackStatusCode {
	fn decode(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		Self::try_from(r.varint()?).map_err(|_| DecodeError::InvalidValue)
	}
}

#[cfg(test)]
mod tests;
