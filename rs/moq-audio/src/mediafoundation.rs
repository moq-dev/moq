//! Media Foundation plumbing the Windows decoder and encoder backends share.
//!
//! `mfplat.dll` is loaded at the first open rather than imported, so this crate
//! adds no load-time dependency on Media Foundation, which Windows N lacks
//! without the Media Feature Pack. There every open refuses with `Unsupported`,
//! naming the missing library. (A binary that also links `moq-video` still
//! imports it from there.)

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Media::MediaFoundation::{
	IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_VERSION, MFMediaType_Audio, MFSTARTUP_LITE,
	MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::{CO_MTA_USAGE_COOKIE, CoDecrementMTAUsage, CoIncrementMTAUsage, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{GUID, HRESULT, Interface, PCSTR, s, w};

use crate::Error;

/// The first synchronous MFT the host registers in `category` that takes audio
/// `input` or emits audio `output` (both when both are given), or `None` when it
/// registers none.
pub(crate) fn enumerate(
	mfplat: &Mfplat,
	category: GUID,
	input: Option<GUID>,
	output: Option<GUID>,
) -> Result<Option<IMFTransform>, Error> {
	let info = |subtype| MFT_REGISTER_TYPE_INFO {
		guidMajorType: MFMediaType_Audio,
		guidSubtype: subtype,
	};
	let (input, output) = (input.map(info), output.map(info));
	let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
	let mut count = 0;
	let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
	// SAFETY: the arguments match MFTEnumEx's signature, each type filter is null or
	// points at a live struct, and both out-pointers are valid for writes.
	unsafe {
		(mfplat.enum_ex)(
			category,
			flags.0 as u32,
			input.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
			output.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
			&mut activates,
			&mut count,
		)
	}
	.ok()
	.map_err(|err| mf("MFTEnumEx", err))?;
	if count == 0 || activates.is_null() {
		return Ok(None);
	}

	// SAFETY: MFTEnumEx returned `count` activation objects at `activates`, which
	// we take ownership of and release, then free the array with CoTaskMemFree.
	let entries = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
	let mut transform = None;
	let mut failure = None;
	for slot in entries.iter_mut() {
		let Some(activate) = slot.take() else { continue };
		if transform.is_none() {
			match unsafe { activate.ActivateObject::<IMFTransform>() } {
				Ok(mft) => transform = Some(mft),
				Err(err) => failure = Some(err),
			}
		}
	}
	unsafe { CoTaskMemFree(Some(activates as *const c_void)) };

	match (transform, failure) {
		(Some(transform), _) => Ok(Some(transform)),
		(None, Some(err)) => Err(mf("activate MFT", err)),
		(None, None) => Ok(None),
	}
}

/// Media Foundation, and an MTA that outlives whichever thread opened the
/// backend, for as long as a backend holds one.
///
/// `CoIncrementMTAUsage` rather than `CoInitializeEx`: a backend is `Send`,
/// so it may be dropped on a thread other than the one that opened it, and
/// `CoUninitialize` must run on the thread that initialized.
pub(crate) struct Runtime {
	pub(crate) mfplat: &'static Mfplat,
	cookie: CO_MTA_USAGE_COOKIE,
}

impl Runtime {
	pub(crate) fn new() -> Result<Self, Error> {
		let mfplat = Mfplat::get()?;
		let cookie = unsafe { CoIncrementMTAUsage() }.map_err(|err| mf("CoIncrementMTAUsage", err))?;
		// SAFETY: MFStartup takes the version and flags by value.
		if let Err(err) = unsafe { (mfplat.startup)(MF_VERSION, MFSTARTUP_LITE) }.ok() {
			let _ = unsafe { CoDecrementMTAUsage(cookie) };
			return Err(mf("MFStartup", err));
		}
		Ok(Self { mfplat, cookie })
	}
}

impl Drop for Runtime {
	fn drop(&mut self) {
		// SAFETY: this balances the MFStartup in `new`.
		unsafe {
			let _ = (self.mfplat.shutdown)();
			let _ = CoDecrementMTAUsage(self.cookie);
		}
	}
}

/// The `mfplat.dll` entry points the backends call, resolved at runtime.
///
/// Importing them would make every binary linking this crate fail to start where
/// the DLL is missing, even one that never touches Media Foundation.
pub(crate) struct Mfplat {
	startup: unsafe extern "system" fn(u32, u32) -> HRESULT,
	shutdown: unsafe extern "system" fn() -> HRESULT,
	create_media_type: unsafe extern "system" fn(*mut *mut c_void) -> HRESULT,
	create_memory_buffer: unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT,
	create_sample: unsafe extern "system" fn(*mut *mut c_void) -> HRESULT,
	enum_ex: MftEnumEx,
}

/// `MFTEnumEx`.
type MftEnumEx = unsafe extern "system" fn(
	GUID,
	u32,
	*const MFT_REGISTER_TYPE_INFO,
	*const MFT_REGISTER_TYPE_INFO,
	*mut *mut Option<IMFActivate>,
	*mut u32,
) -> HRESULT;

impl Mfplat {
	/// The process's copy, loaded on first use and never unloaded, or why it can't be.
	fn get() -> Result<&'static Self, Error> {
		static MFPLAT: OnceLock<Result<Mfplat, String>> = OnceLock::new();
		MFPLAT.get_or_init(Self::load).as_ref().map_err(|err| {
			Error::Unsupported(format!(
				"Media Foundation is not installed (on Windows N, install the Media Feature Pack): {err}"
			))
		})
	}

	fn load() -> Result<Self, String> {
		// System32 only, so no DLL beside the binary or in the working directory
		// stands in for it.
		let module = unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
			.map_err(|err| format!("loading mfplat.dll: {err}"))?;
		// SAFETY: each field's type is its export's signature, as the windows crate
		// declares it.
		unsafe {
			Ok(Self {
				startup: export(module, s!("MFStartup"))?,
				shutdown: export(module, s!("MFShutdown"))?,
				create_media_type: export(module, s!("MFCreateMediaType"))?,
				create_memory_buffer: export(module, s!("MFCreateMemoryBuffer"))?,
				create_sample: export(module, s!("MFCreateSample"))?,
				enum_ex: export(module, s!("MFTEnumEx"))?,
			})
		}
	}

	pub(crate) fn create_media_type(&self) -> windows::core::Result<IMFMediaType> {
		// SAFETY: MFCreateMediaType writes one interface pointer.
		created(|out| unsafe { (self.create_media_type)(out) })
	}

	pub(crate) fn create_memory_buffer(&self, len: u32) -> windows::core::Result<IMFMediaBuffer> {
		// SAFETY: MFCreateMemoryBuffer writes one interface pointer.
		created(|out| unsafe { (self.create_memory_buffer)(len, out) })
	}

	pub(crate) fn create_sample(&self) -> windows::core::Result<IMFSample> {
		// SAFETY: MFCreateSample writes one interface pointer.
		created(|out| unsafe { (self.create_sample)(out) })
	}
}

/// `module`'s export `name`, as the function pointer type `F`.
///
/// # Safety
///
/// `F` must be the export's signature.
unsafe fn export<F: Copy>(module: HMODULE, name: PCSTR) -> Result<F, String> {
	const { assert!(size_of::<F>() == size_of::<usize>()) };
	let Some(proc) = (unsafe { GetProcAddress(module, name) }) else {
		return Err(format!("mfplat.dll exports no {}", unsafe { name.display() }));
	};
	// SAFETY: both are function pointers, and the caller vouches for the signature.
	Ok(unsafe { std::mem::transmute_copy(&proc) })
}

/// The interface an `MFCreate*` call hands back through its out-pointer.
fn created<T: Interface>(call: impl FnOnce(*mut *mut c_void) -> HRESULT) -> windows::core::Result<T> {
	let mut raw = std::ptr::null_mut();
	call(&mut raw).ok()?;
	if raw.is_null() {
		return Err(E_POINTER.into());
	}
	// SAFETY: a successful call hands over one reference to a `T`.
	Ok(unsafe { T::from_raw(raw) })
}

/// An `IMFMediaBuffer` locked for access, unlocked on drop.
pub(crate) struct Locked<'a> {
	buffer: &'a IMFMediaBuffer,
	data: *mut u8,
	max: usize,
	current: usize,
}

impl<'a> Locked<'a> {
	pub(crate) fn new(buffer: &'a IMFMediaBuffer) -> Result<Self, Error> {
		let mut data = std::ptr::null_mut();
		let mut max = 0;
		let mut current = 0;
		unsafe { buffer.Lock(&mut data, Some(&mut max), Some(&mut current)) }.map_err(|err| mf("lock buffer", err))?;
		if data.is_null() && max != 0 {
			unsafe { buffer.Unlock() }.map_err(|unlock| mf("unlock invalid buffer", unlock))?;
			return Err(Error::Codec(format!(
				"Media Foundation locked a {max} byte buffer at a null address"
			)));
		}
		Ok(Self {
			buffer,
			data,
			max: max as usize,
			current: current as usize,
		})
	}

	pub(crate) fn data(&self) -> &[u8] {
		if self.data.is_null() {
			return &[];
		}
		// SAFETY: the lock maps `max` bytes at `data` until it is released, and the
		// current length is clamped to them.
		unsafe { std::slice::from_raw_parts(self.data, self.current.min(self.max)) }
	}

	/// Copy `bytes` to the start of the mapped buffer, whose spare capacity may be
	/// uninitialized, so it is never viewed as a slice.
	pub(crate) fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
		if bytes.len() > self.max {
			return Err(Error::Codec(format!(
				"Media Foundation buffer holds {} bytes, not {}",
				self.max,
				bytes.len()
			)));
		}
		if bytes.is_empty() {
			return Ok(());
		}
		// SAFETY: the lock maps `max` writable bytes at `data`, `bytes` fits in them,
		// and `&mut self` excludes any other view of them.
		unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data, bytes.len()) };
		Ok(())
	}
}

impl Drop for Locked<'_> {
	fn drop(&mut self) {
		let _ = unsafe { self.buffer.Unlock() };
	}
}

/// A Media Foundation call's failure, as a codec error naming the call.
pub(crate) fn mf(context: &str, err: windows::core::Error) -> Error {
	Error::Codec(format!("Media Foundation {context}: {err}"))
}
