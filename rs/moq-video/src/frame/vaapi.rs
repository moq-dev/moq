//! VA-API's side of [`DmaBuf`](super::DmaBuf): handing one to `kodecs-vaapi`,
//! wrapping what `kodecs-vaapi` exports, and scaling one on the GPU.
//!
//! The decoder and the encoder backends and
//! [`Surface::resize`](super::Surface::resize) all meet
//! `kodecs-vaapi` here, so there is one place that knows how a crate `DmaBuf` maps
//! to a VA-API import descriptor and back.
//!
//! All three open the render node [`device`] names, so a picture moving between
//! them stays on one GPU. Scaling goes through the VA-API video processor on
//! that node. It stays on the GPU: the input is imported, blitted into an NV12
//! surface of the target size (converting packed RGB on the way), and that
//! surface is exported as a new DMA-BUF, which the VAAPI encoder then imports
//! in turn. A simulcast publisher resizing one captured frame into several
//! renditions pays one blit per rendition instead of a download and a CPU
//! scale each, and no allocation once the first frame of each size has been
//! let go: its surface is the next one written at that size.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use kodecs_vaapi::decode::ExportedFrame;
use kodecs_vaapi::dmabuf::{DmaBuf as VaapiDmaBuf, Plane};
use kodecs_vaapi::encode::Limits;
use kodecs_vaapi::vpp::Processor;
use kodecs_vaapi::{Codec, Matrix};

use super::{DmaBuf, DmaBufExport, DmaBufFrame, DmaBufLayout, DmaBufPlane, DrmFormat, I420};
use crate::color::{self, Color};
use crate::gpu::record::{Context, Identity};
use crate::{Error, Size};

#[cfg(test)]
pub(crate) fn test_node() -> PathBuf {
	std::env::var_os("VAAPI_TEST_DEVICE").expect("run just rs gpu").into()
}

/// The render node the VA-API encoders, decoders, and resize share.
struct Shared {
	node: PathBuf,
	/// The sizes it encodes H.264 at.
	h264: Limits,
	/// The sizes it encodes H.265 at, when it decodes H.265 too, which not every node that does H.264 can.
	h265: Option<Limits>,
	/// The sizes it encodes AV1 at, if it does, which `kodecs-vaapi` does not decode.
	av1: Option<Limits>,
}

impl Shared {
	/// The sizes the node encodes `codec` at, or `None` when `codec` is not shared.
	fn limits(&self, codec: Codec) -> Option<Limits> {
		match codec {
			Codec::H264 => Some(self.h264),
			Codec::H265 => self.h265,
			Codec::Av1 => self.av1,
			_ => None,
		}
	}
}

/// Returns the node shared by the VA-API codecs and resize, or `None` for each to find its own.
///
/// The first node whose driver encodes and decodes H.264 and
/// post-processes video, preferring one that also encodes and decodes H.265.
/// Sharing one node is what lets a DMA-BUF move from the decoder through a
/// resize into the encoder without a copy; on a machine with two GPUs, the first
/// node that decodes need not be one that encodes. Where no node offers all
/// three, each opens the first node that offers what it needs.
///
/// Resolved once per process, since finding it opens every render node.
fn shared() -> Option<&'static Shared> {
	static SHARED: OnceLock<Option<Shared>> = OnceLock::new();
	SHARED
		.get_or_init(|| {
			let nodes = kodecs_vaapi::DrmDeviceIterator::default().filter_map(|node| {
				let display = kodecs_vaapi::Display::open_drm_display(&node).ok()?;
				let codes = |codec| {
					let limits = kodecs_vaapi::encode::probe(&display, codec).ok()?;
					kodecs_vaapi::decode::probe(&display, codec, None).ok()?;
					Some(limits)
				};
				let h264 = codes(Codec::H264)?;
				kodecs_vaapi::vpp::probe(&display).ok()?;
				Some(Shared {
					h264,
					h265: codes(Codec::H265),
					av1: kodecs_vaapi::encode::probe(&display, Codec::Av1).ok(),
					node,
				})
			});
			let shared = choose(nodes, |shared| shared.h265.is_some());
			match &shared {
				Some(shared) => {
					tracing::debug!(device = %shared.node.display(), h265 = shared.h265.is_some(), av1 = shared.av1.is_some(), "VA-API render node")
				}
				None => tracing::debug!("no VA-API render node encodes, decodes, and scales; each opens its own"),
			}
			shared
		})
		.as_ref()
}

/// Returns the first of `candidates` that does `h265` too, or else the first.
fn choose<T>(mut candidates: impl Iterator<Item = T>, h265: impl Fn(&T) -> bool) -> Option<T> {
	let first = candidates.next()?;
	if h265(&first) {
		return Some(first);
	}
	Some(candidates.find(|candidate| h265(candidate)).unwrap_or(first))
}

/// Returns the render node a VA-API `codec` encoder or decoder opens, or `None` for it to find its own.
///
/// The `named` node outright, used even when it fails to open, so a typo is an
/// error rather than a silent fallback. Otherwise the shared node, unless it
/// does not do H.265 or AV1: that codec then opens the first node that offers it,
/// rather than failing on one that cannot.
pub(crate) fn device(codec: Codec, named: Option<&Path>) -> Option<PathBuf> {
	if let Some(node) = named {
		return Some(node.to_path_buf());
	}
	shared()
		.filter(|shared| shared.limits(codec).is_some())
		.map(|shared| shared.node.clone())
}

/// The process-wide record of the GPU behind the render node at `path`.
pub(crate) fn context(path: &Path) -> Result<Context, Error> {
	use std::os::unix::fs::MetadataExt;

	let node = std::fs::metadata(path).map_err(|e| Error::codec(anyhow::anyhow!("{}: {e}", path.display())))?;
	Ok(Context::open(Identity::RenderNode(node.rdev())))
}

/// Yields the render nodes that encode `codec` and the sizes each driver takes: `named` alone when
/// given, or else the node [`device`] shares ahead of the others.
///
/// A node that cannot be opened or asked is left out, for the open to report. The shared node's
/// limits are already known, so only going past it opens another.
pub(crate) fn encoders(codec: Codec, named: Option<&Path>) -> impl Iterator<Item = (PathBuf, Limits)> {
	let shared = match named {
		Some(_) => None,
		None => shared().and_then(|shared| Some((shared.node.clone(), shared.limits(codec)?))),
	};
	let first = shared.as_ref().map(|(node, _)| node.clone());
	let others = match named {
		Some(_) => None,
		None => Some(kodecs_vaapi::DrmDeviceIterator::default()),
	};
	let probed = named
		.map(Path::to_path_buf)
		.into_iter()
		.chain(others.into_iter().flatten())
		.filter(move |node| Some(node) != first.as_ref())
		.filter_map(move |node| {
			let display = kodecs_vaapi::Display::open_drm_display(&node).ok()?;
			let limits = kodecs_vaapi::encode::probe(&display, codec).ok()?;
			Some((node, limits))
		});
	shared.into_iter().chain(probed)
}

/// Describes `buffer` for a VA-API import, returning the producer lease to hold until the import is done with.
///
/// Waits on the producer's write fence first, since a VA-API import does not.
/// The descriptor handed to `kodecs-vaapi` is a duplicate, owned by the imported
/// surface; the returned lease keeps the producer from recycling the buffer
/// underneath it.
pub(crate) fn import(buffer: &DmaBuf) -> Result<(VaapiDmaBuf, DmaBufExport), Error> {
	let export = buffer
		.export()
		.map_err(|e| Error::codec(anyhow::anyhow!("export a DMA-BUF for VA-API: {e}")))?;
	let fd: OwnedFd = export
		.as_fd()
		.try_clone_to_owned()
		.map_err(|e| Error::codec(anyhow::anyhow!("duplicate a DMA-BUF descriptor: {e}")))?;
	let descriptor = VaapiDmaBuf {
		drm_format: buffer.format().as_raw(),
		modifier: buffer.modifier(),
		width: buffer.width(),
		height: buffer.height(),
		planes: buffer
			.planes()
			.iter()
			.map(|plane| Plane {
				offset: plane.offset(),
				pitch: plane.stride(),
			})
			.collect(),
		fd,
		color: buffer.color().map(color).transpose()?,
	};
	Ok((descriptor, export))
}

/// Returns the `kodecs-vaapi` matrix and range of `color`, which is all its video
/// processor reads.
///
/// # Errors
///
/// Fails for a matrix `kodecs-vaapi` cannot name.
pub(crate) fn color(color: Color) -> Result<kodecs_vaapi::Color, Error> {
	let matrix = match color.matrix {
		color::Matrix::Bt601 => Matrix::Bt601,
		color::Matrix::Bt709 => Matrix::Bt709,
		other => return Err(Error::Unsupported(format!("VA-API has no {other:?} matrix"))),
	};
	Ok(kodecs_vaapi::Color {
		matrix,
		full_range: color.range == color::Range::Full,
	})
}

/// Returns whether `format` is packed RGB, which carries no YUV matrix of its own.
pub(crate) fn is_rgb(format: DrmFormat) -> bool {
	matches!(
		format,
		DrmFormat::XRGB8888 | DrmFormat::ARGB8888 | DrmFormat::XBGR8888 | DrmFormat::ABGR8888
	)
}

thread_local! {
	/// The video processors this thread scales with, by render node (`None` for
	/// one that finds its own), each opened on its first resize.
	///
	/// Per thread because a processor keeps its contexts behind an `Rc`. Each
	/// thread that resizes pays for one display per node and one context per size.
	/// The cache is bounded so a thread that visits several render nodes does not
	/// retain every DRM fd and surface pool until thread teardown.
	static PROCESSORS: RefCell<HashMap<Option<PathBuf>, Result<Processor, String>>> = RefCell::new(HashMap::new());

	/// Buffer layouts a video processor refused on this thread, by node, format,
	/// and modifier, so a buffer it cannot read goes straight to the CPU path.
	static REFUSED: RefCell<HashSet<(Option<PathBuf>, DrmFormat, u64)>> = RefCell::new(HashSet::new());
}

/// Scales `buffer` to `size` on the GPU, returning an NV12 DMA-BUF.
///
/// Scales on the `named` render node, otherwise the shared one.
///
/// The color handling matches the CPU resize. A YUV input keeps whatever space
/// it was labelled with, including none. A packed RGB input is converted into
/// [`Color::infer`] for its own size, the space the CPU download would have
/// picked, and the result is labelled with it.
///
/// # Errors
///
/// Fails when this thread has no video processor, when the processor refused
/// this buffer's format and modifier before, and when the export, the import,
/// or the blit fails. The caller falls back to the CPU.
pub(crate) fn resize(buffer: &DmaBuf, size: Size, named: Option<&Path>) -> Result<DmaBuf, Error> {
	let node = named
		.map(Path::to_path_buf)
		.or_else(|| shared().map(|shared| shared.node.clone()));
	let key = (node, buffer.format(), buffer.modifier());
	if REFUSED.with(|refused| refused.borrow().contains(&key)) {
		return Err(Error::Unsupported(format!(
			"the VA-API video processor refused {:?} with modifier {:#x}",
			key.1, key.2
		)));
	}
	let (input_space, output_space, label) = match is_rgb(buffer.format()) {
		true => {
			let inferred = Color::infer(Size::new(buffer.width(), buffer.height()));
			(None, Some(color(inferred)?), Some(inferred))
		}
		false => {
			let space = buffer.color().map(color).transpose()?;
			(space, space, buffer.color())
		}
	};

	let exported = PROCESSORS.with(|processors| -> Result<ExportedFrame, Error> {
		let mut processors = processors.borrow_mut();
		// Checked before exporting, so a machine without VA-API does not pay a
		// fence wait and a descriptor duplicate on every frame to learn it again.
		if !processors.contains_key(&key.0) {
			const MAX_PROCESSORS: usize = 4;
			if processors.len() >= MAX_PROCESSORS
				&& let Some(node) = processors.keys().next().cloned()
			{
				processors.remove(&node);
			}
			let processor = match &key.0 {
				Some(node) => Processor::new(node),
				None => Processor::open(),
			};
			// Failed opens do not retain a partially initialized display forever.
			processors.insert(key.0.clone(), processor.map_err(|e| format!("{e:#}")));
		}
		let processor = processors
			.get(&key.0)
			.expect("inserted VA-API processor")
			.as_ref()
			.map_err(|e| Error::Unsupported(format!("no VA-API video processor: {e}")))?;
		let (descriptor, lease) = import(buffer)?;
		// Into a surface the processor recycles once the frame drops.
		let resized = processor
			.import(descriptor)
			.map_err(kodecs_vaapi::Error::Refused)
			.and_then(|input| processor.resize(&input, (size.width, size.height), input_space, output_space));
		// The blit has synced, so the producer's buffer is free to go back.
		drop(lease);
		resized.map_err(|e| {
			// A blit that failed says nothing about the next buffer like this one.
			if let kodecs_vaapi::Error::Refused(_) = e {
				REFUSED.with(|refused| refused.borrow_mut().insert(key));
			}
			Error::codec(anyhow::Error::from(e).context("scale a DMA-BUF with the VA-API video processor"))
		})
	})?;
	adopt(exported, label).map_err(Error::codec)
}

/// Describes an exported picture as a [`DmaBuf`]: the driver's format modifier,
/// and the offset and pitch of each of its memory planes.
///
/// The width and height are the visible frame rather than the exported extent,
/// which is the driver's padded allocation. Neither the pitches nor the offsets
/// follow from the visible size, which is exactly why they are read off the
/// export rather than computed from it. `color` is the space the pixels are in,
/// where the producer knows it.
///
/// # Errors
///
/// When the export is not the one shape a [`DmaBuf`] can describe: a single NV12
/// layer whose planes all live in a single object. The Intel and AMD drivers
/// export exactly that, and the alternatives are refused rather than guessed at,
/// because every one of them draws as a plausible-looking picture made of the
/// wrong bytes.
pub(crate) fn adopt(frame: ExportedFrame, color: Option<Color>) -> anyhow::Result<DmaBuf> {
	let layout = layout(&frame, color)?;
	DmaBuf::adopt(
		layout,
		Arc::new(Exported {
			frame: Mutex::new(frame),
			color,
		}),
	)
	.map_err(|e| anyhow::anyhow!("{e}"))
}

/// The layout [`adopt`] gives `frame`, or why it refuses it, leaving the caller the frame.
pub(crate) fn layout(frame: &ExportedFrame, color: Option<Color>) -> anyhow::Result<DmaBufLayout> {
	let (width, height) = (frame.width, frame.height);
	// One object, because a consumer imports every plane from the one descriptor
	// `Exported::export` hands out, and one layer, because the planes are read
	// off it as a group. Both are what `VA_EXPORT_SURFACE_COMPOSED_LAYERS` asks
	// for; neither is what it guarantees.
	let mut objects = frame.objects();
	let (Some(object), 0) = (objects.next(), objects.len()) else {
		anyhow::bail!(
			"VA-API exported {} objects, expected one holding every plane",
			frame.objects().len()
		);
	};
	let [layer] = frame.layers() else {
		anyhow::bail!(
			"VA-API exported {} layers, expected one composed layer",
			frame.layers().len()
		);
	};
	if layer.drm_format != DrmFormat::NV12.as_raw() {
		anyhow::bail!("VA-API exported DRM format {:#x}, expected NV12", layer.drm_format);
	}

	// `num_planes` and the arrays it indexes both come from the driver, and only
	// the arrays are bounded, so indexing on the count would panic rather than
	// fail.
	let count = layer.num_planes as usize;
	anyhow::ensure!(
		count <= layer.offset.len(),
		"VA-API exported {count} planes, more than a PRIME descriptor holds"
	);
	let planes = (0..count)
		.map(|plane| DmaBufPlane::new(layer.offset[plane], layer.pitch[plane]))
		.collect();
	let modifier = object.modifier;

	let layout = DmaBufLayout {
		format: DrmFormat::NV12,
		modifier,
		size: Size::new(width, height),
		planes,
		color,
	};
	layout.validate().map_err(|e| anyhow::anyhow!("{e}"))?;
	Ok(layout)
}

/// A picture on a VA-API surface the consumer holds as a DMA-BUF.
///
/// Both of the things a consumer can do with one: hand a descriptor to a
/// graphics API, or give up on drawing it and read the pixels back. Dropping the
/// last clone hands a decoded picture's surface back to the decoder, which
/// decodes into it again, and destroys any other surface.
struct Exported {
	/// Locked because [`DmaBufFrame`] hands out `&self` while what is behind it
	/// is a single libva surface: `download_i420` maps that surface, and two
	/// threads doing so at once is more than libva promises to serialize. The
	/// frame is [`Send`] on its own, so a lock is enough and no `unsafe impl` is
	/// involved.
	frame: Mutex<ExportedFrame>,
	/// The space the pixels are in, for the read-back to carry.
	color: Option<Color>,
}

impl DmaBufFrame for Exported {
	/// Vulkan takes ownership of an imported descriptor on success and closes it
	/// on failure, so every import needs one of its own and the original stays
	/// with the picture.
	fn export(&self) -> std::io::Result<OwnedFd> {
		let frame = self.frame.lock().expect("poisoned");
		let object = frame.objects().next().ok_or_else(|| {
			std::io::Error::new(std::io::ErrorKind::InvalidData, "the VA-API export carries no object")
		})?;
		object.try_clone_fd()
	}

	/// Read the picture back through the retained surface rather than the
	/// descriptor: a VA-API surface is tiled, so mapping the file descriptor as
	/// rows would be wrong.
	fn download_i420(&self) -> Result<I420, Error> {
		let frame = self.frame.lock().expect("poisoned");
		let nv12 = frame
			.download()
			.map_err(|e| Error::codec(anyhow::anyhow!("read a VA-API surface back: {e:?}")))?;
		let i420 = I420::from_nv12(&nv12.data, crate::Size::new(nv12.width, nv12.height))?;
		Ok(match self.color {
			Some(color) => i420.with_color(color),
			None => i420,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The node the codecs share is one that does everything it is shared for.
	#[test]
	fn the_shared_node_encodes_decodes_and_scales() {
		let Some(shared) = shared() else {
			eprintln!("skipping: no render node encodes, decodes, and scales");
			return;
		};
		let display = kodecs_vaapi::Display::open_drm_display(&shared.node).expect("reopen the shared node");
		kodecs_vaapi::encode::probe(&display, Codec::H264).expect("the shared node encodes H.264");
		kodecs_vaapi::decode::probe(&display, Codec::H264, None).expect("the shared node decodes H.264");
		kodecs_vaapi::vpp::probe(&display).expect("the shared node scales");
		let h265 = kodecs_vaapi::encode::probe(&display, Codec::H265).is_ok()
			&& kodecs_vaapi::decode::probe(&display, Codec::H265, None).is_ok();
		assert_eq!(shared.h265.is_some(), h265, "whether the shared node does H.265");
		let av1 = kodecs_vaapi::encode::probe(&display, Codec::Av1).is_ok();
		assert_eq!(shared.av1.is_some(), av1, "whether the shared node encodes AV1");
	}

	/// On two GPUs where only the second does H.265, the second is shared, so
	/// neither codec is pinned to a node that cannot do it.
	#[test]
	fn a_node_that_does_h265_too_is_shared_first() {
		let chosen = |nodes: Vec<(&'static str, bool)>| choose(nodes.into_iter(), |&(_, h265)| h265);

		let later = chosen(vec![("first", false), ("second", true)]);
		assert_eq!(later, Some(("second", true)));
		// Without one, H.264 still shares the first, and H.265 finds its own.
		let none = chosen(vec![("first", false), ("second", false)]);
		assert_eq!(none, Some(("first", false)));
		assert_eq!(chosen(Vec::new()), None);
	}
}

// For the encoder backend's tests, which need the openh264 feature.
#[cfg(all(test, feature = "openh264"))]
pub(crate) mod testing {
	use std::os::fd::OwnedFd;
	use std::sync::Arc;

	use kodecs_vaapi::{Display, ImageMut, Surface as VaSurface, UsageHint, VA_FOURCC_BGRX, VA_RT_FORMAT_RGB32};

	use super::super::{DmaBuf, DmaBufFrame, DmaBufLayout, DmaBufPlane, DrmFormat, I420};
	use crate::{Error, Size};

	/// A driver surface exported as a DMA-BUF, standing in for a PipeWire buffer.
	struct Allocated {
		_surface: VaSurface<()>,
		fd: OwnedFd,
	}

	impl DmaBufFrame for Allocated {
		fn export(&self) -> std::io::Result<OwnedFd> {
			self.fd.try_clone()
		}

		fn download_i420(&self) -> Result<I420, Error> {
			Err(Error::Unsupported("a test buffer has no CPU path".into()))
		}
	}

	/// A buffer no driver imports, whose CPU read-back still works.
	struct Unimportable {
		fd: OwnedFd,
		pixels: I420,
	}

	impl DmaBufFrame for Unimportable {
		fn export(&self) -> std::io::Result<OwnedFd> {
			self.fd.try_clone()
		}

		fn download_i420(&self) -> Result<I420, Error> {
			Ok(self.pixels.clone())
		}
	}

	/// Returns an NV12 DMA-BUF the driver refuses to import (its descriptor is
	/// `/dev/null` and its modifier made up) whose CPU read-back yields `pixels`.
	pub(crate) fn unimportable_dmabuf(pixels: I420) -> DmaBuf {
		let fd = OwnedFd::from(std::fs::File::open("/dev/null").expect("open /dev/null"));
		let (width, height) = (pixels.width(), pixels.height());
		DmaBuf::adopt(
			DmaBufLayout {
				format: DrmFormat::NV12,
				modifier: 0x00ff_ffff_ffff_fffe,
				size: Size::new(width, height),
				planes: vec![DmaBufPlane::new(0, width), DmaBufPlane::new(width * height, width)],
				color: None,
			},
			Arc::new(Unimportable { fd, pixels }),
		)
		.expect("a valid description")
	}

	/// Returns a BGRX DMA-BUF holding `rgba`, allocated by VA-API, or `None` without a device.
	pub(crate) fn bgrx_dmabuf(rgba: &[u8], size: Size) -> Option<DmaBuf> {
		// The same node resize and the encoder open. On two GPUs `Display::open`
		// can be a different device, and the processor then refuses the import.
		let display = match super::shared() {
			Some(shared) => Display::open_drm_display(&shared.node).ok()?,
			None => Display::open()?,
		};
		let (width, height) = (size.width, size.height);
		let mut surface = display
			.create_surfaces(
				VA_RT_FORMAT_RGB32,
				Some(VA_FOURCC_BGRX),
				width,
				height,
				Some(UsageHint::USAGE_HINT_EXPORT),
				vec![()],
			)
			.ok()?
			.pop()?;
		let format = display
			.query_image_formats()
			.ok()?
			.into_iter()
			.find(|format| format.fourcc == VA_FOURCC_BGRX)?;
		{
			let mut image = ImageMut::create_uninitialized(&mut surface, format).ok()?;
			let va_image = *image.image();
			let data = image.as_mut();
			for y in 0..height as usize {
				for x in 0..width as usize {
					let from = (y * width as usize + x) * 4;
					let to = va_image.offsets[0] as usize + y * va_image.pitches[0] as usize + x * 4;
					let [r, g, b, _] = [rgba[from], rgba[from + 1], rgba[from + 2], rgba[from + 3]];
					data[to..to + 4].copy_from_slice(&[b, g, r, 255]);
				}
			}
			image.put().expect("put the image");
		}
		let mut exported = surface.export_prime().ok()?;
		let layer = &exported.layers[0];
		assert_eq!(layer.drm_format, DrmFormat::XRGB8888.as_raw());
		let plane = DmaBufPlane::new(layer.offset[0], layer.pitch[0]);
		let object = exported.objects.remove(0);
		DmaBuf::adopt(
			DmaBufLayout {
				format: DrmFormat::XRGB8888,
				modifier: object.drm_format_modifier,
				size,
				planes: vec![plane],
				color: None,
			},
			Arc::new(Allocated {
				_surface: surface,
				fd: object.fd,
			}),
		)
		.ok()
	}
}
