//! Watching files for rotation: the reloads in [`super`] and [`Watcher`].

#[cfg(feature = "watch")]
use std::path::Path;
use std::path::PathBuf;

/// Holds a file watch open; dropping it stops the callbacks without waiting for one in progress.
///
/// The OS watch itself closes once that call returns, since the worker thread owns it.
#[cfg(feature = "watch")]
#[derive(Debug)]
pub(super) struct Handle(#[expect(dead_code, reason = "held for its drop, which stops the watch")] Worker);
/// Without the `watch` feature files are read once, so there is no watch to hold.
#[cfg(not(feature = "watch"))]
#[derive(Debug)]
pub(super) struct Handle;

/// Call `changed` after one of `paths` changes, for as long as the returned [`Handle`] lives.
///
/// Without the `watch` feature this registers nothing and never calls `changed`.
pub(super) fn watch(paths: &[PathBuf], changed: impl FnMut() + Send + 'static) -> super::Result<Handle> {
	#[cfg(feature = "watch")]
	return callback(paths, changed).map_err(|err| super::Error::Watch(super::message(err)));
	#[cfg(not(feature = "watch"))]
	{
		let _ = (paths, changed);
		Ok(Handle)
	}
}

/// Calls back whenever a watched file is written or replaced, until dropped.
///
/// Reacting to the filesystem (rather than a SIGHUP/SIGUSR1) is what lets
/// cert-manager, Kubernetes secret mounts, and `mv`-into-place rotate files with
/// no extra signalling: they rewrite the file and the watcher fires.
///
/// Watches each file's *parent directory*, not the file itself. Editors,
/// cert-manager, and K8s secret mounts replace files by atomic rename or symlink
/// swap, which changes the inode (and, for the K8s `..data` symlink, fires on the
/// directory without ever naming the file), so a watch set directly on the path
/// would be missed. A file that is a symlink also has the directory it resolves
/// to watched, moving as the link is repointed, so a target rewritten in place
/// elsewhere still reloads. Events for anything else in those directories are ignored.
#[cfg(feature = "watch")]
#[derive(Debug)]
pub struct Watcher(#[expect(dead_code, reason = "held for its drop, which stops the watch")] Handle);

#[cfg(feature = "watch")]
impl Watcher {
	/// Watch `paths`, calling `changed` on a thread of its own after each write or
	/// atomic replacement.
	///
	/// `changed` may block, as on a stalled file read: changes reported meanwhile
	/// coalesce into one more call once it returns, and dropping the watcher never
	/// waits for it. That thread exits once the call in progress (if any) returns.
	///
	/// Errors if the OS watcher or that thread can't be created, or a directory can't
	/// be watched (e.g. the inotify watch limit is hit). A spurious call costs the
	/// caller only a redundant reload.
	pub fn new(paths: &[PathBuf], changed: impl FnMut() + Send + 'static) -> std::io::Result<Self> {
		callback(paths, changed).map(Self).map_err(std::io::Error::other)
	}
}

/// Watch `paths` and invoke `changed` on a [`Worker`] after a write or atomic replacement.
#[cfg(feature = "watch")]
fn callback(paths: &[PathBuf], mut changed: impl FnMut() + Send + 'static) -> notify::Result<Handle> {
	let signal = std::sync::Arc::new(Signal::default());
	let raise = signal.clone();
	let mut filter = Filter::new(paths);
	let mut watches = Watches::new(paths, move |res: notify::Result<notify::Event>| {
		let reload = match res {
			Ok(event) => filter.matches(&event),
			// A watcher error may mean we missed a real change, so reload to be safe.
			Err(_) => true,
		};
		if reload {
			raise.raise();
		}
	})?;

	// The worker owns the OS watcher: moving a watch can't happen on notify's own
	// thread (registering waits on that thread), and the worker runs before each
	// reload anyway. Moving the watches first means a write landing after the reload
	// started still raises an event, so the reload never misses the latest bytes.
	let worker = Worker::spawn(signal, move || {
		if let Err(err) = watches.sync() {
			tracing::warn!(%err, "failed to watch a file's new symlink target directory");
		}
		changed();
	})
	.map_err(notify::Error::io)?;
	Ok(Handle(worker))
}

/// The OS watches covering a set of files: each file's own directory, and the
/// directory it currently resolves to through its symlinks.
///
/// The configured directory catches renames and symlink swaps there; the target's
/// directory catches a write in place to a target that lives elsewhere, which
/// raises no event in the configured directory at all.
#[cfg(feature = "watch")]
struct Watches {
	watcher: notify::RecommendedWatcher,
	paths: Vec<PathBuf>,
	/// Each path's last known target directory, kept while the path stops resolving
	/// so a rotation that briefly moves the target away still sees its replacement.
	targets: Vec<Option<PathBuf>>,
	/// The directories currently watched.
	dirs: std::collections::BTreeSet<PathBuf>,
}

#[cfg(feature = "watch")]
impl Watches {
	fn new(paths: &[PathBuf], handler: impl notify::EventHandler) -> notify::Result<Self> {
		let mut watches = Self {
			watcher: notify::recommended_watcher(handler)?,
			paths: paths.to_vec(),
			targets: vec![None; paths.len()],
			dirs: Default::default(),
		};
		watches.sync()?;
		Ok(watches)
	}

	/// Watch the directories the files resolve to now, dropping those they left.
	///
	/// Tries every directory, returning the first failure; one that fails is
	/// retried on the next sync.
	fn sync(&mut self) -> notify::Result<()> {
		use notify::Watcher as _;

		for (target, resolved) in self.targets.iter_mut().zip(resolve(&self.paths)) {
			if let Some(dir) = resolved.as_deref().and_then(Path::parent) {
				*target = Some(dir.to_path_buf());
			}
		}
		// A bare filename like `cert.pem` has an empty-string parent (`Some("")`, not
		// `None`), which the OS watcher rejects with "No path was found", so map that
		// to the current directory. Canonicalized like the targets, so one directory
		// spelled two ways is watched once: inotify shares a single watch between them,
		// and unwatching either spelling would silently drop the other.
		let configured = self
			.paths
			.iter()
			.filter_map(|p| p.parent())
			.map(|p| if p.as_os_str().is_empty() { Path::new(".") } else { p })
			.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
		let wanted: std::collections::BTreeSet<PathBuf> =
			configured.chain(self.targets.iter().flatten().cloned()).collect();

		self.dirs.retain(|dir| {
			let keep = wanted.contains(dir);
			if !keep {
				// A directory deleted along with an old target already lost its watch.
				let _ = self.watcher.unwatch(dir);
			}
			keep
		});
		let mut result = Ok(());
		for dir in wanted {
			if self.dirs.contains(&dir) {
				continue;
			}
			match self.watcher.watch(&dir, notify::RecursiveMode::NonRecursive) {
				Ok(()) => {
					self.dirs.insert(dir);
				}
				Err(err) => {
					if result.is_ok() {
						result = Err(err);
					}
				}
			}
		}
		result
	}
}

/// Runs a watch's callback on a thread of its own, off notify's.
///
/// A reload reads files, and a read can stall (a hung network mount, a FIFO). On
/// notify's thread that would stall the watch, and on macOS the drop too, since
/// FSEvents joins its callback thread when its watcher drops. Dropping a `Worker`
/// never joins: its thread finishes the call in progress, if any, then exits.
#[cfg(feature = "watch")]
#[derive(Debug)]
struct Worker(std::sync::Arc<Signal>);

#[cfg(feature = "watch")]
impl Worker {
	/// Call `changed` once per batch of changes `signal` raises.
	fn spawn(signal: std::sync::Arc<Signal>, mut changed: impl FnMut() + Send + 'static) -> std::io::Result<Self> {
		let next = signal.clone();
		std::thread::Builder::new()
			.name("moq-tls-watch".into())
			.spawn(move || {
				while next.next() {
					changed();
				}
			})?;
		Ok(Self(signal))
	}
}

#[cfg(feature = "watch")]
impl Drop for Worker {
	fn drop(&mut self) {
		self.0.close();
	}
}

/// What a [`Worker`] does next.
#[cfg(feature = "watch")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
	/// Waiting for a change.
	#[default]
	Idle,
	/// A change arrived that no call has started reading yet; any more coalesce into it.
	Pending,
	/// Dropped: start no further call.
	Closed,
}

#[cfg(feature = "watch")]
#[derive(Debug, Default)]
struct Signal {
	state: std::sync::Mutex<State>,
	wake: std::sync::Condvar,
}

#[cfg(feature = "watch")]
impl Signal {
	fn lock(&self) -> std::sync::MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Report a change, waking the worker unless one is already pending or it's closed.
	fn raise(&self) {
		let mut state = self.lock();
		if *state == State::Idle {
			*state = State::Pending;
			self.wake.notify_one();
		}
	}

	fn close(&self) {
		*self.lock() = State::Closed;
		self.wake.notify_one();
	}

	/// Wait for a pending change and claim it, or return false once closed.
	fn next(&self) -> bool {
		let mut state = self.lock();
		loop {
			match *state {
				State::Idle => state = self.wake.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner),
				State::Pending => {
					*state = State::Idle;
					return true;
				}
				State::Closed => return false,
			}
		}
	}
}

/// Picks the events in the watched directories that concern the watched files.
///
/// Anything else sharing a directory must be ignored: a relay logging into its
/// certificate directory otherwise reloads on every line, and each reload logs
/// another line, a self-sustaining storm.
#[cfg(feature = "watch")]
struct Filter {
	paths: Vec<PathBuf>,
	/// Each path with its directory canonicalized, as `locate` spells an event's path.
	located: Vec<PathBuf>,
	/// Where each path currently resolves through its symlinks, `None` while it
	/// doesn't resolve at all.
	resolved: Vec<Option<PathBuf>>,
}

#[cfg(feature = "watch")]
impl Filter {
	fn new(paths: &[PathBuf]) -> Self {
		let paths = paths.to_vec();
		let located = paths.iter().filter_map(|p| locate(p)).collect();
		let resolved = resolve(&paths);
		Self {
			paths,
			located,
			resolved,
		}
	}

	fn matches(&mut self, event: &notify::Event) -> bool {
		// The OS dropped events (e.g. an inotify queue overflow), so a real change
		// may have gone unseen.
		if event.need_rescan() {
			return true;
		}
		if !is_reload_trigger(&event.kind) {
			return false;
		}

		let resolved = resolve(&self.paths);

		// An event names a watched file by its own path or, for a symlink, by the
		// target it resolves to (an in-place write reports the target's name).
		// Compared with the directory canonicalized, since backends spell it
		// differently (FSEvents reports canonical paths). The file name check first
		// skips that syscall for the unrelated churn that dominates these directories.
		let watched = || self.located.iter().chain(resolved.iter().flatten());
		let named = event.paths.iter().any(|p| {
			let name = p.file_name();
			name.is_some()
				&& watched().any(|f| f.file_name() == name)
				&& locate(p).is_some_and(|p| watched().any(|f| *f == p))
		});

		// A Kubernetes secret mount links `cert.pem` to `..data/cert.pem` and rotates
		// by swapping the `..data` symlink, so no event ever names the file. Catch
		// that by where the paths resolve, refreshed on every event so a rotation
		// that was named doesn't fire again on the next unrelated one.
		let moved = resolved != self.resolved;
		self.resolved = resolved;

		named || moved
	}
}

#[cfg(feature = "watch")]
fn locate(path: &Path) -> Option<PathBuf> {
	let name = path.file_name()?;
	let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
	Some(std::fs::canonicalize(dir.unwrap_or(Path::new("."))).ok()?.join(name))
}

#[cfg(feature = "watch")]
fn resolve(paths: &[PathBuf]) -> Vec<Option<PathBuf>> {
	paths.iter().map(|p| std::fs::canonicalize(p).ok()).collect()
}

/// Whether a raw notify event reflects a real change that should trigger a reload.
///
/// The reload path opens and reads the watched files, and notify's inotify backend
/// reports IN_OPEN/IN_ACCESS for those reads. Treating them as changes makes a reload
/// re-trigger itself in a tight loop (a ~400/sec storm that starved TLS handshakes in
/// production), so we react only to events that can mean new cert bytes: a create, a
/// modify/rename, or a finished write (IN_CLOSE_WRITE).
#[cfg(feature = "watch")]
fn is_reload_trigger(kind: &notify::EventKind) -> bool {
	use notify::EventKind;
	use notify::event::{AccessKind, AccessMode};
	match kind {
		// A finished write is the only access event that signals new content. The
		// reload opens and reads these files itself (and other processes may read them
		// too), so open/read/close-without-write must be ignored or it loops forever.
		EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
		EventKind::Access(_) => false,
		// Rotations arrive as a create or a modify/rename: cert-manager and
		// mv-into-place rename over the file, the K8s `..data` symlink swap fires a
		// directory rename, and in-place rewrites modify the data.
		EventKind::Create(_) | EventKind::Modify(_) => true,
		// A bare removal leaves nothing to load (wait for the replacement's create),
		// and Any/Other are unclassified noise we don't act on.
		_ => false,
	}
}

#[cfg(all(test, feature = "watch"))]
mod test;
