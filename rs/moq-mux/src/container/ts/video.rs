//! Publishing the access units the engine assembles and times.

pub(super) use kodecs_mpegts::video::{Assembly, Codec};
use moq_net::Timestamp;

use crate::container::ts::error::{Result, engine, ensure_supported};

/// An engine timestamp, on the clock the PES it came from was shifted onto.
fn timestamp(at: kodecs_mpegts::video::Timestamp) -> Result<Timestamp> {
	use kodecs_mpegts::video::Timestamp as Engine;
	Ok(match at {
		Engine::Ticks(ticks) => super::timestamp(ticks)?,
		Engine::Micros(micros) => Timestamp::from_micros(micros)?,
	})
}

/// Whether the TS descriptors declare one proportional AVC picture clock.
pub(super) fn temporal_poc(descriptors: &[super::catalog::Descriptor]) -> Result<bool> {
	let descriptors: Vec<_> = descriptors.iter().map(|descriptor| descriptor.to_ts()).collect();
	kodecs_mpegts::video::temporal_poc(&descriptors).map_err(engine)
}

// Both codecs publish one AU before inspecting the next. HEVC commits parameter
// sets only after that AU is accepted, and AVC updates its parser in place.
// EOF and PMT retirement use the same path.
macro_rules! publish {
	($name:ident, $codec:ident) => {
		pub(super) fn $name(
			split: &mut crate::codec::$codec::Split,
			import: &mut crate::codec::$codec::Import,
			captions: &mut crate::container::captions::Captions,
			assembly: &mut Assembly,
			eof: bool,
		) -> Result<u64> {
			let mut published = 0;
			while let Some(unit) = assembly.next(eof).map_err(engine)? {
				// A clock that lost its parser context takes the retained sets, whether or not this
				// AU carries sets of its own, or it stays untimed until one does.
				let params = assembly.clock.bootstrap(split.revision()).then(|| split.params());
				// No provisional timestamp reaches the producer: the AU's own replaces it below.
				let provisional = unit.pts.map(timestamp).transpose()?.unwrap_or(Timestamp::ZERO);
				let mut frames = split
					.decode(&unit.data, provisional)
					.map_err(crate::Error::from)?;
				frames.extend(split.flush(provisional).map_err(crate::Error::from)?);
				ensure_supported!(frames.len() == 1, "unsupported TS video access-unit framing");
				for frame in &frames {
					if frame.keyframe {
						crate::codec::$codec::config(&frame.payload).map_err(crate::Error::from)?;
					}
				}
				let pts = (assembly.clock)
					.$name(
						&unit,
						params.as_ref().into_iter().flat_map(|params| params.nals()),
					)
					.map_err(engine)?;
				let pts = timestamp(pts)?;
				let reorder = unit.reorder.map(super::timestamp).transpose()?;
				let decode = reorder
					.map(|reorder| crate::container::decode_time(pts, reorder))
					.transpose()?;
				for mut frame in frames {
					frame.timestamp = pts;
					frame.decode = decode;
					let (payload, keyframe) = (frame.payload.clone(), frame.keyframe);
					// Captions follow the pictures the video publishes.
					if super::skip_missing_keyframe(import.decode([frame]))? {
						published += 1;
						captions.access_unit(&payload, None, pts, decode, keyframe);
					}
				}
				assembly.clock.commit();
				if let Some(reorder) = reorder {
					import.observe_reorder(reorder.try_into()?)?;
				}
				if unit.end_sequence {
					assembly.clock.reset();
				}
			}
			Ok(published)
		}
	};
}
publish!(avc, h264);
publish!(hevc, h265);
