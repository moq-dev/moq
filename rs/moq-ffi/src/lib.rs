#![warn(missing_docs)]
// A panic can abort the host: take a mutex through `ffi::Poisonable`.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

//! UniFFI bindings for [`moq_net`].
//!
//! Provides a Kotlin/Swift-compatible API for real-time pub/sub over QUIC.
//! Uses async UniFFI objects instead of callbacks for a native async experience.

#[cfg(target_os = "android")]
mod android;
pub mod audio;
pub mod auth;
pub mod bandwidth;
pub mod consumer;
pub mod datagram;
pub mod demand;
pub mod error;
mod ffi;
pub mod identity;
mod join;
pub mod json;
mod log;
pub mod media;
pub mod origin;
pub mod producer;
pub mod server;
pub mod session;
pub mod video;

uniffi::setup_scaffolding!("moq");

/// Remove userinfo, query parameters, and fragments while retaining the URL path.
#[uniffi::export]
pub fn moq_redact_url(url: String) -> Result<String, error::MoqError> {
	let url = url::Url::parse(&url)?;
	Ok(moq_net::redact_url(&url))
}

/// Extract the first non-empty `jwt` query parameter from a URL.
#[uniffi::export]
pub fn moq_extract_jwt(url: String) -> Result<Option<String>, error::MoqError> {
	let url = url::Url::parse(&url)?;
	Ok(moq_net::extract_jwt(&url))
}

/// Stop the runtime workers before the host runtime goes away.
///
/// Every task is dropped, so a call parked on the runtime resolves `Cancelled`, and so does any
/// later call that needs the runtime or a background task it ran; the handles stay safe to use
/// and drop. This is for process exit, not a reset.
///
/// It exists because the runtime workers call back into the host to wake an awaiting future,
/// and CPython (before 3.14) terminates a foreign thread that touches the interpreter once
/// finalization has begun, by `pthread_exit`, whose forced unwind cannot pass through Rust
/// frames and aborts the process. The Python binding calls this from `atexit`, which runs
/// before finalization, so every worker finishes its current callback and never starts another.
/// A plain C symbol rather than a uniffi export: no other binding kills threads this way.
///
/// Call it from a host thread. A callback running on a runtime worker would wait on itself.
#[unsafe(no_mangle)]
pub extern "C" fn moq_ffi_shutdown() {
	// `ffi::shutdown` contains and logs the panics it expects. This only keeps any other from
	// aborting the host, so its payload is leaked: dropping one may panic again.
	if let Err(payload) = std::panic::catch_unwind(ffi::shutdown) {
		std::mem::forget(payload);
	}
}

/// Whether the runtime workers have ever started, which [`moq_ffi_shutdown`] does not undo.
///
/// The Python binding asks after a `fork`, whose child inherits a started runtime with none of
/// its threads: any call that needs it, [`moq_ffi_shutdown`] included, would wait forever. This
/// one only reads an atomic, so it is safe there. A runtime that has not started is still
/// usable in the child, which starts its own.
#[unsafe(no_mangle)]
pub extern "C" fn moq_ffi_started() -> bool {
	ffi::started()
}

/// Start the runtime on a clock that moves only by [`moq_ffi_test_clock_advance`].
///
/// Test builds only (the `testing` feature), for host test suites that keep native time in
/// step with their own loop. Call it before anything else uses the bindings: false means the
/// runtime already started on the host clock.
#[cfg(feature = "testing")]
#[unsafe(no_mangle)]
pub extern "C" fn moq_ffi_test_clock_start() -> bool {
	ffi::start_test_clock()
}

/// Let `nanos` pass on the test clock, waking every timer due by then.
///
/// False without a test clock, or when the advance would run past the clock's range, which
/// would otherwise panic across this boundary and abort the host.
#[cfg(feature = "testing")]
#[unsafe(no_mangle)]
pub extern "C" fn moq_ffi_test_clock_advance(nanos: u64) -> bool {
	ffi::test_clock().is_some_and(|clock| clock.advance(std::time::Duration::from_nanos(nanos)).is_some())
}

/// Write the test clock's nanoseconds since it started to `nanos`.
///
/// False, writing nothing, without a test clock.
///
/// # Safety
///
/// `nanos` must be valid for a `u64` write.
#[cfg(feature = "testing")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_ffi_test_clock_now(nanos: *mut u64) -> bool {
	let Some(clock) = ffi::test_clock() else {
		return false;
	};
	let elapsed = clock.now().duration_since(kio::clock::Instant::ZERO).as_nanos();
	// SAFETY: the caller guarantees `nanos` is valid for a write.
	unsafe { nanos.write(elapsed as u64) };
	true
}

// The test suite drives a native relay over a tokio runtime.
#[cfg(test)]
mod test;

// The binding benchmark's Rust baselines; ignored unless a run asks for them (see bench/bindings/README.md).
#[cfg(all(test, unix))]
#[expect(
	clippy::disallowed_methods,
	clippy::disallowed_types,
	reason = "the binding benchmark measures real throughput and call cost"
)]
mod bench;
