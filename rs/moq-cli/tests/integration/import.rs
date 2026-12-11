//! `moq import` over a real relay: at stdin EOF the process finishes its tracks and
//! exits, and a subscriber sees the catalog finish rather than the publisher vanish.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Child;

const TIMEOUT: Duration = Duration::from_secs(10);
/// How long a finished import stays up: long enough for a subscriber to request its media
/// after reading the final catalog. A test interrupts it once it has what it waited for.
const LINGER: &str = "5s";
const BBB: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");

/// Await `step` while `moq` still holds stdin open, failing as soon as the process exits.
///
/// Until stdin ends, an exit is the publisher failing, so report its status rather than
/// waiting out `TIMEOUT` and blaming the step.
async fn running<T>(child: &mut Child, what: &str, step: impl Future<Output = T>) -> T {
	tokio::select! {
		out = step => out,
		status = child.wait() => panic!("moq exited with {} before {what}", status.expect("wait for moq")),
		_ = kio::clock::sleep(TIMEOUT) => panic!("{what} timed out"),
	}
}

/// End the linger the way an operator does, once the test has what it waited for, and expect
/// a clean exit: waiting the linger out proves nothing more and costs its whole length.
async fn interrupt(child: &mut Child) {
	let pid = child.id().expect("moq still running") as libc::pid_t;
	// SAFETY: `kill` has no memory-safety preconditions; the pid is our unreaped child.
	assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0, "failed to signal moq");
	let status = kio::clock::timeout(TIMEOUT, child.wait())
		.await
		.expect("moq never exited")
		.expect("wait for moq");
	assert!(status.success(), "moq exited with {status}");
}

/// Start `moq import ts`, publishing `demo` from stdin to the relay at `url`.
fn import(url: &str, fingerprint: &str) -> Child {
	import_as(url, fingerprint, &[], "demo")
}

/// Start `moq <global> import ts`, publishing `name` from stdin to the relay at `url`.
fn import_as(url: &str, fingerprint: &str, global: &[&str], name: &str) -> Child {
	let mut command =
		tokio::process::Command::new(std::env::var_os("CARGO_BIN_EXE_moq").expect("cargo sets CARGO_BIN_EXE_moq"));
	// The guard on host timers is for tests, not the binaries they run.
	command.env_remove("KIO_DENY_HOST_TIMERS");
	// A `MOQ_*` variable in the developer's shell must not reconfigure the child.
	for (var, _) in std::env::vars_os() {
		if var.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(var);
		}
	}
	command
		.args([
			"--connect",
			url,
			"--connect-tls-fingerprint",
			fingerprint,
			"--broadcast",
			name,
		])
		.args(global)
		.args(["import", "--linger", LINGER, "ts"])
		.stdin(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.expect("spawn moq")
}

#[tokio::test]
async fn import_delivers_the_catalog_finish_at_eof() {
	moq_tokio::crypto::install_default();
	let fixture = moq_relay::test_relay().await.expect("test relay");
	let ready = fixture.relay.ready();
	tokio::spawn(fixture.relay.run());
	ready.wait().await.expect("relay ready");

	let mut child = import(fixture.url.as_str(), &fixture.fingerprint);
	let mut stdin = child.stdin.take().expect("stdin");
	stdin.write_all(BBB).await.expect("write stdin");

	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announced = consumer.announced();
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	let _connection = config
		.init(Default::default())
		.expect("client")
		.with_subscriber(origin)
		.with_reconnect(false)
		.connect(fixture.url.clone())
		.await
		.expect("subscriber connects");

	let event = running(&mut child, "the announce", announced.next())
		.await
		.expect("origin closed");
	let moq_net::announce::Event::Present(announce) = event else {
		panic!("the first announce event is {event:?}, not a start");
	};
	assert_eq!(announce.prefix.as_str(), "demo");
	let broadcast = running(&mut child, "the broadcast", consumer.request("demo", None))
		.await
		.expect("announced broadcast resolves");
	let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast)
		.await
		.expect("subscribe to the catalog");

	// The relay is serving the catalog before stdin ends, so the finish is queued on a
	// live subscription when the process exits.
	running(&mut child, "the first catalog", catalogs.next())
		.await
		.expect("catalog read")
		.expect("a catalog");

	drop(stdin);
	loop {
		match kio::clock::timeout(TIMEOUT, catalogs.next())
			.await
			.expect("the catalog never ended")
		{
			Ok(Some(_)) => {}
			Ok(None) => break,
			Err(err) => panic!("the catalog ends with {err} instead of finishing"),
		}
	}
	interrupt(&mut child).await;
}

/// About one second of CBR HEVC and Opus: shorter than the two-second mux-rate window, so
/// the import ends before it records a rate.
const SHORT: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts")
	.split_at(256 * 188)
	.0;

/// A subscriber already waiting when a short import ends still receives its media: the
/// import keeps its tracks servable for the linger after EOF.
#[tokio::test]
async fn a_short_import_drains_its_media_to_a_waiting_subscriber() {
	moq_tokio::crypto::install_default();
	let fixture = moq_relay::test_relay().await.expect("test relay");
	let ready = fixture.relay.ready();
	tokio::spawn(fixture.relay.run());
	ready.wait().await.expect("relay ready");

	let mut child = import(fixture.url.as_str(), &fixture.fingerprint);
	let mut stdin = child.stdin.take().expect("stdin");

	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announced = consumer.announced();
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	let _connection = config
		.init(Default::default())
		.expect("client")
		.with_subscriber(origin)
		.with_reconnect(false)
		.connect(fixture.url.clone())
		.await
		.expect("subscriber connects");

	stdin.write_all(SHORT).await.expect("write stdin");
	drop(stdin);

	running(&mut child, "the announce", announced.next())
		.await
		.expect("origin closed");
	let broadcast = running(&mut child, "the broadcast", consumer.request("demo", None))
		.await
		.expect("announced broadcast resolves");
	let mut catalogs = running(
		&mut child,
		"the catalog subscription",
		hang::catalog::Catalog::<()>::subscribe(&broadcast),
	)
	.await
	.expect("subscribe to the catalog");

	let catalog = kio::clock::timeout(TIMEOUT, catalogs.next())
		.await
		.expect("no catalog")
		.expect("catalog read")
		.expect("the import released its catalog")
		.value;
	let name = catalog
		.video
		.renditions
		.keys()
		.next()
		.expect("a video rendition")
		.clone();
	let mut track = kio::clock::timeout(TIMEOUT, broadcast.track(&name).expect("track").subscribe(None))
		.await
		.expect("the video subscription timed out")
		.expect("subscribe to the video");
	let mut frames = 0;
	while let Some(mut group) = kio::clock::timeout(TIMEOUT, track.recv_group())
		.await
		.expect("the video never ended")
		.expect("video group")
	{
		while group.read_frame().await.expect("video frame").is_some() {
			frames += 1;
		}
	}
	assert!(frames > 0, "the subscriber received no video");
	interrupt(&mut child).await;
}
