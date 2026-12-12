//! The NDK calls behind Android camera capture: listing cameras, reading their
//! characteristics, and running a repeating capture into an `ImageReader`.

use std::ffi::{CStr, CString, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Arc, OnceLock, Weak};

use moq_net::Timestamp;
use ndk::hardware_buffer::HardwareBufferUsage;
use ndk::media::image_reader::{AcquireResult, ImageFormat, ImageReader};
use ndk::native_window::NativeWindow;
use ndk_sys as sys;

use super::{Facing, Streams, select};
use crate::capture::channel::FrameChannel;
use crate::capture::mode::Request;
use crate::capture::{Camera, Config, Mode, Stream};
use crate::frame::Surface;
use crate::frame::android::{HardwareBuffer, Reader};
use crate::{Error, Size};

#[link(name = "camera2ndk")]
unsafe extern "C" {}

/// The size a request without one asks for, as the Linux cameras do.
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 720;

/// How many captured frames can be held at once: the one the channel holds for
/// the reader, the one each rendition is encoding, and room for the reader to
/// swap in the latest. A camera whose frames are all held stalls until one
/// drops, which the latest-frame channel keeps brief.
const QUEUE_DEPTH: i32 = 6;

/// List the cameras, each named by which way it faces.
pub(in crate::capture) async fn cameras() -> Result<Vec<Camera>, Error> {
	super::super::blocking(|| {
		let manager = Manager::new()?;
		Ok(manager
			.cameras()?
			.into_iter()
			.map(|(id, facing)| Camera {
				name: facing.name(&id),
				id,
			})
			.collect())
	})
	.await
}

/// The modes a camera streams at, largest first.
pub(in crate::capture) async fn modes(camera: Option<&str>) -> Result<Vec<Mode>, Error> {
	let camera = camera.map(str::to_owned);
	super::super::blocking(move || {
		let manager = Manager::new()?;
		let (id, _) = manager.select(camera.as_deref())?;
		Ok(manager.characteristics(&id)?.streams().modes())
	})
	.await
}

/// Open a camera, named by its id or else the default, and start it delivering.
pub(in crate::capture) async fn open(config: &Config, camera: Option<&str>) -> Result<Stream, Error> {
	let config = config.clone();
	let camera = camera.map(str::to_owned);
	super::super::blocking(move || open_blocking(&config, camera.as_deref())).await
}

fn open_blocking(config: &Config, camera: Option<&str>) -> Result<Stream, Error> {
	let manager = Manager::new()?;
	let (id, facing) = manager.select(camera)?;
	let label = facing.name(&id);
	let want = Request {
		size: Size::new(
			config.width.unwrap_or(DEFAULT_WIDTH),
			config.height.unwrap_or(DEFAULT_HEIGHT),
		),
		framerate: config.framerate,
	};
	let (size, range) = manager
		.characteristics(&id)?
		.streams()
		.choose(want)
		.ok_or_else(|| Error::SourceUnavailable(format!("{label} reports no YUV stream it can run")))?;

	// The encoder samples it on the GPU; reading it back is the fallback a CPU
	// encoder or `Output::Cpu` takes, as with the decoder's frames.
	let mut reader = ImageReader::new_with_usage(
		dimension(size.width)?,
		dimension(size.height)?,
		ImageFormat::YUV_420_888,
		HardwareBufferUsage::GPU_SAMPLED_IMAGE | HardwareBufferUsage::CPU_READ_OFTEN,
		QUEUE_DEPTH,
	)
	.map_err(|e| reader_err("create an ImageReader", e))?;

	// The listener holds the channel and the reader weakly: a frame waiting in the
	// channel keeps the reader alive, and the reader keeps the listener, so a
	// strong reference either way would be a cycle.
	let chan = FrameChannel::new();
	let shared = Arc::new(Owner(OnceLock::new()));
	let (listening, frames) = (shared.clone(), Arc::downgrade(&chan));
	reader
		.set_image_listener(Box::new(move |reader| deliver(reader, &listening, &frames)))
		.map_err(|e| reader_err("register the image listener", e))?;
	// A consumer may `AHardwareBuffer_acquire` a frame's buffer, and Android then
	// requires a removal listener. The consumer's reference keeps the allocation
	// alive, so there is nothing to do in it.
	reader
		.set_buffer_removed_listener(Box::new(|_, _| {}))
		.map_err(|e| reader_err("register the buffer removal listener", e))?;
	let window = reader.window().map_err(|e| reader_err("get the reader's window", e))?;
	let reader = Reader::shared(reader);
	shared
		.0
		.set(Arc::downgrade(&reader))
		.expect("set once, before the camera starts");

	let session = Session::start(manager, &id, &label, window, reader, &chan, range)?;
	tracing::info!(
		camera = %label,
		width = size.width,
		height = size.height,
		fps = range.max,
		"opened Android camera"
	);
	Ok(Stream::new(
		chan,
		size.width,
		size.height,
		super::rate(range),
		label,
		None,
		Box::new(session),
	))
}

/// The reader, as its listener reaches it to give each frame a share of it.
struct Owner(OnceLock<Weak<Reader>>);

// SAFETY: the listener, on the reader's own callback thread, only upgrades the
// reader to hand it to the frame it acquired, which asserts its own thread
// safety; nothing calls the reader through it.
unsafe impl Send for Owner {}
unsafe impl Sync for Owner {}

/// Hand the newest captured image to the channel. Runs on the reader's thread.
fn deliver(reader: &ImageReader, shared: &Owner, chan: &Weak<FrameChannel>) {
	let Some(chan) = chan.upgrade() else { return };
	// Gone only while the capture is being torn down.
	let Some(owner) = shared.0.get().and_then(Weak::upgrade) else {
		return;
	};
	let image = match reader.acquire_latest_image() {
		Ok(AcquireResult::Image(image)) => image,
		Ok(AcquireResult::NoBufferAvailable) => return,
		// Every frame is still held downstream. The camera waits for a free slot,
		// and the next frame it delivers tries again.
		Ok(AcquireResult::MaxImagesAcquired) => {
			tracing::debug!("every captured frame is still held; skipping one");
			return;
		}
		Err(err) => return chan.fail(reader_err("acquire an image", err)),
	};
	let delivered = image
		.timestamp()
		.map_err(|e| reader_err("read an image's timestamp", e))
		.and_then(|nanos| Ok(Timestamp::from_micros(u64::try_from(nanos).unwrap_or(0) / 1_000)?))
		.and_then(|timestamp| Ok((timestamp, HardwareBuffer::new(owner, image)?)));
	match delivered {
		// The sensor's clock, mapped onto the stream's so the frames keep the
		// camera's own spacing.
		Ok((timestamp, buffer)) => chan.push_native(Surface::HardwareBuffer(buffer), timestamp),
		Err(err) => chan.fail(err),
	}
}

/// A connection to the camera service.
struct Manager(NonNull<sys::ACameraManager>);

// SAFETY: an `ACameraManager` is a handle to the camera service, which the NDK
// documents as callable from any thread.
unsafe impl Send for Manager {}

impl Manager {
	fn new() -> Result<Self, Error> {
		// SAFETY: no preconditions; the result is null only on failure.
		let manager = unsafe { sys::ACameraManager_create() };
		NonNull::new(manager)
			.map(Self)
			.ok_or_else(|| Error::Unsupported("this device has no camera service".to_string()))
	}

	/// Every camera's id and facing, in the service's order.
	fn cameras(&self) -> Result<Vec<(String, Facing)>, Error> {
		let mut list: *mut sys::ACameraIdList = ptr::null_mut();
		// SAFETY: the manager is live and `list` is a valid output slot.
		status(
			unsafe { sys::ACameraManager_getCameraIdList(self.0.as_ptr(), &mut list) },
			"list the cameras",
		)?;
		let ids: Vec<String> = {
			// SAFETY: a successful call leaves `list` pointing at `numCameras` ids,
			// each a NUL-terminated string, valid until the list is deleted below.
			let list = unsafe { &*list };
			let count = usize::try_from(list.numCameras).unwrap_or(0);
			let ids = match count {
				0 => &[][..],
				count => unsafe { std::slice::from_raw_parts(list.cameraIds, count) },
			};
			ids.iter()
				.map(|&id| unsafe { CStr::from_ptr(id) }.to_string_lossy().into_owned())
				.collect()
		};
		// SAFETY: deleted once, after the last read of it.
		unsafe { sys::ACameraManager_deleteCameraIdList(list) };

		ids.into_iter()
			.map(|id| {
				let facing = self.characteristics(&id)?.facing();
				Ok((id, facing))
			})
			.collect()
	}

	/// The camera `id` names, or the default, with its facing.
	fn select(&self, id: Option<&str>) -> Result<(String, Facing), Error> {
		let cameras = self.cameras()?;
		let found = select(&cameras, id).ok_or_else(|| match id {
			Some(id) => Error::SourceUnavailable(format!("no camera with id {id}")),
			None => Error::SourceUnavailable("this device has no camera".to_string()),
		})?;
		Ok(cameras
			.iter()
			.find(|(listed, _)| listed == found)
			.cloned()
			.expect("selected from the list"))
	}

	fn characteristics(&self, id: &str) -> Result<Metadata, Error> {
		let id = camera_id(id)?;
		let mut metadata: *mut sys::ACameraMetadata = ptr::null_mut();
		// SAFETY: the manager is live, `id` is NUL-terminated, and `metadata` is a valid output slot.
		status(
			unsafe { sys::ACameraManager_getCameraCharacteristics(self.0.as_ptr(), id.as_ptr(), &mut metadata) },
			"read a camera's characteristics",
		)?;
		NonNull::new(metadata)
			.map(Metadata)
			.ok_or_else(|| Error::codec(anyhow::anyhow!("the camera service returned no characteristics")))
	}
}

impl Drop for Manager {
	fn drop(&mut self) {
		// SAFETY: created by `ACameraManager_create` and deleted once.
		unsafe { sys::ACameraManager_delete(self.0.as_ptr()) };
	}
}

/// A camera's characteristics.
struct Metadata(NonNull<sys::ACameraMetadata>);

impl Metadata {
	fn facing(&self) -> Facing {
		self.entry(sys::acamera_metadata_tag::ACAMERA_LENS_FACING, |entry| unsafe {
			// SAFETY: `ACAMERA_LENS_FACING` is a `u8` entry.
			slice(entry.data.u8_, entry.count)
		})
		.and_then(|lens| lens.first().copied())
		.map_or(Facing::External, Facing::from_lens)
	}

	fn streams(&self) -> Streams {
		// SAFETY (each): the tag's documented entry type is the union member read.
		let configurations = self.entry(
			sys::acamera_metadata_tag::ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS,
			|entry| unsafe { slice(entry.data.i32_, entry.count) },
		);
		let ranges = self.entry(
			sys::acamera_metadata_tag::ACAMERA_CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES,
			|entry| unsafe { slice(entry.data.i32_, entry.count) },
		);
		let durations = self.entry(
			sys::acamera_metadata_tag::ACAMERA_SCALER_AVAILABLE_MIN_FRAME_DURATIONS,
			|entry| unsafe { slice(entry.data.i64_, entry.count) },
		);
		Streams::parse(
			configurations.unwrap_or_default(),
			ranges.unwrap_or_default(),
			durations.unwrap_or_default(),
		)
	}

	/// Read the entry for `tag` through `read`, or `None` when the camera omits it.
	fn entry<'a, T: ?Sized>(
		&'a self,
		tag: sys::acamera_metadata_tag,
		read: impl FnOnce(&sys::ACameraMetadata_const_entry) -> &'a T,
	) -> Option<&'a T> {
		let mut entry = std::mem::MaybeUninit::<sys::ACameraMetadata_const_entry>::uninit();
		// SAFETY: the metadata is live, and `entry` is a valid output slot.
		let found = unsafe { sys::ACameraMetadata_getConstEntry(self.0.as_ptr(), tag.0, entry.as_mut_ptr()) };
		if found != sys::camera_status_t::ACAMERA_OK {
			return None;
		}
		// SAFETY: a successful lookup filled the entry, whose data lives as long as
		// the metadata, which `'a` borrows.
		Some(read(unsafe { entry.assume_init_ref() }))
	}
}

impl Drop for Metadata {
	fn drop(&mut self) {
		// SAFETY: returned by `ACameraManager_getCameraCharacteristics` and freed once.
		unsafe { sys::ACameraMetadata_free(self.0.as_ptr()) };
	}
}

/// `count` elements at `data`, empty when there are none.
///
/// # Safety
///
/// `data` must point at `count` initialized elements that outlive `'a`.
unsafe fn slice<'a, T>(data: *const T, count: u32) -> &'a [T] {
	if data.is_null() || count == 0 {
		return &[];
	}
	// SAFETY: per this function's contract.
	unsafe { std::slice::from_raw_parts(data, count as usize) }
}

/// What the camera device and its capture session call back with. Boxed, so
/// the address the NDK holds stays put, and dropped only once the device is
/// closed.
struct Callbacks {
	device: sys::ACameraDevice_StateCallbacks,
	session: sys::ACameraCaptureSession_stateCallbacks,
	chan: Weak<FrameChannel>,
	label: String,
}

/// The device lost the camera: another app with priority took it, or the
/// camera service restarted. A revoked permission ends the app's process
/// instead.
unsafe extern "C" fn disconnected(context: *mut c_void, _device: *mut sys::ACameraDevice) {
	// SAFETY: `context` is the session's boxed `Callbacks`, which outlives the device.
	let callbacks = unsafe { &*context.cast::<Callbacks>() };
	if let Some(chan) = callbacks.chan.upgrade() {
		chan.fail(Error::SourceUnavailable(format!(
			"{} disconnected: another app took it, or the camera service restarted",
			callbacks.label
		)));
	}
}

/// The device failed for good.
unsafe extern "C" fn failed(context: *mut c_void, _device: *mut sys::ACameraDevice, error: c_int) {
	// SAFETY: `context` is the session's boxed `Callbacks`, which outlives the device.
	let callbacks = unsafe { &*context.cast::<Callbacks>() };
	let error = match u32::try_from(error) {
		Ok(sys::ERROR_CAMERA_IN_USE) => "it is in use by another app".to_string(),
		Ok(sys::ERROR_MAX_CAMERAS_IN_USE) => "too many cameras are open".to_string(),
		Ok(sys::ERROR_CAMERA_DISABLED) => "a device policy disabled it".to_string(),
		Ok(sys::ERROR_CAMERA_DEVICE) => "the camera device failed".to_string(),
		Ok(sys::ERROR_CAMERA_SERVICE) => "the camera service failed".to_string(),
		_ => format!("error {error}"),
	};
	if let Some(chan) = callbacks.chan.upgrade() {
		chan.fail(Error::SourceUnavailable(format!(
			"{} stopped: {error}",
			callbacks.label
		)));
	}
}

/// Session state changes, which nothing here waits on.
unsafe extern "C" fn session_changed(_context: *mut c_void, _session: *mut sys::ACameraCaptureSession) {}

/// An open camera repeating a capture into the reader; dropping it closes the
/// camera, then lets the reader go.
///
/// Each handle is null until made, so a session that failed partway releases
/// exactly what it made.
struct Session {
	device: *mut sys::ACameraDevice,
	container: *mut sys::ACaptureSessionOutputContainer,
	output: *mut sys::ACaptureSessionOutput,
	session: *mut sys::ACameraCaptureSession,
	target: *mut sys::ACameraOutputTarget,
	request: *mut sys::ACaptureRequest,
	/// Kept until the device closes, since it calls back with it until then.
	callbacks: Box<Callbacks>,
	manager: Manager,
	/// The reader's input, which the camera writes into until it closes.
	window: NativeWindow,
	_reader: Arc<Reader>,
}

// SAFETY: the camera handles are only ever closed and freed, in `Drop`, which
// the NDK allows from any thread; nothing calls them concurrently.
unsafe impl Send for Session {}

impl Session {
	fn start(
		manager: Manager,
		id: &str,
		label: &str,
		window: NativeWindow,
		reader: Arc<Reader>,
		chan: &Arc<FrameChannel>,
		range: super::Range,
	) -> Result<Self, Error> {
		let mut callbacks = Box::new(Callbacks {
			device: sys::ACameraDevice_StateCallbacks {
				context: ptr::null_mut(),
				onDisconnected: Some(disconnected),
				onError: Some(failed),
			},
			session: sys::ACameraCaptureSession_stateCallbacks {
				context: ptr::null_mut(),
				onClosed: Some(session_changed),
				onReady: Some(session_changed),
				onActive: Some(session_changed),
			},
			chan: Arc::downgrade(chan),
			label: label.to_string(),
		});
		let context: *mut Callbacks = &mut *callbacks;
		callbacks.device.context = context.cast();

		let mut session = Self {
			device: ptr::null_mut(),
			container: ptr::null_mut(),
			output: ptr::null_mut(),
			session: ptr::null_mut(),
			target: ptr::null_mut(),
			request: ptr::null_mut(),
			callbacks,
			manager,
			window,
			_reader: reader,
		};
		let id = camera_id(id)?;
		let window = session.window.ptr().as_ptr();

		// SAFETY (each call): every handle passed is live and was made above it in
		// this function, every output slot is a field `Drop` releases, and the
		// callbacks are boxed in the session, which outlives the device.
		unsafe {
			let opened = sys::ACameraManager_openCamera(
				session.manager.0.as_ptr(),
				id.as_ptr(),
				&mut session.callbacks.device,
				&mut session.device,
			);
			if opened == sys::camera_status_t::ACAMERA_ERROR_PERMISSION_DENIED {
				return Err(Error::PermissionDenied(format!(
					"{label}: the app does not hold android.permission.CAMERA"
				)));
			}
			status(opened, "open the camera")?;

			status(
				sys::ACaptureSessionOutputContainer_create(&mut session.container),
				"create the session's output list",
			)?;
			status(
				sys::ACaptureSessionOutput_create(window, &mut session.output),
				"create the session's output",
			)?;
			status(
				sys::ACaptureSessionOutputContainer_add(session.container, session.output),
				"add the session's output",
			)?;
			status(
				sys::ACameraDevice_createCaptureSession(
					session.device,
					session.container,
					&session.callbacks.session,
					&mut session.session,
				),
				"create the capture session",
			)?;

			status(
				sys::ACameraDevice_createCaptureRequest(
					session.device,
					sys::ACameraDevice_request_template::TEMPLATE_RECORD,
					&mut session.request,
				),
				"create the capture request",
			)?;
			status(
				sys::ACameraOutputTarget_create(window, &mut session.target),
				"create the request's target",
			)?;
			status(
				sys::ACaptureRequest_addTarget(session.request, session.target),
				"add the request's target",
			)?;
			let fps = [range.min, range.max];
			status(
				sys::ACaptureRequest_setEntry_i32(
					session.request,
					sys::acamera_metadata_tag::ACAMERA_CONTROL_AE_TARGET_FPS_RANGE.0,
					2,
					fps.as_ptr(),
				),
				"set the frame rate",
			)?;
			status(
				sys::ACameraCaptureSession_setRepeatingRequest(
					session.session,
					ptr::null_mut(),
					1,
					&mut session.request,
					ptr::null_mut(),
				),
				"start capturing",
			)?;
		}
		Ok(session)
	}
}

impl Drop for Session {
	fn drop(&mut self) {
		// SAFETY: each handle is released once, in the reverse of the order it was
		// made, and only if it was made. Closing the device stops its callbacks
		// before it returns, so the boxed callbacks drop safely after it.
		unsafe {
			if !self.session.is_null() {
				sys::ACameraCaptureSession_stopRepeating(self.session);
				sys::ACameraCaptureSession_close(self.session);
			}
			if !self.device.is_null() {
				sys::ACameraDevice_close(self.device);
			}
			if !self.request.is_null() {
				sys::ACaptureRequest_free(self.request);
			}
			if !self.target.is_null() {
				sys::ACameraOutputTarget_free(self.target);
			}
			if !self.output.is_null() {
				if !self.container.is_null() {
					sys::ACaptureSessionOutputContainer_remove(self.container, self.output);
				}
				sys::ACaptureSessionOutput_free(self.output);
			}
			if !self.container.is_null() {
				sys::ACaptureSessionOutputContainer_free(self.container);
			}
		}
	}
}

/// Fail unless `code` is `ACAMERA_OK`, naming what was being done.
fn status(code: sys::camera_status_t, what: &str) -> Result<(), Error> {
	use sys::camera_status_t as Status;
	match code {
		Status::ACAMERA_OK => Ok(()),
		Status::ACAMERA_ERROR_PERMISSION_DENIED => Err(Error::PermissionDenied(format!(
			"failed to {what}: the app does not hold android.permission.CAMERA"
		))),
		Status::ACAMERA_ERROR_CAMERA_IN_USE
		| Status::ACAMERA_ERROR_MAX_CAMERA_IN_USE
		| Status::ACAMERA_ERROR_CAMERA_DISABLED
		| Status::ACAMERA_ERROR_CAMERA_DISCONNECTED => Err(Error::SourceUnavailable(format!(
			"failed to {what}: camera status {}",
			code.0
		))),
		_ => Err(Error::codec(anyhow::anyhow!(
			"failed to {what}: camera status {}",
			code.0
		))),
	}
}

fn camera_id(id: &str) -> Result<CString, Error> {
	CString::new(id).map_err(|_| Error::SourceUnavailable(format!("camera id {id:?} contains a NUL byte")))
}

fn dimension(length: u32) -> Result<i32, Error> {
	i32::try_from(length).map_err(|_| Error::codec(anyhow::anyhow!("{length} pixels is too large to capture")))
}

fn reader_err(what: &str, error: ndk::media_error::MediaError) -> Error {
	Error::codec(anyhow::anyhow!("failed to {what} on the camera's ImageReader: {error}"))
}

#[cfg(test)]
mod tests {
	use crate::capture::{self, Config};
	use crate::encode::{Backend, Config as EncodeConfig, Encoder};
	use crate::frame::Surface;
	use crate::frame::android::DOWNLOADS;

	/// The camera's frames reach a MediaCodec encoder's input surface without a
	/// CPU read-back, which is the point of capturing into hardware buffers.
	///
	/// Needs a camera, and `android.permission.CAMERA` for the user running the
	/// test binary, which a plain `adb shell` may not have, so `just rs
	/// android-test` leaves it out. Run it with the ABI the device reports:
	/// `bash sh/local.sh cargo ndk -t arm64-v8a --platform 26 test --locked -p moq-video --features capture --lib -- --ignored camera2::`
	#[tokio::test]
	#[ignore = "needs an Android camera and the CAMERA permission"]
	async fn encodes_the_camera_without_reading_it_back() {
		crate::frame::android::binder_thread_pool();
		let mut stream = capture::open(&Config::default()).await.expect("the default camera");
		let framerate = stream.framerate().expect("the camera runs at a fixed ceiling");
		let mut config = EncodeConfig::new(stream.width(), stream.height(), framerate);
		config.backend = Backend::Named("mediacodec".to_owned());
		let mut encoder = Encoder::new(&config).expect("a MediaCodec encoder");

		// Reads, conversions, and encodes all run on this thread, where the
		// read-back counter lives.
		let before = DOWNLOADS.get();
		let mut encoded = Vec::new();
		for _ in 0..30 {
			let frame = stream.read().await.unwrap().expect("the camera keeps delivering");
			assert!(
				matches!(frame.surface, Surface::HardwareBuffer(_)),
				"the camera should deliver hardware buffers",
			);
			encoded.extend(encoder.encode_all(&frame).unwrap());
		}
		encoded.extend(encoder.flush_all().unwrap());
		assert_eq!(DOWNLOADS.get(), before, "a camera frame was read back to the CPU");

		let first = encoded.first().expect("the camera's frames encoded");
		assert!(first.keyframe);
		moq_mux::codec::h264::config(&first.payload).expect("a keyframe carrying its own parameter sets");
	}
}
