//! Windows displays, windows, apps, and icons, and following them and cameras.

use super::{Camera, Desktop, Icon, Watch};
use crate::Error;

/// List the displays, windows, and apps.
pub(super) fn desktop() -> Result<Desktop, Error> {
	Err(Error::Unsupported("listing the Windows desktop".to_string()))
}

/// The icon of the app with this id.
pub(super) fn icon(_app: &str, _size: u32) -> Result<Option<Icon>, Error> {
	Err(Error::Unsupported("app icons on Windows".to_string()))
}

/// Follow the cameras.
pub(super) async fn watch_cameras() -> Result<Watch<Vec<Camera>>, Error> {
	Err(Error::Unsupported("watching cameras on Windows".to_string()))
}

/// Follow the desktop.
pub(super) async fn watch_desktop() -> Result<Watch<Desktop>, Error> {
	Err(Error::Unsupported("watching the Windows desktop".to_string()))
}
