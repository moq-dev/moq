//! Spawning tasks with tokio's task machinery compiled once per output type.
//!
//! `tokio::spawn` instantiates the task's vtable, harness, and panic catching for
//! every future type it is given; boxing first leaves one copy per output type.

use std::{future::Future, pin::Pin};

type Task<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// [`tokio::spawn`], boxed.
pub(crate) fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	spawn_task(Box::pin(future))
}

#[inline(never)]
fn spawn_task<T: Send + 'static>(task: Task<T>) -> tokio::task::JoinHandle<T> {
	crate::task::spawn(task)
}

/// [`tokio::runtime::Handle::spawn`], boxed.
pub(crate) fn spawn_on<F>(handle: &tokio::runtime::Handle, future: F) -> tokio::task::JoinHandle<F::Output>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	spawn_task_on(handle, Box::pin(future))
}

#[inline(never)]
fn spawn_task_on<T: Send + 'static>(handle: &tokio::runtime::Handle, task: Task<T>) -> tokio::task::JoinHandle<T> {
	handle.spawn(task)
}
