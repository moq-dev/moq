//! A Jetson queue's pool of buffers, each plane mapped through the DMA-BUF `libnvv4l2` exports.

use std::collections::VecDeque;
use std::ffi::c_int;
use std::io;
use std::os::fd::RawFd;
use std::ptr::NonNull;
use std::time::Duration;

use super::sys::{self, Arg as _};
use super::{Device, Dir, Format};
use crate::Error;

/// Planes a format may use here: Y, U, and V.
pub(super) const MAX_PLANES: usize = 3;

/// One mapped plane of one buffer.
struct Mapping {
	ptr: NonNull<u8>,
	len: usize,
	/// What the plane is mapped through, and how the hardware names it. `libnvv4l2` owns it: every
	/// export of the plane returns this one descriptor, so it is never closed here.
	dmabuf: RawFd,
}

// SAFETY: a mapping is only reached through its queue, which travels with the backend that owns it
// as one value. Nothing here is shared between threads.
unsafe impl Send for Mapping {}

impl Mapping {
	/// Map `len` bytes at `offset` of the plane exported as `dmabuf`.
	///
	/// The mapping is cached and needs no maintenance around the hardware's access, which
	/// `NvBufSurfaceSyncForDevice` refuses for a mapping `NvBufSurfaceMap` did not make. The
	/// surface libraries this module needs arrived with L4T r34, whose oldest board is a Xavier,
	/// and from Xavier on NVIDIA's devices read through the CPU's caches ("I/O Coherency" in the
	/// CUDA for Tegra guide). `cpu_frames_reach_the_jetson_encoder` holds an encoder to it.
	fn new(dmabuf: RawFd, len: usize, offset: u32) -> io::Result<Self> {
		let prot = libc::PROT_READ | libc::PROT_WRITE;
		// SAFETY: a new mapping, at an address the kernel picks, replaces none that exists.
		let ptr = unsafe {
			libc::mmap(
				std::ptr::null_mut(),
				len,
				prot,
				libc::MAP_SHARED,
				dmabuf,
				offset as libc::off_t,
			)
		};
		if ptr == libc::MAP_FAILED {
			return Err(io::Error::last_os_error());
		}
		let ptr = NonNull::new(ptr.cast()).ok_or(io::ErrorKind::InvalidData)?;
		Ok(Self { ptr, len, dmabuf })
	}
}

impl Drop for Mapping {
	fn drop(&mut self) {
		// SAFETY: the pointer and length are what `mmap` returned and this is the only owner, so
		// nothing can still be reading the region.
		unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
	}
}

/// A queue's buffers, plus which of them are ours to fill.
pub(crate) struct Queue {
	dir: Dir,
	buffers: Vec<Vec<Mapping>>,
	/// Buffers the engine is done with, so userspace may write them again.
	free: VecDeque<u32>,
	streaming: bool,
}

impl Queue {
	/// Allocate and map about `count` buffers for `format`, which is what `dir` is set to.
	///
	/// Every buffer is zeroed once here rather than before each frame. Only the visible region is
	/// written afterwards, so the padding past it keeps the zeroes it started with.
	pub(crate) fn alloc(device: &Device, dir: Dir, format: &Format, count: u32) -> Result<Self, Error> {
		let planes = format.strides.len();
		let count = request_buffers(device, dir, count)?;
		if count == 0 {
			return Err(device.err("REQBUFS")(io::ErrorKind::OutOfMemory.into()));
		}

		let mut buffers = Vec::with_capacity(count as usize);
		for index in 0..count {
			let mut infos = <[sys::Plane; MAX_PLANES]>::zeroed();
			let mut buffer = new_buffer(dir, planes, &mut infos);
			buffer.index = index;
			// SAFETY: the plane array lives for the call and is at least `buffer.length` long.
			unsafe { device.fd.ioctl(sys::QUERYBUF, &mut buffer) }
				.map_err(device.err(format_args!("QUERYBUF {index}")))?;

			let mut mappings = Vec::with_capacity(planes);
			for (plane, info) in infos[..planes].iter().enumerate() {
				let len = info.length as usize;
				let mapping = export(device, dir, index, plane as u32)
					.and_then(|dmabuf| Mapping::new(dmabuf, len, info.mem_offset))
					.map_err(device.err(format_args!("map buffer {index}")))?;
				// SAFETY: `mmap` just returned this region for `len` bytes and nothing else has a
				// pointer into it yet.
				unsafe { std::ptr::write_bytes(mapping.ptr.as_ptr(), 0, len) };
				mappings.push(mapping);
			}
			buffers.push(mappings);
		}

		Ok(Self {
			dir,
			buffers,
			free: (0..count).collect(),
			streaming: false,
		})
	}

	/// Take a buffer userspace may write, or `None` while the engine holds them all.
	pub(crate) fn take_free(&mut self) -> Option<u32> {
		self.free.pop_front()
	}

	/// Hand a dequeued buffer back to the free list.
	pub(crate) fn reclaim(&mut self, index: u32) {
		self.free.push_back(index);
	}

	/// The DMA-BUF one plane maps through, which is how the surface libraries name it.
	pub(super) fn dmabuf(&self, index: u32, plane: usize) -> Option<RawFd> {
		Some(self.buffers.get(index as usize)?.get(plane)?.dmabuf)
	}

	/// The bytes the engine wrote to the first plane of a dequeued buffer.
	pub(crate) fn payload(&self, buffer: &Dequeued) -> &[u8] {
		let mapping = &self.buffers[buffer.index as usize][0];
		// SAFETY: the mapping lives as long as this queue, and `&self` excludes a write through
		// `plane_mut`.
		let plane = unsafe { std::slice::from_raw_parts(mapping.ptr.as_ptr(), mapping.len) };
		let start = (buffer.data_offset as usize).min(plane.len());
		let end = (buffer.bytesused as usize).clamp(start, plane.len());
		&plane[start..end]
	}

	/// One plane of a buffer off the free list, or `None` past its last.
	pub(crate) fn plane_mut(&mut self, index: u32, plane: usize) -> Option<&mut [u8]> {
		let mapping = self.buffers.get_mut(index as usize)?.get_mut(plane)?;
		// SAFETY: the mapping lives as long as this queue, and `&mut self` excludes any other view
		// of it. The engine does not touch a buffer that is not queued.
		Some(unsafe { std::slice::from_raw_parts_mut(mapping.ptr.as_ptr(), mapping.len) })
	}

	/// Hand a buffer to the engine, `bytesused` bytes per plane, stamped with `timestamp`, which
	/// comes back on what the engine makes of it. A buffer it refuses goes back on the free list.
	pub(crate) fn queue(
		&mut self,
		device: &Device,
		index: u32,
		bytesused: &[u32],
		timestamp: Duration,
	) -> Result<(), Error> {
		let mappings = &self.buffers[index as usize];
		let mut infos = <[sys::Plane; MAX_PLANES]>::zeroed();
		// Every plane carries its length, whatever `bytesused` names: a decoder queues an empty
		// buffer back with none.
		for (plane, mapping) in mappings.iter().enumerate() {
			infos[plane].bytesused = bytesused.get(plane).copied().unwrap_or(0);
			infos[plane].length = mapping.len as u32;
		}
		let mut buffer = new_buffer(self.dir, mappings.len(), &mut infos);
		buffer.index = index;
		buffer.timestamp.tv_sec = timestamp.as_secs() as _;
		buffer.timestamp.tv_usec = timestamp.subsec_micros() as _;
		// `libnvv4l2` stamps what it hands back off its own clock at the configured rate unless
		// asked to carry the timestamp across, which the kernel's M2M drivers always do.
		if self.dir == Dir::Output {
			buffer.flags |= sys::BUF_FLAG_TIMESTAMP_COPY;
		}
		// SAFETY: the plane array lives for the call and is at least `buffer.length` long.
		unsafe { device.fd.ioctl(sys::QBUF, &mut buffer) }.map_err(|err| {
			self.free.push_back(index);
			device.err(format_args!("QBUF {index}"))(err)
		})
	}

	/// Take back a buffer the engine has finished with.
	pub(crate) fn dequeue(&self, device: &Device) -> Result<Dequeue, Error> {
		// Nothing is in a queue that has not started, and asking is an error.
		if !self.streaming {
			return Ok(Dequeue::Empty);
		}

		let mut infos = <[sys::Plane; MAX_PLANES]>::zeroed();
		let planes = self.buffers.first().map_or(1, Vec::len);
		let mut buffer = new_buffer(self.dir, planes, &mut infos);
		// SAFETY: the plane array lives for the call and is at least `buffer.length` long.
		if let Err(err) = unsafe { device.fd.ioctl(sys::DQBUF, &mut buffer) } {
			return match err.kind() {
				// A dequeue past the last buffer answers as an empty queue does, with the flag left set.
				io::ErrorKind::WouldBlock if buffer.flags & sys::BUF_FLAG_LAST != 0 => Ok(Dequeue::Ended),
				io::ErrorKind::WouldBlock => Ok(Dequeue::Empty),
				// `EPIPE`, the kernel's answer to the same.
				io::ErrorKind::BrokenPipe => Ok(Dequeue::Ended),
				_ => Err(device.err("DQBUF")(err)),
			};
		}
		if buffer.index as usize >= self.buffers.len() {
			return Err(Error::codec(anyhow::anyhow!(
				"{}: DQBUF returned buffer {} of {}",
				device.path().display(),
				buffer.index,
				self.buffers.len()
			)));
		}

		Ok(Dequeue::Buffer(Dequeued {
			index: buffer.index,
			bytesused: infos[0].bytesused,
			data_offset: infos[0].data_offset,
			timestamp: timestamp(buffer.timestamp),
			flags: buffer.flags,
		}))
	}

	/// Start the queue.
	pub(crate) fn start(&mut self, device: &Device) -> Result<(), Error> {
		device.stream(self.dir, true)?;
		self.streaming = true;
		Ok(())
	}

	/// Stop the queue, taking every buffer back, queued ahead of a start that failed or not.
	pub(crate) fn stop(&mut self, device: &Device) -> Result<(), Error> {
		device.stream(self.dir, false)?;
		self.streaming = false;
		self.free = (0..self.buffers.len() as u32).collect();
		Ok(())
	}

	/// Stop the queue and free its buffers, which a decoder needs before it takes a new size.
	pub(crate) fn release(mut self, device: &Device) -> Result<(), Error> {
		if self.streaming {
			device.stream(self.dir, false)?;
			self.streaming = false;
		}
		// Unmapped before the library is asked to free them.
		self.buffers.clear();
		self.free.clear();
		request_buffers(device, self.dir, 0).map(|_| ())
	}
}

/// Allocate a queue's buffers, or free them with a `count` of zero, returning how many there are.
fn request_buffers(device: &Device, dir: Dir, count: u32) -> Result<u32, Error> {
	let mut request = sys::RequestBuffers::zeroed();
	request.count = count;
	request.type_ = dir.buf_type();
	request.memory = sys::MEMORY_MMAP;
	// SAFETY: `v4l2_requestbuffers` holds no pointer.
	unsafe { device.fd.ioctl(sys::REQBUFS, &mut request) }.map_err(device.err(format_args!("REQBUFS {count}")))?;
	Ok(request.count)
}

/// The DMA-BUF behind one plane of a buffer, which `libnvv4l2` keeps.
fn export(device: &Device, dir: Dir, index: u32, plane: u32) -> io::Result<RawFd> {
	let mut export = sys::ExportBuffer::zeroed();
	export.type_ = dir.buf_type();
	export.index = index;
	export.plane = plane;
	export.flags = (libc::O_CLOEXEC | libc::O_RDWR) as u32;
	// SAFETY: `v4l2_exportbuffer` holds no pointer.
	unsafe { device.fd.ioctl(sys::EXPBUF, &mut export) }?;
	Ok(export.fd as c_int)
}

/// A zeroed buffer of a mapped queue, whose first `count` planes are described in `planes`.
fn new_buffer(dir: Dir, count: usize, planes: &mut [sys::Plane; MAX_PLANES]) -> sys::Buffer {
	let mut buffer = sys::Buffer::zeroed();
	buffer.type_ = dir.buf_type();
	buffer.memory = sys::MEMORY_MMAP;
	buffer.planes = planes.as_mut_ptr();
	buffer.length = count.min(MAX_PLANES) as u32;
	buffer
}

/// What a dequeue found.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Dequeue {
	/// A buffer the engine has finished with.
	Buffer(Dequeued),
	/// Nothing is ready yet, so a caller with time left should wait.
	Empty,
	/// The sequence has already ended, so there is nothing left to wait for.
	Ended,
}

impl Dequeue {
	/// The buffer, if there was one, for a caller that collects what is ready and comes back later.
	pub(crate) fn buffer(self) -> Option<Dequeued> {
		match self {
			Dequeue::Buffer(buffer) => Some(buffer),
			Dequeue::Empty | Dequeue::Ended => None,
		}
	}
}

/// A buffer the engine has handed back.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Dequeued {
	/// Which buffer of the pool it is.
	pub index: u32,
	/// Bytes written to the first plane, any header ahead of the payload included.
	bytesused: u32,
	/// Where the payload starts in the first plane.
	data_offset: u32,
	/// The timestamp the matching OUTPUT buffer carried.
	pub timestamp: Duration,
	flags: u32,
}

impl Dequeued {
	/// Whether the buffer holds nothing, which is how the decoder ends a sequence.
	pub(crate) fn is_empty(&self) -> bool {
		self.bytesused <= self.data_offset
	}

	/// Whether the engine marked the buffer's contents unusable.
	pub(crate) fn failed(&self) -> bool {
		self.flags & sys::BUF_FLAG_ERROR != 0
	}

	/// Whether this is the last buffer of a sequence.
	pub(crate) fn last(&self) -> bool {
		self.flags & sys::BUF_FLAG_LAST != 0
	}
}

/// The timestamp a dequeued buffer carries. Negative fields are not a time, so they read as zero.
fn timestamp(time: libc::timeval) -> Duration {
	Duration::from_secs(time.tv_sec.max(0) as u64) + Duration::from_micros(time.tv_usec.max(0) as u64)
}

#[cfg(test)]
mod test;
