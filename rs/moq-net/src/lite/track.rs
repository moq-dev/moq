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
	pub node: Option<crate::route::NodeId>,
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
	/// goes out as milliseconds (see [`Version::wire_timescale`]).
	pub timescale: Option<Timescale>,
	/// How FRAME payloads and datagrams are compressed per group. Lite07+ only: an earlier
	/// peer is served the frames inflated, so it is always [`Compression::None`] there.
	pub compression: Compression,
	/// The track answers live subscriptions alone: a relay's copy of it came over lite-05/06,
	/// whose groups no key can be asked by. Lite07+ only.
	pub live_only: bool,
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
			live_only: info.legacy && version.has_compression(),
		}
	}
}

impl From<TrackInfo> for crate::track::Info {
	fn from(info: TrackInfo) -> Self {
		Self {
			legacy: info.live_only,
			..Self::default()
				.with_timescale(info.timescale)
				.with_max_age(info.max_age)
				.with_priority(info.priority)
				.with_refresh(info.refresh)
				.with_compression(info.compression)
		}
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
	/// untimed track's with its group's start as milliseconds.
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
		let timescale = match r.varint()? {
			// Lite05/06 have no untimed encoding, so zero is malformed there.
			0 if !matches!(version, Version::Lite05 | Version::Lite06) => None,
			scale => Some(Timescale::new(scale).map_err(|_| DecodeError::InvalidValue)?),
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
		let live_only = match version.has_compression() {
			true => match r.varint()? {
				0 => false,
				1 => true,
				_ => return Err(DecodeError::InvalidValue),
			},
			false => false,
		};

		Ok(Self {
			priority,
			refresh,
			max_age,
			timescale,
			compression,
			live_only,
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
			(Version::Lite05 | Version::Lite06, Some(age)) => age.as_millis().min(u128::from(LEGACY_UNLIMITED)) as u64,
			(_, None) => 0,
			(_, Some(age)) => u64::try_from(age.as_millis() + 1).map_err(|_| EncodeError::BoundsExceeded)?,
		};
		w.varint(encoded)?;
		w.varint(version.wire_timescale(self.timescale).map_or(0, u64::from))?;
		if version.has_refresh() {
			w.varint(self.refresh.ratio.map_or(0, |ratio| u64::from(ratio) + 1))?;
			let interval = match self.refresh.interval {
				None => 0,
				Some(interval) => u64::try_from(interval.as_millis() + 1).map_err(|_| EncodeError::BoundsExceeded)?,
			};
			w.varint(interval)?;
		}
		if version.has_compression() {
			w.varint(self.compression as u64)?;
			w.varint(u64::from(self.live_only))?;
		} else if self.compression != Compression::None {
			// The frames would arrive compressed with nothing saying so.
			return Err(EncodeError::Version);
		}
		Ok(())
	}
}

#[cfg(test)]
mod test {
	use super::*;

	fn info_sample() -> TrackInfo {
		TrackInfo {
			live_only: false,
			refresh: crate::track::Refresh::default(),
			priority: 7,
			max_age: Some(Duration::from_millis(2000)),
			timescale: Some(Timescale::MICRO),
			compression: Compression::None,
		}
	}

	fn info_roundtrip(version: Version, info: &TrackInfo) -> TrackInfo {
		let mut buf = Vec::new();
		info.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
			.unwrap();
		let mut slice = buf.as_slice();
		crate::coding::decode_buf(&mut slice, version, |r, v| TrackInfo::decode_msg(r, v)).unwrap()
	}

	#[test]
	fn refresh_is_lite07_only() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			for ratio in [None, Some(0), Some(1), Some(u32::MAX)] {
				for interval in [None, Some(Duration::ZERO), Some(Duration::from_millis(1500))] {
					let refresh = crate::track::Refresh::default()
						.with_ratio(ratio)
						.with_interval(interval);
					let info = TrackInfo {
						refresh,
						..info_sample()
					};
					let expected = match version.has_refresh() {
						true => refresh,
						false => crate::track::Refresh::default(),
					};
					assert_eq!(info_roundtrip(version, &info).refresh, expected);
				}
			}
		}
	}

	#[test]
	fn optional_max_age_roundtrips() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			for max_age in [None, Some(Duration::ZERO), Some(Duration::from_secs(30))] {
				let info = TrackInfo {
					max_age,
					..info_sample()
				};
				assert_eq!(info_roundtrip(version, &info).max_age, max_age);
			}
		}
	}

	#[test]
	fn lite07_reserves_zero_for_none_and_offsets_finite_ages() {
		for (age, encoded) in [
			(None, 0),
			(Some(Duration::ZERO), 1),
			(Some(Duration::from_millis(10)), 11),
		] {
			let mut buf = Vec::new();
			TrackInfo {
				max_age: age,
				..info_sample()
			}
			.encode_msg(&mut Encoder::new(&mut buf, Version::Lite07.into()), Version::Lite07)
			.unwrap();
			assert_eq!(buf[1], encoded);
		}
	}

	#[test]
	fn legacy_unlimited_range_stays_safe_for_old_readers() {
		for version in [Version::Lite05, Version::Lite06] {
			for millis in [LEGACY_UNLIMITED - 1, LEGACY_UNLIMITED, 1 << 53, 1 << 60, (1 << 62) - 1] {
				let mut raw = Vec::new();
				let w = &mut Encoder::new(&mut raw, version.into());
				w.u8(0);
				super::super::subscribe::pad_group_order(w, version).unwrap();
				w.varint(millis).unwrap();
				w.varint(1000u64).unwrap();
				let decoded = TrackInfo::decode_msg(&mut Decoder::new(&raw, version.into()), version).unwrap();
				assert_eq!(
					decoded.max_age,
					(millis < LEGACY_UNLIMITED).then(|| Duration::from_millis(millis))
				);
				let info = TrackInfo {
					max_age: Some(Duration::from_millis(millis)),
					..info_sample()
				};
				let mut encoded = Vec::new();
				info.encode_msg(&mut Encoder::new(&mut encoded, version.into()), version)
					.unwrap();
				let old_reader = &mut Decoder::new(&encoded, version.into());
				old_reader.u8().unwrap();
				super::super::subscribe::skip_group_order(old_reader, version).unwrap();
				assert_eq!(old_reader.varint().unwrap(), millis.min(LEGACY_UNLIMITED));
			}
		}
	}

	#[test]
	fn track_info_roundtrips_on_lite05() {
		let got = info_roundtrip(Version::Lite05, &info_sample());
		assert_eq!(got.priority, 7);
		assert_eq!(got.max_age, Some(Duration::from_millis(2000)));
		assert_eq!(got.timescale, Some(Timescale::MICRO));
	}

	/// A TRACK_INFO without a max age is a track with no publisher limit, never the zero an
	/// authored track defaults to.
	#[test]
	fn a_received_track_without_a_max_age_has_no_limit() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let sent = TrackInfo {
				max_age: None,
				..info_sample()
			};
			let info = crate::track::Info::from(info_roundtrip(version, &sent));
			assert_eq!(info.max_age, None, "{version}");
		}
	}

	#[test]
	fn track_info_defaults_match_cross_language_wire_bytes() {
		// The default authored track is untimed, which lite-05 declares as milliseconds, and
		// advertises the default zero max age.
		let info = TrackInfo::serve(&crate::track::Info::default(), Version::Lite05);
		let mut buf = Vec::new();
		info.encode(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
			.unwrap();

		assert_eq!(buf, [0x05, 0x80, 0x00, 0x00, 0x43, 0xe8]);
	}

	#[test]
	fn lite07_encodes_an_untimed_track_as_zero() {
		let info = TrackInfo {
			timescale: None,
			..info_sample()
		};
		let buf = info.encode_bytes(Version::Lite07).unwrap();
		assert_eq!(buf.last(), Some(&0));
		assert_eq!(info_roundtrip(Version::Lite07, &info).timescale, None);
	}

	#[test]
	fn lite06_declares_an_untimed_track_as_milliseconds() {
		for version in [Version::Lite05, Version::Lite06] {
			let info = TrackInfo {
				timescale: None,
				..info_sample()
			};
			assert_eq!(info_roundtrip(version, &info).timescale, Some(Timescale::MILLI));
		}
	}

	#[test]
	fn lite06_rejects_a_zero_timescale() {
		for version in [Version::Lite05, Version::Lite06] {
			let mut raw = Vec::new();
			let w = &mut Encoder::new(&mut raw, version.into());
			w.u8(0);
			super::super::subscribe::pad_group_order(w, version).unwrap();
			w.varint(0u64).unwrap();
			w.varint(0u64).unwrap();
			assert!(matches!(
				TrackInfo::decode_msg(&mut Decoder::new(&raw, version.into()), version),
				Err(DecodeError::InvalidValue)
			));
		}
	}

	#[test]
	fn lite07_carries_the_compression_codec() {
		for compression in [Compression::None, Compression::Deflate] {
			let info = TrackInfo {
				compression,
				..info_sample()
			};
			let buf = info.encode_bytes(Version::Lite07).unwrap();
			assert_eq!(buf[buf.len() - 2], compression as u8);
			assert_eq!(info_roundtrip(Version::Lite07, &info).compression, compression);
		}

		// The message body, without its length prefix, ends in the codec id then Live Only.
		let mut buf = Vec::new();
		TrackInfo {
			compression: Compression::Deflate,
			..info_sample()
		}
		.encode_msg(&mut Encoder::new(&mut buf, Version::Lite07.into()), Version::Lite07)
		.unwrap();
		// An unknown codec id, then a Live Only other than 0 or 1, each still a one-byte varint.
		for back in [2, 1] {
			let mut bad = buf.clone();
			let at = bad.len() - back;
			bad[at] = 2;
			let mut slice = bad.as_slice();
			assert!(matches!(
				crate::coding::decode_buf(&mut slice, Version::Lite07, |r, v| TrackInfo::decode_msg(r, v)),
				Err(DecodeError::InvalidValue)
			));
		}
	}

	/// A relay's lite-05/06 copy tells a lite-07 subscriber it answers live subscriptions alone,
	/// which the subscriber's copy then carries as legacy too.
	#[test]
	fn lite07_carries_live_only() {
		let legacy = crate::track::Info {
			legacy: true,
			..Default::default()
		};
		let info = TrackInfo::serve(&legacy, Version::Lite07);
		assert!(info.live_only);
		assert_eq!(info.encode_bytes(Version::Lite07).unwrap().last(), Some(&1));
		assert!(crate::track::Info::from(info_roundtrip(Version::Lite07, &info)).legacy);

		// An older peer cannot be told, and a fresh track is not live-only.
		assert!(!TrackInfo::serve(&legacy, Version::Lite06).live_only);
		assert!(!TrackInfo::serve(&crate::track::Info::default(), Version::Lite07).live_only);
	}

	/// An older peer cannot be told, so a compressed track is never described to one.
	#[test]
	fn compression_needs_lite07() {
		let info = TrackInfo {
			compression: Compression::Deflate,
			..info_sample()
		};
		for version in [Version::Lite05, Version::Lite06] {
			assert!(
				matches!(info.encode_bytes(version), Err(EncodeError::Version)),
				"{version}"
			);
			let plain = TrackInfo {
				compression: Compression::None,
				..info_sample()
			};
			assert_eq!(info_roundtrip(version, &plain).compression, Compression::None);
		}
	}

	#[test]
	fn track_info_errors_before_lite05() {
		let mut buf = Vec::new();
		assert!(
			info_sample()
				.encode_msg(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
				.is_err()
		);
	}

	#[test]
	fn track_info_roundtrips_varint_and_priority_bounds() {
		let info = TrackInfo {
			live_only: false,
			refresh: crate::track::Refresh::default(),
			priority: i8::MIN,
			max_age: None,
			timescale: Some(Timescale::new((1u64 << 62) - 1).unwrap()),
			compression: Compression::None,
		};
		let got = info_roundtrip(Version::Lite05, &info);
		assert_eq!(got.priority, i8::MIN);
		let info = TrackInfo {
			priority: i8::MAX,
			..info
		};
		assert_eq!(info_roundtrip(Version::Lite05, &info).priority, i8::MAX);
		assert_eq!(got.max_age, info.max_age);
		assert_eq!(got.timescale, info.timescale);
	}

	#[test]
	fn track_info_encodes_sub_millisecond_max_age_as_zero() {
		let info = TrackInfo {
			live_only: false,
			refresh: crate::track::Refresh::default(),
			priority: 0,
			max_age: Some(Duration::from_nanos(999_999)),
			timescale: Some(Timescale::MILLI),
			compression: Compression::None,
		};
		let got = info_roundtrip(Version::Lite05, &info);
		assert_eq!(got.max_age, Some(Duration::ZERO));
	}

	#[test]
	fn track_info_encode_rejects_max_age_past_varint() {
		// Lite-07 varints carry the whole u64, and the age goes on the wire plus one.
		let info = TrackInfo {
			live_only: false,
			refresh: crate::track::Refresh::default(),
			priority: 7,
			max_age: Some(Duration::from_millis(u64::MAX)),
			timescale: Some(Timescale::MILLI),
			compression: Compression::None,
		};
		// The partial bytes are the Writer's to drop; see `a_failed_encode_leaves_no_partial_bytes`.
		assert!(matches!(
			info.encode_bytes(Version::Lite07),
			Err(EncodeError::BoundsExceeded)
		));
	}

	/// Lite-07 names the node right after the identity; older versions carry none, so
	/// the publisher always selects.
	#[test]
	fn track_request_names_its_node_on_lite07_only() {
		let msg = Track {
			identity: None,
			node: Some(crate::route::NodeId {
				relay: 5,
				marked: false,
			}),
			broadcast: Path::from_static("room"),
			track: Cow::Borrowed("v"),
		};
		let buf = msg.encode_bytes(Version::Lite07).unwrap();
		// Length, the path, an empty unminted identity, the node with its Marked, then the
		// track name.
		assert_eq!(&buf[..], [11, 4, b'r', b'o', b'o', b'm', 0, 0, 5, 0, 1, b'v']);
		assert_eq!(Track::decode_slice(&buf, Version::Lite07).unwrap().0.node, msg.node);

		// A request may name a node's marked identity, and a Marked past 1 is refused.
		let marked = Track {
			node: msg.node.map(|node| crate::route::NodeId { marked: true, ..node }),
			..msg.clone()
		};
		let buf = marked.encode_bytes(Version::Lite07).unwrap();
		assert_eq!(buf[9], 1);
		assert_eq!(Track::decode_slice(&buf, Version::Lite07).unwrap().0.node, marked.node);
		let mut bad = buf.to_vec();
		bad[9] = 2;
		assert!(Track::decode_slice(&bad, Version::Lite07).is_err());

		// No node is a Node ID of 0, which nothing follows.
		let unnamed = Track {
			node: None,
			..msg.clone()
		};
		let buf = unnamed.encode_bytes(Version::Lite07).unwrap();
		assert_eq!(&buf[..], [10, 4, b'r', b'o', b'o', b'm', 0, 0, 0, 1, b'v']);
		assert_eq!(Track::decode_slice(&buf, Version::Lite07).unwrap().0.node, None);

		let buf = msg.encode_bytes(Version::Lite06).unwrap();
		assert_eq!(&buf[..], [7, 4, b'r', b'o', b'o', b'm', 1, b'v']);
		assert_eq!(Track::decode_slice(&buf, Version::Lite06).unwrap().0.node, None);
	}

	#[test]
	fn track_request_roundtrips_on_lite05() {
		let msg = Track {
			identity: None,
			node: None,
			broadcast: Path::from_static("room"),
			track: Cow::Borrowed("video"),
		};
		let mut buf = Vec::new();
		msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
			.unwrap();
		let mut slice = buf.as_slice();
		let got = crate::coding::decode_from(&mut slice, Version::Lite05, Track::decode_msg).unwrap();
		assert_eq!(got.broadcast, Path::from_static("room"));
		assert_eq!(got.track, "video");
	}

	#[test]
	fn track_request_errors_before_lite05() {
		let msg = Track {
			identity: None,
			node: None,
			broadcast: Path::from_static("room"),
			track: Cow::Borrowed("video"),
		};
		let mut buf = Vec::new();
		assert!(
			msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
				.is_err()
		);
	}
}
