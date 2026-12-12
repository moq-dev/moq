use std::path::PathBuf;

/// Holds a file watch open; dropping it stops the callbacks.
#[cfg(feature = "watch")]
pub(crate) type Watcher = moq_crypto::tls::Watcher;
/// Without the `watch` feature files are read once, so there is no watch to hold.
#[cfg(not(feature = "watch"))]
#[derive(Debug)]
pub(crate) struct Watcher;

/// Call `changed` after one of `paths` changes, for as long as the returned [`Watcher`] lives.
///
/// Without the `watch` feature this registers nothing and never calls `changed`.
pub(crate) fn watch(paths: &[PathBuf], changed: impl FnMut() + Send + 'static) -> Result<Watcher, String> {
	#[cfg(feature = "watch")]
	return Watcher::new(paths, changed).map_err(crate::error::message);
	#[cfg(not(feature = "watch"))]
	{
		let _ = (paths, changed);
		Ok(Watcher)
	}
}
