//! The `ietf` extension (draft-lcurley-moq-ietf): the moq-transport object state a relay
//! preserves, carried across a lite-07 hop when both SETUPs offer it.
//!
//! Every field here is crate-private relay metadata (see `model::object`). Plain readers
//! never see it, and only a track a moq-transport publisher made carries it, so a moq-lite
//! track crosses a negotiated hop exactly as it crosses one without the extension.

use std::sync::Arc;

use bytes::Bytes;

use crate::{
	Error,
	coding::{DecodeError, Decoder, EncodeError, Encoder},
	group,
	model::object::{Fields, Properties, Property, Value},
};

use super::{Message, Version};

/// The largest record body a peer may make us buffer: the largest block moq-transport
/// admits.
pub(crate) const MAX_PROPERTIES: usize = crate::ietf::object::MAX_BLOCK;

// Group State bits.
const RELAYED: u64 = 0x1;
const FIRST_OBJECT: u64 = 0x2;
const EXTENSIONS: u64 = 0x4;
const END_OF_GROUP: u64 = 0x8;

/// Immutable Properties, whose keys TRACK_PROPERTIES derives its sealed list from.
const IMMUTABLE: u64 = 0x0b;

/// The Group State a stream sends for its group's `wire` state.
///
/// `whole` when the stream starts at the copy's first frame, so FIRST_OBJECT still holds,
/// and `capped` when it stops before the group may end, so its FIN cannot end the group.
pub(crate) fn encode_state(wire: Option<&group::Wire>, whole: bool, capped: bool) -> u64 {
	let Some(wire) = wire else {
		return 0;
	};
	let mut state = RELAYED;
	if wire.first_object && whole {
		state |= FIRST_OBJECT;
	}
	if wire.extensions {
		state |= EXTENSIONS;
	}
	if wire.has_end && !capped {
		state |= END_OF_GROUP;
	}
	state
}

/// The relay state a received Group State describes, or `None` for a plain group.
///
/// The first object's ID is learned from the first record, so it starts at `frame_start`.
pub(crate) fn decode_state(state: u64, frame_start: u64) -> Result<Option<group::Wire>, Error> {
	if state == 0 {
		return Ok(None);
	}
	if state & RELAYED == 0 || state & !(RELAYED | FIRST_OBJECT | EXTENSIONS | END_OF_GROUP) != 0 {
		return Err(Error::MalformedTrack);
	}
	Ok(Some(group::Wire {
		sparse: false,
		first_object: state & FIRST_OBJECT != 0,
		first_id: frame_start,
		extensions: state & EXTENSIONS != 0,
		has_end: state & END_OF_GROUP != 0,
		hole: None,
		last: None,
	}))
}

/// The first varint of an object record: the Object ID delta from `prior`, or the absolute
/// ID for the first record, with the END_OF_GROUP status in the low bit.
pub(crate) fn encode_object(prior: Option<u64>, id: u64, end: bool) -> Result<u64, Error> {
	let delta = match prior {
		None => id,
		Some(prior) => id
			.checked_sub(prior)
			.and_then(|step| step.checked_sub(1))
			.ok_or(Error::MalformedTrack)?,
	};
	if delta > u64::MAX >> 1 {
		return Err(Error::BoundsExceeded(crate::coding::BoundsExceeded));
	}
	Ok(delta << 1 | u64::from(end))
}

/// The Object ID and END_OF_GROUP status an object record's first varint names.
pub(crate) fn decode_object(prior: Option<u64>, code: u64) -> Result<(u64, bool), Error> {
	let delta = code >> 1;
	let id = match prior {
		None => Some(delta),
		Some(prior) => prior.checked_add(1).and_then(|next| next.checked_add(delta)),
	};
	Ok((id.ok_or(Error::MalformedTrack)?, code & 1 != 0))
}

/// Track Properties delta-encoded as the publisher's draft encodes them, as moq-transport
/// sent them less the properties TRACK_INFO carries, so the list is never wider than it
/// arrived.
///
/// An even ID has an integer value, an odd one bytes.
fn encode_list(properties: &crate::model::object::TrackProperties) -> Result<Vec<u8>, EncodeError> {
	let mut out = Vec::new();
	let w = &mut Encoder::new(&mut out, properties.version.into());
	let mut prior = 0;
	for property in &properties.values {
		w.varint(property.id.checked_sub(prior).ok_or(EncodeError::InvalidState)?)?;
		prior = property.id;
		match (&property.value, property.id % 2) {
			(Value::Int(value), 0) => w.varint(*value)?,
			(Value::Bytes(value), 1) => w.bytes(value)?,
			_ => return Err(EncodeError::InvalidState),
		}
	}
	Ok(out)
}

/// Whether both TRACK_PROPERTIES and the downstream IETF replies can carry `properties`.
///
/// Dropping the understood properties can widen the delta that spans them, and the list
/// shares the message with its Version, so a list that fit its moq-transport message may
/// still not fit, though only by a few bytes.
pub(crate) fn fits(properties: &crate::model::object::TrackProperties) -> bool {
	let code = crate::Version::ietf(properties.version).code();
	let Ok(code) = crate::coding::varint::size(code, Version::Lite07.into()) else {
		return false;
	};
	encode_list(properties).is_ok_and(|list| {
		code + list.len() <= super::message::MAX_MESSAGE_SIZE
			&& list.len() <= crate::ietf::properties::MAX_FORWARDED_BYTES
	})
}

/// Decode Track Properties to the end of `r`, delta-encoded as `version` encodes them.
///
/// No more than moq-transport ingress keeps, which is all a relay forwards.
fn decode_list(r: &mut Decoder<'_>, version: crate::ietf::Version) -> Result<Vec<Property>, DecodeError> {
	let r = &mut Decoder::new(r.rest(), version.into());
	let mut values: Vec<Property> = Vec::new();
	let mut prior = 0u64;
	while !r.is_empty() {
		if values.len() as u64 >= crate::ietf::properties::MAX_PROPERTIES {
			return Err(DecodeError::TooMany);
		}
		let id = prior.checked_add(r.varint()?).ok_or(DecodeError::BoundsExceeded)?;
		prior = id;
		let value = match id % 2 {
			0 => Value::Int(r.varint()?),
			// A small cached property must not pin the reader's larger receive buffer.
			_ => Value::Bytes(Bytes::copy_from_slice(r.bytes()?)),
		};
		values.push(Property { id, value });
	}
	Ok(values)
}

/// An object's properties as a record body, empty when it has none.
///
/// The block is sent as it is held.
fn encode_properties(properties: &Properties) -> &[u8] {
	properties.block.as_ref().map_or(&[], |block| &block.bytes)
}

/// An object's decoded properties and the Prior Object ID Gap they mark, if any.
pub(crate) struct Decoded {
	pub fin_tie: Option<u64>,
	pub properties: Properties,
	pub gap: Option<u64>,
}

/// Decode an object's record body on a track `framing` describes, whose draft serialized
/// the block.
///
/// Only the canonical form is accepted, so what decodes re-encodes to the same bytes.
pub(crate) fn decode_properties(body: &[u8], framing: super::Framing) -> Result<Decoded, DecodeError> {
	if body.is_empty() {
		return Ok(Decoded {
			fin_tie: None,
			properties: Properties::default(),
			gap: None,
		});
	}
	// A track published over moq-lite has no moq-transport properties.
	let version = framing.ietf.ok_or(DecodeError::InvalidValue)?;
	// A small cached block must not pin the reader's larger receive buffer.
	let bytes = Bytes::copy_from_slice(body);
	let checked = crate::ietf::object::check(&bytes, version).map_err(|_| DecodeError::InvalidValue)?;
	Ok(Decoded {
		properties: Properties {
			block: Some(crate::model::object::Block {
				bytes,
				immutable: checked.immutable,
			}),
		},
		gap: checked.gap,
		fin_tie: checked.fin_tie,
	})
}

/// Decode the END_OF_GROUP record's body on a track `framing` describes. It is a status
/// object, so it may not carry properties.
#[cfg(feature = "async")]
pub(crate) fn decode_end(body: &[u8], framing: super::Framing) -> Result<Decoded, DecodeError> {
	let decoded = decode_properties(body, framing)?;
	if decoded.properties.block.is_some() {
		return Err(DecodeError::InvalidValue);
	}
	Ok(decoded)
}

/// A group stream's object records on egress, sent before each frame of a track with a
/// Version on a session that negotiated the extension.
#[cfg(feature = "async")]
#[derive(Default)]
pub(crate) struct Records {
	/// Whether the Group State is written, which waits for the group's relay state.
	stated: bool,
	/// The previous record's Object ID, `None` before the first.
	prior: Option<u64>,
}

#[cfg(feature = "async")]
impl Records {
	/// Buffer the Group State for a stream serving `group` from its current index, once the
	/// ingest has settled its relay state. Call before any record.
	pub fn poll_state<W: crate::transport::poll::SendStream>(
		&mut self,
		writer: &mut crate::coding::Writer<W, Version>,
		group: &mut group::Consumer,
		capped: bool,
		waiter: &kio::Waiter,
	) -> std::task::Poll<Result<(), Error>> {
		if self.stated {
			return std::task::Poll::Ready(Ok(()));
		}
		let wire = std::task::ready!(group.poll_wire(waiter))?;
		let whole = group.index() <= group.first_frame();
		writer.buffer_varint(encode_state(wire.as_ref(), whole, capped))?;
		self.stated = true;
		std::task::Poll::Ready(Ok(()))
	}

	/// Buffer the record for the frame at `index`, ahead of its timestamp and size.
	pub fn frame<W: crate::transport::poll::SendStream>(
		&mut self,
		writer: &mut crate::coding::Writer<W, Version>,
		index: u64,
		fields: Option<&Fields>,
	) -> Result<(), Error> {
		self.record(writer, fields.map_or(index, |fields| fields.id), fields, false)
	}

	/// Buffer the END_OF_GROUP record once every frame is written, if the group has one.
	pub fn end<W: crate::transport::poll::SendStream>(
		&mut self,
		writer: &mut crate::coding::Writer<W, Version>,
		group: &group::Consumer,
		clock: &mut super::Clock,
		meta: bool,
	) -> Result<(), Error> {
		// Position End stops a partial stream before EOF. A cap beyond EOF still
		// delivers the whole tail, including its declared end.
		if group.index() < group.frame_count() as u64 {
			return Ok(());
		}
		// Pass GROUP_FIN across the existing object-record format as the empty normal
		// object an opaque relay sees. The record carries its ID even at implicit frame 0.
		if let Some(fin) = group.group_fin()
			&& let Some(end) = group.end()
		{
			self.record(writer, fin.id, Some(&fin), false)?;
			writer.buffer_varint(1)?;
			if !clock.implicit()
				&& let Some(delta) = clock.encode_delta(end)?
			{
				writer.buffer_varint(delta)?;
			}
			if !meta && group.stored_compressed() {
				writer.buffer_varint(0)?;
			}
		}
		match group.end_object() {
			Some(end) => self.record(writer, end.id, Some(&end), true),
			None => Ok(()),
		}
	}

	fn record<W: crate::transport::poll::SendStream>(
		&mut self,
		writer: &mut crate::coding::Writer<W, Version>,
		id: u64,
		fields: Option<&Fields>,
		end: bool,
	) -> Result<(), Error> {
		writer.buffer_varint(encode_object(self.prior, id, end)?)?;
		self.prior = Some(id);
		let block = fields.map_or(&[][..], |fields| encode_properties(&fields.properties));
		writer.buffer_varint(block.len() as u64)?;
		writer.buffer_raw(block);
		Ok(())
	}
}

/// The moq-transport Track Properties a relay forwards, sent on the Track Stream right
/// after TRACK_INFO when the extension is negotiated.
#[derive(Clone, Debug, Default)]
pub struct TrackProperties(pub Option<Arc<crate::model::object::TrackProperties>>);

impl<'a> Message<'a> for TrackProperties {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::TrackInfo);
	fn encode_msg(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		// A track published over moq-lite is a lone 0.
		let Some(properties) = &self.0 else {
			return w.varint(0);
		};
		w.varint(crate::Version::ietf(properties.version).code())?;
		w.slice(&encode_list(properties)?);
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		let code = r.varint()?;
		if code == 0 {
			// A track published over moq-lite has no moq-transport properties.
			return match r.is_empty() {
				true => Ok(Self(None)),
				false => Err(DecodeError::InvalidValue),
			};
		}
		let Some(crate::Version(crate::Draft::Ietf(version))) = crate::Version::from_code(code) else {
			return Err(DecodeError::InvalidValue);
		};
		let properties = crate::model::object::TrackProperties {
			version,
			values: decode_list(r, version)?,
		};
		// TRACK_INFO carries these, so a second copy could only contradict it.
		if properties
			.values
			.iter()
			.any(|property| crate::ietf::properties::understood(property.id))
		{
			return Err(DecodeError::InvalidValue);
		}
		// Egress reads the sealed keys from the block, so it must be the one ingress would keep.
		if properties
			.values
			.iter()
			.filter(|property| property.id == IMMUTABLE)
			.count() > 1
		{
			return Err(DecodeError::InvalidValue);
		}
		if let Some(block) = properties.immutable() {
			crate::ietf::properties::check_immutable(block, version)?;
		}
		Ok(Self(Some(Arc::new(properties))))
	}
}

#[cfg(test)]
mod tests;

/// Peer a relay behind `upstream` over moq-lite 07, the way a cluster does, or over a Kixel
/// `link`. The client (downstream) and server (upstream) each offer the `ietf` extension per
/// `offer`, as naming a node does over a link. Returns the downstream origin once it learned of
/// `broadcast`, and the sessions to hold.
#[cfg(all(test, feature = "async"))]
pub(crate) async fn test_hop(
	upstream: &crate::origin::Producer,
	broadcast: &str,
	link: bool,
	offer: [bool; 2],
) -> (crate::origin::Producer, [crate::Session; 2]) {
	use crate::model::ProduceTest;
	let version = crate::Version::lite(Version::Lite07);
	let downstream = crate::origin::Config::new(std::num::NonZeroU64::new(3).unwrap()).produce();
	let (client, server) = crate::transport::memory::pair({
		let mut config = crate::transport::memory::Config::default();
		let protocol = if link { kixel_net::ALPN } else { version.alpn() };
		config.protocol = Some(protocol.to_string());
		config
	});
	let sessions = match link {
		true => {
			let dial = crate::link::Service::new().with_subscriber(downstream.clone());
			let serve = crate::link::Service::new().with_publisher(upstream.consume());
			let config = |service: &crate::link::Service, node: crate::NodeId, offer: bool| {
				let mut config = service.config().unwrap();
				config.node = offer.then_some(node);
				config
			};
			let now = kio::clock::now();
			let near = config(&dial, downstream.consume().node(), offer[0]);
			let (near, driver) = kixel_net::link::connect(client, near, now).unwrap();
			drop(kio::clock::sim::spawn(driver.run()));
			let request = kixel_net::link::Accept::new(server).request().await.unwrap();
			let far = config(&serve, upstream.consume().node(), offer[1]);
			let (far, driver) = request.ok(far, now).unwrap();
			drop(kio::clock::sim::spawn(driver.run()));
			[(dial, near), (serve, far)].map(|(service, link)| {
				let (session, driver) = service.start(&link, now).unwrap();
				drop(kio::clock::sim::spawn(crate::clock::run(driver)));
				session
			})
		}
		false => {
			let dial = crate::Client::new()
				.with_versions(version.into())
				.with_ietf(offer[0])
				.with_subscriber(downstream.clone());
			let serve = crate::Server::new()
				.with_versions(version.into())
				.with_ietf(offer[1])
				.with_publisher(upstream.consume());
			futures_util::future::join(
				async {
					let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
					drop(kio::clock::sim::spawn(crate::clock::run(driver)));
					session
				},
				async {
					let (session, driver) = serve.accept(kio::clock::now(), server).await.unwrap();
					drop(kio::clock::sim::spawn(crate::clock::run(driver)));
					session
				},
			)
			.await
			.into()
		}
	};
	downstream
		.consume()
		.path_routes(broadcast)
		.unwrap()
		.next()
		.await
		.expect("the hop announced the broadcast");
	(downstream, sessions)
}

#[cfg(all(test, feature = "async"))]
mod hop_tests;
