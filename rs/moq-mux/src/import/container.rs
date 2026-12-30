//! The container importer.
//!
//! [`Demuxer`] decodes a container from chunks split anywhere: every container
//! recovers its own framing. A container may publish more than one MoQ track, so
//! it exposes no single-track demand/name handle.

use super::{ContainerFormat, ContainerInit};
use crate::Result;

/// The concrete container importers [`Demuxer`] dispatches to.
enum ContainerImpl<E: crate::catalog::hang::CatalogExt = ()> {
	// Boxed because it's a large struct and clippy complains about the size.
	#[cfg(feature = "mp4")]
	Fmp4(Box<crate::container::fmp4::Import<E>>),
	#[cfg(feature = "mp4")]
	Mp4(Box<crate::container::mp4::Import<E>>),
	#[cfg(feature = "mkv")]
	Mkv(Box<crate::container::mkv::Import<E>>),
	#[cfg(feature = "ts")]
	Ts(Box<crate::container::ts::Import<E>>),
	#[cfg(feature = "flv")]
	Flv(Box<crate::container::flv::Import<E>>),
}

impl<E: crate::catalog::hang::CatalogExt> ContainerImpl<E> {
	fn new(
		broadcast: moq_net::broadcast::Producer,
		reserved: crate::catalog::Reserved<E>,
		timebase: crate::catalog::Timebase<E>,
		format: ContainerFormat,
		#[cfg(feature = "ts")] mpegts: Option<crate::container::ts::Access<E>>,
	) -> Result<Self> {
		#[cfg(feature = "flv")]
		use crate::container::flv;
		#[cfg(feature = "mkv")]
		use crate::container::mkv;
		#[cfg(feature = "ts")]
		use crate::container::ts;
		#[cfg(feature = "mp4")]
		use crate::container::{fmp4, mp4};
		Ok(match format {
			#[cfg(feature = "mp4")]
			ContainerFormat::Fmp4 => Self::Fmp4(Box::new(fmp4::Import::new(broadcast, reserved).with_timebase(timebase))),
			#[cfg(feature = "mp4")]
			ContainerFormat::Mp4 => Self::Mp4(Box::new(mp4::Import::new(broadcast, reserved).with_timebase(timebase))),
			#[cfg(feature = "mkv")]
			ContainerFormat::Mkv => Self::Mkv(Box::new(mkv::Import::new(broadcast, reserved).with_timebase(timebase))),
			#[cfg(feature = "ts")]
			// Records an `mpegts` section only when the init opted in with `with_mpegts`.
			ContainerFormat::Ts => Self::Ts(Box::new(
				ts::Import::with_access(broadcast, reserved, mpegts.unwrap_or(|_| None)).with_timebase(timebase),
			)),
			#[cfg(feature = "flv")]
			ContainerFormat::Flv => Self::Flv(Box::new(flv::Import::new(broadcast, reserved).with_timebase(timebase))),
			#[cfg(not(feature = "mp4"))]
			ContainerFormat::Fmp4 | ContainerFormat::Mp4 => return Err(crate::Error::FeatureDisabled("mp4")),
			#[cfg(not(feature = "mkv"))]
			ContainerFormat::Mkv => return Err(crate::Error::FeatureDisabled("mkv")),
			#[cfg(not(feature = "ts"))]
			ContainerFormat::Ts => return Err(crate::Error::FeatureDisabled("ts")),
			#[cfg(not(feature = "flv"))]
			ContainerFormat::Flv => return Err(crate::Error::FeatureDisabled("flv")),
		})
	}

	fn decode(&mut self, data: &[u8]) -> Result<()> {
		match self {
			#[cfg(feature = "mp4")]
			ContainerImpl::Fmp4(decoder) => decoder.decode(data),
			#[cfg(feature = "mp4")]
			ContainerImpl::Mp4(decoder) => decoder.decode(data),
			#[cfg(feature = "mkv")]
			ContainerImpl::Mkv(decoder) => decoder.decode(data),
			#[cfg(feature = "ts")]
			ContainerImpl::Ts(decoder) => Ok(decoder.decode_at(data, None)?),
			#[cfg(feature = "flv")]
			ContainerImpl::Flv(decoder) => decoder.decode(data),
		}
	}

	fn finish(self) -> Result<FinishedImpl<E>> {
		Ok(match self {
			#[cfg(feature = "mp4")]
			ContainerImpl::Fmp4(decoder) => FinishedImpl::Fmp4(Box::new(decoder.finish()?)),
			#[cfg(feature = "mp4")]
			ContainerImpl::Mp4(decoder) => FinishedImpl::Mp4(Box::new(decoder.finish()?)),
			#[cfg(feature = "mkv")]
			ContainerImpl::Mkv(decoder) => FinishedImpl::Mkv(Box::new(decoder.finish()?)),
			#[cfg(feature = "ts")]
			ContainerImpl::Ts(decoder) => FinishedImpl::Ts(Box::new(decoder.finish()?)),
			#[cfg(feature = "flv")]
			ContainerImpl::Flv(decoder) => FinishedImpl::Flv(Box::new(decoder.finish()?)),
		})
	}

	fn cut(&mut self) -> Result<()> {
		// Only fMP4 has a segment concept to declare. The others recover their own framing and
		// group on what they find in it, so there is nothing for a caller to draw.
		match self {
			#[cfg(feature = "mp4")]
			ContainerImpl::Fmp4(decoder) => decoder.cut(),
			_ => Ok(()),
		}
	}
}

/// A container importer, fed chunks split anywhere. May publish more than one track.
pub struct Demuxer<E: crate::catalog::hang::CatalogExt = ()> {
	inner: ContainerImpl<E>,
}

impl<E: crate::catalog::hang::CatalogExt> Demuxer<E> {
	/// Create a new container importer, decoding [`ContainerInit::data`] as the initial chunk.
	///
	/// The data may be empty, leaving every byte to [`Self::decode`]. It shifts through
	/// [`ContainerInit::timebase`] when shared, a timestamp base of the catalog `reserved` belongs to,
	/// or a fresh one of its own.
	///
	/// Fails with [`FeatureDisabled`](crate::Error::FeatureDisabled) for a format whose Cargo feature
	/// this build leaves out.
	pub fn new(
		broadcast: moq_net::broadcast::Producer,
		reserved: crate::catalog::Reserved<E>,
		init: &ContainerInit<E>,
	) -> Result<Self> {
		let timebase = init.timebase.clone().unwrap_or_else(|| reserved.producer().timebase());
		let mut inner = ContainerImpl::new(
			broadcast,
			reserved,
			timebase,
			init.format,
			#[cfg(feature = "ts")]
			init.mpegts,
		)?;
		inner.decode(&init.data)?;
		Ok(Self { inner })
	}

	/// Decode a chunk of container bytes.
	///
	/// An fMP4, MP4, or MKV decode error is terminal: replace the importer before feeding more input.
	pub fn decode(&mut self, data: &[u8]) -> Result<()> {
		self.inner.decode(data)
	}

	/// Finish the importer, flushing any buffered data, and return the [`Finished`]
	/// importer.
	///
	/// A failed finish consumes the importer. Truncated or refused MP4 and fMP4
	/// inputs leave their tracks unfinished.
	pub fn finish(self) -> Result<Finished<E>> {
		Ok(Finished {
			inner: self.inner.finish()?,
		})
	}

	/// Declare that the next fragment starts a new segment, rolling a group on every track.
	///
	/// For a caller that knows the source's segmentation out of band (an HLS import following its
	/// playlist). An fMP4 source that carries `styp` atoms declares its own, so this is only
	/// needed when it doesn't. Ignored by container formats with no segment concept (MP4, MKV, TS, FLV).
	pub fn cut(&mut self) -> Result<()> {
		self.inner.cut()
	}
}

/// The finished importers [`Finished`] holds, so their tracks stay published until it drops.
#[expect(dead_code, reason = "held only to be dropped")]
enum FinishedImpl<E: crate::catalog::hang::CatalogExt = ()> {
	// Boxed like the importers they finished.
	#[cfg(feature = "mp4")]
	Fmp4(Box<crate::container::fmp4::Finished<E>>),
	#[cfg(feature = "mp4")]
	Mp4(Box<crate::container::mp4::Finished<E>>),
	#[cfg(feature = "mkv")]
	Mkv(Box<crate::container::mkv::Finished<E>>),
	#[cfg(feature = "ts")]
	Ts(Box<crate::container::ts::Finished<E>>),
	#[cfg(feature = "flv")]
	Flv(Box<crate::container::flv::Finished<E>>),
}

/// A container importer that [finished](Demuxer::finish): every track has ended, and they can
/// still be read, but it takes no more input.
///
/// Dropping it retires the tracks and their catalog renditions, as dropping the [`Demuxer`]
/// does.
///
/// ```compile_fail,E0599
/// # fn cannot_decode(mut container: moq_mux::import::container::Finished) {
/// container.decode(b"").unwrap();
/// # }
/// ```
#[must_use = "dropping it retires the tracks and their catalog renditions"]
pub struct Finished<E: crate::catalog::hang::CatalogExt = ()> {
	inner: FinishedImpl<E>,
}

impl<E: crate::catalog::hang::CatalogExt> Finished<E> {
	/// The tracks that failed on their own instead of ending cleanly, by name; see
	/// [`fmp4::Finished::failed`](crate::container::fmp4::Finished::failed).
	pub fn failed(&self) -> &[String] {
		match &self.inner {
			#[cfg(feature = "mp4")]
			FinishedImpl::Fmp4(finished) => finished.failed(),
			#[cfg(feature = "mp4")]
			FinishedImpl::Mp4(_) => &[],
			#[cfg(feature = "mkv")]
			FinishedImpl::Mkv(_) => &[],
			#[cfg(feature = "ts")]
			FinishedImpl::Ts(_) => &[],
			#[cfg(feature = "flv")]
			FinishedImpl::Flv(_) => &[],
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A container recovers its own framing, so it needs no leading bytes to seed it. Prove it:
	/// start empty, hand the whole file to `decode` in two chunks split mid-header, and the tracks
	/// still land.
	#[test]
	fn a_split_stream_publishes_its_tracks() {
		let _clock = crate::clock::mock();
		let data = include_bytes!("../container/fmp4/test_data/bbb.mp4");
		let (head, tail) = data.split_at(100);

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

		let init = ContainerInit::new(ContainerFormat::Fmp4, bytes::Bytes::new());
		let mut stream: Demuxer = Demuxer::new(broadcast, catalog.reserve(), &init).unwrap();

		stream.decode(head).unwrap();
		// The test file ends on a malformed fragment, so a trailing decode error is expected.
		let _ = stream.decode(tail);

		let snapshot = catalog.snapshot();
		assert_eq!(
			snapshot.video.renditions.len(),
			1,
			"video rendition missing from a split stream"
		);
		assert_eq!(
			snapshot.audio.renditions.len(),
			1,
			"audio rendition missing from a split stream"
		);
	}
}
