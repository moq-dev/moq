use std::borrow::Cow;

use crate::{
	Path,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
};

use super::{Message, Version};

/// Sent by a lite-05/06 subscriber on a FETCH stream (0x3) to read one group of a track.
///
/// The publisher answers with the group's frames and a bare FIN. Lite-07 drops FETCH for
/// bounded SUBSCRIBE ranges, and this side never sends one: it only serves released
/// lite-05/06 subscribers.
#[derive(Clone, Debug)]
pub struct Fetch<'a> {
	pub broadcast: Path,
	pub track: Cow<'a, str>,
	pub priority: i8,
	pub group: u64,
	/// Index of the first frame to return; 0 is the start of the group. Lite06+ only.
	pub start_frame: u64,
	/// Index of the last frame to return (inclusive), or `None` for through the end of
	/// the group. Lite06+ only.
	pub end_frame: Option<u64>,
}

impl Fetch<'_> {
	/// Copy the borrowed track name, so the request outlives the bytes it came from.
	pub fn into_owned(self) -> Fetch<'static> {
		Fetch {
			broadcast: self.broadcast,
			track: Cow::Owned(self.track.into_owned()),
			priority: self.priority,
			group: self.group,
			start_frame: self.start_frame,
			end_frame: self.end_frame,
		}
	}
}

impl<'a> Message<'a> for Fetch<'a> {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Fetch);

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_fetch() {
			return Err(DecodeError::Version);
		}

		let broadcast = Path::decode(r, version)?;
		let track = Cow::Borrowed(r.str()?);
		let priority = super::priority::from_wire(r.u8()?);
		let group = r.varint()?;
		let (start_frame, end_frame) = match version.has_frame_bounds() {
			true => (r.varint()?, r.varint_opt()?),
			false => (0, None),
		};
		// A range that ends before it starts can never be served.
		if end_frame.is_some_and(|end| end < start_frame) {
			return Err(DecodeError::InvalidSubscribeLocation);
		}

		Ok(Self {
			broadcast,
			track,
			priority,
			group,
			start_frame,
			end_frame,
		})
	}

	// Never sent on a session: kept for the tests and the fuzzer's round trip.
	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_fetch() {
			return Err(EncodeError::Version);
		}

		self.broadcast.encode(w, version)?;
		w.string(&self.track)?;
		w.u8(super::priority::to_wire(self.priority));
		w.varint(self.group)?;
		if version.has_frame_bounds() {
			w.varint(self.start_frame)?;
			w.varint_opt(self.end_frame)?;
		} else if self.start_frame != 0 || self.end_frame.is_some() {
			// A lite-05 FETCH names the whole group.
			return Err(EncodeError::Version);
		}
		Ok(())
	}
}

#[cfg(test)]
mod test {
	use super::*;

	fn sample() -> Fetch<'static> {
		Fetch {
			broadcast: Path::from_static("room"),
			track: Cow::Borrowed("video"),
			priority: 3,
			group: 7,
			start_frame: 0,
			end_frame: None,
		}
	}

	fn encode(version: Version, msg: &Fetch<'_>) -> Result<Vec<u8>, EncodeError> {
		let mut buf = Vec::new();
		msg.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)?;
		Ok(buf)
	}

	fn decode(version: Version, buf: &[u8]) -> Result<Fetch<'static>, DecodeError> {
		crate::coding::decode_from(&mut &buf[..], version, Fetch::decode_msg).map(Fetch::into_owned)
	}

	/// The exact lite-05 and lite-06 bytes a released subscriber sends.
	#[test]
	fn decodes_released_bytes() {
		// broadcast "room" (one segment), track "video", priority 3, group 7.
		let lite05 = [4, b'r', b'o', b'o', b'm', 5, b'v', b'i', b'd', b'e', b'o', 3, 7];
		let got = decode(Version::Lite05, &lite05).unwrap();
		assert_eq!(got.broadcast, Path::from_static("room"));
		assert_eq!(got.track, "video");
		assert_eq!((got.group, got.start_frame, got.end_frame), (7, 0, None));
		assert_eq!(encode(Version::Lite05, &got).unwrap(), lite05);

		// Lite-06 adds the start frame and the end frame plus one (0 for none).
		let mut lite06 = lite05.to_vec();
		lite06.extend([2, 7]);
		let got = decode(Version::Lite06, &lite06).unwrap();
		assert_eq!((got.start_frame, got.end_frame), (2, Some(6)));
		assert_eq!(encode(Version::Lite06, &got).unwrap(), lite06);
	}

	/// A range that ends before it starts can never be served.
	#[test]
	fn an_inverted_frame_range_is_invalid() {
		let msg = Fetch {
			start_frame: 6,
			end_frame: Some(2),
			..sample()
		};
		let buf = encode(Version::Lite06, &msg).unwrap();
		assert!(matches!(
			decode(Version::Lite06, &buf),
			Err(DecodeError::InvalidSubscribeLocation)
		));
	}

	/// A lite-05 FETCH cannot name frames, so it never claims to.
	#[test]
	fn a_frame_range_needs_lite06() {
		let msg = Fetch {
			start_frame: 2,
			..sample()
		};
		assert!(encode(Version::Lite05, &msg).is_err());
	}

	/// Only lite-05 and lite-06 carry FETCH.
	#[test]
	fn other_versions_refuse_it() {
		let buf = encode(Version::Lite06, &sample()).unwrap();
		for version in [Version::Lite04, Version::Lite07, Version::Lite08] {
			assert!(encode(version, &sample()).is_err(), "{version}");
			assert!(matches!(decode(version, &buf), Err(DecodeError::Version)), "{version}");
		}
	}
}
