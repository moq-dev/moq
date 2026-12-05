//! VideoToolbox helpers shared by the encoder and decoder backends.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFBoolean, CFRetained, CFString, CFType};
use objc2_video_toolbox::{VTSession, VTSessionCopyProperty};

/// Whether VideoToolbox put `session` on a hardware codec, read from the session's
/// `UsingHardwareAccelerated…` property `key`, so a silent software fallback shows up in logs.
///
/// `None` when the session does not report it: a log field is no reason to fail an open.
pub(crate) fn using_hardware(session: &VTSession, key: &CFString) -> Option<bool> {
	let mut value: *mut CFType = ptr::null_mut();
	// The status is the only error signal: on failure `value` stays null.
	let status =
		unsafe { VTSessionCopyProperty(session, key, None, (&mut value as *mut *mut CFType).cast::<c_void>()) };
	if status != 0 {
		return None;
	}
	let value = unsafe { CFRetained::from_raw(NonNull::new(value)?) };
	Some(value.downcast_ref::<CFBoolean>()?.as_bool())
}
