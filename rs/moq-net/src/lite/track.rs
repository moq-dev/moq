use std::{borrow::Cow, time::Duration};

use crate::{
	Path, Timescale,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
};

use super::{Message, Version};
use crate::track::Compression;

// Older JS readers use safe integer milliseconds; larger legacy ages mean no limit.
const LEGACY_UNLIMITED: u64 = (1u64 << 53) - 1;

/// Sent by the subscriber on a Track Stream (0x6) to request a track's immutable
/// publisher properties, without subscribing or fetching.
///
/// Lite05+ only.
#[derive(Clone, Debug)]
pub struct Track<'a> {
	pub broadcast: Path,
	/// The identity the subscriber expects; see [`crate::origin::RouteInfo::identity`].
	/// Lite07+ only.
	pub identity: Option<crate::Identity>,
	/// The forwarding node whose claim the request follows, or `None` for whichever the
	/// publisher selects. Lite07+ only.
	pub node: Option<crate::route::NodeName>,
	pub track: Cow<'a, str>,
}

impl Track<'_> {
	/// Copy the borrowed track name, so the request outlives the bytes it came from.
	pub fn into_owned(self) -> Track<'static> {
		Track {
			broadcast: self.broadcast,
			identity: self.identity,
			node: self.node,
			track: Cow::Owned(self.track.into_owned()),
		}
	}
}

impl<'a> Message<'a> for Track<'a> {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::TrackInfo);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_track_stream() {
			return Err(DecodeError::Version);
		}

		let broadcast = Path::decode(r, version)?;
		let identity = super::identity::decode_pin(r, version)?;
		let node = super::identity::decode_node(r, version)?;
		let track = Cow::Borrowed(r.str()?);

		Ok(Self {
			broadcast,
			identity,
			node,
			track,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_track_stream() {
			return Err(EncodeError::Version);
		}

		self.broadcast.encode(w, version)?;
		super::identity::encode_pin(w, version, self.identity.as_ref())?;
		super::identity::encode_node(w, version, self.node)?;
		w.string(&self.track)?;
		Ok(())
	}
}

/// The publisher's sole reply on a Track Stream, carrying the track's immutable
/// properties. Every field is fixed for the lifetime of the track, so a subscriber
/// fetches this once and reuses it across every SUBSCRIBE and FETCH.
///
/// Lite05+ only.
#[derive(Clone, Debug)]
pub struct TrackInfo {
	/// When a reader asks for a new group, advertised on lite-07 only.
	pub refresh: crate::track::Refresh,
	/// The publisher's tie-break priority for this track.
	pub priority: i8,
	/// Publisher Max Age: an upper bound on how long the publisher caches a
	/// non-latest group past the arrival of a newer one. Encoded as milliseconds.
	pub max_age: Option<Duration>,
	/// Per-frame timestamp scale (units per second), or `None` for an untimed track.
	/// Lite07 encodes `None` as zero; Lite05/06 have no untimed encoding, so `None`
	/// goes out as milliseconds (see [`Version::wire_timescale`]), and a received one
	/// always decodes as `None`: their frame timestamps are not trusted media time.
	pub timescale: Option<Timescale>,
	/// How FRAME payloads and datagrams are compressed per group. Lite07+ only: an earlier
	/// peer is served the frames inflated, so it is always [`Compression::None`] there.
	pub compression: Compression,
}

impl TrackInfo {
	/// The TRACK_INFO a publisher serves for `info` on `version`.
	pub(crate) fn serve(info: &crate::track::Info, version: Version) -> Self {
		Self {
			refresh: info.refresh,
			priority: info.priority,
			max_age: info.max_age,
			timescale: info.timescale,
			// An older peer is served the frames inflated.
			compression: match version.has_compression() {
				true => info.compression,
				false => Compression::None,
			},
		}
	}
}

impl From<TrackInfo> for crate::track::Info {
	fn from(info: TrackInfo) -> Self {
		Self::default()
			.with_timescale(info.timescale)
			.with_max_age(info.max_age)
			.with_priority(info.priority)
			.with_refresh(info.refresh)
			.with_compression(info.compression)
	}
}

/// What reading a track's groups and datagrams needs from its TRACK_INFO and, with the
/// `ietf` extension, TRACK_PROPERTIES.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Framing {
	/// The units of every frame Timestamp on the wire, or `None` when frames carry none: before
	/// lite-05, and on a scale-less lite-07 track.
	pub timescale: Option<Timescale>,
	/// The draft the track's moq-transport publisher spoke, which serialized its objects'
	/// properties, or `None` for a moq-lite one, which carries no moq-transport state.
	pub ietf: Option<crate::ietf::Version>,
	/// The track is compressed, so a datagram's payload follows its inflated size.
	pub compressed: bool,
	/// FRAME leads with its `Payload Length`, the payload size plus one (lite-07), rather
	/// than ending its header with the size.
	pub length_first: bool,
}

impl Framing {
	/// How `version` frames a track accepted as `info`. Lite05/06 stamp every frame, an
	/// untimed track's with 0 as milliseconds.
	pub fn new(info: &crate::track::Info, version: Version) -> Self {
		Self {
			timescale: version.wire_timescale(info.timescale),
			ietf: info.ietf(),
			compressed: info.compressed(),
			length_first: version.has_length_first(),
		}
	}

	/// Whether every FRAME carries a timestamp: lite-05/06 always declare a timescale, and a
	/// scale-less lite-07 track's frames carry none, since each one's time is its group's start.
	pub fn stamped(&self) -> bool {
		self.timescale.is_some()
	}
}

impl<'a> Message<'a> for TrackInfo {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::TrackInfo);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_track_stream() {
			return Err(DecodeError::Version);
		}

		let priority = super::priority::from_wire(r.u8()?);
		super::subscribe::skip_group_order(r, version)?;
		let encoded = r.varint()?;
		let max_age = match version {
			Version::Lite05 | Version::Lite06 => (encoded < LEGACY_UNLIMITED).then(|| Duration::from_millis(encoded)),
			_ => encoded.checked_sub(1).map(Duration::from_millis),
		};
		let timescale = match (r.varint()?, version) {
			// Lite05/06 have no untimed encoding, so zero is malformed there.
			(0, Version::Lite05 | Version::Lite06) => return Err(DecodeError::InvalidValue),
			(0, _) => None,
			(scale, Version::Lite05 | Version::Lite06) => {
				// Validated, then dropped: their frame timestamps are not trusted media time, so the
				// copy is scale-less and each frame takes its group's key.
				Timescale::new(scale).map_err(|_| DecodeError::InvalidValue)?;
				None
			}
			(scale, _) => Some(Timescale::new(scale).map_err(|_| DecodeError::InvalidValue)?),
		};

		let refresh = match version.has_refresh() {
			true => {
				let ratio = r
					.varint()?
					.checked_sub(1)
					.map(u32::try_from)
					.transpose()
					.map_err(|_| DecodeError::InvalidValue)?;
				let interval = r.varint()?.checked_sub(1).map(Duration::from_millis);
				crate::track::Refresh::default()
					.with_ratio(ratio)
					.with_interval(interval)
			}
			false => crate::track::Refresh::default(),
		};
		let compression = match version.has_compression() {
			true => match r.varint()? {
				0 => Compression::None,
				1 => Compression::Deflate,
				_ => return Err(DecodeError::InvalidValue),
			},
			false => Compression::None,
		};

		Ok(Self {
			priority,
			refresh,
			max_age,
			timescale,
			compression,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_track_stream() {
			return Err(EncodeError::Version);
		}

		w.u8(super::priority::to_wire(self.priority));
		super::subscribe::pad_group_order(w, version)?;
		let encoded = match (version, self.max_age) {
			(Version::Lite05 | Version::Lite06, None) => LEGACY_UNLIMITED,
			// Whole milliseconds rounded up, as `@moq/net` authors them, so a nonzero age never
			// reaches the wire as zero.
			(Version::Lite05 | Version::Lite06, Some(age)) => crate::track::live_millis(age).min(LEGACY_UNLIMITED),
			(_, None) => 0,
			(_, Some(age)) => crate::track::live_millis(age)
				.checked_add(1)
				.ok_or(EncodeError::BoundsExceeded)?,
		};
		w.varint(encoded)?;
		w.varint(version.wire_timescale(self.timescale).map_or(0, u64::from))?;
		if version.has_refresh() {
			w.varint(self.refresh.ratio.map_or(0, |ratio| u64::from(ratio) + 1))?;
			let interval = match self.refresh.interval {
				None => 0,
				Some(interval) => crate::track::live_millis(interval)
					.checked_add(1)
					.ok_or(EncodeError::BoundsExceeded)?,
			};
			w.varint(interval)?;
		}
		if version.has_compression() {
			w.varint(self.compression as u64)?;
		} else if self.compression != Compression::None {
			// The frames would arrive compressed with nothing saying so.
			return Err(EncodeError::Version);
		}
		Ok(())
	}
}

#[cfg(test)]
mod test;
