//! Follows the pointer on a system that has no event for every way it moves.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use super::{Consumer, Pointer, Producer};
use crate::Error;
use crate::capture::channel::FrameChannel;

/// The report interval of a USB mouse at its default rate of 125 Hz.
const INTERVAL: Duration = Duration::from_millis(8);

/// Samples the pointer on a thread of its own until dropped or the capture ends.
pub(crate) struct Sampler {
	stop: Arc<AtomicBool>,
	thread: Option<JoinHandle<()>>,
}

impl Sampler {
	/// Run `open` on the new thread, then the sampling function it returns.
	///
	/// Resolves once the first sample is in, so a system that cannot report the
	/// cursor fails here. A later failure fails the whole capture.
	pub async fn spawn<S>(
		chan: Arc<FrameChannel>,
		open: impl FnOnce() -> Result<S, Error> + Send + 'static,
	) -> Result<(Self, Consumer), Error>
	where
		S: FnMut() -> Result<Option<Pointer>, Error>,
	{
		Self::spawn_paced(chan, || std::thread::park_timeout(INTERVAL), open).await
	}

	/// [`spawn`](Self::spawn), calling `pause` between samples. It returns early
	/// when its thread is unparked.
	async fn spawn_paced<S>(
		chan: Arc<FrameChannel>,
		pause: fn(),
		open: impl FnOnce() -> Result<S, Error> + Send + 'static,
	) -> Result<(Self, Consumer), Error>
	where
		S: FnMut() -> Result<Option<Pointer>, Error>,
	{
		let stop = Arc::new(AtomicBool::new(false));
		let (opened, first) = tokio::sync::oneshot::channel();
		let thread = std::thread::Builder::new()
			.name("moq-video-cursor".into())
			.spawn({
				let stop = stop.clone();
				move || {
					let result = open().and_then(|mut sample| Ok((sample()?, sample)));
					let (producer, mut sample) = match result {
						Ok((pointer, sample)) => (Producer::new(chan.now(), pointer), sample),
						Err(error) => return drop(opened.send(Err(error))),
					};
					// The `open` this belongs to was cancelled.
					if opened.send(Ok(producer.consume())).is_err() {
						return;
					}
					loop {
						pause();
						if stop.load(Ordering::SeqCst) || chan.closed() {
							return;
						}
						match sample() {
							Ok(pointer) => producer.update(chan.now(), pointer),
							Err(error) => return chan.fail(error),
						}
					}
				}
			})
			.map_err(|error| Error::codec(anyhow::anyhow!("spawn the cursor thread: {error}")))?;
		// Own the thread from here on, so cancelling this still stops it.
		let sampler = Self {
			stop,
			thread: Some(thread),
		};
		match first.await {
			Ok(consumer) => Ok((sampler, consumer?)),
			Err(_) => Err(Error::codec(anyhow::anyhow!("the cursor thread exited early"))),
		}
	}
}

impl Drop for Sampler {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::SeqCst);
		if let Some(thread) = self.thread.take() {
			thread.thread().unpark();
			let _ = thread.join();
		}
	}
}

#[cfg(test)]
mod test;
