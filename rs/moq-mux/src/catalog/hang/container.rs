#[cfg(feature = "mp4")]
use crate::container::fmp4;
use crate::container::{Container, Frame, Kind, cts, legacy, loc, raw};

/// Runtime-dispatched wire format for a track described by a hang catalog.
///
/// Built from a track's audio or video configuration, including its container, or from a media
/// role with [`legacy`](Self::legacy), [`loc`](Self::loc), [`raw`](Self::raw), [`cts`](Self::cts),
/// or [`cmaf`](Self::cmaf). Audio built from an [`AudioConfig`](hang::catalog::AudioConfig) whose
/// codec states each packet's duration reads it; one built from a role alone reads none.
pub struct Wire(Format);

enum Format {
	/// varint timestamp + raw codec bitstream. The original hang wire format.
	Legacy(Kind, Option<legacy::Audio>),
	/// ISO-BMFF moof+mdat fragments, holding the track's `trak` box so per-frame writes and reads
	/// have the timescale and track id available.
	#[cfg(feature = "mp4")]
	Cmaf(fmp4::Wire),
	/// Low Overhead Container. One LOC frame per moq frame.
	Loc(Kind, Option<legacy::Audio>),
	/// Zero-byte header: raw codec bitstream timed by the MoQ transport timestamp (DTS == PTS).
	Raw(Kind, Option<legacy::Audio>),
	/// QUIC varint composition time offset (in track timescale) + raw codec bitstream, timed by
	/// the MoQ transport timestamp as its decode time.
	Cts(Kind, Option<legacy::Audio>),
	/// Raw TS packet runs, paced by in-band PCR.
	#[cfg(feature = "ts")]
	Mpeg2ts,
}

impl Wire {
	/// The original hang wire format, a varint timestamp before each payload, for `kind`.
	pub fn legacy(kind: Kind) -> Self {
		Self(Format::Legacy(kind, None))
	}

	/// ISO-BMFF moof+mdat fragments for the track `wire` describes.
	#[cfg(feature = "mp4")]
	pub fn cmaf(wire: fmp4::Wire) -> Self {
		Self(Format::Cmaf(wire))
	}

	/// The Low Overhead Container, one LOC frame per moq frame, for `kind`.
	pub fn loc(kind: Kind) -> Self {
		Self(Format::Loc(kind, None))
	}

	/// The raw codec payload timed by the transport timestamp, for `kind`.
	pub fn raw(kind: Kind) -> Self {
		Self(Format::Raw(kind, None))
	}

	/// A composition time offset before the raw codec payload, timed by the transport timestamp as
	/// its decode time, for `kind`.
	pub fn cts(kind: Kind) -> Self {
		Self(Format::Cts(kind, None))
	}

	#[cfg(feature = "ts")]
	pub(crate) fn mpeg2ts() -> Self {
		Self(Format::Mpeg2ts)
	}

	pub(crate) fn is_mpeg2ts(&self) -> bool {
		match self.0 {
			#[cfg(feature = "ts")]
			Format::Mpeg2ts => true,
			_ => false,
		}
	}

	/// Configure a wire format for an explicitly named media role.
	pub fn new(container: &hang::catalog::Container, kind: Kind) -> crate::Result<Self> {
		match container {
			hang::catalog::Container::Legacy => Ok(Self::legacy(kind)),
			#[cfg(feature = "mp4")]
			hang::catalog::Container::Cmaf { init, .. } => Ok(Self::cmaf(fmp4::Wire::from_init(init)?)),
			#[cfg(not(feature = "mp4"))]
			hang::catalog::Container::Cmaf { .. } => Err(crate::Error::FeatureDisabled("mp4")),
			hang::catalog::Container::Loc => Ok(Self::loc(kind)),
			hang::catalog::Container::Raw => Ok(Self::raw(kind)),
			hang::catalog::Container::Cts => Ok(Self::cts(kind)),
			other => Err(crate::Error::unsupported_container(other)),
		}
	}

	/// The bytes preceding a frame's payload, when they depend on nothing but its timestamp, so the
	/// payload can stream in after them. `None` for CMAF and CTS.
	pub(crate) fn prefix(&self, timestamp: moq_net::Timestamp) -> crate::Result<Option<bytes::Bytes>> {
		match &self.0 {
			Format::Legacy(kind, _) => legacy::Wire(*kind).prefix(timestamp).map(Some),
			Format::Loc(kind, _) => loc::Wire(*kind).prefix(timestamp).map(Some),
			Format::Raw(kind, _) => Ok(Some(raw::Wire(*kind).prefix())),
			Format::Cts(..) => Ok(None),
			#[cfg(feature = "mp4")]
			Format::Cmaf(_) => Ok(None),
			#[cfg(feature = "ts")]
			Format::Mpeg2ts => Ok(None),
		}
	}
}

impl TryFrom<&hang::catalog::VideoConfig> for Wire {
	type Error = crate::Error;
	fn try_from(config: &hang::catalog::VideoConfig) -> crate::Result<Self> {
		Self::new(&config.container, Kind::Video)
	}
}

impl TryFrom<&hang::catalog::AudioConfig> for Wire {
	type Error = crate::Error;
	fn try_from(config: &hang::catalog::AudioConfig) -> crate::Result<Self> {
		let mut container = Self::new(&config.container, Kind::Audio)?;
		match &mut container.0 {
			Format::Legacy(_, audio) | Format::Loc(_, audio) | Format::Raw(_, audio) | Format::Cts(_, audio) => {
				*audio = legacy::Audio::new(config);
			}
			#[cfg(feature = "mp4")]
			Format::Cmaf(_) => {}
			#[cfg(feature = "ts")]
			Format::Mpeg2ts => {}
		}
		Ok(container)
	}
}

impl TryFrom<&crate::catalog::VideoHint> for Wire {
	type Error = crate::Error;
	fn try_from(hint: &crate::catalog::VideoHint) -> crate::Result<Self> {
		Self::new(&hint.container, Kind::Video)
	}
}

/// Whether a text rendition's frames can be read, logging the ones dropped: [`supported`], save
/// CMAF, whose init declares a text handler the fMP4 wire refuses.
pub(crate) fn supported_text(rendition: &str, container: &hang::catalog::Container) -> bool {
	if matches!(container, hang::catalog::Container::Cmaf { .. }) {
		tracing::warn!(rendition, "ignoring a text rendition in a CMAF container");
		return false;
	}
	supported(rendition, container)
}

/// Whether a rendition's container is one we recognize, logging the ones dropped.
///
/// CMAF counts even without the `mp4` feature, so its reader refuses it instead of finding no media.
/// The hang spec requires a consumer to ignore a rendition whose container `kind` it does not
/// recognize, so filter on this instead of failing the entire broadcast.
pub(crate) fn supported(rendition: &str, container: &hang::catalog::Container) -> bool {
	use hang::catalog::Container;
	match container {
		Container::Legacy | Container::Cmaf { .. } | Container::Loc | Container::Raw | Container::Cts => true,
		other => {
			tracing::warn!(
				rendition,
				kind = crate::error::container_kind(other),
				"ignoring unknown container"
			);
			false
		}
	}
}

impl Container for Wire {
	type Error = crate::Error;

	fn end(&self, frame: &Frame) -> Option<moq_net::Timestamp> {
		match &self.0 {
			Format::Legacy(kind, _) => legacy::Wire(*kind).end(frame),
			#[cfg(feature = "mp4")]
			Format::Cmaf(cmaf) => cmaf.end(frame),
			Format::Loc(kind, _) => loc::Wire(*kind).end(frame),
			Format::Raw(kind, _) => raw::Wire(*kind).end(frame),
			Format::Cts(kind, _) => cts::Wire(*kind).end(frame),
			#[cfg(feature = "ts")]
			Format::Mpeg2ts => None,
		}
	}

	fn kind(&self) -> Kind {
		match &self.0 {
			Format::Legacy(kind, _) | Format::Loc(kind, _) | Format::Raw(kind, _) | Format::Cts(kind, _) => *kind,
			#[cfg(feature = "mp4")]
			Format::Cmaf(wire) => <fmp4::Wire as Container>::kind(wire),
			#[cfg(feature = "ts")]
			Format::Mpeg2ts => Kind::Data,
		}
	}

	fn writable(&self) -> Result<(), Self::Error> {
		match &self.0 {
			Format::Cts(kind, _) => cts::Wire(*kind).writable(),
			_ => Ok(()),
		}
	}

	fn decode_order(&self) -> bool {
		matches!(self.0, Format::Raw(..) | Format::Cts(..)) || self.is_mpeg2ts()
	}

	fn check(&self, frame: &Frame) -> Result<(), Self::Error> {
		match &self.0 {
			Format::Raw(kind, _) => raw::Wire(*kind).check(frame),
			Format::Cts(kind, _) => cts::Wire(*kind).check(frame),
			_ => Ok(()),
		}
	}

	fn finish_group(
		&self,
		group: &mut crate::container::Writer<'_>,
		end: Option<moq_net::Timestamp>,
	) -> Result<(), Self::Error> {
		match &self.0 {
			Format::Legacy(kind, _) => legacy::Wire(*kind).finish_group(group, end),
			#[cfg(feature = "mp4")]
			Format::Cmaf(wire) => wire.finish_group(group, end).map_err(Into::into),
			Format::Loc(kind, _) => loc::Wire(*kind).finish_group(group, end),
			Format::Raw(kind, _) => raw::Wire(*kind).finish_group(group, end),
			Format::Cts(kind, _) => cts::Wire(*kind).finish_group(group, end),
			#[cfg(feature = "ts")]
			Format::Mpeg2ts => Ok(()),
		}
	}

	fn write(&self, group: &mut crate::container::Writer<'_>, frames: &[Frame]) -> Result<(), Self::Error> {
		match &self.0 {
			Format::Legacy(kind, _) => legacy::Wire(*kind).write(group, frames),
			#[cfg(feature = "mp4")]
			Format::Cmaf(cmaf) => cmaf.write(group, frames).map_err(Into::into),
			Format::Loc(kind, _) => loc::Wire(*kind).write(group, frames),
			Format::Raw(kind, _) => raw::Wire(*kind).write(group, frames),
			Format::Cts(kind, _) => cts::Wire(*kind).write(group, frames),
			#[cfg(feature = "ts")]
			Format::Mpeg2ts => raw::Wire(Kind::Data).write(group, frames),
		}
	}

	fn decode(&self, frame: moq_net::frame::Frame) -> Result<Vec<Frame>, Self::Error> {
		let (mut frames, audio) = match &self.0 {
			Format::Legacy(kind, audio) => (legacy::Wire(*kind).decode(frame)?, audio),
			#[cfg(feature = "mp4")]
			Format::Cmaf(cmaf) => return Ok(cmaf.decode(frame)?),
			Format::Loc(kind, audio) => (loc::Wire(*kind).decode(frame)?, audio),
			Format::Raw(kind, audio) => (raw::Wire(*kind).decode(frame)?, audio),
			Format::Cts(kind, audio) => (cts::Wire(*kind).decode(frame)?, audio),
			#[cfg(feature = "ts")]
			Format::Mpeg2ts => {
				if frame.payload.is_empty() || !frame.payload.len().is_multiple_of(kodecs_mpegts::packet::PACKET_SIZE) {
					return Err(crate::Error::from(crate::container::ts::Error::InvalidObject));
				}
				// An untimed track uses the ordered reader without timestamp-based skips.
				// Release replaces this placeholder before presenting any bytes.
				let timestamp = if frame.timestamp.scale().is_some() {
					frame.timestamp
				} else {
					moq_net::Timestamp::ZERO
				};
				return Ok(vec![Frame {
					timestamp,
					payload: frame.payload,
					keyframe: false,
					decode: None,
					duration: None,
				}]);
			}
		};
		// These wires carry no duration, but the codec states each packet's.
		if let Some(audio) = audio {
			for frame in &mut frames {
				frame.duration = audio.duration(&frame.payload);
			}
		}
		Ok(frames)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A 20 ms Opus packet: TOC config 31, one frame.
	const OPUS: [u8; 2] = [31 << 3, 0];

	/// `wire`'s moq frame carrying [`OPUS`] at 20 ms.
	fn opus_frame(wire: &hang::catalog::Container) -> moq_net::frame::Frame {
		let at = moq_net::Timestamp::from_micros(20_000).unwrap();
		let mut payload = match wire {
			hang::catalog::Container::Legacy => Wire::legacy(Kind::Audio).prefix(at).unwrap().unwrap().to_vec(),
			hang::catalog::Container::Raw => Vec::new(),
			// A zero composition offset.
			hang::catalog::Container::Cts => vec![0],
			other => unreachable!("{other:?}"),
		};
		payload.extend_from_slice(&OPUS);
		moq_net::frame::Frame::new(at, bytes::Bytes::from(payload))
	}

	/// Audio built from its config reads each packet's duration from the codec on every wire that
	/// carries none, and audio built from its role alone reads none.
	#[test]
	fn audio_from_its_config_reads_codec_durations() {
		let wires = [
			(hang::catalog::Container::Legacy, Wire::legacy(Kind::Audio)),
			(hang::catalog::Container::Raw, Wire::raw(Kind::Audio)),
			(hang::catalog::Container::Cts, Wire::cts(Kind::Audio)),
		];
		for (wire, role) in wires {
			let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
			config.container = wire.clone();
			let configured = Wire::try_from(&config).unwrap();
			assert_eq!(configured.kind(), Kind::Audio);

			let frames = configured.decode(opus_frame(&wire)).unwrap();
			assert_eq!(frames.len(), 1, "{wire:?}");
			assert_eq!(&frames[0].payload[..], OPUS, "{wire:?}");
			let duration = frames[0].duration.map(|duration| duration.as_micros().unwrap());
			assert_eq!(duration, Some(20_000), "{wire:?}");

			let frames = role.decode(opus_frame(&wire)).unwrap();
			assert_eq!(&frames[0].payload[..], OPUS, "{wire:?}");
			assert_eq!(frames[0].duration, None, "{wire:?}");
		}
	}
}
