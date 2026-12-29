//! The thread-per-core QUIC workers, against real sockets.
//!
//! Linux-only, because the mode is: every worker binds the listen address with
//! `SO_REUSEPORT`, and no other platform load-balances a unicast UDP port across
//! the group.
#![cfg(target_os = "linux")]

use std::net::UdpSocket;

use moq_tokio::worker::{self, Workers};
use test_env::sockets;

const WORKERS: u16 = 4;

/// The UDP sockets this process holds bound to `addr`, of which there must be at least one.
fn bound(addr: std::net::SocketAddr) -> std::collections::HashSet<u64> {
	let bound = sockets::udp(addr);
	assert!(!bound.is_empty(), "this process holds no socket on {addr}");
	bound
}

/// A self-signed certificate on disk.
fn certificate(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
	let params = rcgen::CertificateParams::new(vec!["localhost".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.expect("cert params");
	let cert = params.self_signed(&key).expect("self-signed cert");
	let cert_path = dir.join("cert.pem");
	let key_path = dir.join("key.pem");
	std::fs::write(&cert_path, cert.pem()).expect("write cert");
	std::fs::write(
		&key_path,
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)
	.expect("write key");
	(cert_path, key_path)
}

fn listen_config(cert: &std::path::Path, key: &std::path::Path, port: u16) -> moq_tokio::listen::Config {
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some(format!("127.0.0.1:{port}").parse().unwrap());
	config.tls.cert = vec![cert.to_path_buf()];
	config.tls.key = vec![key.to_path_buf()];
	config
}

fn bind_workers(
	listen: moq_tokio::listen::Config,
	quic: moq_tokio::quic::Config,
	worker: worker::Config,
) -> moq_tokio::Result<Workers> {
	let mut server = moq_tokio::server::Config::default();
	server.listen = listen;
	server.quic = quic;
	Workers::bind(server, worker)
}

/// Pinning is off throughout: a CI container may restrict which cores it may run
/// on, and none of these tests are about placement.
fn config(count: u16) -> worker::Config {
	worker::Config::new(std::num::NonZeroU16::new(count).unwrap())
}

/// Workers that outlive their owner are a leak with teeth: the threads keep
/// accepting into nothing, and a replacement group joins the same reuseport
/// group as the orphans and loses a share of its traffic to them. Dropping them
/// has to actually release the port.
#[tokio::test]
async fn dropping_the_workers_releases_the_port() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers =
		bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS)).expect("bind workers");
	let addr = workers.local_addr();
	assert_eq!(workers.len(), usize::from(WORKERS));

	// Serving first is the case that used to strand the threads. The accept
	// loops never return: ending them is the group's job, via shutdown below.
	let mut group = workers.split();
	for member in group.members() {
		member.serve(|server| async move {
			let _listener = server.listen().await.expect("bind stream listeners");
			std::future::pending::<()>().await;
		});
	}
	let owned = bound(addr);
	group.shutdown().await;

	assert_eq!(
		sockets::still_open(&owned),
		Default::default(),
		"workers left the port bound"
	);
}

/// Stopping a group closes its sessions on the wire. The endpoint driver dies
/// with the worker's runtime, so a close still queued at that point never
/// leaves, and the peer only notices at its idle timeout.
#[tokio::test]
async fn stopping_the_group_closes_its_sessions() {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS)).unwrap();
	let addr = workers.local_addr();
	let fingerprints = workers.certificates().fingerprints();
	let mut group = workers.split();
	for member in group.members() {
		member.serve(|server| async move {
			let mut listener = server.listen().await.unwrap();
			while let Ok(request) = listener.accept().await {
				tokio::spawn(async move {
					let _session = request.ok().await.unwrap();
					std::future::pending::<()>().await;
				});
			}
		});
	}

	let mut connect = moq_tokio::connect::Config::default();
	connect.tls.fingerprint = fingerprints;
	connect.websocket.enabled = Some(false);
	// Far past the wait below, so only a close on the wire can end the session.
	let mut quic = moq_tokio::quic::Config::default();
	quic.idle_timeout = Some((std::time::Duration::from_secs(600)).into());
	quic.ping_interval = None;
	let client = connect.init(quic).unwrap().with_reconnect(false);
	let url: url::Url = format!("https://{addr}/").parse().unwrap();
	let session = client.connect(url).await.expect("connect");

	group.shutdown().await;
	kio::clock::timeout(std::time::Duration::from_secs(5), session.closed())
		.await
		.expect("the session must see the close")
		.expect_err("a stopped server ends the session");
}

/// The future factory runs on the worker, so the future may hold local state
/// across an await without making that state thread-safe, and spawn more of it
/// onto the same task set.
#[tokio::test]
async fn spawner_runs_a_send_less_future() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(1)).expect("bind worker");

	let mut group = workers.split();
	let task = {
		let mut split = group.members();
		let member = split.pop().expect("one worker");
		member.run(|| async move {
			let value = std::rc::Rc::new(std::cell::Cell::new(1));
			tokio::task::yield_now().await;
			value.set(value.get() + 1);

			// A nested `!Send` task, which panics outside a local task set.
			let shared = value.clone();
			tokio::task::spawn_local(async move { shared.set(shared.get() + 1) })
				.await
				.expect("local spawn");

			value.get()
		})
	};

	assert_eq!(task.await.expect("local task"), 3);
	group.shutdown().await;
}

/// A factory that panics while building its future takes the task down, not the
/// worker thread: the group keeps running and the next future still starts.
#[tokio::test]
async fn spawner_contains_a_factory_panic() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(1)).expect("bind worker");

	let mut group = workers.split();
	let (panicked, survived) = {
		let mut split = group.members();
		let member = split.pop().expect("one worker");
		let panicked = member.run(|| -> std::future::Pending<()> { panic!("factory") });
		let survived = member.run(|| async { "still here" });
		(panicked, survived)
	};

	assert!(panicked.await.expect_err("factory panic").is_panic());
	assert_eq!(survived.await.expect("worker survived"), "still here");
	group.shutdown().await;
}

/// Aborting the returned handle stops the worker-local future, rather than
/// detaching it to run unreachable until the group stops.
#[tokio::test]
async fn spawner_abort_reaches_the_worker() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(1)).expect("bind worker");

	// Dropped when the future is, so it reports the cancellation from the worker.
	let (dropped, was_dropped) = tokio::sync::oneshot::channel::<()>();
	let (started, has_started) = tokio::sync::oneshot::channel::<()>();

	let mut group = workers.split();
	let task = {
		let mut split = group.members();
		let member = split.pop().expect("one worker");
		member.run(move || async move {
			let _dropped = dropped;
			let _ = started.send(());
			std::future::pending::<()>().await;
		})
	};

	has_started.await.expect("future started");
	task.abort();

	let waited = kio::clock::timeout(std::time::Duration::from_secs(5), was_dropped).await;
	assert!(waited.expect("abort reached the worker").is_err());
	group.shutdown().await;
}

/// The same, but aborting before the factory has even reached its worker. The
/// task is owned from the moment it is spawned, so no handoff window detaches
/// it: a caller that aborts while the handle is still in flight cancels it.
#[tokio::test]
async fn spawner_abort_races_the_handoff() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(1)).expect("bind worker");

	// Dropped with the future, whether or not it was ever polled.
	let (dropped, was_dropped) = tokio::sync::oneshot::channel::<()>();

	let mut group = workers.split();
	let task = {
		let mut split = group.members();
		let member = split.pop().expect("one worker");
		member.run(move || async move {
			let _dropped = dropped;
			std::future::pending::<()>().await;
		})
	};

	// No wait: the closure may still be in the channel, or its handle buffered in
	// the oneshot the forwarding task has yet to read.
	task.abort();

	let waited = kio::clock::timeout(std::time::Duration::from_secs(5), was_dropped).await;
	assert!(waited.expect("abort reached the worker").is_err());
	group.shutdown().await;
}

/// Never splitting them has to release the port too, or a failure between bind
/// and serve strands the group. Dropping is the path `shutdown` is the async
/// alternative to, so both are covered.
#[tokio::test]
async fn dropping_unserved_workers_releases_the_port() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers =
		bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS)).expect("bind workers");
	let addr = workers.local_addr();
	let owned = bound(addr);
	drop(workers);

	assert_eq!(
		sockets::still_open(&owned),
		Default::default(),
		"workers left the port bound"
	);
}

/// The group holds one port, so an ephemeral request resolves to one port that
/// every member joins. A member picking a port of its own would sit
/// unreachable behind an address that reads as bound.
#[tokio::test]
async fn an_ephemeral_port_is_shared_by_the_group() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());

	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS))
		.expect("a group may take an ephemeral port");
	assert_eq!(workers.len(), usize::from(WORKERS));

	let addr = workers.local_addr();
	let owned = bound(addr);
	assert_ne!(addr.port(), 0, "the group reports the port it bound");

	// A plain bind refuses a port any socket holds, so this fails while the
	// group is alive and succeeds once every member has let go.
	moq_tokio::bind::udp(moq_tokio::bind::Udp::new(addr)).expect_err("the group must hold its port");
	workers.shutdown().await;
	assert_eq!(
		sockets::still_open(&owned),
		Default::default(),
		"the group must release its port"
	);
}

/// `SO_REUSEPORT` groups by address and UID, so a second group on a served
/// address would silently join the first, as two relays overlapping in a rolling
/// restart do: the old group's filter keeps steering every packet to the old
/// process while the new one reports ready and serves nothing. The group locks
/// its address for its lifetime, which turns the overlap back into the loud
/// startup failure it is without workers.
#[tokio::test]
async fn an_occupied_port_is_refused() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers =
		bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS)).expect("bind workers");
	let port = workers.local_addr().port();

	let err = bind_workers(listen_config(&cert, &key, port), Default::default(), config(WORKERS))
		.expect_err("a second group must not join the first");
	assert!(
		matches!(err, moq_tokio::Error::WorkerOverlap { .. }),
		"unexpected error: {err}"
	);

	// The lock and the probe must be gone with the group: a second group takes
	// the same address cleanly once the first shuts down.
	workers.shutdown().await;
	let again = bind_workers(listen_config(&cert, &key, port), Default::default(), config(WORKERS))
		.expect("the released address must be bindable again");
	drop(again);
}

/// A dual-stack `[::]` group and a `0.0.0.0` group overlap on IPv4, so both
/// spellings must share one lock: constructing them concurrently under
/// different locks would silently strip the dual-stack group's IPv4 side. The
/// lock has to catch this, not the probe, so the error is asserted exactly.
#[tokio::test]
async fn the_other_wildcard_spelling_is_refused() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let mut v4 = listen_config(&cert, &key, 0);
	v4.bind = Some("0.0.0.0:0".parse().unwrap());
	let workers = bind_workers(v4, Default::default(), config(WORKERS)).expect("bind v4 wildcard workers");
	let port = workers.local_addr().port();

	let mut v6 = listen_config(&cert, &key, port);
	v6.bind = Some(format!("[::]:{port}").parse().unwrap());
	let err = bind_workers(v6, Default::default(), config(WORKERS))
		.expect_err("the overlapping wildcard spelling must be refused");
	assert!(
		matches!(err, moq_tokio::Error::WorkerOverlap { .. }),
		"unexpected error: {err}"
	);

	drop(workers);
}

/// The lock is keyed by port alone, so a group on a *different* address sharing
/// the port is refused too. Deliberate over-exclusion: wildcard and specific
/// addresses overlap in ways a per-address lock cannot serialize, and this
/// failure is loud and names the port, while the failure it prevents was
/// silent traffic loss. Asserted exactly so the lock, not the probe, catches it
/// (the probe would let two specific addresses coexist).
#[tokio::test]
async fn a_shared_port_is_refused_across_addresses() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers =
		bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS)).expect("bind workers");
	let port = workers.local_addr().port();

	// A distinct loopback address: no bind conflict with 127.0.0.1, only the
	// shared port.
	let mut other = listen_config(&cert, &key, port);
	other.bind = Some(format!("127.0.0.2:{port}").parse().unwrap());
	let err = bind_workers(other, Default::default(), config(WORKERS))
		.expect_err("a second group sharing the port must be refused");
	assert!(
		matches!(err, moq_tokio::Error::WorkerOverlap { .. }),
		"unexpected error: {err}"
	);

	drop(workers);
}

/// The lifetime lock only excludes groups that take it, so a reuseport member
/// bound by something else entirely, a relay predating the lock or an unrelated
/// same-UID process, is caught by the first member's plain-bind probe instead:
/// a plain bind refuses a port any socket holds, reuseport or not.
#[tokio::test]
async fn a_foreign_reuseport_group_is_refused() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());

	// A reuseport socket bound outside any worker group, holding no lock.
	let foreign = moq_tokio::bind::udp(moq_tokio::bind::Udp::new("127.0.0.1:0".parse().unwrap()).with_reuse_port(true))
		.expect("bind foreign reuseport socket");
	let port = foreign.local_addr().expect("local addr").port();

	bind_workers(listen_config(&cert, &key, port), Default::default(), config(WORKERS))
		.expect_err("a group must not join a foreign reuseport member");
}

/// The steering filter picks a member with one byte of the connection ID, so a
/// group past 256 has members it could never name. Refused at bind rather than
/// panicking later, when the first server-issued connection ID has no stride
/// left to spend.
#[tokio::test]
async fn an_unaddressable_group_is_refused() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());

	let err = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(257))
		.expect_err("a group larger than the prefix can name");
	assert!(
		matches!(err, moq_tokio::Error::WorkerCount { count: 257, max: 256 }),
		"unexpected error: {err}"
	);
}

/// Generated certificates are minted once and shared by the whole worker group.
#[tokio::test]
async fn generated_certificates_are_shared() {
	let _ = rind_rustls::default_provider().install_default();
	let mut listen = moq_tokio::listen::Config::default();
	listen.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tls.generate = vec!["localhost".to_string()];
	let workers =
		bind_workers(listen, Default::default(), config(WORKERS)).expect("one generated identity for all workers");
	let expected = workers.certificates().fingerprints();
	assert_eq!(expected.len(), 1);
	let mut group = workers.split();
	let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
	for member in group.members() {
		let send = send.clone();
		member.serve(|server| async move {
			send.send(server.certificates().fingerprints()).unwrap();
			std::future::pending::<()>().await;
		});
	}
	drop(send);
	for _ in 0..WORKERS {
		assert_eq!(recv.recv().await.unwrap(), expected);
	}
	group.shutdown().await;
}

/// Dropping a server handle cannot take its socket out of the reuseport group.
///
/// The group retains every socket until serving has stopped, so the survivors
/// keep the steering their connection IDs were issued against. Without the
/// retainer, dropping one server would close its socket and the kernel would
/// move the last socket into the vacated slot, misrouting live sessions on a
/// worker that never failed.
#[tokio::test]
async fn dropping_a_server_keeps_its_socket() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(2)).expect("bind workers");
	let addr = workers.local_addr();
	let port = addr.port();
	// A stranger on the same port but another address must not be counted.
	let _stranger = UdpSocket::bind(("127.0.0.2", port)).expect("bind stranger");
	let mut group = workers.split();
	let sockets = bound(addr);
	assert!(sockets.len() >= 2, "every member holds at least one socket");
	assert_eq!(group.local_addr().port(), port);

	let mut members = group.members();
	assert_eq!(members.len(), 2);

	// An unused handle: never served, just dropped.
	let dropped = members.pop().expect("two members");
	drop(dropped);

	assert_eq!(
		bound(addr),
		sockets,
		"dropping a server must not lose its socket while the group lives"
	);

	// The survivor still owns its address, and the port is still held.
	// `members` is in index order and `pop` takes the last, so this drops
	// member 1 and keeps member 0.
	let member = members.pop().expect("one member");
	assert_eq!(member.index(), 0);
	drop(member);
	assert_eq!(bound(addr), sockets, "the retainer outlives both handles");

	group.shutdown().await;
	assert!(
		sockets::still_open(&sockets).is_empty(),
		"stopping the group releases every socket"
	);
}

/// One serving member ending, whether it completes, is cancelled, or panics, ends
/// serving for the whole group, and its outcome still reaches its own handle.
///
/// The group owns termination: the first member to return stops its siblings
/// and the threads join, rather than leaving a resized reuseport group behind.
#[tokio::test]
async fn an_ending_member_stops_its_siblings() {
	#[derive(Clone, Copy, Debug)]
	enum End {
		Complete,
		Cancel,
		Panic,
	}

	let _ = rind_rustls::default_provider().install_default();
	const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

	for end in [End::Complete, End::Cancel, End::Panic] {
		let dir = tempfile::tempdir().expect("tempdir");
		let (cert, key) = certificate(dir.path());
		let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(2)).expect("bind workers");
		let addr = workers.local_addr();
		let owned = bound(addr);
		let mut group = workers.split();
		let mut members = group.members();
		assert_eq!(members.len(), 2);

		// The sibling signals once its serving future is running, so the ending
		// member cannot win the race before it has started.
		let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
		let sibling = members.pop().expect("sibling").serve(|server| async move {
			let _listener = server.listen().await.expect("bind stream listeners");
			let _ = started_tx.send(());
			std::future::pending::<()>().await;
		});
		let ending = members.pop().expect("ending member").serve(move |server| async move {
			let _listener = server.listen().await.expect("bind stream listeners");
			started_rx.await.expect("sibling started");
			match end {
				End::Complete => "done",
				End::Cancel => std::future::pending().await,
				End::Panic => panic!("serving panicked"),
			}
		});
		// Spawners are borrows; ending them lets the group shut down below.
		drop(members);

		match end {
			End::Complete => assert_eq!(
				kio::clock::timeout(WAIT, ending)
					.await
					.expect("completing member hangs")
					.expect("completing member failed"),
				"done"
			),
			End::Cancel => {
				ending.abort();
				let _ = kio::clock::timeout(WAIT, ending)
					.await
					.expect("an aborted member must not hang");
			}
			End::Panic => {
				let err = kio::clock::timeout(WAIT, ending)
					.await
					.expect("a panicking member must not hang")
					.expect_err("a panic must reach its handle");
				assert!(err.is_panic(), "expected a panic, got cancellation");
			}
		}
		kio::clock::timeout(WAIT, group.finished())
			.await
			.unwrap_or_else(|_| panic!("{end:?} must end the group"));
		let _ = kio::clock::timeout(WAIT, sibling)
			.await
			.unwrap_or_else(|_| panic!("{end:?}: a stopped sibling must not hang"));

		group.shutdown().await;
		assert!(
			sockets::still_open(&owned).is_empty(),
			"{end:?}: the group must release its port"
		);
	}
}

/// Explicit shutdown with work in flight stops every worker and joins.
#[tokio::test]
async fn shutdown_with_work_in_flight_joins() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(2)).expect("bind workers");
	let addr = workers.local_addr();
	let owned = bound(addr);
	let mut group = workers.split();
	let mut tasks = Vec::new();
	for member in group.members() {
		tasks.push(member.serve(|server| async move {
			let _listener = server.listen().await.expect("bind stream listeners");
			std::future::pending::<()>().await;
		}));
	}

	group.shutdown().await;
	for task in tasks {
		let _ = kio::clock::timeout(std::time::Duration::from_secs(10), task)
			.await
			.expect("shutdown must stop every member");
	}

	assert_eq!(
		sockets::still_open(&owned),
		Default::default(),
		"shutdown must release the port"
	);
}

/// Dropping the owner with work in flight stops every worker without joining
/// the calling thread.
#[tokio::test]
async fn dropping_the_group_with_work_in_flight_stops() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(2)).expect("bind workers");
	let addr = workers.local_addr();
	let owned = bound(addr);
	let mut group = workers.split();
	let mut tasks = Vec::new();
	{
		let mut members = group.members();
		for member in members.drain(..) {
			tasks.push(member.serve(|server| async move {
				let _listener = server.listen().await.expect("bind stream listeners");
				std::future::pending::<()>().await;
			}));
		}
	}

	drop(group);
	for task in tasks {
		let _ = kio::clock::timeout(std::time::Duration::from_secs(10), task)
			.await
			.expect("dropping the group must stop every member");
	}

	assert!(
		sockets::still_open(&owned).is_empty(),
		"dropping the group must release the port"
	);
}

/// Every member's next fresh handshake uses the fingerprint exposed by the group.
#[cfg(feature = "watch")]
#[tokio::test]
async fn rotated_identity_reaches_every_worker() {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	let workers = bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS)).unwrap();
	let addr = workers.local_addr();
	let certificates = workers.certificates();
	let before = certificates.fingerprints();
	let mut group = workers.split();
	let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
	for member in group.members() {
		let index = member.index();
		let send = send.clone();
		member.serve(move |server| async move {
			let certificates = server.certificates();
			let mut listener = server.listen().await.unwrap();
			while let Ok(request) = listener.accept().await {
				let send = send.clone();
				let certificates = certificates.clone();
				tokio::spawn(async move {
					let session = request.ok().await.unwrap();
					send.send((index, certificates.fingerprints())).unwrap();
					let _ = session.closed().await;
				});
			}
		});
	}
	drop(send);
	let probe = async {
		for rotated in [false, true] {
			let expected = if rotated {
				let replacement = tempfile::tempdir().unwrap();
				let (new_cert, new_key) = certificate(replacement.path());
				std::fs::rename(new_cert, &cert).unwrap();
				std::fs::rename(new_key, &key).unwrap();
				loop {
					let current = certificates.fingerprints();
					if current != before {
						break current;
					}
					tokio::task::yield_now().await;
				}
			} else {
				before.clone()
			};
			let mut seen = std::collections::HashSet::new();
			while seen.len() < usize::from(WORKERS) {
				// Fresh client endpoints make independent handshakes, without session resumption.
				let mut config = moq_tokio::connect::Config::default();
				config.tls.fingerprint = expected.clone();
				config.websocket.enabled = Some(false);
				let client = config.init(Default::default()).unwrap().with_reconnect(false);
				let url: url::Url = format!("https://{addr}/").parse().unwrap();
				let session = client
					.connect(url)
					.await
					.expect("handshake must match the shared fingerprint");
				let (worker, served) = recv.recv().await.unwrap();
				assert_eq!(served, expected, "worker {worker}");
				seen.insert(worker);
				drop(session);
			}
		}
	};
	let result = kio::clock::timeout(std::time::Duration::from_secs(10), probe).await;
	group.shutdown().await;
	result.expect("every worker must serve both snapshots");
}

/// Both shutdowns join on tokio's blocking pool, which a caller outside any runtime
/// reaches through moq-tokio's fallback.
#[test]
fn shutting_down_outside_a_runtime_joins_the_workers() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());

	let workers =
		bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS)).expect("bind workers");
	let owned = bound(workers.local_addr());
	pollster::block_on(workers.shutdown());
	assert_eq!(
		sockets::still_open(&owned),
		Default::default(),
		"the workers left the port bound"
	);

	let workers =
		bind_workers(listen_config(&cert, &key, 0), Default::default(), config(WORKERS)).expect("bind workers");
	let owned = bound(workers.local_addr());
	pollster::block_on(workers.split().shutdown());
	assert_eq!(
		sockets::still_open(&owned),
		Default::default(),
		"the group left the port bound"
	);
}

/// A group whose member was taken before it was served would leave that member's
/// share of the port to nobody, so serving it is refused.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_group_missing_a_member_is_refused() {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	for taken in [1, 2] {
		let mut group =
			kuic_sock::shard::bind("127.0.0.1:0".parse().unwrap(), std::num::NonZeroU16::new(2).unwrap()).unwrap();
		for _ in 0..taken {
			group.member().unwrap().expect("a member");
		}
		let mut server = moq_tokio::server::Config::default();
		server.listen = listen_config(&cert, &key, 0);
		Workers::from_group(server, group, false).expect_err("served a group missing a member");
	}
}
/// Each worker builds its generator from the embedder's `listen.cids` with its own index and
/// the group's shard, one generation or two, and every ID it issues names that shard, so the
/// steering filter delivers each session's short headers to the worker that owns it.
#[tokio::test]
async fn each_worker_builds_its_ids_from_the_embedders_generator() {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());

	for handoff in [false, true] {
		let generations = if handoff { 2 } else { 1 };
		let mut group = kuic_sock::shard::Config::new(
			"127.0.0.1:0".parse().unwrap(),
			std::num::NonZeroU16::new(WORKERS).unwrap(),
		);
		group.handoff = handoff;
		let group = group.bind().unwrap();

		let recorder = crate::cids::Recorder::default();
		let mut server = moq_tokio::server::Config::default();
		server.listen = listen_config(&cert, &key, 0);
		server.listen.cids = Some(recorder.cids());
		let workers = Workers::from_group(server, group, false).unwrap();
		let addr = workers.local_addr();
		let fingerprints = workers.certificates().fingerprints();
		let mut group = workers.split();
		for member in group.members() {
			member.serve(|server| async move {
				let mut listener = server.listen().await.unwrap();
				while let Ok(request) = listener.accept().await {
					tokio::spawn(async move {
						let _session = request.ok().await.unwrap();
						std::future::pending::<()>().await;
					});
				}
			});
		}

		let mut built = recorder.built();
		built.sort_by_key(|built| built.worker);
		assert_eq!(built.len(), usize::from(WORKERS), "one generator per worker");
		for (worker, built) in (0..WORKERS).zip(&built) {
			let shard = built.shard.as_ref().expect("a relay-bound member names its shard");
			assert_eq!(built.worker, worker);
			assert_eq!(shard.index(), worker, "the first generation serves the first slots");
			assert_eq!(shard.count(), WORKERS * generations);
			assert_eq!(shard.generations(), generations);
		}

		// Each dial's session runs on short headers once the handshake is done, so one steered
		// to a worker that never issued its ID would stall or be reset.
		let mut connect = moq_tokio::connect::Config::default();
		connect.tls.fingerprint = fingerprints;
		connect.websocket.enabled = Some(false);
		let mut sessions = Vec::new();
		for _ in 0..8 {
			let client = connect.clone().init(Default::default()).unwrap().with_reconnect(false);
			let url: url::Url = format!("https://{addr}/").parse().unwrap();
			let session = kio::clock::timeout(std::time::Duration::from_secs(10), client.connect(url))
				.await
				.expect("connect timeout")
				.expect("connect");
			sessions.push(session);
		}

		let mut issued = 0;
		for built in &built {
			let shard = built.shard.as_ref().unwrap();
			for cid in built.issued() {
				assert_eq!(
					u16::from(cid[0]) % shard.count(),
					shard.index(),
					"worker {} issued an ID naming another shard",
					built.worker
				);
				issued += 1;
			}
		}
		assert!(
			issued >= sessions.len(),
			"only {issued} IDs issued for {} sessions",
			sessions.len()
		);
		group.shutdown().await;
	}
}

/// Sockets the caller bound and steers are served by one worker each, whose generator is
/// built with its position and no shard, and stay bound until the group is gone.
#[tokio::test]
async fn external_sockets_are_served_one_per_worker() {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());

	let mut steered = kuic_sock::shard::bind(
		"127.0.0.1:0".parse().unwrap(),
		std::num::NonZeroU16::new(WORKERS).unwrap(),
	)
	.unwrap();
	let addr = steered.addr();
	let (mut sockets, mut shards) = (Vec::new(), Vec::new());
	while let Some(member) = steered.member().unwrap() {
		shards.push(member.shard());
		sockets.push(member.into_inner());
	}
	drop(steered);
	let built = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	let record = built.clone();
	let cids = moq_tokio::quic::Cids::new(move |worker, shard| {
		record.lock().unwrap().push((worker, shard));
		let shard = &shards[usize::from(worker)];
		let mut cids = moq_tokio::quic::RandomConnectionIdGenerator::default();
		cids.set_shard(shard.index(), shard.count(), shard.handoff());
		std::sync::Arc::new(cids)
	});

	let external = worker::External::new(sockets, cids).unwrap();
	assert_eq!(external.count().get(), WORKERS);
	let mut server = moq_tokio::server::Config::default();
	server.listen = listen_config(&cert, &key, 0);
	server.listen.bind = None;
	let workers = worker::ExternalWorkers::from_external(server, external, false).unwrap();
	assert_eq!(workers.local_addr(), addr);
	let owned = bound(addr);
	let fingerprints = workers.certificates().fingerprints();
	let mut group: worker::ExternalGroup = workers.split();
	for member in group.members() {
		member.serve(|server| async move {
			let mut listener = server.listen().await.unwrap();
			while let Ok(request) = listener.accept().await {
				tokio::spawn(async move {
					let _session = request.ok().await.unwrap();
					std::future::pending::<()>().await;
				});
			}
		});
	}
	let expected: Vec<_> = (0..WORKERS).map(|worker| (worker, None)).collect();
	assert_eq!(*built.lock().unwrap(), expected);

	let mut connect = moq_tokio::connect::Config::default();
	connect.tls.fingerprint = fingerprints;
	connect.websocket.enabled = Some(false);
	let mut sessions = Vec::new();
	for _ in 0..8 {
		let client = connect.clone().init(Default::default()).unwrap().with_reconnect(false);
		let url: url::Url = format!("https://{addr}/").parse().unwrap();
		let session = kio::clock::timeout(std::time::Duration::from_secs(10), client.connect(url))
			.await
			.expect("connect timeout")
			.expect("connect");
		sessions.push(session);
	}
	group.shutdown().await;
	assert_eq!(
		sockets::still_open(&owned),
		Default::default(),
		"the port is still bound"
	);
}

/// Sockets that could not serve one port, and generators that could not steer to them, are
/// refused before any worker starts.
#[tokio::test]
async fn unservable_external_sockets_are_refused() {
	let _ = rind_rustls::default_provider().install_default();
	let socket = || UdpSocket::bind("127.0.0.1:0").unwrap();
	let recorder = crate::cids::Recorder::default();
	let refused = |sockets, cids| {
		let err = worker::External::new(sockets, cids).expect_err("refused");
		assert!(matches!(err, moq_tokio::Error::ExternalSockets(_)), "{err}");
	};
	refused(Vec::new(), recorder.cids());
	refused(vec![socket(), socket()], recorder.cids());

	let shared: std::sync::Arc<dyn moq_tokio::quic::CidGenerator> =
		std::sync::Arc::new(moq_tokio::quic::RandomConnectionIdGenerator::default());
	let lone = socket();
	let twice = vec![lone.try_clone().unwrap(), lone.try_clone().unwrap()];
	refused(twice, shared.clone().into());
	let external = worker::External::new(vec![lone], shared.into()).expect("one socket needs no more");

	// The sockets come with their generators, and a lone socket is no group's.
	let mut server = moq_tokio::server::Config::default();
	server.listen.tls.generate = vec!["localhost".into()];
	server.listen.cids = Some(recorder.cids());
	worker::ExternalWorkers::from_external(server, external, false).expect_err("two sources of generators");
	let mut server = moq_tokio::server::Config::default();
	server.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	server.listen.tls.generate = vec!["localhost".into()];
	server.udp = Some(socket());
	Workers::bind(server, config(1)).expect_err("a group serves no lone socket");
}
