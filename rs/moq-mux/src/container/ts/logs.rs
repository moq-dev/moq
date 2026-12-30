//! What a test logs on its own thread, kodecs-mpegts' lines included.

use std::{
	io,
	sync::{Arc, Mutex},
};

/// `traced_test` keeps only this crate's lines, and widening its filter widens it for the whole
/// workspace.
pub(super) struct Logs {
	text: Buffer,
	_guard: tracing::subscriber::DefaultGuard,
	/// With one dispatcher registered, tracing caches each callsite's interest from the first
	/// thread to hit it, so a parallel test could disable a warning this one waits for. A second
	/// leaves every thread to ask its own subscriber.
	_second: tracing::Dispatch,
}

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl io::Write for Buffer {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.0.lock().unwrap().write(buf)
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

impl Logs {
	pub(super) fn capture() -> Self {
		let text = Buffer::default();
		let writer = text.clone();
		let subscriber = tracing_subscriber::fmt()
			.with_max_level(tracing::Level::INFO)
			.with_ansi(false)
			.with_writer(move || writer.clone())
			.finish();
		Self {
			text,
			_guard: tracing::subscriber::set_default(subscriber),
			_second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
		}
	}

	#[track_caller]
	pub(super) fn assert(&self, check: impl FnOnce(&[&str]) -> Result<(), String>) {
		let text = String::from_utf8(self.text.0.lock().unwrap().clone()).unwrap();
		let lines: Vec<_> = text.lines().collect();
		if let Err(message) = check(&lines) {
			panic!("{message}");
		}
	}
}
