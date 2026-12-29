use std::str::FromStr;
use std::sync::Mutex;

use crate::error::MoqError;
use crate::ffi::Poisonable;
use moq_tokio::{Log, LogHandle};
use tracing::Level;

/// Who set the level this process logs at.
enum State {
	/// Nobody: nothing is installed.
	Unset,
	/// [`init_default`], until the app picks one.
	Default(LogHandle),
	/// The app, which picks once.
	Chosen,
}

static STATE: Mutex<State> = Mutex::new(State::Unset);

/// Log errors until the app picks a level, so a failure no call returns, such as a refused
/// publish, still shows.
pub(crate) fn init_default() {
	let mut state = STATE.lock().recover();
	if let State::Unset = *state {
		// Fails on the host's own subscriber, or a `RUST_LOG` we cannot apply, which may be meant for
		// another library. Neither may fail the call that started the runtime: `moq_log_level` reports it.
		if let Ok(handle) = Log::new(Level::ERROR).init() {
			*state = State::Default(handle);
		}
	}
}

/// Set the log level: "error", "warn", "info", "debug", "trace", or "" for "info".
///
/// Errors are logged until it is called. A set `RUST_LOG` overrides both with levels, `target`, and
/// `target=level` directives, and `RUST_LOG=off` logs nothing; a span or field filter, or anything
/// else in it, is an error.
///
/// Returns an error if called more than once.
#[uniffi::export]
pub fn moq_log_level(level: String) -> Result<(), MoqError> {
	let level = match level.as_str() {
		"" => Level::INFO,
		s => Level::from_str(s)?,
	};

	let mut state = STATE.lock().checked()?;
	match &*state {
		State::Unset => Log::new(level).init().map(drop),
		State::Default(handle) => handle.set_level(level),
		State::Chosen => {
			return Err(MoqError::Log {
				reason: "logging already initialized".into(),
			});
		}
	}
	.map_err(|err| MoqError::Log {
		reason: err.to_string(),
	})?;
	*state = State::Chosen;

	Ok(())
}

#[cfg(test)]
mod test;
