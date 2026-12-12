//! Boxing futures before spawning them, so tokio's task machinery compiles once per output type.
//!
//! `tokio::spawn` instantiates the task's vtable, harness, and panic catching for every future
//! type it is given; spawning [`boxed`] futures leaves one copy per output type.

use std::{future::Future, pin::Pin};

/// Box `future` for `tokio::spawn` or `Handle::spawn`; see the module docs.
pub(crate) fn boxed<F>(future: F) -> Pin<Box<dyn Future<Output = F::Output> + Send + 'static>>
where
	F: Future + Send + 'static,
{
	Box::pin(future)
}
