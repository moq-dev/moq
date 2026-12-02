//! Following Linux cameras as they come and go.

use super::{Camera, Watch};
use crate::Error;

/// Follow the cameras.
pub(super) async fn watch() -> Result<Watch<Vec<Camera>>, Error> {
	Err(Error::Unsupported("watching cameras on Linux".to_string()))
}
