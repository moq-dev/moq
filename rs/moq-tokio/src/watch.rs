//! Watch on-disk TLS certificates, keys, and root CAs for rotation.

use std::path::PathBuf;

use tokio::sync::mpsc;

/// Watches a set of files and resolves whenever one of them changes.
///
/// An async wrapper over [`moq_crypto::tls::Watcher`], which says which events count as
/// a change and why it watches each file's parent directory.
pub struct Files {
	// Holds the OS watcher alive; dropping it stops events.
	_watcher: moq_crypto::tls::Watcher,
	events: mpsc::Receiver<()>,
}

impl Files {
	/// Start watching the parent directories of `paths`, and the directories their
	/// symlinks resolve to. Errors if the OS watcher
	/// can't be created or a directory can't be watched (e.g. the inotify
	/// instance/watch limit is hit). `notify` already falls back to a built-in
	/// poll watcher on platforms without a native backend, so there's no manual
	/// polling here.
	pub fn new(paths: &[PathBuf]) -> crate::Result<Self> {
		// A capacity-1 channel of unit wakeups coalesces the burst of raw events
		// notify emits per change: a full buffer already has a pending wakeup, so
		// extra sends are dropped.
		let (tx, rx) = mpsc::channel(1);
		let watcher = moq_crypto::tls::Watcher::new(paths, move || {
			let _ = tx.try_send(());
		})
		.map_err(|err| crate::Error::Watch(crate::error::message(err)))?;

		Ok(Self {
			_watcher: watcher,
			events: rx,
		})
	}

	/// Resolve once the OS reports a change to a watched file. The caller reloads
	/// on return; reloads are idempotent, so a redundant wakeup costs only a
	/// redundant reload.
	pub async fn changed(&mut self) {
		// The sender lives inside `_watcher`, which we hold for `&mut self`, so the
		// channel can't be closed here.
		self.events
			.recv()
			.await
			.expect("file watcher channel closed unexpectedly");
	}
}
