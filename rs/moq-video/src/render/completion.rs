//! Holding producer-owned storage until the GPU work reading it retires.

use std::fmt;
use std::sync::{Arc, mpsc};

use crate::Error;

/// A share of the producer's lease on an imported frame's memory.
///
/// The producer reuses the memory once every clone has dropped, so hold one for
/// as long as the frame may still be drawn, and hand one to
/// [`Importer::retain`](super::Importer::retain) for each submission that reads it.
#[derive(Clone)]
pub struct Keepalive {
	_lease: Arc<dyn Send + Sync>,
}

impl Keepalive {
	#[cfg(any(target_os = "linux", test))]
	pub(super) fn new(lease: impl Send + Sync + 'static) -> Self {
		Self {
			_lease: Arc::new(lease),
		}
	}
}

impl fmt::Debug for Keepalive {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Keepalive").finish_non_exhaustive()
	}
}

/// One submission, and what must outlive its reads.
type Work = (wgpu::SubmissionIndex, Vec<Keepalive>);

/// Waits for submitted GPU work before releasing its keepalives.
///
/// A thread rather than `Queue::on_submitted_work_done`, whose callback only
/// runs when something later submits or polls: an application that stops drawing
/// would never hand its last buffers back to the producer.
pub(super) struct Completion {
	device: wgpu::Device,
	tx: Option<mpsc::Sender<Work>>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl Completion {
	pub fn new(device: &wgpu::Device) -> Result<Self, Error> {
		let (tx, rx) = mpsc::channel::<Work>();
		let worker = device.clone();
		let thread = std::thread::Builder::new()
			.name("moq-video-gpu-completion".into())
			.spawn(move || {
				while let Ok(work) = rx.recv() {
					finish(&worker, work);
				}
			})
			.map_err(|err| Error::render(anyhow::anyhow!("start GPU completion worker: {err}")))?;

		Ok(Self {
			device: device.clone(),
			tx: Some(tx),
			thread: Some(thread),
		})
	}

	pub fn submit(&self, submission: wgpu::SubmissionIndex, keepalives: Vec<Keepalive>) {
		let tx = self.tx.as_ref().expect("completion sender lives until drop");
		// The worker only stops early if a producer's release panicked on it.
		if let Err(err) = tx.send((submission, keepalives)) {
			finish(&self.device, err.0);
		}
	}
}

impl Drop for Completion {
	fn drop(&mut self) {
		drop(self.tx.take());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// Block until the submission retires, then release what it was reading.
pub(super) fn finish(device: &wgpu::Device, (submission, keepalives): Work) {
	if let Err(err) = device.poll(wgpu::PollType::Wait {
		submission_index: Some(submission),
		timeout: None,
	}) {
		tracing::warn!(%err, "waiting for imported GPU surface failed");
	}
	drop(keepalives);
}
