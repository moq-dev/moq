use std::str::FromStr;

use crate::error::MoqError;
use tracing::Level;

/// Initialize logging with a level string: "error", "warn", "info", "debug", "trace", or "".
///
/// A set `RUST_LOG` overrides it with levels, `target=level`, and `target[{field}]=level`
/// directives; a span filter or anything else in it is an error.
///
/// Returns an error if called more than once.
#[uniffi::export]
pub fn moq_log_level(level: String) -> Result<(), MoqError> {
	use std::sync::atomic::{AtomicBool, Ordering};

	static INITIALIZED: AtomicBool = AtomicBool::new(false);

	let level = match level.as_str() {
		"" => Level::INFO,
		s => Level::from_str(s)?,
	};

	if INITIALIZED.swap(true, Ordering::SeqCst) {
		return Err(MoqError::Log {
			reason: "logging already initialized".into(),
		});
	}

	moq_tokio::Log::new(level)
		.init()
		.inspect_err(|_| INITIALIZED.store(false, Ordering::SeqCst))
		.map_err(|err| MoqError::Log {
			reason: err.to_string(),
		})?;

	Ok(())
}
