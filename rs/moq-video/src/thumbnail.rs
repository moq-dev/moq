//! On-demand PNG and JPEG renditions of a live source.

use std::sync::Arc;
use std::task::{Poll, ready};
use std::time::Duration;

use fast_image_resize::{
	PixelType, Resizer,
	images::{Image, ImageRef},
};
use hang::catalog::{CatalogExt, ThumbnailConfig};
use moq_mux::container::{self, Kind, raw};

use crate::worker::{Reply, Teardown, Worker};
use crate::{Error, Frame, Size};

/// Publication settings for one thumbnail rendition.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Options {
	/// Track name and catalog ID. By default the broadcast allocates a unique name.
	pub track: Option<String>,
	/// Image media type: `image/png` or `image/jpeg`.
	pub mime: String,
	/// Exact output dimensions. Choose the source's aspect ratio to preserve its shape.
	pub size: Size,
	/// Minimum time between groups. The first reader gets a still immediately.
	pub interval: Duration,
}

impl Options {
	/// A thumbnail track with an automatically assigned name.
	pub fn new(mime: impl Into<String>, size: Size, interval: Duration) -> Self {
		Self {
			track: None,
			mime: mime.into(),
			size,
			interval,
		}
	}
}

/// Publishes one thumbnail rendition from the most recent captured or decoded [`Frame`].
///
/// Run one producer per rendition, sharing the same latest-frame channel. Replace its
/// value with `Some(Arc::new(frame))` on each update, including the initial picture, and
/// leave it in place when a change-only capture goes quiet. Use a surface that supports
/// [`crate::Surface::to_rgba`]. Dropping the channel's last writer finishes the track.
pub struct Producer {
	track: container::Producer<raw::Wire, ThumbnailConfig>,
	worker: Worker<(Arc<Frame>, Reply<Vec<u8>>), ()>,
}

impl Producer {
	/// Validate the format and publish the catalog entry before any reader asks.
	pub async fn new<E: CatalogExt>(
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer<E>,
		options: Options,
	) -> Result<Self, Error> {
		let Options {
			track,
			mime,
			size,
			interval,
		} = options;
		let encoder = Encoder::new(&mime, size)?;
		let worker = Worker::<(Arc<Frame>, Reply<Vec<u8>>), ()>::open(
			"moq-thumbnail",
			Teardown::Join,
			move |ready, mut requests| {
				if !ready.ok(()) {
					return;
				}
				while let Some((frame, reply)) = requests.blocking_recv() {
					let _ = reply.send(encoder.encode(&frame).map_err(Error::codec));
				}
			},
		)
		.await?;

		let info = catalog
			.track_info(hang::catalog::PRIORITY.video)
			.with_max_age(Duration::ZERO)
			.with_refresh(moq_net::track::Refresh::default().with_interval(interval));
		let track = match track {
			Some(name) => broadcast.create_track(name, info).ok_or(moq_net::Error::Duplicate)?,
			None => broadcast.unique_track("thumbnail", info),
		};
		let config = ThumbnailConfig::new(mime, size.width, size.height);
		let track = catalog.track(track, raw::Wire(Kind::Data), config)?;
		Ok(Self { track, worker })
	}

	/// The published track's name and rendition ID.
	pub fn name(&self) -> &str {
		self.track.name()
	}

	/// Serve live joins and refresh requests until the source closes.
	///
	/// Each request samples the newest frame once the track's refresh interval permits it.
	/// An empty source waits for its first picture. Further requests can sample that same
	/// picture again, with a fresh timestamp and encode, even if no new frame arrives.
	pub async fn run(mut self, frames: kio::Consumer<Option<Arc<Frame>>>) -> Result<(), Error> {
		let demand = self.track.demand();
		while let Some((timestamp, frame)) = kio::wait(|waiter| {
			if frames.poll_closed(waiter).is_ready() {
				return Poll::Ready(Ok::<_, Error>(None));
			}
			ready!(demand.poll_refresh(waiter))?;
			// Take the sample under the frame lock. The mux clock advances a tick on
			// collisions, including repeated samples of a static picture.
			let sample = ready!(frames.poll(waiter, |latest| match &**latest {
				Some(frame) => Poll::Ready((self.track.timestamp(None), frame.clone())),
				None => Poll::Pending,
			}));
			Poll::Ready(match sample {
				Ok((timestamp, frame)) => Ok(Some((timestamp?, frame))),
				Err(_) => Ok(None),
			})
		})
		.await?
		{
			let bytes = self.worker.request(|reply| (frame, reply)).await?;
			self.track
				.write(container::Frame::new(timestamp, bytes).with_keyframe(true))?;
			self.track.cut(None)?;
		}
		drop(self.track.finish()?);
		Ok(())
	}
}

enum Encoder {
	Png(Size),
	Jpeg { width: u16, height: u16 },
}

impl Encoder {
	fn new(mime: &str, size: Size) -> Result<Self, Error> {
		size.validate_nonzero("thumbnail")?;
		let unsupported = || Error::UnsupportedConfig(format!("thumbnail {mime} at {size}"));
		if size.byte_len(4, "thumbnail")? > isize::MAX as usize {
			return Err(unsupported());
		}
		match mime {
			"image/png" if size.width <= i32::MAX as u32 && size.height <= i32::MAX as u32 => Ok(Self::Png(size)),
			"image/jpeg" => Ok(Self::Jpeg {
				width: size.width.try_into().map_err(|_| unsupported())?,
				height: size.height.try_into().map_err(|_| unsupported())?,
			}),
			_ => Err(unsupported()),
		}
	}

	fn encode(&self, frame: &Frame) -> anyhow::Result<Vec<u8>> {
		let size = match *self {
			Self::Png(size) => size,
			Self::Jpeg { width, height } => Size::new(width.into(), height.into()),
		};
		// Scale packed pixels: unlike I420, a thumbnail can have odd dimensions.
		let rgba = frame.surface.to_rgba(&Default::default())?;
		let pixels = if rgba.size() == size {
			rgba.into_data()
		} else {
			let src = ImageRef::new(rgba.width(), rgba.height(), rgba.data(), PixelType::U8x4)?;
			let mut dst = Image::new(size.width, size.height, PixelType::U8x4);
			Resizer::new().resize(&src, &mut dst, None)?;
			dst.into_vec()
		};

		let mut bytes = Vec::new();
		match *self {
			Self::Png(size) => {
				let mut encoder = png::Encoder::new(&mut bytes, size.width, size.height);
				encoder.set_color(png::ColorType::Rgba);
				encoder.set_compression(png::Compression::Fast);
				let mut writer = encoder.write_header()?;
				writer.write_image_data(&pixels)?;
				writer.finish()?;
			}
			Self::Jpeg { width, height } => {
				jpeg_encoder::Encoder::new(&mut bytes, 85).encode(
					&pixels,
					width,
					height,
					jpeg_encoder::ColorType::Rgba,
				)?;
			}
		}
		Ok(bytes)
	}
}

#[cfg(test)]
mod test;
