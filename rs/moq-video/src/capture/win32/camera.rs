//! What kind of camera each device is, and following the cameras.

use std::sync::Arc;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
	CM_Get_DevNode_PropertyW, CM_Get_Device_Interface_PropertyW, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW,
	CONFIGRET, CR_SUCCESS,
};
use windows::Win32::Devices::Properties::{
	DEVPKEY_Device_EnumeratorName, DEVPKEY_Device_InLocalMachineContainer, DEVPKEY_Device_InstanceId,
	DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_STRING, DEVPROPTYPE,
};
use windows::Win32::Foundation::{DEVPROPKEY, HANDLE};
use windows::Win32::Media::KernelStreaming::{KSCATEGORY_VIDEO, KSCATEGORY_VIDEO_CAMERA};
use windows::Win32::UI::WindowsAndMessaging::{
	DBT_DEVTYP_DEVICEINTERFACE, DEV_BROADCAST_DEVICEINTERFACE_W, DEVICE_NOTIFY_WINDOW_HANDLE, HDEVNOTIFY,
	RegisterDeviceNotificationW, UnregisterDeviceNotification,
};
use windows::core::{GUID, HSTRING};

use super::{Hidden, Listener, error, pump, wide};
use crate::Error;
use crate::capture::watch::Publisher;
use crate::capture::{Camera, CameraKind, Watch};

/// What kind of camera the device behind a Media Foundation symbolic link is,
/// as its device node says, or `None` where it does not say.
pub(in crate::capture) fn camera_kind(link: &str) -> Option<CameraKind> {
	let link = HSTRING::from(link);
	let instance = string(&property(DEVPROP_TYPE_STRING, |kind, buffer, size| {
		// SAFETY: forwards `property`'s buffer and its size.
		unsafe { CM_Get_Device_Interface_PropertyW(&link, &DEVPKEY_Device_InstanceId, kind, buffer, size, 0) }
	})?);
	let mut node = 0u32;
	// SAFETY: `node` outlives the call; the id is a NUL-terminated string.
	let located = unsafe { CM_Locate_DevNodeW(&mut node, &HSTRING::from(instance), CM_LOCATE_DEVNODE_NORMAL) };
	if located != CR_SUCCESS {
		return None;
	}
	let node_property = |key: &DEVPROPKEY, expected: DEVPROPTYPE| {
		property(expected, |kind, buffer, size| {
			// SAFETY: forwards `property`'s buffer and its size.
			unsafe { CM_Get_DevNode_PropertyW(node, key, kind, buffer, size, 0) }
		})
	};
	let enumerator = node_property(&DEVPKEY_Device_EnumeratorName, DEVPROP_TYPE_STRING).map(|name| string(&name));
	// A software device, such as a camera made with `MFCreateVirtualCamera`,
	// which also sits in the computer's own container.
	if enumerator
		.as_deref()
		.is_some_and(|name| name.eq_ignore_ascii_case("SWD"))
	{
		return Some(CameraKind::Virtual);
	}
	// Part of the computer, such as a laptop's camera, whatever bus it is on.
	let built_in = node_property(&DEVPKEY_Device_InLocalMachineContainer, DEVPROP_TYPE_BOOLEAN)
		.is_some_and(|value| value.first().is_some_and(|value| *value != 0));
	if built_in {
		return Some(CameraKind::BuiltIn);
	}
	enumerator
		.is_some_and(|name| name.eq_ignore_ascii_case("USB"))
		.then_some(CameraKind::External)
}

/// Read a device property of the `expected` type through `get`, which takes
/// the type to fill, the buffer, and its size, as the `CM_Get_*_PropertyW`
/// functions do.
fn property(
	expected: DEVPROPTYPE,
	get: impl Fn(*mut DEVPROPTYPE, Option<*mut u8>, *mut u32) -> CONFIGRET,
) -> Option<Vec<u8>> {
	let mut kind = DEVPROPTYPE::default();
	let mut size = 0u32;
	// The first call only sizes the value.
	get(&mut kind, None, &mut size);
	if size == 0 {
		return None;
	}
	let mut buffer = vec![0u8; size as usize];
	(get(&mut kind, Some(buffer.as_mut_ptr()), &mut size) == CR_SUCCESS && kind == expected).then_some(buffer)
}

/// A `DEVPROP_TYPE_STRING` value: NUL-terminated UTF-16, in little-endian bytes.
fn string(bytes: &[u8]) -> String {
	let units: Vec<u16> = bytes
		.as_chunks::<2>()
		.0
		.iter()
		.map(|pair| u16::from_le_bytes(*pair))
		.collect();
	wide(&units)
}

/// Follow the cameras.
pub(in crate::capture) async fn watch_cameras() -> Result<Watch<Vec<Camera>>, Error> {
	let publisher = Arc::new(Publisher::new());
	let listener = Listener::spawn("moq-cameras", publisher.clone(), follow_cameras)?;
	Watch::new(&publisher, Box::new(listener)).started().await
}

fn follow_cameras(stop: HANDLE, publisher: &Publisher<Vec<Camera>>) -> Result<(), Error> {
	let window = Hidden::create()?;
	// Media Foundation lists both classes: cameras, and older video capture
	// drivers that register only as video devices.
	let _notifications = [KSCATEGORY_VIDEO_CAMERA, KSCATEGORY_VIDEO]
		.into_iter()
		.map(|class| Notification::register(&window, class))
		.collect::<Result<Vec<_>, _>>()?;
	pump(stop, || {
		publisher.publish(crate::capture::mediafoundation::cameras()?);
		Ok(())
	})
}

/// A device interface notification to a [`Hidden`] window, unregistered on drop.
struct Notification(HDEVNOTIFY);

impl Notification {
	fn register(window: &Hidden, class: GUID) -> Result<Self, Error> {
		let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
			dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
			dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
			dbcc_classguid: class,
			..Default::default()
		};
		// SAFETY: `filter` is the size it says and outlives the call.
		unsafe {
			RegisterDeviceNotificationW(
				HANDLE(window.0.0),
				(&filter as *const DEV_BROADCAST_DEVICEINTERFACE_W).cast(),
				DEVICE_NOTIFY_WINDOW_HANDLE,
			)
		}
		.map(Self)
		.map_err(|e| error("register for camera notifications", e))
	}
}

impl Drop for Notification {
	fn drop(&mut self) {
		// SAFETY: the registration is ours, and ends once.
		let _ = unsafe { UnregisterDeviceNotification(self.0) };
	}
}

#[cfg(test)]
mod test;
