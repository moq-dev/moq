//! IETF moq-transport subscribe messages

use std::borrow::Cow;

use crate::{
	Path,
	coding::*,
	ietf::{Fill, Filter, GroupOrder, Location, Opaque, Properties, RequestId},
};

use super::token::RequestToken;

use super::Message;
use super::namespace::{decode_track, encode_track};

use super::Version;

/// Subscribe message (0x03)
/// Sent by the subscriber to request all future objects for the given track.
#[derive(Clone, Debug)]
pub struct Subscribe<'a> {
	pub request_id: RequestId,
	pub track_namespace: Path,
	pub track_name: Cow<'a, str>,
	pub subscriber_priority: u8,
	pub group_order: GroupOrder,
	/// Which Objects the subscription delivers.
	pub filter: Filter,
	/// The draft-22 backfill request, if the subscriber asked for one.
	pub fill: Option<Fill>,
	/// Whether the subscriber wants Track Properties on the response (draft-22).
	pub properties_wanted: bool,
	/// Whether Objects are forwarded (FORWARD); a paused subscription forwards none until resumed.
	pub forward: bool,
	/// Whether RENDEZVOUS_TIMEOUT asks to wait for a missing publisher; never sent.
	pub rendezvous: bool,
	/// Whether the request carried a Range Filter (0x25-0x28). We advertise no
	/// MAX_FILTER_RANGES, so the request is refused rather than served unfiltered.
	/// Never encoded; we send no range filters.
	pub range_filters: bool,
	/// The `AUTHORIZATION TOKEN` (0x03) this request presents. At most one is
	/// accepted: decoding refuses a repeated or second token.
	pub authorization_token: Option<RequestToken>,
	/// NEW_GROUP_REQUEST (0x32): the subscriber's largest known Group ID plus one, or 0
	/// when it knows none.
	pub new_group: Option<u64>,
}

impl Subscribe<'_> {
	/// Copy the borrowed track name, so the request outlives the bytes it came from.
	pub fn into_owned(self) -> Subscribe<'static> {
		Subscribe {
			request_id: self.request_id,
			track_namespace: self.track_namespace,
			track_name: Cow::Owned(self.track_name.into_owned()),
			subscriber_priority: self.subscriber_priority,
			group_order: self.group_order,
			filter: self.filter,
			fill: self.fill,
			properties_wanted: self.properties_wanted,
			forward: self.forward,
			rendezvous: self.rendezvous,
			range_filters: self.range_filters,
			authorization_token: self.authorization_token,
			new_group: self.new_group,
		}
	}
}

/// The Range Filters (0x25-0x29) arrived in draft-22.
pub(super) fn has_range_filters(version: Version) -> bool {
	!matches!(version, Version::Draft18)
}

impl<'a> Message<'a> for Subscribe<'a> {
	const ID: u64 = 0x03;

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let request_id = RequestId::decode(r, version)?;
		let (track_namespace, track_name) = decode_track(r)?;
		let track_name = Cow::Borrowed(track_name);

		decode_params!(r, version,
			0x02 => _object_delivery_timeout: Option<u64>,
			0x03 => authorization_token: Vec<super::token::RequestToken>,
			0x04 => rendezvous_timeout: Option<u64>,
			0x06 => _subgroup_delivery_timeout: Option<u64>,
			0x10 => forward: Option<bool> where !version.paused(),
			0x11 => paused: Option<bool> where version.paused(),
			0x20 => subscriber_priority: Option<u8>,
			0x21 => filter: Option<Filter>,
			0x22 => group_order: Option<GroupOrder>,
			0x23 => fill: Option<Fill> where Filter::is_draft20(version),
			0x25 => subgroup_filter: Vec<Opaque> where has_range_filters(version),
			0x26 => object_id_filter: Vec<Opaque> where has_range_filters(version),
			0x27 => priority_filter: Vec<Opaque> where has_range_filters(version),
			0x28 => object_property_filter: Vec<Opaque> where has_range_filters(version),
			0x32 => new_group: Option<u64>,
			0x35 => include_properties: Option<bool> where Filter::is_draft20(version),
		);
		let authorization_token = super::token::single(authorization_token)?;

		let range_filters = [
			subgroup_filter,
			object_id_filter,
			priority_filter,
			object_property_filter,
		]
		.iter()
		.any(|filter| !filter.is_empty());

		// Defaults to 1, so an absent parameter means the subscriber wants them.
		let properties_wanted = include_properties.unwrap_or(true);

		// A zero cap still distinguishes a requested wait from an immediate miss.
		let rendezvous = rendezvous_timeout.is_some_and(|millis| millis > 0);

		let subscriber_priority = subscriber_priority.unwrap_or(super::priority::DEFAULT_WIRE);
		let group_order = group_order.unwrap_or(GroupOrder::Descending);
		// An absent LOCATION_FILTER means the subscription is unfiltered.
		let filter = filter.unwrap_or(Filter::Unfiltered);

		Ok(Self {
			request_id,
			track_namespace,
			track_name,
			subscriber_priority,
			group_order,
			filter,
			fill,
			properties_wanted,
			// Absent means forwarding: FORWARD defaults to 1, PAUSED to 0.
			forward: Version::forward_state(forward, paused).unwrap_or(true),
			rendezvous,
			range_filters,
			authorization_token,
			new_group,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		self.request_id.encode(w, version)?;
		encode_track(w, &self.track_namespace, &self.track_name)?;

		// FILL_PARAMETERS arrived in draft-22. Sending it to an older peer would be an
		// unknown parameter, which is a protocol violation, so it is dropped instead.
		// A subscriber there simply joins mid-group, which is what it did all along.
		let fill = self.fill.filter(|_| Filter::is_draft20(version));

		// INCLUDE_PROPERTIES defaults to 1, so only the opt-out is worth bytes. It
		// arrived in draft-22, and an older peer would read it as an unknown
		// parameter, which is a protocol violation.
		let include_properties = (!self.properties_wanted && Filter::is_draft20(version)).then_some(false);

		encode_params!(w, version,
			0x03 => self.authorization_token.clone(),
			0x10 => (!version.paused()).then_some(self.forward),
			0x11 => version.paused().then_some(!self.forward),
			0x20 => self.subscriber_priority,
			0x21 => self.filter,
			0x22 => self.group_order,
			0x23 => fill,
			0x32 => self.new_group,
			0x35 => include_properties,
		);

		Ok(())
	}
}

/// SubscribeOk message (0x04)
#[derive(Clone, Debug)]
pub struct SubscribeOk {
	pub track_alias: u64,

	/// The largest Location in the track (LARGEST_OBJECT, 0x09), which the spec requires
	/// once the track has content. It is what a subscriber sizes a fill against.
	pub largest: Option<Location>,

	/// Metadata about the track, sent as Track Properties.
	pub properties: Properties,
}

impl<'a> Message<'a> for SubscribeOk {
	const ID: u64 = 0x04;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		w.varint(self.track_alias)?;

		// GROUP_ORDER is not a legal SUBSCRIBE_OK parameter; a peer closes the session with
		// PROTOCOL_VIOLATION when it sees one. The publisher's preference is a
		// DEFAULT_PUBLISHER_GROUP_ORDER track property instead.
		encode_params!(w, version,
			0x09 => self.largest,
		);

		// Track Properties are the final field, so nothing may follow.
		self.properties.encode(w, version)?;

		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let track_alias = r.varint()?;

		// GROUP_ORDER closes the session. LARGEST_OBJECT is required once the track has
		// content, so rejecting it would tear down a session over a parameter compliant
		// publishers must send. EXPIRES is ignored.
		decode_params!(r, version,
			0x08 => _expires: Option<u64>,
			0x09 => largest: Option<Location>,
		);
		let properties = Properties::decode(r, version)?;

		Ok(Self {
			track_alias,
			largest,
			properties,
		})
	}
}

/// SubscribeUpdate message (0x02)
#[derive(Clone, Debug)]
pub struct SubscribeUpdate {
	pub request_id: RequestId,
	/// `None` leaves the priority as it is.
	pub subscriber_priority: Option<u8>,
	/// `None` leaves forwarding as it is, as for the priority.
	pub forward: Option<bool>,
	/// The new LOCATION_FILTER; `None` keeps the subscription's own range.
	pub filter: Option<Filter>,
	/// The `AUTHORIZATION TOKEN` (0x03) renewing the request's credential, if any. At
	/// most one is accepted: decoding refuses a repeated or second token.
	pub authorization_token: Option<RequestToken>,
	/// NEW_GROUP_REQUEST (0x32), as on [`Subscribe::new_group`].
	pub new_group: Option<u64>,
	/// FILL_PARAMETERS (0x23, draft-22): the backfill requested with this update.
	pub fill: Option<Fill>,
}

impl<'a> Message<'a> for SubscribeUpdate {
	const ID: u64 = 0x02;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		// REQUEST_UPDATE
		self.request_id.encode(w, version)?;
		encode_params!(w, version,
			0x03 => self.authorization_token.clone(),
			0x10 => self.forward.filter(|_| !version.paused()),
			0x11 => self.forward.filter(|_| version.paused()).map(|forward| !forward),
			0x20 => self.subscriber_priority,
			0x21 => self.filter,
			0x23 => self.fill.filter(|_| Filter::is_draft20(version)),
			0x32 => self.new_group,
		);

		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		// REQUEST_UPDATE
		let request_id = RequestId::decode(r, version)?;
		// Nothing reads an update's Range Filters yet; they are
		// consumed so a legal update does not fail the session.
		decode_params!(r, version,
			0x02 => _object_delivery_timeout: Option<u64>,
			0x03 => authorization_token: Vec<RequestToken>,
			0x06 => _subgroup_delivery_timeout: Option<u64>,
			0x10 => forward: Option<bool> where !version.paused(),
			0x11 => paused: Option<bool> where version.paused(),
			0x20 => subscriber_priority: Option<u8>,
			0x21 => filter: Option<Filter>,
			0x23 => fill: Option<Fill> where Filter::is_draft20(version),
			0x25 => _subgroup_filter: Vec<Opaque> where has_range_filters(version),
			0x26 => _object_id_filter: Vec<Opaque> where has_range_filters(version),
			0x27 => _priority_filter: Vec<Opaque> where has_range_filters(version),
			0x28 => _object_property_filter: Vec<Opaque> where has_range_filters(version),
			0x29 => _track_property_filter: Vec<Opaque> where has_range_filters(version),
			0x32 => new_group: Option<u64>,
		);

		Ok(Self {
			request_id,
			subscriber_priority,
			forward: Version::forward_state(forward, paused),
			filter,
			authorization_token: super::token::single(authorization_token)?,
			new_group,
			fill,
		})
	}
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cache_duration_tests;
