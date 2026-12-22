//! `moq import rtsp` over a real relay: every RTSP session is its own broadcast under a fresh
//! identity, so a camera whose RTP time restarts never splices onto the broadcast before it.

use std::process::Stdio;
use std::time::Duration;

use moq_rtsp::fake::{self, Media, Server};
use tokio::process::Child;

const TIMEOUT: Duration = Duration::from_secs(10);
/// 30 fps at the RTP video clock.
const FRAME: u32 = 3000;

/// Await `step` while `moq` runs, failing as soon as it exits.
async fn running<T>(child: &mut Child, what: &str, step: impl Future<Output = T>) -> T {
	tokio::select! {
		out = step => out,
		status = child.wait() => panic!("moq exited with {} before {what}", status.expect("wait for moq")),
		_ = kio::clock::sleep(TIMEOUT) => panic!("{what} timed out"),
	}
}

/// The importer's stderr, in a file so that a failure anywhere in the test can print all of it.
struct Log(tempfile::NamedTempFile);

impl Log {
	fn read(&self) -> String {
		std::fs::read_to_string(self.0.path()).expect("read the importer's stderr")
	}
}

impl Drop for Log {
	fn drop(&mut self) {
		if std::thread::panicking() {
			eprintln!("importer stderr:\n{}", self.read());
		}
	}
}

/// Start `moq import rtsp`, publishing `camera` from `rtsp` to the relay at `url`.
fn import(url: &str, fingerprint: &str, rtsp: &str, log: &Log) -> Child {
	let mut command = super::moq();
	// The guards on the host clock are for tests, not the binaries they run.
	command.env_remove("KIO_DENY_HOST_TIMERS");
	command.env_remove("KIO_DENY_HOST_WALL");
	// A `MOQ_*` variable in the developer's shell must not reconfigure the child.
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(name);
		}
	}
	command
		.args([
			"--connect",
			url,
			"--connect-tls-fingerprint",
			fingerprint,
			"--broadcast",
			"camera",
			"import",
			"rtsp",
			"--connect",
			rtsp,
		])
		// The publisher logs why a subscription ended only at debug.
		.env("RUST_LOG", "info,moq_net::lite::publisher=debug")
		.env("NO_COLOR", "1")
		.stderr(Stdio::from(log.0.reopen().expect("open the importer's stderr")))
		.kill_on_drop(true)
		.spawn()
		.expect("spawn moq")
}

/// Advance both tracks at live pace so the importer can release its startup hold.
async fn start(session: &mut fake::Session, rtptime: u32, audio: &[u8]) {
	session.video(0, rtptime, &[fake::H264_IDR]).await;
	session.aac(1, rtptime, audio).await;
	let now = kio::clock::wall().saturating_duration_since(kio::clock::Wall::UNIX_EPOCH);
	// Q32.32 seconds since 1900, which is 2,208,988,800 s before the Unix epoch.
	let ntp = ((now.as_secs() + 2_208_988_800) << 32) | ((u64::from(now.subsec_nanos()) << 32) / 1_000_000_000);
	for track in 0..2 {
		session.report(track, rtptime, ntp).await;
	}
	kio::clock::sleep(Duration::from_millis(300)).await;
	session.video(0, rtptime + 9 * FRAME, &[fake::H264_SLICE]).await;
	session.aac(1, rtptime + 14 * 1024, audio).await;
}

/// Wait for `camera` to be announced, then read its first catalog and video group.
async fn next_broadcast(
	child: &mut Child,
	consumer: &moq_net::origin::Consumer,
	announced: &mut moq_net::origin::Routes,
) -> hang::catalog::Consumer {
	loop {
		match running(child, "the announce", announced.next())
			.await
			.expect("origin closed")
		{
			moq_net::origin::RouteEvent {
				kind: moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Restart,
				..
			} => break,
			moq_net::origin::RouteEvent {
				kind:
					moq_net::origin::RouteKind::End
					| moq_net::origin::RouteKind::Offline
					| moq_net::origin::RouteKind::Update,
				..
			} => {}
			other => panic!("unexpected route event {other:?}"),
		}
	}
	let broadcast = running(child, "the broadcast", consumer.request("camera", None))
		.await
		.expect("announced broadcast resolves");
	let mut catalogs = running(
		child,
		"the catalog",
		hang::catalog::Catalog::<()>::subscribe(&broadcast),
	)
	.await
	.expect("subscribe to the catalog");
	let catalog = running(child, "the first catalog", catalogs.next())
		.await
		.expect("catalog read")
		.expect("a catalog")
		.value;
	assert_eq!(
		catalog.video.renditions.len(),
		1,
		"a fresh catalog with the session's video"
	);
	assert_eq!(
		catalog.audio.renditions.len(),
		1,
		"a fresh catalog with the session's audio"
	);

	let name = catalog.video.renditions.keys().next().unwrap();
	let mut track = running(child, "the video", broadcast.track(name).unwrap().subscribe(None))
		.await
		.expect("subscribe to the video");
	running(child, "the first group", track.recv_group())
		.await
		.expect("video group")
		.expect("the broadcast starts on a keyframe");
	catalogs
}

/// The first broadcast ends cleanly rather than vanishing: its catalog finishes.
async fn finished(child: &mut Child, mut catalogs: hang::catalog::Consumer) {
	loop {
		match running(child, "the catalog to finish", catalogs.next()).await {
			Ok(Some(_)) => {}
			Ok(None) => return,
			Err(err) => panic!("the catalog ends with {err} instead of finishing"),
		}
	}
}

#[tokio::test]
async fn every_rtsp_session_is_a_fresh_broadcast() {
	kio::clock::host_time(); // a real relay and `moq` process, timed on the host's wall clock
	moq_tokio::crypto::install_default();
	let fixture = moq_relay::test_relay().await.expect("test relay");
	let ready = fixture.relay.ready();
	tokio::spawn(fixture.relay.run());
	ready.wait().await.expect("relay ready");

	let server = Server::bind(vec![Media::H264 { sprop: true }, Media::Aac]).await;
	let log = Log(tempfile::NamedTempFile::new().expect("create the importer's stderr"));
	let mut child = import(fixture.url.as_str(), &fixture.fingerprint, server.url().as_str(), &log);

	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announced = consumer.routes();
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

	// The first session, whose RTP clock then resets mid-stream. Each prints its name, so a
	// failure says which one it was in.
	eprintln!("first session");
	let mut session = running(&mut child, "the first PLAY", server.accept(90_000)).await;
	start(&mut session, 90_000, b"first").await;
	let catalogs = next_broadcast(&mut child, &consumer, &mut announced).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	finished(&mut child, catalogs).await;

	// The jump ends the run, and the import redials: a new session from RTP time zero.
	eprintln!("second session, after the RTP clock reset");
	let mut session = running(&mut child, "the second PLAY", server.accept(0)).await;
	start(&mut session, 0, b"second").await;
	let catalogs = next_broadcast(&mut child, &consumer, &mut announced).await;

	// The camera restarts: the session ends, and the import reconnects after its backoff.
	session.close().await;
	finished(&mut child, catalogs).await;
	eprintln!("third session, after the camera restarted");
	let mut session = running(&mut child, "the third PLAY", server.accept(0)).await;
	start(&mut session, 0, b"third").await;
	next_broadcast(&mut child, &consumer, &mut announced).await;

	child.kill().await.expect("kill moq");
	let log = log.read();
	let mut identities: Vec<&str> = log
		.lines()
		.filter(|line| line.contains("publishing RTSP broadcast"))
		.filter_map(|line| line.split("identity=").nth(1))
		.map(|rest| rest.split_whitespace().next().unwrap())
		.collect();
	assert_eq!(identities.len(), 3, "one broadcast per session:\n{log}");
	identities.sort_unstable();
	identities.dedup();
	assert_eq!(identities.len(), 3, "every session mints its own identity:\n{log}");
}
