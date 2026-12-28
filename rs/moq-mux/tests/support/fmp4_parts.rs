//! Helpers shared by the `parts` tests here and the private ones in `src/container/fmp4/parts/test.rs`.

use bytes::Bytes;
use moq_mux::container::Frame;
use moq_mux::container::fmp4::{Muxer, Part};
use moq_net::Timestamp;
use std::time::Duration;

pub(crate) const STEP: Duration = Duration::from_millis(500);

/// A sample as a player reads it: decode tick, presentation tick, duration, sync, and payload.
pub(crate) type Sample = (i128, i128, Option<u32>, bool, Vec<u8>);

/// Every sample of `bytes`, fragments back to back, as its `tfdt` and `trun` lay it out.
pub(crate) fn samples(bytes: &[u8]) -> Vec<Sample> {
	use mp4_atom::DecodeMaybe;
	let mut cursor = std::io::Cursor::new(bytes);
	let mut out = Vec::new();
	let mut moof = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
		match atom {
			mp4_atom::Any::Moof(found) => moof = Some(found),
			mp4_atom::Any::Mdat(mdat) => {
				let traf = &moof.take().expect("a moof before its mdat").traf[0];
				let mut dts = i128::from(traf.tfdt.as_ref().unwrap().base_media_decode_time);
				let mut data = &mdat.data[..];
				for entry in traf.trun[0].samples.iter() {
					let (payload, rest) = data.split_at(entry.size.unwrap() as usize);
					data = rest;
					let pts = dts + i128::from(entry.cts.unwrap_or_default());
					let sync = entry.flags.unwrap() & 0x0001_0000 == 0;
					out.push((dts, pts, entry.duration, sync, payload.to_vec()));
					dts += i128::from(entry.duration.unwrap_or_default());
				}
			}
			_ => {}
		}
	}
	out
}

pub(crate) fn at(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

pub(crate) fn frame(micros: u64, keyframe: bool, payload: u8) -> Frame {
	Frame::new(at(micros), Bytes::from(vec![payload; 3])).with_keyframe(keyframe)
}

/// Cut `frames` into parts, ending the segment at `end`.
pub(crate) fn cut(muxer: &Muxer, frames: &[Frame], end: Option<Timestamp>) -> Vec<Part> {
	let mut parts = muxer
		.parts(7, frames.first().map_or(at(0), |frame| frame.timestamp), STEP)
		.unwrap();
	let mut out = Vec::new();
	for frame in frames {
		out.extend(parts.push(frame.clone()).unwrap());
	}
	out.extend(
		parts
			.finish(
				end.zip(frames.first()).map_or(Duration::MAX, |(end, first)| {
					Duration::try_from(end)
						.unwrap()
						.saturating_sub(Duration::try_from(first.timestamp).unwrap())
				}),
				end,
			)
			.unwrap(),
	);
	out
}

pub(crate) fn joined(parts: &[Part]) -> Vec<u8> {
	parts.iter().flat_map(|part| part.bytes.to_vec()).collect()
}

/// Cut `groups` into one segment's parts on `step` twice: read into the parts a group at a time,
/// and read whole, then fed frame by frame.
pub(crate) async fn read_both(
	muxer: impl Fn() -> Muxer,
	groups: &[moq_net::group::Consumer],
	step: Duration,
) -> [Vec<Part>; 2] {
	let mut reader = muxer();
	let mut parts = reader.parts(7, at(0), step).unwrap();
	let mut read = Vec::new();
	for group in groups {
		let mut group = group.clone();
		while let Some(cut) = kio::wait(|waiter| reader.poll_read_parts(waiter, &mut group, &mut parts))
			.await
			.unwrap()
		{
			read.extend(cut);
		}
	}
	read.extend(parts.finish(Duration::MAX, None).unwrap());

	let mut whole = muxer();
	let mut parts = whole.parts(7, at(0), step).unwrap();
	let mut fed = Vec::new();
	for group in groups {
		for frame in whole.read(&mut group.clone()).await.unwrap() {
			fed.extend(parts.push(frame).unwrap());
		}
	}
	fed.extend(parts.finish(Duration::MAX, None).unwrap());
	[read, fed]
}
