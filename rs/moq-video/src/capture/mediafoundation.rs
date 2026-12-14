//! Native Windows webcam capture via Media Foundation.
//!
//! Drives an [`IMFSourceReader`] over the selected capture device. When a
//! Direct3D11 device is available the reader runs with that device's DXGI
//! manager and the advanced video processor, so each sample arrives as a
//! GPU-resident NV12 texture: one blit out of the reader's pool (see
//! [`Texture::copy_from_sample`]) and it is a [`Surface::Texture`] the hardware
//! encoder MFT consumes with no further copy. Without a GPU (e.g. a headless VM)
//! it falls back to the source reader's software video processor, copying each
//! sample to a packed CPU [`I420`] ([`Surface::I420`]) the encoder uploads.

use std::ffi::c_void;
use std::ptr;
use std::slice;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
	CM_Get_DevNode_PropertyW, CM_Get_Device_Interface_PropertyW, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW,
	CR_SUCCESS, MAX_DEVICE_ID_LEN,
};
use windows::Win32::Devices::Properties::{
	DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_DeviceDesc, DEVPKEY_Device_FriendlyName,
	DEVPKEY_Device_InstanceId, DEVPROP_TYPE_STRING, DEVPROPTYPE,
};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::{
	IMF2DBuffer, IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaSource, IMFSample, IMFSourceReader,
	IMFSourceReaderEx, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
	MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
	MF_E_NO_MORE_TYPES, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
	MF_SOURCE_READER_D3D_MANAGER, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
	MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM,
	MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video,
	MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, HSTRING, Interface, PCWSTR, PWSTR};

use super::channel::FrameChannel;
use super::mode;
use super::pump::{self, Geometry};
use super::{Config, Stream};
use crate::Error;
use crate::frame::d3d11::Texture;
use crate::frame::{I420, Surface};

/// List Media Foundation capture devices by their stable symbolic links.
pub(super) fn cameras() -> Result<Vec<super::Camera>, Error> {
	let _com = ComGuard::new()?;
	Ok(enumerate_sources()?
		.into_iter()
		.map(|source| super::Camera {
			id: source.id,
			name: source.name,
		})
		.collect())
}

/// Open a Media Foundation camera and stream its frames over a pump thread.
pub(super) async fn open(config: &Config, device: Option<&str>) -> Result<Stream, Error> {
	let config = config.clone();
	// The device opens on the pump thread, so the selector has to be owned.
	let device = device.map(str::to_string);
	let chan = FrameChannel::new();
	let (geo, guard) = pump::spawn(
		chan.clone(),
		move || {
			let camera = Camera::open(&config, device.as_deref())?;
			let geometry = Geometry {
				width: camera.width,
				height: camera.height,
				framerate: camera.framerate,
				label: camera.device_name.clone(),
			};
			Ok((camera, geometry))
		},
		Camera::read,
	)
	.await?;

	Ok(Stream::new(
		chan,
		geo.width,
		geo.height,
		geo.framerate,
		geo.label,
		None,
		Box::new(guard),
	))
}
use crate::mf::{ComGuard, Locked, create_d3d_device, mf_err, pack_2x32, unpack_2x32};

/// Select the actual source format before asking the video processor for NV12.
/// Setting only the output dimensions can upscale the default VGA input.
fn select_native(reader: &IMFSourceReader, config: &Config) -> Result<(), Error> {
	let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
	let mut modes = Vec::new();
	for index in 0..=u32::MAX {
		// SAFETY: the reader owns the stream and returns an owned media type.
		let result = unsafe { reader.GetNativeMediaType(stream, index) };
		if result.as_ref().is_err_and(|e| e.code() == MF_E_NO_MORE_TYPES) {
			break;
		}
		let media = result.map_err(|e| mf_err("enumerate native camera modes", e))?;
		// SAFETY: both attributes are packed UINT64s on a live media type.
		let (size, rate) = unsafe { (media.GetUINT64(&MF_MT_FRAME_SIZE), media.GetUINT64(&MF_MT_FRAME_RATE)) };
		let Ok(size) = size else { continue };
		let (width, height) = unpack_2x32(size);
		let framerate = rate.ok().and_then(|rate| {
			let (num, den) = unpack_2x32(rate);
			crate::FrameRate::new(num, den).ok()
		});
		modes.push((
			media,
			mode::Candidate {
				size: crate::Size::new(width, height),
				framerate,
				cost: 0,
			},
		));
	}
	let request = mode::Request {
		size: crate::Size::new(mode::DEFAULT_WIDTH, mode::DEFAULT_HEIGHT),
		// USB cameras may advertise low-rate uncompressed modes before
		// MJPEG at the same size. Prefer 30 fps without forcing resampling.
		framerate: Some(config.framerate.unwrap_or(crate::FrameRate::integer(30))),
	};
	let (native, _) = mode::nearest(modes, request, |(_, candidate)| *candidate)
		.ok_or_else(|| Error::SourceUnavailable("no usable native camera mode".into()))?;
	let reader: IMFSourceReaderEx = reader.cast().map_err(|e| mf_err("query source reader", e))?;
	// SAFETY: this exact type came from the same reader and stream.
	unsafe { reader.SetNativeMediaType(stream, &native) }.map_err(|e| mf_err("set native camera mode", e))?;
	Ok(())
}

/// An open camera, read frame-by-frame via [`read`](Self::read) on the pump thread.
struct Camera {
	source: IMFMediaSource,
	reader: IMFSourceReader,
	/// The shared Direct3D11 device when capturing on the GPU; `None` on the CPU
	/// fallback. Its presence is what selects the texture vs I420 read path.
	device: Option<ID3D11Device>,
	width: u32,
	height: u32,
	framerate: Option<crate::FrameRate>,
	device_name: String,
	// Keep the DXGI manager alive for the reader's lifetime (the reader holds its
	// own ref, but we own the pairing). Drops before `_com`.
	_manager: Option<IMFDXGIDeviceManager>,
	// Drop last: tear down Media Foundation only after the reader/source release.
	_com: ComGuard,
}

impl Camera {
	fn open(config: &Config, selector: Option<&str>) -> Result<Self, Error> {
		let com = ComGuard::new()?;
		let (source, device_name) = open_source(selector)?;

		// Try for a GPU device; fall back to the CPU video processor if it (or any
		// of its setup) fails, e.g. on a headless VM with no D3D11 hardware.
		let gpu = match create_d3d_device() {
			Ok(gpu) => Some(gpu),
			Err(e) => {
				tracing::debug!(error = %e, "no D3D11 device; using CPU capture path");
				None
			}
		};

		let reader_attrs = create_attributes(2)?;
		unsafe {
			match &gpu {
				Some((_, manager)) => {
					// Bind the reader to our device and enable the advanced
					// (D3D-capable) video processor, so output stays a GPU texture.
					reader_attrs
						.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, manager)
						.map_err(|e| mf_err("set D3D manager", e))?;
					reader_attrs
						.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
						.map_err(|e| mf_err("enable advanced video processing", e))?;
				}
				None => {
					// Software video processor: converts the camera's native format
					// (MJPEG / YUY2 / ...) to NV12 in system memory.
					reader_attrs
						.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
						.map_err(|e| mf_err("enable video processing", e))?;
				}
			}
		}

		let reader = unsafe {
			MFCreateSourceReaderFromMediaSource(&source, &reader_attrs)
				.map_err(|e| mf_err("create source reader", e))?
		};

		if config.width.is_none() && config.height.is_none() {
			select_native(&reader, config)?;
		}

		// Ask for NV12 at the requested geometry; the reader substitutes the
		// nearest mode it can produce.
		let want = unsafe { MFCreateMediaType().map_err(|e| mf_err("create media type", e))? };
		unsafe {
			want.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
				.map_err(|e| mf_err("set major type", e))?;
			want.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
				.map_err(|e| mf_err("set subtype", e))?;
			if let (Some(w), Some(h)) = (config.width, config.height) {
				want.SetUINT64(&MF_MT_FRAME_SIZE, pack_2x32(w, h))
					.map_err(|e| mf_err("set frame size", e))?;
			}
			if let Some(fps) = config.framerate {
				want.SetUINT64(&MF_MT_FRAME_RATE, pack_2x32(fps.numerator(), fps.denominator()))
					.map_err(|e| mf_err("set frame rate", e))?;
			}
			reader
				.SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &want)
				.map_err(|e| mf_err("set NV12 output type", e))?;
		}

		// Read back what we actually negotiated.
		let current = unsafe {
			reader
				.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
				.map_err(|e| mf_err("get current media type", e))?
		};
		let frame_size = unsafe {
			current
				.GetUINT64(&MF_MT_FRAME_SIZE)
				.map_err(|e| mf_err("read frame size", e))?
		};
		let (width, height) = unpack_2x32(frame_size);
		// I420 chroma is 2x2 subsampled, so the encoder needs even dimensions.
		if width % 2 != 0 || height % 2 != 0 {
			return Err(Error::codec(anyhow::anyhow!(
				"camera resolution {width}x{height} must be even for H.264 encoding"
			)));
		}
		let framerate = unsafe { current.GetUINT64(&MF_MT_FRAME_RATE).ok() }.and_then(|packed| {
			let (num, den) = unpack_2x32(packed);
			crate::FrameRate::new(num, den).ok()
		});

		let (device, manager) = match gpu {
			Some((device, manager)) => (Some(device), Some(manager)),
			None => (None, None),
		};
		tracing::info!(
			device = %device_name,
			width,
			height,
			framerate = ?framerate,
			gpu = device.is_some(),
			"opened Media Foundation capture"
		);
		Ok(Self {
			source,
			reader,
			device,
			width,
			height,
			framerate,
			device_name,
			_manager: manager,
			_com: com,
		})
	}

	/// Take a GPU sample's picture into a [`Surface::Texture`] of our own, on the
	/// GPU.
	///
	/// The reader hands out textures from a pool it recycles as soon as the sample
	/// is released, and a captured frame outlives that: it waits in the frame
	/// channel while the pump reads on. Blitting it out is what stops the next
	/// picture landing on a frame the encoder has not reached yet.
	fn sample_to_texture(&self, device: &ID3D11Device, sample: &IMFSample) -> Result<Surface, Error> {
		let texture = Texture::copy_from_sample(device, sample, self.width, self.height)?;
		Ok(Surface::Texture(texture))
	}

	/// Copy a CPU sample's NV12 to a packed [`Surface::I420`] (the fallback path).
	fn sample_to_i420(&self, sample: &IMFSample) -> Result<Surface, Error> {
		let buffer = unsafe {
			sample
				.ConvertToContiguousBuffer()
				.map_err(|e| mf_err("contiguous buffer", e))?
		};

		// Prefer the 2D copy: it strips per-row stride padding, yielding canonical
		// tightly-packed NV12. Fall back to a flat lock if the buffer isn't 2D
		// (then we trust the buffer is already unpadded, i.e. stride == width).
		let nv12 = if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
			let len = unsafe {
				buf2d
					.GetContiguousLength()
					.map_err(|e| mf_err("contiguous length", e))?
			};
			let mut data = vec![0u8; len as usize];
			unsafe {
				buf2d
					.ContiguousCopyTo(&mut data)
					.map_err(|e| mf_err("contiguous copy", e))?;
			}
			data
		} else {
			Locked::new(&buffer)?.data().to_vec()
		};

		Ok(Surface::I420(I420::from_nv12(
			&nv12,
			crate::Size::new(self.width, self.height),
		)?))
	}

	/// Pull the next frame. Blocks per frame; the pump thread calls this in a loop
	/// and checks its stop flag between calls.
	fn read(&mut self) -> Result<pump::Read, Error> {
		loop {
			let mut flags: u32 = 0;
			let mut sample: Option<IMFSample> = None;
			unsafe {
				self.reader
					.ReadSample(
						MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
						0,
						None,
						Some(&mut flags),
						None,
						Some(&mut sample),
					)
					.map_err(|error| capture_error(&format!("camera {}: read sample", self.device_name), error))?;
			}

			if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
				return Ok(pump::Read::Done);
			}
			// A null sample with no end-of-stream is a gap / stream tick (e.g. a
			// mid-stream format change); keep reading until a real frame arrives.
			let Some(sample) = sample else {
				continue;
			};
			let frame = match &self.device {
				Some(device) => self.sample_to_texture(device, &sample)?,
				None => self.sample_to_i420(&sample)?,
			};
			let timestamp = unsafe { sample.GetSampleTime().ok() }
				.and_then(|ticks| u64::try_from(ticks).ok())
				.and_then(|ticks| moq_net::Timestamp::from_micros(ticks / 10).ok());
			return Ok(match timestamp {
				Some(timestamp) => pump::Read::FrameAt(frame, timestamp),
				None => pump::Read::Frame(frame),
			});
		}
	}
}

impl Drop for Camera {
	fn drop(&mut self) {
		// Shut the media source so the camera releases promptly (LED off) when a
		// viewer leaves, rather than waiting on refcounted teardown.
		unsafe {
			let _ = self.source.Shutdown();
		}
	}
}

fn create_attributes(capacity: u32) -> Result<IMFAttributes, Error> {
	let mut attrs: Option<IMFAttributes> = None;
	unsafe {
		MFCreateAttributes(&mut attrs, capacity).map_err(|e| mf_err("create attributes", e))?;
	}
	attrs.ok_or_else(|| Error::codec(anyhow::anyhow!("MFCreateAttributes returned null")))
}

/// Which device to open.
enum Selector {
	Index(usize),
	IdOrName(String),
}

/// Enumerate video capture devices and activate the one matching `selector`
/// (a bare integer selects by index, anything else is an exact symbolic link or
/// a friendly-name substring; `None` opens index 0).
fn open_source(selector: Option<&str>) -> Result<(IMFMediaSource, String), Error> {
	let selector = match selector {
		None => Selector::Index(0),
		Some(spec) => match spec.parse::<usize>() {
			Ok(i) => Selector::Index(i),
			Err(_) => Selector::IdOrName(spec.to_string()),
		},
	};

	let sources = enumerate_sources()?;
	let count = sources.len();
	let chosen = sources
		.into_iter()
		.enumerate()
		.find(|(index, source)| match &selector {
			Selector::Index(want) => *index == *want,
			Selector::IdOrName(want) => {
				let needle = want.to_lowercase();
				source.id.eq_ignore_ascii_case(want)
					|| source.name.to_lowercase().contains(&needle)
					|| source.mf_name.to_lowercase().contains(&needle)
			}
		})
		.map(|(_, source)| source);

	let source = chosen.ok_or_else(|| match &selector {
		Selector::Index(i) => Error::SourceUnavailable(format!("camera index {i} out of range ({count} found)")),
		Selector::IdOrName(value) => Error::SourceUnavailable(format!("no camera matching {value:?} ({count} found)")),
	})?;

	let media: IMFMediaSource = unsafe {
		source
			.activate
			.ActivateObject()
			.map_err(|error| capture_error("activate camera", error))?
	};
	Ok((media, source.name))
}

fn capture_error(context: &str, error: windows::core::Error) -> Error {
	if error.code() == E_ACCESSDENIED {
		Error::PermissionDenied(format!("{context}: {error}"))
	} else {
		Error::SourceUnavailable(format!("{context}: {error}"))
	}
}

/// One Media Foundation capture source and the metadata exposed publicly.
struct SourceInfo {
	activate: IMFActivate,
	id: String,
	name: String,
	mf_name: String,
}

/// Enumerate every Media Foundation video-capture source on the current thread.
fn enumerate_sources() -> Result<Vec<SourceInfo>, Error> {
	let attrs = create_attributes(1)?;
	unsafe {
		attrs
			.SetGUID(
				&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
				&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
			)
			.map_err(|e| mf_err("set device source type", e))?;
	}

	let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
	let mut count: u32 = 0;
	unsafe {
		MFEnumDeviceSources(&attrs, &mut activates, &mut count).map_err(|e| mf_err("enumerate devices", e))?;
	}
	if count == 0 {
		return Ok(Vec::new());
	}

	// `MFEnumDeviceSources` hands back a CoTaskMemAlloc'd array, each entry holding
	// one ref we own. `take()` each into an owned handle, then free the array.
	let entries = unsafe { slice::from_raw_parts_mut(activates, count as usize) };
	let mut sources = Vec::with_capacity(count as usize);
	for (i, slot) in entries.iter_mut().enumerate() {
		let Some(activate) = slot.take() else { continue };
		let mf_name = unsafe { allocated_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME) }.unwrap_or_default();
		let id = unsafe { allocated_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK) }
			.unwrap_or_else(|_| i.to_string());
		let name = device_name(&id, &mf_name).unwrap_or_else(|| {
			if mf_name.trim().is_empty() {
				format!("camera {i}")
			} else {
				mf_name.clone()
			}
		});
		sources.push(SourceInfo {
			activate,
			id,
			name,
			mf_name,
		});
	}
	unsafe {
		CoTaskMemFree(Some(activates as *const c_void));
	}
	Ok(sources)
}

/// Read an allocated string attribute, freeing the COM allocation afterward.
unsafe fn allocated_string(activate: &IMFActivate, key: &GUID) -> Result<String, Error> {
	let mut value = PWSTR::null();
	let mut len: u32 = 0;
	unsafe {
		activate
			.GetAllocatedString(key, &mut value, &mut len)
			.map_err(|e| mf_err("capture source attribute", e))?;
	}
	let name = unsafe { value.to_string() }.unwrap_or_default();
	unsafe {
		CoTaskMemFree(Some(value.0 as *const c_void));
	}
	Ok(name)
}

/// USB class drivers may give every camera the same label. Resolve the MF
/// symbolic link to its device node and prefer its friendly name, then the USB product string.
fn device_name(id: &str, mf_name: &str) -> Option<String> {
	let mut instance = [0u16; MAX_DEVICE_ID_LEN as usize];
	let mut len = std::mem::size_of_val(&instance) as u32;
	let mut kind = DEVPROPTYPE::default();
	let mut node = 0;

	// SAFETY: the link and instance ID are NUL terminated. Both property buffers
	// are aligned for UTF-16 and their capacities are supplied in bytes.
	unsafe {
		if CM_Get_Device_Interface_PropertyW(
			&HSTRING::from(id),
			&DEVPKEY_Device_InstanceId,
			&mut kind,
			Some(instance.as_mut_ptr().cast()),
			&mut len,
			0,
		) != CR_SUCCESS
			|| kind != DEVPROP_TYPE_STRING
			|| !instance.contains(&0)
			|| CM_Locate_DevNodeW(&mut node, PCWSTR(instance.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS
		{
			return None;
		}
	}
	let property = |key: &windows::Win32::Foundation::DEVPROPKEY| {
		let mut name = [0u16; 256];
		let mut len = std::mem::size_of_val(&name) as u32;
		let mut kind = DEVPROPTYPE::default();
		// SAFETY: the UTF-16 buffer is writable for len bytes.
		if unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, Some(name.as_mut_ptr().cast()), &mut len, 0) }
			!= CR_SUCCESS
			|| kind != DEVPROP_TYPE_STRING
		{
			return None;
		}
		let name = String::from_utf16_lossy(name.split(|v| *v == 0).next()?);
		(!name.trim().is_empty()).then_some(name)
	};
	// The driver's generic description is localized by its INF.
	let description = property(&DEVPKEY_Device_DeviceDesc);
	let generic = |name: &str| {
		name.trim().is_empty() || name.eq_ignore_ascii_case("USB Video Device") || description.as_deref() == Some(name)
	};
	if !generic(mf_name) {
		return None;
	}
	property(&DEVPKEY_Device_FriendlyName)
		.filter(|name| !generic(name))
		.or_else(|| property(&DEVPKEY_Device_BusReportedDeviceDesc))
}
