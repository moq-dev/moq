use super::*;

// A bare filename has a `Some("")` parent; watching "" is rejected by the OS
// watcher, so `new` must fall back to the current directory rather than error.
#[test]
fn bare_filename_watches_current_dir() {
	match callback(&[PathBuf::from("cert.pem"), PathBuf::from("key.pem")], || {}) {
		Ok(_) => {}
		Err(err) if matches!(err.kind, notify::ErrorKind::MaxFilesWatch) => {
			eprintln!("skipping bare_filename_watches_current_dir: {err}");
		}
		Err(err) => panic!("bare filenames should watch the current directory: {err}"),
	}
}

// The reload reads its own files; reads and bare removals must not re-trigger it.
#[test]
fn ignored_events_do_not_trigger_reload() {
	use notify::EventKind;
	use notify::event::{AccessKind, AccessMode, RemoveKind};
	assert!(!is_reload_trigger(&EventKind::Access(AccessKind::Read)));
	assert!(!is_reload_trigger(&EventKind::Access(AccessKind::Open(
		AccessMode::Read
	))));
	assert!(!is_reload_trigger(&EventKind::Access(AccessKind::Open(
		AccessMode::Any
	))));
	assert!(!is_reload_trigger(&EventKind::Access(AccessKind::Close(
		AccessMode::Read
	))));
	assert!(!is_reload_trigger(&EventKind::Remove(RemoveKind::Any)));
}

// A finished write, a create, and a modify/rename are real rotations.
#[test]
fn writes_and_rotations_trigger_reload() {
	use notify::EventKind;
	use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind};
	assert!(is_reload_trigger(&EventKind::Access(AccessKind::Close(
		AccessMode::Write
	))));
	assert!(is_reload_trigger(&EventKind::Create(CreateKind::Any)));
	assert!(is_reload_trigger(&EventKind::Modify(ModifyKind::Any)));
}

fn event(kind: notify::EventKind, path: PathBuf) -> notify::Event {
	notify::Event::new(kind).add_path(path)
}

// A log written into the certificate directory must not reload: each reload
// logs a line, so reacting to it never stops.
#[test]
fn unrelated_files_do_not_trigger_reload() {
	use notify::EventKind;
	use notify::event::{AccessKind, AccessMode, CreateKind, DataChange, ModifyKind, RenameMode};

	let dir = tempfile::TempDir::new().unwrap();
	let cert = dir.path().join("cert.pem");
	let key = dir.path().join("key.pem");
	let log = dir.path().join("relay.log");
	let mut filter = Filter::new(&[cert.clone(), key.clone()]);

	let write = EventKind::Modify(ModifyKind::Data(DataChange::Any));
	let closed = EventKind::Access(AccessKind::Close(AccessMode::Write));
	assert!(!filter.matches(&event(EventKind::Create(CreateKind::File), log.clone())));
	assert!(!filter.matches(&event(write, log.clone())));
	assert!(!filter.matches(&event(closed, log)));

	assert!(filter.matches(&event(closed, cert)));
	let renamed = EventKind::Modify(ModifyKind::Name(RenameMode::To));
	assert!(filter.matches(&event(renamed, key)));

	// Dropped events may have hidden a rotation.
	let rescan = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
	assert!(filter.matches(&rescan));
}

// With the certificate and key in different directories, a file in one that
// shares the other's name is still unrelated.
#[test]
fn same_name_in_another_watched_directory_does_not_trigger_reload() {
	use notify::EventKind;
	use notify::event::{AccessKind, AccessMode};

	let certs = tempfile::TempDir::new().unwrap();
	let keys = tempfile::TempDir::new().unwrap();
	let mut filter = Filter::new(&[certs.path().join("cert.pem"), keys.path().join("key.pem")]);

	let closed = EventKind::Access(AccessKind::Close(AccessMode::Write));
	assert!(!filter.matches(&event(closed, keys.path().join("cert.pem"))));
	assert!(filter.matches(&event(closed, certs.path().join("cert.pem"))));
	assert!(filter.matches(&event(closed, keys.path().join("key.pem"))));
}

// A configured symlink whose target is rewritten in place reports the target's
// name, and nothing resolves anywhere new.
#[cfg(unix)]
#[test]
fn write_to_symlink_target_triggers_reload() {
	use notify::EventKind;
	use notify::event::{AccessKind, AccessMode};

	let dir = tempfile::TempDir::new().unwrap();
	std::fs::write(dir.path().join("actual.pem"), "v1").unwrap();
	std::os::unix::fs::symlink("actual.pem", dir.path().join("cert.pem")).unwrap();
	let mut filter = Filter::new(&[dir.path().join("cert.pem")]);

	let closed = EventKind::Access(AccessKind::Close(AccessMode::Write));
	assert!(filter.matches(&event(closed, dir.path().join("actual.pem"))));
	assert!(!filter.matches(&event(closed, dir.path().join("relay.log"))));
}

// Drives a real inotify watch through a Kubernetes secret rotation while a log
// churns in the same directory. Each step blocks until its own events arrive, so
// the filter judges every event against the disk as it was at that step.
#[cfg(target_os = "linux")]
#[test]
fn kubernetes_rotation_reloads_and_log_writes_do_not() {
	use notify::Watcher as _;
	use std::os::unix::fs::symlink;
	use std::sync::mpsc;

	// Lay out the mount like the kubelet: `tls.crt -> ..data/tls.crt` and
	// `..data -> ..<timestamp>`.
	let dir = tempfile::TempDir::new().unwrap();
	let path = |name: &str| dir.path().join(name);
	std::fs::create_dir(path("..v1")).unwrap();
	std::fs::write(path("..v1/tls.crt"), "v1").unwrap();
	symlink("..v1", path("..data")).unwrap();
	symlink("..data/tls.crt", path("tls.crt")).unwrap();

	let (tx, rx) = mpsc::channel();
	let mut watcher = match notify::recommended_watcher(tx) {
		Ok(watcher) => watcher,
		Err(err) if matches!(err.kind, notify::ErrorKind::MaxFilesWatch) => {
			eprintln!("skipping kubernetes_rotation_reloads_and_log_writes_do_not: {err}");
			return;
		}
		Err(err) => panic!("failed to create watcher: {err}"),
	};
	if let Err(err) = watcher.watch(dir.path(), notify::RecursiveMode::NonRecursive) {
		if matches!(err.kind, notify::ErrorKind::MaxFilesWatch) {
			eprintln!("skipping kubernetes_rotation_reloads_and_log_writes_do_not: {err}");
			return;
		}
		panic!("failed to watch: {err}");
	}
	let mut filter = Filter::new(&[path("tls.crt")]);

	// Judge every event up to and including the first that `done` accepts.
	let mut step = |done: &dyn Fn(&notify::Event) -> bool| -> Vec<bool> {
		let mut verdicts = Vec::new();
		loop {
			// The awaited event is already on its way; a lost one hangs until the
			// test runner's timeout.
			let event = rx.recv().expect("watcher dropped").unwrap();
			verdicts.push(filter.matches(&event));
			if done(&event) {
				return verdicts;
			}
		}
	};
	let named = |name: &'static str| {
		move |event: &notify::Event| event.paths.iter().any(|p| p.file_name() == Some(name.as_ref()))
	};
	let closed = |name: &'static str| {
		let named = named(name);
		move |event: &notify::Event| {
			use notify::event::{AccessKind, AccessMode};
			event.kind == notify::EventKind::Access(AccessKind::Close(AccessMode::Write)) && named(event)
		}
	};

	std::fs::write(path("relay.log"), "reloading server certificates\n").unwrap();
	let verdicts = step(&closed("relay.log"));
	assert!(
		verdicts.iter().all(|reload| !reload),
		"log write reloaded: {verdicts:?}"
	);

	// Rotate the way the kubelet does: write the new data, point `..data_tmp` at it,
	// rename that over `..data`, then remove the old data. No event names `tls.crt`.
	std::fs::create_dir(path("..v2")).unwrap();
	std::fs::write(path("..v2/tls.crt"), "v2").unwrap();
	symlink("..v2", path("..data_tmp")).unwrap();
	std::fs::rename(path("..data_tmp"), path("..data")).unwrap();
	std::fs::remove_dir_all(path("..v1")).unwrap();
	let verdicts = step(&named("..v1"));
	let reloads = verdicts.iter().filter(|reload| **reload).count();
	assert_eq!(reloads, 1, "rotation should reload once: {verdicts:?}");

	std::fs::write(path("relay.log"), "reloading server certificates\n").unwrap();
	let verdicts = step(&closed("relay.log"));
	assert!(
		verdicts.iter().all(|reload| !reload),
		"log write reloaded: {verdicts:?}"
	);
}

// A configured symlink whose target lives in another directory: a write in place
// to the target must raise an event, and repointing the link must move that watch
// to the new target's directory. Each step ends on a marker written into the
// configured directory, so the watch's single ordered queue has delivered
// everything before it.
#[cfg(target_os = "linux")]
#[test]
fn watches_follow_symlink_targets_into_other_directories() {
	use std::os::unix::fs::symlink;
	use std::sync::mpsc;

	let root = tempfile::TempDir::new().unwrap();
	let path = |name: &str| root.path().join(name);
	for dir in ["conf", "v1", "v2"] {
		std::fs::create_dir(path(dir)).unwrap();
	}
	std::fs::write(path("v1/cert.pem"), "v1").unwrap();
	std::fs::write(path("v2/cert.pem"), "v2").unwrap();
	symlink(path("v1/cert.pem"), path("conf/cert.pem")).unwrap();

	let (tx, rx) = mpsc::channel();
	let mut watches = match Watches::new(&[path("conf/cert.pem")], tx) {
		Ok(watches) => watches,
		Err(err) if matches!(err.kind, notify::ErrorKind::MaxFilesWatch) => {
			eprintln!("skipping watches_follow_symlink_targets_into_other_directories: {err}");
			return;
		}
		Err(err) => panic!("failed to watch: {err}"),
	};

	// Every directory that reported a finished write, up to the marker's.
	let written = || {
		std::fs::write(path("conf/marker"), "").unwrap();
		let mut dirs = Vec::new();
		loop {
			let event = rx.recv().expect("watcher dropped").unwrap();
			if event.kind
				!= notify::EventKind::Access(notify::event::AccessKind::Close(notify::event::AccessMode::Write))
			{
				continue;
			}
			for p in event.paths {
				if p.file_name() == Some("marker".as_ref()) {
					return dirs;
				}
				let dir = p.parent().unwrap().file_name().unwrap().to_str().unwrap().to_owned();
				dirs.push(dir);
			}
		}
	};

	std::fs::write(path("v1/cert.pem"), "v1 rewritten").unwrap();
	assert_eq!(written(), ["v1"], "a write to the target went unseen");

	// Repoint the link the way an atomic swap does.
	symlink(path("v2/cert.pem"), path("conf/cert.tmp")).unwrap();
	std::fs::rename(path("conf/cert.tmp"), path("conf/cert.pem")).unwrap();
	watches.sync().unwrap();

	std::fs::write(path("v1/cert.pem"), "v1 stale").unwrap();
	std::fs::write(path("v2/cert.pem"), "v2 rewritten").unwrap();
	assert_eq!(written(), ["v2"], "the watch did not move to the new target");

	// A rotation that moves the target aside before writing its replacement leaves
	// the link dangling for a moment; the target's directory must stay watched.
	std::fs::rename(path("v2/cert.pem"), path("v2/cert.bak")).unwrap();
	watches.sync().unwrap();
	std::fs::write(path("v2/cert.pem"), "v3").unwrap();
	assert_eq!(written(), ["v2"], "the dangling target's directory was dropped");
}

/// A worker whose every call reports its start, then blocks until released.
fn blocking_worker() -> (Worker, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
	let (started, starts) = std::sync::mpsc::channel();
	let (release, released) = std::sync::mpsc::channel();
	let worker = Worker::spawn(Default::default(), move || {
		started.send(()).unwrap();
		// A dropped sender releases too, so a failing test never strands the thread.
		let _ = released.recv();
	})
	.unwrap();
	(worker, starts, release)
}

// A reload stuck in a read must not stall the drop (FSEvents joins its callback
// thread on drop), and once it returns the worker exits without starting another.
#[test]
fn dropping_the_worker_does_not_wait_for_a_blocked_call() {
	let (worker, starts, release) = blocking_worker();
	worker.0.raise();
	starts.recv().unwrap();
	// Pending when the worker is dropped, so it must never run.
	worker.0.raise();

	drop(worker);

	release.send(()).unwrap();
	// The receiver disconnects only once the thread exits and drops the callback,
	// and it must do so without a second start.
	assert_eq!(starts.recv(), Err(std::sync::mpsc::RecvError));
}

// Changes reported during a call coalesce into exactly one more, which starts
// after they land, so the last change is always read.
#[test]
fn changes_during_a_call_coalesce_into_one_more() {
	let (worker, starts, release) = blocking_worker();
	worker.0.raise();
	starts.recv().unwrap();
	worker.0.raise();
	worker.0.raise();

	release.send(()).unwrap();
	starts.recv().unwrap();
	release.send(()).unwrap();

	drop(worker);
	assert_eq!(starts.recv(), Err(std::sync::mpsc::RecvError));
}
