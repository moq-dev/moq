/*
9.13. PUBLISH
The publisher sends the PUBLISH control message to initiate a subscription to a track. The receiver verifies the publisher is authorized to publish this track.

PUBLISH Message {
  Type (i) = 0x1D,
  Length (i),
  Request ID (i),
  Track Namespace (tuple),
  Track Name Length (i),
  Track Name (..),
  Track Alias (i),
  Group Order (8),
  Content Exists (8),
  [Largest Location (Location),]
  Forward (8),
  Number of Parameters (i),
  Parameters (..) ...,
}
Figure 15: MOQT PUBLISH Message
Request ID: See Section 9.1.

Track Namespace: Identifies a track's namespace as defined in (Section 2.4.1)

Track Name: Identifies the track name as defined in (Section 2.4.1).

Track Alias: The identifer used for this track in Subgroups or Datagrams (see Section 10.1). The same Track Alias MUST NOT be used to refer to two different Tracks simultaneously. If a subscriber receives a PUBLISH that uses the same Track Alias as a different track with an active subscription, it MUST close the session with error DUPLICATE_TRACK_ALIAS.

Group Order: Indicates the subscription will be delivered in Ascending (0x1) or Descending (0x2) order by group. See Section 7. Values of 0x0 and those larger than 0x2 are a protocol error.

Content Exists: 1 if an object has been published on this track, 0 if not. If 0, then the Largest Group ID and Largest Object ID fields will not be present. Any other value is a protocol error and MUST terminate the session with a PROTOCOL_VIOLATION (Section 3.4).

Largest Location: The location of the largest object available for this track.

Forward: The forward mode for this subscription. Any value other than 0 or 1 is a PROTOCOL_VIOLATION. 0 indicates the publisher will not transmit any objects until the subscriber sets the Forward State to 1. 1 indicates the publisher will start transmitting objects immediately, even before PUBLISH_OK.

Parameters: The parameters are defined in Section 9.2.1.

A subscriber receiving a PUBLISH for a Track it does not wish to receive SHOULD send PUBLISH_ERROR with error code UNINTERESTED, and abandon reading any publisher initiated streams associated with that subscription using a STOP_SENDING frame.

9.14. PUBLISH_OK
The subscriber sends a PUBLISH_OK control message to acknowledge the successful authorization and acceptance of a PUBLISH message, and establish a subscription.

PUBLISH_OK Message {
  Type (i) = 0x1E,
  Length (i),
  Request ID (i),
  Forward (8),
  Subscriber Priority (8),
  Group Order (8),
  Filter Type (i),
  [Start Location (Location)],
  [End Group (i)],
  Number of Parameters (i),
  Parameters (..) ...,
}
Figure 16: MOQT PUBLISH_OK Message
Request ID: The Request ID of the PUBLISH this message is replying to Section 9.13.

Forward: The Forward State for this subscription, either 0 (don't forward) or 1 (forward).

Subscriber Priority: The Subscriber Priority for this subscription.

Group Order: Indicates the subscription will be delivered in Ascending (0x1) or Descending (0x2) order by group. See Section 7. Values of 0x0 and those larger than 0x2 are a protocol error. This overwrites the GroupOrder specified PUBLISH.

Filter Type, Start Location, End Group: See Section 9.7.

Parameters: Parameters associated with this message.

9.15. PUBLISH_ERROR
The subscriber sends a PUBLISH_ERROR control message to reject a subscription initiated by PUBLISH.

PUBLISH_ERROR Message {
  Type (i) = 0x1F,
  Length (i),
  Request ID (i),
  Error Code (i),
  Error Reason (Reason Phrase),
}
Figure 17: MOQT PUBLISH_ERROR Message
Request ID: The Request ID of the PUBLISH this message is replying to Section 9.13.

Error Code: Identifies an integer error code for failure.

Error Reason: Provides the reason for subscription error. See Section 1.4.3.

The application SHOULD use a relevant error code in PUBLISH_ERROR, as defined below:

INTERNAL_ERROR (0x0):
An implementation specific or generic error occurred.

UNAUTHORIZED (0x1):
The publisher is not authorized to publish the given namespace or track.

TIMEOUT (0x2):
The subscription could not be established before an implementation specific timeout.

NOT_SUPPORTED (0x3):
The endpoint does not support the PUBLISH method.

UNINTERESTED (0x4):
The namespace or track is not of interest to the endpoint.

*/

use std::borrow::Cow;

use crate::{
	Path,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
	ietf::{
		Filter, GroupOrder, Location, Properties, RequestId,
		namespace::{decode_track, encode_track},
	},
};

use super::Message;

use super::Version;

/// PUBLISH_DONE statuses emitted by this implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublishDoneStatus {
	/// An implementation-specific failure ended the subscription.
	InternalError,
	/// The subscriber is no longer authorized for the track.
	Unauthorized,
	/// The track is no longer being published.
	TrackEnded,
	/// A requested subscription update could not be applied.
	UpdateFailed,
	/// A relay found the track malformed, so it ended every subscription to it.
	MalformedTrack,
	/// The authorization token that authorized the subscription expired. Registered from
	/// draft-23 on (section 12.4), so only [`PublishDoneStatus::token_expired`] picks it.
	ExpiredAuthToken,
}

impl PublishDoneStatus {
	/// The status for a subscription whose authorization token expired.
	///
	/// Draft-23 registers EXPIRED_AUTH_TOKEN for it (section 12.4, moq-transport PR 1970).
	/// Earlier drafts register no token expiry, and their EXPIRED means the subscription's
	/// own lifetime ran out, so there the subscriber is told it is no longer authorized.
	pub(crate) const fn token_expired(version: Version) -> Self {
		match version {
			Version::Draft18 | Version::Draft20 | Version::Draft22 => Self::Unauthorized,
			_ => Self::ExpiredAuthToken,
		}
	}

	/// Return the registered wire code. Draft-22 removed SUBSCRIPTION_ENDED (0x3), which
	/// this implementation never emitted, and draft-23 added EXPIRED_AUTH_TOKEN (0x7); the
	/// rest of the registry is the same in every draft.
	pub(crate) const fn code(self) -> u64 {
		match self {
			Self::InternalError => 0x0,
			Self::Unauthorized => 0x1,
			Self::TrackEnded => 0x2,
			Self::UpdateFailed => 0x8,
			Self::MalformedTrack => 0x12,
			Self::ExpiredAuthToken => 0x7,
		}
	}
}

/// Used to be called SubscribeDone
#[derive(Clone, Debug)]
pub struct PublishDone<'a> {
	pub status_code: u64,
	pub stream_count: u64,
	pub reason_phrase: Cow<'a, str>,
}

impl PublishDone<'_> {
	/// Copy the borrowed reason, so the message outlives the bytes it came from.
	pub fn into_owned(self) -> PublishDone<'static> {
		PublishDone {
			status_code: self.status_code,
			stream_count: self.stream_count,
			reason_phrase: Cow::Owned(self.reason_phrase.into_owned()),
		}
	}
}

impl PublishDone<'_> {
	/// How the publisher ended the subscription: cleanly, or with the error its status names.
	pub(crate) fn end(&self, version: Version) -> Result<(), crate::Error> {
		match self.status_code {
			code if code == PublishDoneStatus::TrackEnded.code() => Ok(()),
			code if code == PublishDoneStatus::Unauthorized.code() => {
				Err(crate::Error::Stream(crate::StreamError::Unauthorized))
			}
			// The peer's code, as a moq-lite MALFORMED_TRACK reset reads, so bindings name it.
			code if code == PublishDoneStatus::MalformedTrack.code() => {
				Err(crate::Error::Stream(crate::StreamError::MalformedTrack))
			}
			// SUBSCRIPTION_ENDED: the subscription reached the end its filter asked for.
			// Draft-22 removed it and left 0x3 unassigned.
			0x3 if matches!(version, Version::Draft18) => Ok(()),
			// EXPIRED_AUTH_TOKEN, registered from draft-23: the token that authorized the
			// subscription expired. Read as the UNAUTHORIZED an earlier draft's publisher
			// sends for the same end, so a subscriber and a relay act on it as they always
			// have. Before draft-23 the value is unassigned and stays the peer's code.
			code if code == PublishDoneStatus::ExpiredAuthToken.code()
				&& !matches!(version, Version::Draft18 | Version::Draft20 | Version::Draft22) =>
			{
				Err(crate::Error::Stream(crate::StreamError::Unauthorized))
			}
			code => Err(crate::Error::Remote(u32::try_from(code).unwrap_or(u32::MAX))),
		}
	}
}

impl<'a> Message<'a> for PublishDone<'a> {
	const ID: u64 = 0x0b;

	fn encode_msg(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.varint(self.status_code)?;
		w.varint(self.stream_count)?;
		w.string(&self.reason_phrase)?;
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		let status_code = r.varint()?;
		let stream_count = r.varint()?;
		let reason_phrase = Cow::Borrowed(r.str()?);

		Ok(Self {
			status_code,
			stream_count,
			reason_phrase,
		})
	}
}

#[derive(Debug)]
pub struct Publish<'a> {
	/// The credential authorizing this request alone.
	pub authorization_token: Option<super::token::RequestToken>,
	pub request_id: RequestId,
	pub track_namespace: Path,
	pub track_name: Cow<'a, str>,
	pub track_alias: u64,
	pub largest_location: Option<Location>,
	pub forward: bool,

	/// Metadata about the track, sent as Track Properties.
	pub properties: Properties,
	/// The subscription's SUBSCRIBER_PRIORITY (draft-22), `None` when absent: 128.
	pub subscriber_priority: Option<u8>,
	/// The subscription's GROUP_ORDER (draft-22), `None` when absent: the track's own.
	pub group_order: Option<GroupOrder>,
	/// The subscription's Location Filter (draft-22), `None` when absent: unfiltered.
	pub filter: Option<Filter>,
}

impl Publish<'_> {
	/// Copy the borrowed track name, so the request outlives the bytes it came from.
	pub fn into_owned(self) -> Publish<'static> {
		Publish {
			request_id: self.request_id,
			authorization_token: self.authorization_token,
			track_namespace: self.track_namespace,
			track_name: Cow::Owned(self.track_name.into_owned()),
			track_alias: self.track_alias,
			largest_location: self.largest_location,
			forward: self.forward,
			properties: self.properties,
			subscriber_priority: self.subscriber_priority,
			group_order: self.group_order,
			filter: self.filter,
		}
	}
}

impl<'a> Message<'a> for Publish<'a> {
	const ID: u64 = 0x1D;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		self.request_id.encode(w, version)?;
		encode_track(w, &self.track_namespace, &self.track_name)?;
		w.varint(self.track_alias)?;

		// GROUP_ORDER is illegal on PUBLISH on draft-18 (a peer closes the session with
		// PROTOCOL_VIOLATION), and from draft-22 one of the subscription's parameters, which
		// moved here. The publisher's preference is a DEFAULT_PUBLISHER_GROUP_ORDER track
		// property instead.
		let draft20 = Filter::is_draft20(version);
		encode_params!(w, version,
			0x03 => self.authorization_token.clone(),
			0x09 => self.largest_location,
			0x10 => (!version.paused()).then_some(self.forward),
			0x11 => version.paused().then_some(!self.forward),
			0x20 => self.subscriber_priority.filter(|_| draft20),
			0x21 => self.filter.filter(|_| draft20),
			0x22 => self.group_order.filter(|_| draft20),
		);

		// Track Properties are the final field, so nothing may follow.
		self.properties.encode(w, version)?;

		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let request_id = RequestId::decode(r, version)?;
		let (track_namespace, track_name) = decode_track(r)?;
		let track_name = Cow::Borrowed(track_name);
		let track_alias = r.varint()?;

		// GROUP_ORDER is legal on PUBLISH from draft-22, when the subscription parameters
		// moved here; before that it closes the session.
		//
		// The draft-22 parameters have to parse even though reverse publishing is
		// unsupported: an unlisted parameter fails the whole message, which would kill the
		// session instead of letting the request reach NOT_SUPPORTED. The timeouts are
		// dropped.
		decode_params!(r, version,
			0x02 => _object_delivery_timeout: Option<u64> where Filter::is_draft20(version),
			0x03 => authorization_token: Vec<super::token::RequestToken>,
			0x06 => _subgroup_delivery_timeout: Option<u64> where Filter::is_draft20(version),
			0x08 => _expires: Option<u64>,
			0x09 => largest_location: Option<Location>,
			0x10 => forward: Option<bool> where !version.paused(),
			0x11 => paused: Option<bool> where version.paused(),
			0x20 => subscriber_priority: Option<u8> where Filter::is_draft20(version),
			0x21 => filter: Option<Filter> where Filter::is_draft20(version),
			0x22 => group_order: Option<GroupOrder> where Filter::is_draft20(version),
			// Draft-23 adds two (section 9.8). Both are read and dropped: neither changes
			// the refusal the request is headed for.
			0x23 => _fill: Option<super::Fill> where Self::has_fill(version),
			0x36 => _subscribe_tracks_id: Option<u64> where Self::has_fill(version),
		);
		let properties = Properties::decode(r, version)?;
		// Last, so a malformed field closes the session before a token refusal.
		let authorization_token = super::token::single(authorization_token)?;

		Ok(Self {
			authorization_token,
			request_id,
			track_namespace,
			track_name,
			track_alias,
			largest_location,
			forward: Version::forward_state(forward, paused).unwrap_or(true),
			properties,
			subscriber_priority,
			group_order,
			filter,
		})
	}
}

impl Publish<'_> {
	/// Whether PUBLISH may carry FILL_PARAMETERS and SUBSCRIBE_TRACKS_ID (draft-23 section
	/// 9.8). Before draft-23 neither is listed for it, so either closes the session.
	fn has_fill(version: Version) -> bool {
		!matches!(version, Version::Draft18 | Version::Draft20 | Version::Draft22)
	}
}

#[derive(Debug)]
pub struct PublishOk {
	pub forward: bool,
	/// SUBSCRIBER_PRIORITY, `None` when absent: the subscription keeps the one it had.
	pub subscriber_priority: Option<u8>,
	/// GROUP_ORDER (through draft-18), `None` when absent.
	pub group_order: Option<GroupOrder>,
	/// The Location Filter (through draft-18), `None` when absent.
	pub filter: Option<Filter>,
	/// NEW_GROUP_REQUEST (through draft-18), which a dynamic track judges as a join.
	pub new_group: Option<u64>,
}

impl<'a> Message<'a> for PublishOk {
	const ID: u64 = 0x1E;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match version {
			// Draft-22 moved the subscription parameters out of PUBLISH_OK; they belong to
			// PUBLISH and REQUEST_UPDATE now, so a PUBLISH_OK carries none of them.
			_ if Filter::is_draft20(version) => encode_params!(w, version,),
			_ => {
				// GROUP_ORDER left PUBLISH_OK in draft-22. Sending it there is a parameter
				// on the wrong message, which closes the session.
				let group_order = matches!(version, Version::Draft18)
					.then_some(self.group_order)
					.flatten();
				let new_group = matches!(version, Version::Draft18).then_some(self.new_group).flatten();
				encode_params!(w, version,
					0x10 => self.forward,
					0x20 => self.subscriber_priority,
					0x21 => self.filter,
					0x22 => group_order,
					0x32 => new_group,
				);
			}
		}

		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		// EXPIRES is ignored, as in SUBSCRIBE_OK. Delivery timeouts are legal on the drafts
		// that list them and dropped: nothing here acts on a publisher's timeout. Draft-22
		// moved the subscription parameters off PUBLISH_OK, GROUP_ORDER
		// included.
		decode_params!(r, version,
			0x02 => _delivery_timeout: Option<u64> where !Filter::is_draft20(version),
			0x06 => _subgroup_delivery_timeout: Option<u64> where matches!(version, Version::Draft18),
			0x08 => _expires: Option<u64>,
			0x10 => forward: Option<bool> where !Filter::is_draft20(version),
			0x20 => subscriber_priority: Option<u8> where !Filter::is_draft20(version),
			0x21 => filter: Option<Filter> where !Filter::is_draft20(version),
			0x22 => group_order: Option<GroupOrder> where matches!(version, Version::Draft18),
			0x32 => new_group: Option<u64> where matches!(version, Version::Draft18),
		);

		Ok(Self {
			forward: forward.unwrap_or(true),
			subscriber_priority,
			group_order,
			filter,
			new_group,
		})
	}
}

#[cfg(test)]
mod tests;
