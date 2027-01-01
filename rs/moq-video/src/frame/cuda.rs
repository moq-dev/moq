//! Linux CUDA device memory: the NV12 [`Frame`] behind `Surface::Cuda`, which
//! NVDEC or a `Converter` produces and NVENC scales into its own input on the
//! GPU.
//!
//! # The GPU-only path
//!
//! External producers publish `Surface::Vulkan` with `encode::Config::input`
//! naming their device. NVENC imports and converts those images here, caching
//! one full-size conversion per capture and color space, then scaling each
//! rendition on the GPU. Those images are never downloaded.
//!
//! Native `Surface::Cuda` frames from NVDEC also stay on the GPU. Their portable
//! `Surface` methods permit CPU readback for software transcoding, while an
//! external Vulkan image refuses that fallback.
//!
//! NVENC reads a registered `cuMemAlloc` NV12 buffer
//! (`NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR`): each session's own `Target`,
//! which every frame is copied into, or scaled into when its size differs. The
//! one copy is what lets a session register once rather than per frame, and
//! costs microseconds of GPU time. The SDK 12.1 bindings could also register
//! the imported Vulkan image itself as a CUDA array in an RGB session, but NVENC
//! would then own the color matrix, and the smaller rendition would still need
//! its own conversion, so a kernel that writes NV12 straight from the image is
//! the one pass this path needs: no staging copy in either direction.
//!
//! What the hardware says (RTX 3070 Ti, driver 595.91.07, `just rs gpu`):
//! the kernels match a CPU reference exactly, and an `nsys --trace=cuda` capture
//! of `nvidia::vulkan_cuda_three_view_workload` records no `cuMemcpy` in either
//! direction.
//!
//! # Nothing per frame takes the driver's device lock
//!
//! Allocating, freeing, and registering device memory go through the
//! driver's per-GPU lock, which every process on the device shares, and
//! `cuMemFree` also waits for the whole device. Paid per frame, those calls
//! serialize every transcode on the GPU while its engines sit idle. So every
//! frame's buffer goes back to where it came from, a `Pool` or the decoder that
//! wrote it, and each NVENC session copies or scales its input into one `Target`
//! it registered once. Scaling and copies run on their owner's own stream, never
//! the legacy default stream, which would wait for every other thread's work in
//! the process.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use cudarc::driver::{CudaContext, CudaFunction, CudaStream, LaunchConfig, PushKernelArg, result};

use super::pool::{self, Pool};
use super::{I420, cuda_vulkan, interleave_uv, vulkan};
use crate::{Color, Error, Size};

/// The NV12 box-filter resize kernels, vendored as PTX (see nv12_resize.cu)
/// and JIT-compiled by the driver, so building needs no CUDA toolkit.
const RESIZE_PTX: &str = include_str!("nv12_resize.ptx");

/// The loaded resize kernels, one set per device: a module belongs to the
/// context that loaded it, and every frame on a device shares that device's
/// primary context.
struct Kernels {
	luma: CudaFunction,
	chroma: CudaFunction,
}

/// Keep the driver verdict and module only as long as this pool or encoder lives.
/// Cache only the codec message so unrelated errors cannot affect `Frame` unwind safety.
#[derive(Default)]
pub(crate) struct Scaler(OnceLock<Result<Arc<Kernels>, String>>);

impl Scaler {
	fn get(&self, ctx: &Arc<CudaContext>) -> Result<&Kernels, Error> {
		self.0
			.get_or_init(|| kernels(ctx))
			.as_deref()
			.map_err(|msg| Error::Codec(msg.clone()))
	}

	/// A driver that refuses the PTX leaves scaling to the CPU fallback.
	pub(crate) fn available(&self, ctx: &Arc<CudaContext>) -> bool {
		self.get(ctx).is_ok()
	}
}

fn kernels(ctx: &Arc<CudaContext>) -> Result<Arc<Kernels>, String> {
	// A module retains the primary context. Share it across active users without
	// keeping the device allocated when the last one goes idle.
	static KERNELS: OnceLock<Mutex<HashMap<usize, Weak<Kernels>>>> = OnceLock::new();
	let mut loaded = KERNELS
		.get_or_init(Default::default)
		.lock()
		.expect("CUDA resize kernels poisoned");
	loaded.retain(|_, entry| entry.strong_count() != 0);
	if let Some(kernels) = loaded.get(&ctx.ordinal()).and_then(Weak::upgrade) {
		return Ok(kernels);
	}
	let module = ctx
		.load_module(cudarc::nvrtc::Ptx::from_src(RESIZE_PTX))
		.map_err(|e| format!("load nv12_resize PTX: {e:?}"))?;
	let kernels = Arc::new(Kernels {
		luma: module
			.load_function("resize_luma")
			.map_err(|e| format!("load resize_luma: {e:?}"))?,
		chroma: module
			.load_function("resize_chroma")
			.map_err(|e| format!("load resize_chroma: {e:?}"))?,
	});
	loaded.insert(ctx.ordinal(), Arc::downgrade(&kernels));
	Ok(kernels)
}

/// Whether this host has the CUDA driver.
pub(crate) fn driver_present() -> bool {
	// SAFETY: this only loads the CUDA driver, whose initializers are safe to run.
	unsafe { cudarc::driver::sys::is_culib_present() }
}

/// The CUDA devices this process sees, or an error without the driver, where
/// `CudaContext::device_count` panics.
pub(crate) fn device_count() -> Result<i32, Error> {
	if !driver_present() {
		return Err(Error::codec(anyhow::anyhow!("CUDA driver library not found (libcuda)")));
	}
	CudaContext::device_count().map_err(|e| Error::codec(anyhow::anyhow!("CUDA enumerate: {e:?}")))
}

/// The CUDA ordinal of the device behind `device`'s render node, matched by PCI
/// address, or `None` when it names no render node.
///
/// Fails when no CUDA device sits at the node's address, which a node another
/// driver runs, or one `CUDA_VISIBLE_DEVICES` hides, cannot satisfy.
pub(crate) fn ordinal(device: &crate::Device) -> Result<Option<usize>, Error> {
	let Some(node) = device.render() else {
		return Ok(None);
	};
	let pci = crate::device::Pci::of(node)?;
	let cuda = |e: result::DriverError| Error::codec(anyhow::anyhow!("CUDA enumerate: {e:?}"));
	let mut devices = Vec::new();
	for ordinal in 0..device_count()? {
		let physical = result::device::get(ordinal).map_err(cuda)?;
		let attribute = |attribute| {
			// SAFETY: `physical` came from `device::get` just above.
			let value = unsafe { result::device::get_attribute(physical, attribute) }.map_err(cuda)?;
			u32::try_from(value).map_err(|_| Error::codec(anyhow::anyhow!("CUDA device {ordinal}: negative PCI field")))
		};
		use cudarc::driver::sys::CUdevice_attribute as A;
		let address = crate::device::Pci {
			domain: attribute(A::CU_DEVICE_ATTRIBUTE_PCI_DOMAIN_ID)?,
			bus: attribute(A::CU_DEVICE_ATTRIBUTE_PCI_BUS_ID)?,
			device: attribute(A::CU_DEVICE_ATTRIBUTE_PCI_DEVICE_ID)?,
		};
		devices.push((ordinal as usize, address));
	}
	pci.find(devices)
		.map(Some)
		.ok_or_else(|| Error::Unsupported(format!("no CUDA device is {device}")))
}

/// The UUID CUDA and Vulkan both name `device` by.
pub(crate) fn uuid(device: cudarc::driver::sys::CUdevice) -> Result<[u8; 16], Error> {
	let uuid = result::device::get_uuid(device).map_err(|e| Error::codec(anyhow::anyhow!("CUDA UUID: {e:?}")))?;
	// `CUuuid.bytes` is `[c_char; 16]`, which is `i8` on x86_64 and `u8` on
	// aarch64. Reinterpret per element: an `as u8` cast fails clippy's
	// `unnecessary_cast` where `c_char` is already `u8`.
	Ok(uuid.bytes.map(|byte| u8::from_ne_bytes(byte.to_ne_bytes())))
}

/// An owned device allocation. Plain `cuMemAlloc` on purpose: NVENC's
/// [`Target`]s read it on streams of their own, so it belongs to none, unlike
/// the stream-ordered pool memory (`cuMemAllocAsync`) that cudarc's `CudaSlice`
/// uses on any GPU with memory-pool support.
struct Raw {
	ctx: Arc<CudaContext>,
	ptr: cudarc::driver::sys::CUdeviceptr,
}

impl Drop for Raw {
	fn drop(&mut self) {
		// Drop may run on any thread; freeing needs the context current.
		if self.ctx.bind_to_thread().is_ok() {
			// SAFETY: the pointer came from `malloc_sync` and is freed once.
			let _ = unsafe { result::free_sync(self.ptr) };
		}
	}
}

/// The pool's allocator: one context, plain device memory.
struct Device {
	ctx: Arc<CudaContext>,
	scaler: Scaler,
	stream: OnceLock<Result<Arc<CudaStream>, String>>,
}

impl Device {
	fn new(ctx: &Arc<CudaContext>) -> Self {
		Self {
			ctx: ctx.clone(),
			scaler: Scaler::default(),
			stream: OnceLock::new(),
		}
	}

	fn stream(&self) -> Result<Arc<CudaStream>, Error> {
		self.stream
			.get_or_init(|| self.ctx.new_stream().map_err(|e| format!("CUDA resize stream: {e:?}")))
			.clone()
			.map_err(Error::Codec)
	}

	/// Make the context current on this thread, as a driver call on it needs.
	fn bind(&self) -> Result<(), Error> {
		self.ctx
			.bind_to_thread()
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA bind: {e:?}")))
	}
}

impl pool::Alloc for Device {
	type Buffer = Raw;

	fn alloc(&self, len: usize) -> Result<Raw, Error> {
		self.bind()?;
		// SAFETY: a plain device allocation, freed exactly once by Drop.
		let ptr = unsafe { result::malloc_sync(len) }
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA alloc of {len} bytes: {e:?}")))?;
		Ok(Raw {
			ctx: self.ctx.clone(),
			ptr,
		})
	}
}

/// Wraps a decoder's buffers as [`Frame`]s. Copies scaled from them share one
/// pool, never exhausted since a decoder cannot refuse a picture, and holding at
/// most as many buffers as were ever alive at once.
pub(crate) struct Frames(Arc<Pool<Device>>);

impl Frames {
	/// Frames in `ctx`'s device memory.
	pub(crate) fn new(ctx: &Arc<CudaContext>) -> Self {
		Self(Arc::new(Pool::new(Device::new(ctx), None)))
	}

	/// The picture in `buffer`, which must be in this device's context, without a
	/// copy. The buffer goes back to its decoder once the last clone drops.
	pub(crate) fn wrap(&self, buffer: kodecs_nvenc::cuda::Buffer) -> Frame {
		debug_assert_eq!(buffer.ordinal(), self.0.allocator().ctx.ordinal());
		Frame {
			width: buffer.width(),
			height: buffer.height(),
			pitch: buffer.pitch(),
			color: None,
			buf: Arc::new(Memory::Decoded {
				buffer: AssertUnwindSafe(buffer),
				pool: self.0.clone(),
			}),
		}
	}
}

/// The device memory behind a [`Frame`], which goes back to its owner on drop.
enum Memory {
	/// A picture NVDEC copied out, from the decoder's own recycled buffers.
	Decoded {
		/// Unwind safe because a frame only reads it: a panic leaves nothing half
		/// written that a later reader could see.
		buffer: AssertUnwindSafe<kodecs_nvenc::cuda::Buffer>,
		/// Where copies scaled from the picture go.
		pool: Arc<Pool<Device>>,
	},
	/// A picture this module wrote.
	Pooled(pool::Lease<Device>),
}

impl Memory {
	/// The first luma byte, valid while `self` is alive.
	fn ptr(&self) -> cudarc::driver::sys::CUdeviceptr {
		match self {
			Self::Decoded { buffer, .. } => buffer.address(),
			Self::Pooled(lease) => lease.ptr,
		}
	}

	/// The pool that copies scaled from this memory come from.
	fn pool(&self) -> &Arc<Pool<Device>> {
		match self {
			Self::Decoded { pool, .. } => pool,
			Self::Pooled(lease) => lease.pool(),
		}
	}

	/// The device holding the memory.
	fn device(&self) -> &Device {
		self.pool().allocator()
	}
}

/// A GPU NV12 frame in CUDA device memory: NVDEC's or a `Converter`'s
/// output, which NVENC copies or scales into its own input. One buffer holds
/// both planes at a shared row `pitch`: `height` luma rows, then `height / 2`
/// interleaved-UV rows. Cloning bumps refcounts (no pixel copy), which keeps
/// decode -> encode on the GPU.
///
/// Both codecs use the device's primary CUDA context (`CudaContext::new`
/// retains it), so a frame decoded by NVDEC is directly addressable by NVENC.
#[derive(Clone)]
pub struct Frame {
	buf: Arc<Memory>,
	pub(crate) width: u32,
	pub(crate) height: u32,
	/// Row pitch in bytes of both planes (>= `width`).
	pub(crate) pitch: u32,
	/// The space the samples are in: the one a `Converter` wrote, or the stream's
	/// when a decoder produced them.
	pub(crate) color: Option<Color>,
}

impl std::fmt::Debug for Frame {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Frame")
			.field("size", &self.size())
			.field("pitch", &self.pitch)
			.field("color", &self.color)
			.finish()
	}
}

/// NV12 bytes for `height` rows at `pitch`: the luma rows plus half as many
/// chroma rows. Refused rather than wrapped when the product does not fit, so
/// an absurd size cannot become a short allocation the kernels overrun.
fn nv12_len(height: u32, pitch: u32) -> Result<usize, Error> {
	(pitch as usize)
		.checked_mul(height as usize)
		.and_then(|luma| luma.checked_mul(3))
		.map(|bytes| bytes / 2)
		.ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"NV12 frame of {height} rows at pitch {pitch} is too large"
			))
		})
}

/// Caller-owned device memory that [`Frame::copy_to_device`] writes NV12 into:
/// the frame's height in luma rows, then half as many interleaved-UV rows, all
/// `pitch` bytes apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Destination {
	/// The first luma byte, as a `CUdeviceptr`.
	pub ptr: u64,
	/// Writable bytes from `ptr`: at least `pitch * height * 3 / 2`, counting the
	/// last row's padding.
	pub len: usize,
	/// Bytes between the starts of adjacent rows: at least the frame's width.
	pub pitch: u32,
}

impl Destination {
	/// Refuse memory that a frame of `size` would overrun.
	fn check(&self, size: Size) -> Result<(), Error> {
		if self.ptr == 0 {
			return Err(Error::codec(anyhow::anyhow!("CUDA copy destination is null")));
		}
		if self.pitch < size.width {
			return Err(Error::codec(anyhow::anyhow!(
				"CUDA copy destination pitch {} is less than the {size} frame's width",
				self.pitch
			)));
		}
		let needed = nv12_len(size.height, self.pitch)?;
		if self.len < needed {
			return Err(Error::codec(anyhow::anyhow!(
				"CUDA copy destination holds {} bytes, but a {size} frame at pitch {} needs {needed}",
				self.len,
				self.pitch
			)));
		}
		Ok(())
	}
}

/// The row pitch for frames this module allocates: 256-byte aligned for
/// comfortable coalescing. A width whose pitch does not fit `u32` is refused
/// rather than wrapped into an allocation the kernels would overrun.
fn aligned_pitch(width: u32) -> Result<u32, Error> {
	width
		.checked_next_multiple_of(256)
		.ok_or_else(|| Error::codec(anyhow::anyhow!("frame width {width} is too wide for a CUDA NV12 pitch")))
}

impl Frame {
	/// An uninitialized frame of `size` filling `reservation` at row pitch `pitch`.
	fn pooled(
		reservation: pool::Reservation<Device>,
		size: Size,
		pitch: u32,
		color: Option<Color>,
	) -> Result<Self, Error> {
		debug_assert!(pitch >= size.width && size.width.is_multiple_of(2) && size.height.is_multiple_of(2));
		Ok(Self {
			buf: Arc::new(Memory::Pooled(reservation.fill(nv12_len(size.height, pitch)?)?)),
			width: size.width,
			height: size.height,
			pitch,
			color,
		})
	}

	/// The frame size in pixels.
	pub fn size(&self) -> Size {
		Size::new(self.width, self.height)
	}

	/// The color space of the samples: the one a `Converter` wrote, or `None`
	/// for a decoded frame that merely passed through.
	pub fn color(&self) -> Option<Color> {
		self.color
	}

	/// Download and de-pitch to packed I420 (the CPU fallback: a software
	/// encoder, or a caller that wants bytes).
	pub(crate) fn download_i420(&self) -> Result<I420, Error> {
		self.buf.device().bind()?;
		let mut host = vec![0u8; nv12_len(self.height, self.pitch)?];
		// SAFETY: the frame is that many bytes of device memory at its pitch, and
		// stays alive for the synchronous copy.
		unsafe { result::memcpy_dtoh_sync(&mut host, self.buf.ptr()) }
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA download: {e:?}")))?;

		let (w, h) = (self.width as usize, self.height as usize);
		let (cw, ch) = (w / 2, h / 2);
		let pitch = self.pitch as usize;

		let mut data = vec![0u8; I420::len(self.size())?];
		let (luma, chroma) = data.split_at_mut(w * h);
		let (u_dst, v_dst) = chroma.split_at_mut(cw * ch);

		for row in 0..h {
			luma[row * w..row * w + w].copy_from_slice(&host[row * pitch..row * pitch + w]);
		}
		let uv_base = pitch * h;
		for row in 0..ch {
			let src = &host[uv_base + row * pitch..uv_base + row * pitch + w];
			for col in 0..cw {
				u_dst[row * cw + col] = src[col * 2];
				v_dst[row * cw + col] = src[col * 2 + 1];
			}
		}

		Ok(I420 {
			width: self.width,
			height: self.height,
			data,
			// A deinterleave, not a color conversion: the space is whatever the
			// samples were in, known only when the crate converted them.
			color: self.color,
		})
	}

	/// A copy scaled to `size` (both dimensions even) on the GPU, for
	/// [`Surface::resize`](crate::Surface::resize), which falls back to the CPU
	/// when this fails. The copy comes from this frame's own pool, so a full
	/// bounded pool is one such failure; an NVENC session scales into its own
	/// [`Target`] instead.
	pub(crate) fn resize(&self, size: Size) -> Result<Self, Error> {
		size.validate("resize to")?;
		let pool = self.buf.pool();
		let reservation = pool.reserve().ok_or_else(|| {
			Error::Unsupported(format!(
				"GPU frame pool of {} buffers exhausted",
				pool.capacity().map_or(0, NonZeroUsize::get)
			))
		})?;
		let dst = Self::pooled(reservation, size, aligned_pitch(size.width)?, self.color)?;
		let memory = Destination {
			ptr: dst.buf.ptr(),
			len: nv12_len(size.height, dst.pitch)?,
			pitch: dst.pitch,
		};
		let Device { ctx, scaler, .. } = self.buf.device();
		let kernels = scaler.get(ctx)?;
		// SAFETY: `dst` is a live pool allocation on this frame's device that no
		// one else uses yet.
		let stream = self.buf.device().stream()?;
		unsafe { self.scale_into(memory, size, kernels, &stream) }?;
		Ok(dst)
	}

	/// The CUDA ordinal, in this process, of the device holding the frame.
	pub fn device_ordinal(&self) -> usize {
		self.buf.device().ctx.ordinal()
	}

	/// Copy the picture into `dst` on the GPU, and wait for it.
	///
	/// The copy queues on `stream`, a `CUstream` (null is CUDA's default stream),
	/// behind the work already there, and this blocks until the stream is idle.
	/// `Ok` means the copy has completed. It leaves the device's primary context
	/// current on the calling thread.
	///
	/// Fails before copying when `dst` is null, its pitch is less than the frame's
	/// width, or its length is too short for the frame. A stream can change
	/// resolution, so a reused buffer that fit the last frame may not fit this one.
	///
	/// # Safety
	///
	/// - `dst.ptr` must point to `dst.len` writable bytes of device memory, allocated in
	///   the primary context of device [`device_ordinal`](Self::device_ordinal).
	/// - Nothing else may read or write those bytes during the call, except work
	///   already queued on `stream`.
	/// - `stream` must be null or a live stream of that same context, and stay
	///   live until this returns.
	/// - After an `Err`, the copy may still be running: keep the memory allocated
	///   and unused until `stream` is idle.
	pub unsafe fn copy_to_device(&self, dst: Destination, stream: *mut std::ffi::c_void) -> Result<(), Error> {
		dst.check(self.size())?;
		self.buf.device().bind()?;
		// NV12 keeps its chroma rows right after the luma rows at the same pitch,
		// so one copy of 3/2 the height moves both planes.
		let copy = cudarc::driver::sys::CUDA_MEMCPY2D {
			srcXInBytes: 0,
			srcY: 0,
			srcMemoryType: cudarc::driver::sys::CUmemorytype::CU_MEMORYTYPE_DEVICE,
			srcHost: std::ptr::null(),
			srcDevice: self.buf.ptr(),
			srcArray: std::ptr::null_mut(),
			srcPitch: self.pitch as usize,
			dstXInBytes: 0,
			dstY: 0,
			dstMemoryType: cudarc::driver::sys::CUmemorytype::CU_MEMORYTYPE_DEVICE,
			dstHost: std::ptr::null_mut(),
			dstDevice: dst.ptr,
			dstArray: std::ptr::null_mut(),
			dstPitch: dst.pitch as usize,
			WidthInBytes: self.width as usize,
			Height: self.height as usize * 3 / 2,
		};
		// SAFETY: this frame is a live NV12 allocation of `width` x `height` at its
		// pitch. The caller vouches for `dst.len` bytes at `dst.ptr`, which `check`
		// found to hold as many rows at a pitch of at least `width`.
		unsafe { cudarc::driver::sys::cuMemcpy2DAsync_v2(&copy, stream.cast()) }
			.result()
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA copy: {e:?}")))?;
		// Wait even for an internal copy: NVENC orders only against the default stream.
		//
		// SAFETY: the caller keeps the stream alive until this returns.
		unsafe { result::stream::synchronize(stream.cast()) }
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA copy sync: {e:?}")))
	}

	/// Scale this frame to `size` (both dimensions even) into `dst` with `kernels`
	/// on `stream`, and wait for them.
	///
	/// # Safety
	///
	/// `dst.ptr` must point to `dst.len` writable bytes on this frame's device that
	/// nothing else uses during the call, and `kernels` and `stream` must belong to
	/// that device.
	unsafe fn scale_into(
		&self,
		dst: Destination,
		size: Size,
		kernels: &Kernels,
		stream: &Arc<CudaStream>,
	) -> Result<(), Error> {
		dst.check(size)?;
		let Size { width, height } = size;
		let pitch = dst.pitch;

		let src = self.buf.ptr();
		let block = (16u32, 16, 1);
		let grid = |w: u32, h: u32| (w.div_ceil(16), h.div_ceil(16), 1);
		let launch_err = |plane: &str, e| Error::codec(anyhow::anyhow!("CUDA resize {plane}: {e:?}"));

		// Luma plane: one thread per destination pixel.
		//
		// SAFETY: this frame is a live NV12 allocation of pitch * height * 3 / 2
		// bytes, `check` found the caller's `dst` to hold as much, and the kernels
		// bound every access by the dimensions passed alongside the pointers.
		unsafe {
			stream
				.launch_builder(&kernels.luma)
				.arg(&src)
				.arg(&self.pitch)
				.arg(&self.width)
				.arg(&self.height)
				.arg(&dst.ptr)
				.arg(&pitch)
				.arg(&width)
				.arg(&height)
				.launch(LaunchConfig {
					grid_dim: grid(width, height),
					block_dim: block,
					shared_mem_bytes: 0,
				})
		}
		.map_err(|e| launch_err("luma", e))?;

		// Chroma plane: one thread per destination UV pair, offset past the
		// luma rows in both buffers.
		let src_uv = src + u64::from(self.pitch) * u64::from(self.height);
		let dst_uv = dst.ptr + u64::from(pitch) * u64::from(height);
		let (src_pw, src_ph) = (self.width / 2, self.height / 2);
		let (dst_pw, dst_ph) = (width / 2, height / 2);
		// SAFETY: as above; the UV offsets stay inside the same allocations.
		unsafe {
			stream
				.launch_builder(&kernels.chroma)
				.arg(&src_uv)
				.arg(&self.pitch)
				.arg(&src_pw)
				.arg(&src_ph)
				.arg(&dst_uv)
				.arg(&pitch)
				.arg(&dst_pw)
				.arg(&dst_ph)
				.launch(LaunchConfig {
					grid_dim: grid(dst_pw, dst_ph),
					block_dim: block,
					shared_mem_bytes: 0,
				})
		}
		.map_err(|e| launch_err("chroma", e))?;

		// The frame may head straight to NVENC, which orders only against the
		// default stream, so wait for the kernels rather than queueing.
		stream
			.synchronize()
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA resize sync: {e:?}")))
	}
}

/// The RGBA / BGRA to NV12 kernel, vendored as PTX (see rgba_to_nv12.cu) and
/// JIT-compiled by the driver like the resize kernels.
const CONVERT_PTX: &str = include_str!("rgba_to_nv12.ptx");

/// The conversion kernel loaded on one device, which a driver that cannot
/// compile PTX refuses.
pub(crate) struct ConvertKernel {
	ctx: Arc<CudaContext>,
	function: CudaFunction,
}

impl ConvertKernel {
	pub(crate) fn load(ctx: &Arc<CudaContext>) -> Result<Self, Error> {
		let function = ctx
			.load_module(cudarc::nvrtc::Ptx::from_src(CONVERT_PTX))
			.and_then(|module| module.load_function("rgba_to_nv12"))
			.map_err(|e| Error::Unsupported(format!("CUDA color conversion unavailable: {e:?}")))?;
		Ok(Self {
			ctx: ctx.clone(),
			function,
		})
	}
}

/// Converts imported Vulkan images to NV12 [`Frame`]s on the GPU, from a
/// bounded pool of device buffers.
///
/// One converter serves one device and one color space: the matrix and range
/// it writes are what the encoder opened for the same
/// [`encode::Config::color`](crate::encode::Config::color) declares in the
/// bitstream, and the frames it returns report that space through
/// [`Frame::color`] so the two cannot silently disagree. Convert once at the
/// captured size, into a `Slot` from `reserve`, and let each rendition's
/// encoder scale the result into its own [`Target`]. Every converted buffer
/// comes from the pool sized by `capacity`, so a producer that outruns its
/// encoder gets `None` from `reserve` instead of unbounded device memory. Drop
/// the frames the encoders have finished with and the buffers come back.
///
/// The pixels are taken as the producer's final display-referred output: no
/// transfer function is applied on the way to Y'CbCr, so an sRGB-encoded 8-bit
/// render target is not gamma-encoded twice. Chroma is 4:2:0, each sample the
/// average of its 2x2 block.
pub(crate) struct Converter {
	ctx: Arc<CudaContext>,
	color: Color,
	kernel: CudaFunction,
	pool: Arc<Pool<Device>>,
	importer: cuda_vulkan::Importer,
}

impl std::fmt::Debug for Converter {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Converter")
			.field("device", &self.ctx.ordinal())
			.field("color", &self.color)
			.field("capacity", &self.pool.capacity())
			.finish_non_exhaustive()
	}
}

impl Converter {
	/// Start the completion worker on `kernel`'s device and size the buffer pool.
	/// One live frame per captured frame in flight, plus slack, is a reasonable
	/// `capacity`.
	pub(crate) fn new(kernel: &ConvertKernel, color: Color, capacity: NonZeroUsize) -> Result<Self, Error> {
		Ok(Self {
			importer: cuda_vulkan::Importer::new(kernel.ctx.ordinal())?,
			pool: Arc::new(Pool::new(Device::new(&kernel.ctx), Some(capacity))),
			ctx: kernel.ctx.clone(),
			color,
			kernel: kernel.function.clone(),
		})
	}

	/// Import `frame` as its reader, so dropping it returns the producer slot
	/// even when no pool buffer is free to convert it.
	pub(crate) fn import(&self, frame: &vulkan::Frame) -> Result<(), Error> {
		self.importer.import(frame).map(drop)
	}

	/// Hold one pool buffer for the next frame, or `None` while every buffer is
	/// live: back-pressure, so drop the frame and try again after the encoder
	/// releases one.
	pub(crate) fn reserve(&self) -> Option<Slot> {
		Some(Slot {
			reservation: self.pool.reserve()?,
			ctx: self.ctx.clone(),
			color: self.color,
			kernel: self.kernel.clone(),
			importer: self.importer.clone(),
		})
	}
}

/// One buffer held from a `Converter`'s pool, filled by converting or
/// scaling a frame into it. Dropped unfilled, or on a failed fill, it goes
/// back to the pool.
pub(crate) struct Slot {
	reservation: pool::Reservation<Device>,
	ctx: Arc<CudaContext>,
	color: Color,
	kernel: CudaFunction,
	importer: cuda_vulkan::Importer,
}

impl std::fmt::Debug for Slot {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Slot")
			.field("device", &self.ctx.ordinal())
			.field("color", &self.color)
			.finish_non_exhaustive()
	}
}

impl Slot {
	/// Convert a published Vulkan image to an NV12 frame at the same size.
	///
	/// Reads the image in place on its own stream, behind the producer's
	/// ready signal, and returns once the kernel has finished: the image may
	/// be dropped afterwards, and the frame can go straight to an encoder that
	/// does not order against CUDA streams. Fails without touching the CPU when
	/// the image lives on another device or has an odd dimension (4:2:0 chroma
	/// needs even ones).
	pub(crate) fn convert(self, frame: &vulkan::Frame) -> Result<Frame, Error> {
		let frame = self.importer.import(frame)?;
		if frame.cuda_context().ordinal() != self.ctx.ordinal() {
			return Err(Error::Unsupported(format!(
				"Vulkan image on CUDA device {} cannot be converted on device {}",
				frame.cuda_context().ordinal(),
				self.ctx.ordinal()
			)));
		}
		let size = frame.size();
		size.validate("Vulkan/CUDA conversion of")?;

		let dst = Frame::pooled(self.reservation, size, aligned_pitch(size.width)?, Some(self.color))?;
		let weights = self.color.coefficients();
		let bgra = u32::from(frame.format() == vulkan::Format::Bgra8);
		let stream = frame.cuda_stream();

		// One thread per 2x2 block: the kernel writes four luma samples and one
		// UV pair.
		let (blocks_w, blocks_h) = (size.width / 2, size.height / 2);
		// SAFETY: the surface object is live for as long as `frame` is, the
		// destination is a live NV12 allocation of pitch * height * 3 / 2
		// bytes, and the kernel bounds every access by the dimensions passed
		// alongside.
		unsafe {
			stream
				.launch_builder(&self.kernel)
				.arg(&frame.cuda_surface())
				.arg(&size.width)
				.arg(&size.height)
				.arg(&bgra)
				.arg(&weights.y)
				.arg(&weights.u)
				.arg(&weights.v)
				.arg(&dst.buf.ptr())
				.arg(&dst.pitch)
				.launch(LaunchConfig {
					grid_dim: (blocks_w.div_ceil(16), blocks_h.div_ceil(16), 1),
					block_dim: (16, 16, 1),
					shared_mem_bytes: 0,
				})
		}
		.map_err(|e| Error::codec(anyhow::anyhow!("CUDA color conversion: {e:?}")))?;

		// The frame may head straight to NVENC, which does not order against
		// our stream, and the caller may drop the image next; wait here.
		stream
			.synchronize()
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA color conversion sync: {e:?}")))?;
		Ok(dst)
	}
}

/// One NV12 buffer that frames are written into for NVENC, which registers its
/// memory once and encodes every frame from it. Copies and scaling run on the
/// target's own stream, so they never wait on other work in the process.
pub(crate) struct Target {
	buffer: kodecs_nvenc::cuda::Buffer,
	ctx: Arc<CudaContext>,
	stream: Arc<CudaStream>,
	scaler: Scaler,
}

impl std::fmt::Debug for Target {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Target")
			.field("buffer", &self.buffer)
			.finish_non_exhaustive()
	}
}

impl Target {
	/// Allocate a `size` (both dimensions even) buffer on `ctx`'s device.
	pub(crate) fn new(ctx: &Arc<CudaContext>, size: Size) -> Result<Self, Error> {
		size.validate("CUDA target")?;
		let buffer = kodecs_nvenc::cuda::Buffer::new(ctx, kodecs_nvenc::cuda::Size::new(size.width, size.height))
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA target: {e}")))?;
		let stream = ctx
			.new_stream()
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA stream: {e:?}")))?;
		Ok(Self {
			buffer,
			ctx: ctx.clone(),
			stream,
			scaler: Scaler::default(),
		})
	}

	/// The buffer, uninitialized until the first [`fill`](Self::fill) or
	/// [`upload`](Self::upload).
	pub(crate) fn buffer(&self) -> &kodecs_nvenc::cuda::Buffer {
		&self.buffer
	}

	/// Copy `src`, which must be the target's size, in from the CPU and wait for it.
	pub(crate) fn upload(&mut self, src: &I420) -> Result<(), Error> {
		let mut nv12 = vec![0u8; src.y().len() + src.u().len() + src.v().len()];
		let (luma, chroma) = nv12.split_at_mut(src.y().len());
		luma.copy_from_slice(src.y());
		interleave_uv(src.u(), src.v(), chroma);
		self.buffer
			.upload(&nv12)
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA upload: {e}")))
	}

	/// Copy or scale `src` into the buffer and wait for it, so the consumer may
	/// read the buffer next. A copy needs no kernel; scaling fails without
	/// touching the CPU when the driver refuses the kernels (see [`Scaler::available`]).
	/// Either fails when `src` lives on another device.
	///
	/// Never fill a target again after a failed encode of it: the driver may
	/// still be reading, so drop it instead.
	pub(crate) fn fill(&mut self, src: &Frame) -> Result<(), Error> {
		if src.device_ordinal() != self.ctx.ordinal() {
			return Err(Error::Unsupported(format!(
				"CUDA frame on device {} cannot be scaled on device {}",
				src.device_ordinal(),
				self.ctx.ordinal()
			)));
		}
		let size = Size::new(self.buffer.width(), self.buffer.height());
		let dst = Destination {
			ptr: self.buffer.address(),
			len: nv12_len(size.height, self.buffer.pitch())?,
			pitch: self.buffer.pitch(),
		};
		if src.size() == size {
			// SAFETY: `dst` is the whole of `buffer`, NV12 memory of `size` on the
			// device `src` shares. `&mut self` excludes other users, and the stream
			// is `ctx`'s and borrowed for the whole call.
			unsafe { src.copy_to_device(dst, self.stream.cu_stream().cast()) }
		} else {
			let kernels = self.scaler.get(&self.ctx)?;
			// SAFETY: as above, and the kernels are loaded in `ctx`.
			unsafe { src.scale_into(dst, size, kernels, &self.stream) }
		}
	}
}

#[cfg(test)]
#[path = "cuda_test.rs"]
mod nvidia;
