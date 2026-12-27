//! One of each `lite` message, built rather than decoded.

use super::*;

/// A varint-heavy lite wire object, as the varint bench times it: what a publisher
/// pays per frame, per group, and per request.
#[derive(Clone, Copy, Debug)]
pub enum LiteSample {
	/// A 30 fps video group's FRAME headers: a zigzag timestamp delta in microseconds and
	/// a size, 60 of them, led by a 60 KB keyframe. Payloads are left out.
	Video,
	/// A 50 Hz Opus group's FRAME headers: 50 of 20 ms and 160 bytes.
	Audio,
	/// A GROUP header, well into a long-running track.
	Group,
	/// A SUBSCRIBE for a track, the way a player opens one.
	Subscribe,
	/// A datagram's header, with an empty payload.
	Datagram,
	/// A SETUP declaring a probe level, a cost, and a random Hop ID.
	Setup,
}

impl LiteSample {
	/// Every sample, in the order the bench reports them.
	pub const ALL: [Self; 6] = [
		Self::Video,
		Self::Audio,
		Self::Group,
		Self::Subscribe,
		Self::Datagram,
		Self::Setup,
	];

	/// The FRAME headers for [`Self::Video`] and [`Self::Audio`], as (delta, size) pairs.
	fn frames(self) -> Vec<(i64, u64)> {
		match self {
			Self::Video => (0..60)
				.map(|n| match n {
					0 => (0, 60_000),
					n if n % 10 == 0 => (33_333, 17_000),
					_ => (33_333, 8_000),
				})
				.collect(),
			Self::Audio => (0..50).map(|n| (if n == 0 { 0 } else { 20_000 }, 160)).collect(),
			_ => Vec::new(),
		}
	}

	/// Encode this sample at `version`, which must be a moq-lite version.
	pub fn encode(self, version: crate::Version) -> Vec<u8> {
		let version = lite::Version::try_from(version).expect("a moq-lite version");
		let mut buf = Vec::new();
		let w = &mut Encoder::new(&mut buf, version.into());
		match self {
			Self::Video | Self::Audio => {
				for (delta, size) in self.frames() {
					let wire = match version.has_group_end() {
						true => delta as u64,
						false => varint::zigzag(delta),
					};
					if version.has_length_first() {
						w.varint(size + 1).unwrap();
						w.varint(wire).unwrap();
					} else {
						w.varint(wire).unwrap();
						w.varint(size).unwrap();
					}
				}
			}
			Self::Group => lite::Group {
				subscribe: 3,
				key: 1_234,
				frame_start: 0,
			}
			.encode(w, version)
			.unwrap(),
			Self::Subscribe => lite::Subscribe {
				order: crate::track::Order::Descending,
				identity: None,
				node: None,
				id: 3,
				broadcast: Path::from_static("room/alice"),
				track: "video".into(),
				priority: 2,
				max_delay: Some(std::time::Duration::from_secs(10)),
				ranges: vec![lite::Range::OPEN],
				meta: false,
				continues: None,
			}
			.encode(w, version)
			.unwrap(),
			Self::Datagram => lite::Datagram {
				subscribe: 3,
				sequence: Some(1_234),
				timestamp: 1_234_567_890,
				payload: bytes::Bytes::new(),
			}
			.encode(w, version)
			.unwrap(),
			Self::Setup => lite::Setup {
				probe: lite::ProbeLevel::Report,
				cost: Some(1),
				hop: Some(crate::Hop::new(0x1d_2c3b_4a59_6877).unwrap()),
				..Default::default()
			}
			.encode(w, version)
			.unwrap(),
		}
		buf
	}

	/// Decode what [`Self::encode`] wrote at `version`, returning how many objects it read.
	pub fn decode(self, version: crate::Version, data: &[u8]) -> usize {
		let version = lite::Version::try_from(version).expect("a moq-lite version");
		let r = &mut Decoder::new(data, version.into());
		match self {
			Self::Video | Self::Audio => {
				let mut frames = 0;
				while !r.is_empty() {
					r.varint().unwrap();
					r.varint().unwrap();
					frames += 1;
				}
				frames
			}
			Self::Group => lite::Group::decode(r, version).map(|_| 1).unwrap(),
			Self::Subscribe => lite::Subscribe::decode(r, version).map(|_| 1).unwrap(),
			Self::Datagram => lite::Datagram::decode(bytes::Bytes::copy_from_slice(data), version)
				.map(|_| 1)
				.unwrap(),
			Self::Setup => lite::Setup::decode(r, version).map(|_| 1).unwrap(),
		}
	}
}
