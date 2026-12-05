//! The container importer.
//!
//! [`Demuxer`] decodes a container from chunks split anywhere: every container
//! recovers its own framing. A container may publish more than one MoQ track, so
//! it exposes no single-track demand/name handle.

use super::{ContainerFormat, ContainerInit};
use crate::Result;

/// The concrete container importers [`Demuxer`] dispatches to.
enum ContainerImpl<E: crate::container::ts::Catalog = ()> {
	// Boxed because it's a large struct and clippy complains about the size.
	Fmp4(Box<crate::container::fmp4::Import<E>>),
	Mp4(Box<crate::container::mp4::Import<E>>),
	Mkv(Box<crate::container::mkv::Import<E>>),
	Ts(Box<crate::container::ts::Import<E>>),
	Flv(Box<crate::container::flv::Import<E>>),
}

impl<E: crate::container::ts::Catalog> ContainerImpl<E> {
	fn new(
		broadcast: moq_net::broadcast::Producer,
		reserved: crate::catalog::Reserved<E>,
		timebase: crate::catalog::Timebase<E>,
		format: ContainerFormat,
	) -> Self {
		use crate::container::{flv, fmp4, mkv, mp4, ts};
		match format {
			ContainerFormat::Fmp4 => {
				Self::Fmp4(Box::new(fmp4::Import::new(broadcast, reserved).with_timebase(timebase)))
			}
			ContainerFormat::Mp4 => Self::Mp4(Box::new(mp4::Import::new(broadcast, reserved).with_timebase(timebase))),
			ContainerFormat::Mkv => Self::Mkv(Box::new(mkv::Import::new(broadcast, reserved).with_timebase(timebase))),
			ContainerFormat::Ts => Self::Ts(Box::new(ts::Import::new(broadcast, reserved).with_timebase(timebase))),
			ContainerFormat::Flv => Self::Flv(Box::new(flv::Import::new(broadcast, reserved).with_timebase(timebase))),
		}
	}

	fn decode(&mut self, data: &[u8]) -> Result<()> {
		match self {
			ContainerImpl::Fmp4(decoder) => decoder.decode(data),
			ContainerImpl::Mp4(decoder) => decoder.decode(data),
			ContainerImpl::Mkv(decoder) => decoder.decode(data),
			ContainerImpl::Ts(decoder) => Ok(decoder.decode(data)?),
			ContainerImpl::Flv(decoder) => decoder.decode(data),
		}
	}

	fn finish(self) -> Result<FinishedImpl<E>> {
		Ok(match self {
			ContainerImpl::Fmp4(decoder) => FinishedImpl::Fmp4(Box::new(decoder.finish()?)),
			ContainerImpl::Mp4(decoder) => FinishedImpl::Mp4(Box::new(decoder.finish()?)),
			ContainerImpl::Mkv(decoder) => FinishedImpl::Mkv(Box::new(decoder.finish()?)),
			ContainerImpl::Ts(decoder) => FinishedImpl::Ts(Box::new(decoder.finish()?)),
			ContainerImpl::Flv(decoder) => FinishedImpl::Flv(Box::new(decoder.finish()?)),
		})
	}

	fn abort(self, err: moq_net::Error) {
		match self {
			ContainerImpl::Fmp4(decoder) => decoder.abort(err),
			ContainerImpl::Mp4(decoder) => decoder.abort(err),
			ContainerImpl::Mkv(decoder) => decoder.abort(err),
			ContainerImpl::Ts(decoder) => decoder.abort(err),
			ContainerImpl::Flv(decoder) => decoder.abort(err),
		}
	}

	fn cut(&mut self) -> Result<()> {
		// Only fMP4 has a segment concept to declare. The others recover their own framing and
		// group on what they find in it, so there is nothing for a caller to draw.
		match self {
			ContainerImpl::Fmp4(decoder) => decoder.cut(),
			_ => Ok(()),
		}
	}
}

/// A container importer, fed chunks split anywhere. May publish more than one track.
pub struct Demuxer<E: crate::container::ts::Catalog = ()> {
	inner: ContainerImpl<E>,
}

impl<E: crate::container::ts::Catalog> Demuxer<E> {
	/// Create a new container importer, decoding [`ContainerInit::data`] as the initial chunk.
	///
	/// The data may be empty, leaving every byte to [`Self::decode`]. It shifts through
	/// [`ContainerInit::timebase`] when shared, a timestamp base of the catalog `reserved` belongs to,
	/// or a fresh one of its own.
	pub fn new(
		broadcast: moq_net::broadcast::Producer,
		reserved: crate::catalog::Reserved<E>,
		init: &ContainerInit<E>,
	) -> Result<Self> {
		let timebase = init.timebase.clone().unwrap_or_else(|| reserved.producer().timebase());
		let mut inner = ContainerImpl::new(broadcast, reserved, timebase, init.format);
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
	/// Every track ends either way, so a failed finish can't be retried.
	pub fn finish(self) -> Result<Finished<E>> {
		Ok(Finished {
			inner: self.inner.finish()?,
		})
	}

	/// Abort every published track with `err`, so subscribers see the real cause
	/// rather than [`moq_net::Error::Dropped`]. Consumes the importer.
	pub fn abort(self, err: moq_net::Error) {
		self.inner.abort(err)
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

/// The finished importers [`Finished`] dispatches to.
enum FinishedImpl<E: crate::container::ts::Catalog = ()> {
	// Boxed like the importers they finished.
	Fmp4(Box<crate::container::fmp4::Finished<E>>),
	Mp4(Box<crate::container::mp4::Finished<E>>),
	Mkv(Box<crate::container::mkv::Finished<E>>),
	Ts(Box<crate::container::ts::Finished<E>>),
	Flv(Box<crate::container::flv::Finished<E>>),
}

/// A container importer that [finished](Demuxer::finish): every track has ended, and they can
/// still be read or aborted, but it takes no more input.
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
pub struct Finished<E: crate::container::ts::Catalog = ()> {
	inner: FinishedImpl<E>,
}

impl<E: crate::container::ts::Catalog> Finished<E> {
	/// The tracks that failed on their own instead of ending cleanly, by name; see
	/// [`fmp4::Finished::failed`](crate::container::fmp4::Finished::failed).
	pub fn failed(&self) -> &[String] {
		match &self.inner {
			FinishedImpl::Fmp4(finished) => finished.failed(),
			FinishedImpl::Mp4(_) | FinishedImpl::Mkv(_) | FinishedImpl::Ts(_) | FinishedImpl::Flv(_) => &[],
		}
	}

	/// Abort every track with `err`. Readers still draining a track get its clean end instead once
	/// every group below its end finished.
	pub fn abort(self, err: moq_net::Error) {
		match self.inner {
			FinishedImpl::Fmp4(finished) => finished.abort(err),
			FinishedImpl::Mp4(finished) => finished.abort(err),
			FinishedImpl::Mkv(finished) => finished.abort(err),
			FinishedImpl::Ts(finished) => finished.abort(err),
			FinishedImpl::Flv(finished) => finished.abort(err),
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
