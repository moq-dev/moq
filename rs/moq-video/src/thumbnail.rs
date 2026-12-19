//! On-demand PNG and JPEG renditions of a live source.

use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::task::{Poll, ready};
use std::thread::JoinHandle;
use std::time::Duration;
use std::{fmt, str::FromStr};

use fast_image_resize::{
	PixelType, Resizer,
	images::{Image, ImageRef},
};
use hang::catalog::{CatalogExt, ThumbnailConfig};
use moq_mux::container::{self, Kind, raw};
use moq_net::Timestamp;

use crate::{Error, Frame, Size};

/// Image encoders supported by the thumbnail producer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Format {
	/// Lossless RGBA image.
	Png,
	/// Lossy JPEG image.
	Jpeg,
}

impl Format {
	/// The media type advertised in the catalog.
	pub fn as_mime(&self) -> &'static str {
		match self {
			Self::Png => "image/png",
			Self::Jpeg => "image/jpeg",
		}
	}
}

impl fmt::Display for Format {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_mime())
	}
}

impl FromStr for Format {
	type Err = Error;

	fn from_str(mime: &str) -> Result<Self, Error> {
		match mime {
			"image/png" => Ok(Self::Png),
			"image/jpeg" => Ok(Self::Jpeg),
			_ => Err(Error::UnsupportedConfig(format!("thumbnail {mime}"))),
		}
	}
}

/// Publication settings for one thumbnail rendition.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Options {
	/// Track name and catalog ID. By default the broadcast allocates a unique name.
	pub track: Option<String>,
	/// Image media type: `image/png` or `image/jpeg`.
	pub format: Format,
	/// Exact output dimensions. Choose the source's aspect ratio to preserve its shape.
	pub size: Size,
	/// Minimum time between groups. The first request has no delay.
	pub interval: Duration,
}

impl Options {
	/// A thumbnail track with an automatically assigned name.
	pub fn new(format: Format, size: Size, interval: Duration) -> Self {
		Self {
			track: None,
			format,
			size,
			interval,
		}
	}
}

/// Publishes one thumbnail rendition from the most recent captured or decoded [`Frame`].
///
/// Feed each rendition with [`Self::update`] and drive [`Self::refresh`] alongside capture.
/// Share an [`Arc<Frame>`] across renditions. The surface must support [`crate::Surface::to_rgba`].
pub struct Producer {
	track: container::Producer<raw::Wire, ThumbnailConfig>,
	encoder: Encoder,
	latest: Option<Arc<Frame>>,
	state: State,
	worker: Worker,
}

enum State {
	Idle,
	Encoding {
		timestamp: Timestamp,
		result: kio::Consumer<Option<Result<bytes::Bytes, Error>>>,
	},
}

impl Producer {
	/// Validate the format and publish the catalog entry before any reader asks.
	pub fn new<E: CatalogExt>(
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer<E>,
		options: Options,
	) -> Result<Self, Error> {
		let Options {
			track,
			format,
			size,
			interval,
		} = options;
		let encoder = Encoder::new(format, size)?;

		let info = catalog
			.track_info(hang::catalog::PRIORITY.video)
			.with_max_age(Duration::ZERO)
			.with_refresh(moq_net::track::Refresh::default().with_interval(interval));
		let track = match track {
			Some(name) => broadcast.create_track(name, info).ok_or(moq_net::Error::Duplicate)?,
			None => broadcast.unique_track("thumbnail", info),
		};
		let config = ThumbnailConfig::new(format.as_mime(), size.width, size.height);
		let track = catalog.track(track, raw::Wire(Kind::Data), config)?;
		Ok(Self {
			track,
			encoder,
			latest: None,
			state: State::Idle,
			worker: Worker::default(),
		})
	}

	/// The published track's name and rendition ID.
	pub fn name(&self) -> &str {
		self.track.name()
	}

	/// Observe subscriber demand for this rendition.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}

	/// Replace the picture used by the next sample, even while an earlier one encodes.
	pub fn update(&mut self, frame: impl Into<Arc<Frame>>) {
		self.latest = Some(frame.into());
	}

	/// Publish one still for a live join or refresh, waiting for the first picture if needed.
	///
	/// Cancel-safe. Resume after an update to complete any encode already in flight.
	/// A static picture can be sampled again with a fresh catalog timestamp.
	#[kio::wrapper]
	pub fn poll_refresh(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let demand = self.demand();
		if let Poll::Ready(closed) = demand.poll_closed(waiter) {
			closed?;
			return Poll::Ready(Err(moq_net::Error::Closed.into()));
		}
		let (timestamp, encoded) = loop {
			match &self.state {
				State::Idle => {
					// Polling refresh acknowledges the request and starts its interval.
					let Some(frame) = &self.latest else {
						return Poll::Pending;
					};
					ready!(demand.poll_refresh(waiter))?;
					let timestamp = self.track.timestamp(None)?;
					let frame = frame.clone();
					let encoder = self.encoder;
					let reply = kio::Producer::new(None);
					let result = reply.consume();
					self.worker.send(Job { encoder, frame, reply })?;
					self.state = State::Encoding { timestamp, result };
				}

				State::Encoding { timestamp, result } => {
					ready!(result.poll_closed(waiter));
					break (*timestamp, result.read().clone());
				}
			}
		};
		self.state = State::Idle;
		let bytes = encoded.ok_or_else(|| Error::CodecGone("thumbnail thread exited without a result".into()))??;
		self.track
			.write(container::Frame::new(timestamp, bytes).with_keyframe(true))?;
		self.track.cut(None)?;
		Poll::Ready(Ok(()))
	}

	/// End the track at its last published image, discarding any unfinished encode.
	pub fn finish(self) -> Result<Finished, Error> {
		Ok(Finished {
			track: self.track.finish()?,
		})
	}
}

struct Job {
	encoder: Encoder,
	frame: Arc<Frame>,
	reply: kio::Producer<Option<Result<bytes::Bytes, Error>>>,
}

#[derive(Default)]
struct Worker {
	tx: Option<Sender<Job>>,
	handle: Option<JoinHandle<()>>,
}

impl Worker {
	fn send(&mut self, job: Job) -> Result<(), Error> {
		if self.tx.is_none() {
			let (tx, rx) = mpsc::channel::<Job>();
			let handle = std::thread::Builder::new()
				.name("moq-thumbnail".into())
				.spawn(move || {
					while let Ok(job) = rx.recv() {
						let encoded = job.encoder.encode(&job.frame).map_err(Error::codec);
						if let Ok(mut slot) = job.reply.write() {
							*slot = Some(encoded);
						}
					}
				})
				.map_err(|err| Error::CodecGone(format!("failed to spawn thumbnail thread: {err}")))?;
			self.tx = Some(tx);
			self.handle = Some(handle);
		}
		self.tx
			.as_ref()
			.unwrap()
			.send(job)
			.map_err(|_| Error::CodecGone("thumbnail thread exited".into()))
	}
}

impl Drop for Worker {
	fn drop(&mut self) {
		self.tx.take();
		if let Some(handle) = self.handle.take() {
			let _ = handle.join();
		}
	}
}

/// Keeps a finished thumbnail track and its catalog entry published until dropped.
#[must_use]
pub struct Finished {
	track: container::Finished<raw::Wire, ThumbnailConfig>,
}

impl Finished {
	/// Observe subscriber demand for the finished rendition.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}
}

#[derive(Clone, Copy)]
enum Encoder {
	Png(Size),
	Jpeg { width: u16, height: u16 },
}

impl Encoder {
	fn new(format: Format, size: Size) -> Result<Self, Error> {
		size.validate_nonzero("thumbnail")?;
		let unsupported = || Error::UnsupportedConfig(format!("thumbnail {format} at {size}"));
		if size.byte_len(4, "thumbnail")? > isize::MAX as usize {
			return Err(unsupported());
		}
		match format {
			Format::Png if size.width <= i32::MAX as u32 && size.height <= i32::MAX as u32 => Ok(Self::Png(size)),
			Format::Jpeg => Ok(Self::Jpeg {
				width: size.width.try_into().map_err(|_| unsupported())?,
				height: size.height.try_into().map_err(|_| unsupported())?,
			}),
			Format::Png => Err(unsupported()),
		}
	}

	fn encode(&self, frame: &Frame) -> anyhow::Result<bytes::Bytes> {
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
		Ok(bytes.into())
	}
}

#[cfg(test)]
mod test;
