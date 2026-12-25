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
	let ports = r.reserve(|_| probes += 1, |_| true).unwrap();
	assert_eq!(probes, 400);
	r.count = 1;
	r.cursor = ports.last().copied().map(|p| p + 1);
	for _ in 0..100 {
		let p = r.reserve(|_| probes += 1, |_| true).unwrap();
		r.cursor = Some(p[0] + 1);
	}
	assert_eq!(probes, 500);
}

#[test]
fn rejects_privileged_port_requests() {
	let dir = tempfile::tempdir().unwrap();
	let mut reservation = request(dir.path());
	reservation.base = 1023;
	assert!(reservation.validate().is_err());
	reservation.base = 4500;
	reservation.wanted = Some(1023);
	assert!(reservation.validate().is_err());
}

#[test]
fn concurrent() {
	let dir = tempfile::tempdir().unwrap();
	let start = std::sync::Barrier::new(2);
	let run = || {
		start.wait();
		request(dir.path()).reserve(|_| {}, |_| true).unwrap()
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
	assert!(r.reserve(|_| {}, |_| true).is_err());
	r.count = 2;
	assert_eq!(r.reserve(|_| {}, |_| true).unwrap(), [65535, 65534]);
}

#[test]
fn reused_pid_and_pinned_port() {
	let dir = tempfile::tempdir().unwrap();
	let mut r = request(dir.path());
	r.count = 1;
	r.wanted = Some(60123);
	assert_eq!(r.reserve(|_| {}, |_| true).unwrap(), [60123]);
	assert!(r.reserve(|_| {}, |_| panic!("live claim must not be probed")).is_err());
	let target = dir.path().join("60123");
	fs::write(target.join("identity"), "previous process").unwrap();
	assert_eq!(r.reserve(|_| {}, |_| true).unwrap(), [60123]);
	assert!(release(Path::new("unrelated"), [target.clone()]).is_err());
	release(dir.path(), [target]).unwrap();
}

#[test]
fn interrupted_release() {
	let dir = tempfile::tempdir().unwrap();
	let mut r = request(dir.path());
	r.count = 2;
	fs::create_dir(dir.path().join("4500")).unwrap();
	fs::create_dir(dir.path().join("4501")).unwrap();
	fs::write(dir.path().join("4501/pid"), "partial").unwrap();
	assert_eq!(r.reserve(|_| {}, |_| true).unwrap(), [4500, 4501]);
}

#[test]
fn skips_occupied_loopback_ports() {
	let dir = tempfile::tempdir().unwrap();
	let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let tcp_port = tcp.local_addr().unwrap().port();
	let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let udp_port = udp.local_addr().unwrap().port();

	for occupied in [tcp_port, udp_port] {
		// Stale claim beside a leaked listener is retired, then the occupied port is skipped.
		let stale = dir.path().join(occupied.to_string());
		fs::create_dir(&stale).unwrap();
		fs::write(stale.join("pid"), format!("{}\n", std::process::id())).unwrap();
		fs::write(stale.join("identity"), "previous process\n").unwrap();

		let mut pinned = request(dir.path());
		pinned.count = 1;
		pinned.wanted = Some(occupied);
		assert!(
			pinned.reserve(|_| {}, available).is_err(),
			"pinned occupied port {occupied} must fail"
		);
		assert!(!stale.exists(), "stale claim on {occupied} should be retired");

		let mut r = request(dir.path());
		r.count = 1;
		r.base = occupied.min(u16::MAX - 1);
		r.cursor = Some(occupied);
		let ports = r.reserve(|_| {}, available).unwrap();
		assert_ne!(ports[0], occupied, "occupied port {occupied} must be skipped");
	}
}
