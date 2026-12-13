use super::*;
fn request(root: &std::path::Path) -> Reservation {
	Reservation {
		root: root.into(),
		owner: std::process::id(),
		run: root.into(),
		count: 400,
		base: 4500,
		cursor: None,
		wanted: None,
	}
}

#[test]
fn linear() {
	let dir = tempfile::tempdir().unwrap();
	let mut r = request(dir.path());
	let mut probes = 0;
	let ports = r.reserve(|_| probes += 1).unwrap();
	assert_eq!(probes, 400);
	r.count = 1;
	r.cursor = ports.last().copied().map(|p| p + 1);
	for _ in 0..100 {
		let p = r.reserve(|_| probes += 1).unwrap();
		r.cursor = Some(p[0] + 1);
	}
	assert_eq!(probes, 500);
}

#[test]
fn concurrent() {
	let dir = tempfile::tempdir().unwrap();
	let start = std::sync::Barrier::new(2);
	let run = || {
		start.wait();
		request(dir.path()).reserve(|_| {}).unwrap()
	};
	std::thread::scope(|s| {
		let a = s.spawn(run);
		let mut ports = run();
		ports.extend(a.join().unwrap());
		ports.sort();
		ports.dedup();
		assert_eq!(ports.len(), 800);
	});
}

#[test]
fn wrap_and_rollback() {
	let dir = tempfile::tempdir().unwrap();
	let mut r = request(dir.path());
	r.base = 65534;
	r.cursor = Some(65535);
	assert!(r.reserve(|_| {}).is_err());
	r.count = 2;
	assert_eq!(r.reserve(|_| {}).unwrap(), [65535, 65534]);
}

#[test]
fn reused_pid_and_pinned_port() {
	let dir = tempfile::tempdir().unwrap();
	let mut r = request(dir.path());
	r.count = 1;
	r.wanted = Some(60123);
	assert_eq!(r.reserve(|_| {}).unwrap(), [60123]);
	assert!(r.reserve(|_| {}).is_err());
	let target = dir.path().join("60123");
	fs::write(target.join("identity"), "previous process").unwrap();
	assert_eq!(r.reserve(|_| {}).unwrap(), [60123]);
	assert!(release(Path::new("unrelated"), [target.clone()]).is_err());
	release(dir.path(), [target]).unwrap();
}
