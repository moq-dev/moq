//! Panic isolation for tasks with an independent owner.
//!
//! A session or binding object can end without ending the process. [`isolate`]
//! reports its task panic to that owner, logging it in the current span and
//! counting it for [`count`].
//!
//! Process-wide tasks that have no independent owner, such as the standalone
//! origin helper, abort instead of leaving a healthy-looking process that serves nothing.

use std::{
	any::Any,
	future::Future,
	panic::AssertUnwindSafe,
	sync::atomic::{AtomicU64, Ordering},
};

use futures_util::FutureExt;

static COUNT: AtomicU64 = AtomicU64::new(0);

/// Run one owned task, returning its panic to the owner instead of unwinding past it.
///
/// Returns `None` once the panic is logged and counted.
///
/// Built from combinators, not an `async fn`: an async fn stores its argument twice, and the
/// task is often a session's whole lifetime.
pub fn isolate<F: Future>(task: F) -> impl Future<Output = Option<F::Output>> {
	isolate_with(task, &COUNT)
}

fn isolate_with<'a, F: Future>(
	task: F,
	counter: &'a AtomicU64,
) -> impl Future<Output = Option<F::Output>> + use<'a, F> {
	AssertUnwindSafe(task).catch_unwind().map(move |caught| match caught {
		Ok(output) => Some(output),
		Err(payload) => {
			counter.fetch_add(1, Ordering::Relaxed);
			tracing::error!(panic = message(payload.as_ref()), "owned task panicked");
			None
		}
	})
}

/// How many panics [`isolate`] has contained since the process started.
pub fn count() -> u64 {
	COUNT.load(Ordering::Relaxed)
}

/// The message a `panic!` carries, for logging.
pub fn message(payload: &(dyn Any + Send)) -> &str {
	match payload.downcast_ref::<&str>() {
		Some(message) => message,
		None => payload
			.downcast_ref::<String>()
			.map_or("<non-string panic>", String::as_str),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_panic_is_contained_and_counted() {
		let local = AtomicU64::new(0);
		assert_eq!(isolate_with(async { 7 }, &local).await, Some(7));
		assert_eq!(local.load(Ordering::Relaxed), 0);

		let panicked = isolate_with(async { panic!("injected") }, &local).await;
		assert_eq!(panicked, None::<()>);
		assert_eq!(local.load(Ordering::Relaxed), 1);

		// Also verify `isolate` increments the process-global counter without racing other tests.
		let before = count();
		assert_eq!(isolate(async { panic!("injected") }).await, None::<()>);
		assert!(count() > before);
	}
}
