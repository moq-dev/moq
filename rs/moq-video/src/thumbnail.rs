//! On-demand PNG and JPEG renditions of a live source.

use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::task::{Poll, ready};
use std::time::Duration;
use std::{fmt, str::FromStr};

use fast_image_resize::{
	PixelType, Resizer,
	images::{Image, ImageRef},
};
use hang::catalog::{CatalogExt, ThumbnailConfig};
use moq_mux::container::{self, Kind, raw};
use moq_net::Timestamp;
use sync_wrapper::SyncWrapper;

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

/// Timeline used for thumbnail groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Timing {
	/// Sample on the publisher's catalog clock.
	#[default]
	Catalog,
	/// Preserve the source frame timestamp, advancing repeated samples by one tick.
	Frame,
}

/// Clockwise turn applied before horizontal mirroring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
	/// Upright.
	#[default]
	R0,
	/// A quarter turn.
	R90,
	/// A half turn.
	R180,
	/// Three quarter turns.
	R270,
}

impl Rotation {
	/// Round a catalog rotation to the nearest quarter turn.
	pub fn from_degrees(degrees: f64) -> Self {
		match (degrees.rem_euclid(360.0) / 90.0).round() as u8 {
			1 => Self::R90,
			2 => Self::R180,
			3 => Self::R270,
			_ => Self::R0,
		}
	}

	/// Dimensions after rotation.
	pub fn rotate(self, size: Size) -> Size {
		match self {
			Self::R90 | Self::R270 => Size::new(size.height, size.width),
			Self::R0 | Self::R180 => size,
		}
	}

	fn orient(self, pixels: Vec<u8>, size: Size, flip: bool) -> Vec<u8> {
		if self == Self::R0 && !flip {
			return pixels;
		}
		let mut out = vec![0; pixels.len()];
		let stride = self.rotate(size).width as usize;
		let (width, height) = (size.width as usize, size.height as usize);
		for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
			let (x, y) = (i % stride, i / stride);
			let (x, y) = match self {
				Self::R0 => (x, y),
				Self::R90 => (width - 1 - y, x),
				Self::R180 => (width - 1 - x, height - 1 - y),
				Self::R270 => (y, height - 1 - x),
			};
			let x = if flip { width - 1 - x } else { x };
			let start = (y * width + x) * 4;
			out[start..start + 4].copy_from_slice(pixel);
		}
		out
	}
}

/// Publication settings for one thumbnail rendition.
#[derive(Clone, Debug, PartialEq, Eq)]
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
	/// Clock used to sample this track.
	pub timing: Timing,
	/// Clockwise turn into the requested output dimensions.
	pub rotation: Rotation,
	/// Mirror horizontally after rotation.
	pub flip: bool,
}

impl Options {
	/// A JPEG preview fitting the source inside 320 pixels, refreshed at most every five seconds.
	pub fn preview(source: Size) -> Self {
		Self::preview_oriented(source, Rotation::R0, false)
	}

	/// A preview sized for the upright image after applying the video presentation.
	pub fn preview_oriented(source: Size, rotation: Rotation, flip: bool) -> Self {
		let source = rotation.rotate(source);
		let scale = (320.0 / f64::from(source.width.max(source.height))).min(1.0);
		let side = |pixels| (f64::from(pixels) * scale).round().max(1.0) as u32;
		let mut options = Self::new(
			Format::Jpeg,
			Size::new(side(source.width), side(source.height)),
			Duration::from_secs(5),
		);
		options.rotation = rotation;
		options.flip = flip;
		options
	}

	/// A thumbnail track with an automatically assigned name.
	pub fn new(format: Format, size: Size, interval: Duration) -> Self {
		Self {
			track: None,
			format,
			size,
			interval,
			timing: Timing::Catalog,
			rotation: Rotation::R0,
			flip: false,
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
	timing: Timing,
	rotation: Rotation,
	flip: bool,
	latest: Option<Arc<Frame>>,
	state: State,
	worker: Worker,
}

enum State {
	Idle,
	Discarding(kio::Consumer<Option<Result<bytes::Bytes, Error>>>),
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
			timing,
			rotation,
			flip,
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
			timing,
			rotation,
			flip,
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

	/// Release the last picture when the source goes idle.
	pub fn clear(&mut self) {
		self.latest = None;
		// Keep at most one job on the worker even across rapid subscription changes.
		if let State::Encoding { result, .. } = &self.state {
			self.state = State::Discarding(result.clone());
		}
	}

	/// Publish one still for a live join or refresh, waiting for the first picture if needed.
	///
	/// Cancel-safe. Resume after an update to complete any encode already in flight.
	/// A static picture can be sampled again with a fresh timestamp on the selected timeline.
	#[kio::wrapper]
	pub fn poll_refresh(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let demand = self.demand();
		if let Poll::Ready(closed) = demand.poll_closed(waiter) {
			closed?;
			return Poll::Ready(Err(moq_net::Error::Closed.into()));
		}
		let (timestamp, encoded) = loop {
			match &self.state {
				State::Discarding(result) => {
					ready!(result.poll_closed(waiter));
					self.state = State::Idle;
				}
				State::Idle => {
					// Polling refresh acknowledges the request and starts its interval.
					let Some(frame) = &self.latest else {
						return Poll::Pending;
					};
					ready!(demand.poll_refresh(waiter))?;
					let timestamp = match self.timing {
						Timing::Catalog => self.track.timestamp(None)?,
						Timing::Frame => {
							let track = self.track.track();
							let at = track.info().rescale(frame.timestamp)?;
							// A static picture still needs a distinct group on each refresh.
							if let Some(last) = track.largest()
								&& last.group >= at.value()
							{
								Timestamp::new(
									last.group
										.checked_add(1)
										.ok_or(moq_net::Error::from(moq_net::TimestampError::Overflow))?,
									at.scale()
										.ok_or(moq_net::Error::from(moq_net::TimestampError::Untimed))?,
								)?
							} else {
								at
							}
						}
					};
					let frame = frame.clone();
					let (encoder, rotation, flip) = (self.encoder, self.rotation, self.flip);
					let reply = kio::Producer::new(None);
					let result = reply.consume();
					self.worker.send(move || {
						let encoded = encoder.encode(&frame, rotation, flip).map_err(Error::codec);
						if let Ok(mut slot) = reply.write() {
							*slot = Some(encoded);
						}
					})?;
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
		let demand = self.track.demand();
		Ok(Finished {
			hold: self.track.finish()?.hold,
			demand,
		})
	}
}

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Worker {
	tx: Option<SyncWrapper<Sender<Job>>>,
}

impl Worker {
	fn send(&mut self, job: impl FnOnce() + Send + 'static) -> Result<(), Error> {
		let tx = match &mut self.tx {
			Some(tx) => tx,
			None => {
				let (tx, rx) = mpsc::channel::<Job>();
				// Closing the sender lets the worker exit after the active encode without blocking finish.
				std::thread::Builder::new()
					.name("moq-thumbnail".into())
					.spawn(move || {
						for job in rx {
							job();
						}
					})
					.map_err(|err| Error::CodecGone(format!("failed to spawn thumbnail thread: {err}")))?;
				self.tx.insert(SyncWrapper::new(tx))
			}
		};
		tx.get_mut()
			.send(Box::new(job))
			.map_err(|_| Error::CodecGone("thumbnail thread exited".into()))
	}
}

/// Keeps a finished thumbnail track and its catalog entry published until dropped.
#[must_use]
pub struct Finished {
	/// Ownership of the unretained thumbnail track, if the catalog did not retain it.
	pub hold: Option<moq_mux::Hold>,
	demand: moq_net::track::Demand,
}

impl Finished {
	/// Observe subscriber demand for the finished rendition.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.demand.clone()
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

	fn encode(&self, frame: &Frame, rotation: Rotation, flip: bool) -> anyhow::Result<bytes::Bytes> {
		let size = match *self {
			Self::Png(size) => size,
			Self::Jpeg { width, height } => Size::new(width.into(), height.into()),
		};
		// Scale packed pixels: unlike I420, a thumbnail can have odd dimensions.
		let rgba = frame.surface.to_rgba(&Default::default())?;
		let pre = rotation.rotate(size);
		let pixels = if rgba.size() == pre {
			rgba.into_data()
		} else {
			let src = ImageRef::new(rgba.width(), rgba.height(), rgba.data(), PixelType::U8x4)?;
			let mut dst = Image::new(pre.width, pre.height, PixelType::U8x4);
			Resizer::new().resize(&src, &mut dst, None)?;
			dst.into_vec()
		};

		let pixels = rotation.orient(pixels, size, flip);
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
