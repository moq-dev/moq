//! Listening imports and exports drain accepted sessions on SIGTERM, and what each command
//! says about a broadcast nobody announced.
#![cfg(unix)]

use std::{process::Stdio, task::Poll, time::Duration};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Child;

const TIMEOUT: Duration = Duration::from_secs(10);

struct Listening {
	child: Child,
	// Child::wait closes its own stdin; keep this writer open to expose blocked reads.
	_stdin: tokio::process::ChildStdin,
	url: url::Url,
	errors: tokio::task::JoinHandle<String>,
	_directory: tempfile::TempDir,
}

async fn listen(stage: &str, flags: &[&str], stage_flags: &[&str]) -> Listening {
	let directory = tempfile::tempdir().unwrap();
	let socket = directory.path().join("moq.sock");
	let mut command = super::moq();
	// The guards on the host clock are for tests, not the binaries they run.
	command.env_remove("KIO_DENY_HOST_TIMERS");
	command.env_remove("KIO_DENY_HOST_WALL");
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(name);
		}
	}
	let mut child = command
		.args([
			"--listen-unix-bind",
			socket.to_str().unwrap(),
			"--auth-public",
			"",
			"--broadcast",
			"demo.hang",
		])
		.args(flags)
		.arg(stage)
		.args(stage_flags)
		.arg("ts")
		.env("RUST_LOG", "info")
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	let stdin = child.stdin.take().unwrap();
	let mut stderr = BufReader::new(child.stderr.take().unwrap());
	kio::clock::timeout(TIMEOUT, async {
		let mut output = String::new();
		loop {
			let mut line = String::new();
			assert_ne!(
				stderr.read_line(&mut line).await.unwrap(),
				0,
				"moq stopped before listening: {output}"
			);
			output.push_str(&line);
			if line.contains("listening (unix)") {
				break;
			}
		}
	})
	.await
	.expect("listener never bound");
	let errors = tokio::spawn(async move {
		let mut output = String::new();
		stderr.read_to_string(&mut output).await.unwrap();
		output
	});
	Listening {
		child,
		_stdin: stdin,
		url: format!("unix://{}", socket.display()).parse().unwrap(),
		errors,
		_directory: directory,
	}
}

impl Listening {
	fn signal(&self) {
		let pid = self.child.id().unwrap() as libc::pid_t;
		// SAFETY: this is our live child and kill has no memory-safety preconditions.
		assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
	}

	async fn stopped(mut self) -> String {
		let status = kio::clock::timeout(TIMEOUT, self.child.wait())
			.await
			.expect("listening CLI did not stop after its sessions left")
			.unwrap();
		let errors = self.errors.await.unwrap();
		assert!(status.success(), "CLI exited with {status}: {errors}");
		errors
	}
}

async fn connects(listening: &Listening, stage: &str) -> (moq_tokio::Connection, moq_net::origin::Consumer) {
	moq_tokio::crypto::install_default();
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume().with_hidden(true);
	let client = moq_tokio::connect::Config::default()
		.init(Default::default())
		.unwrap()
		.with_reconnect(false);
	let client = if stage == "import" {
		client.with_subscriber(origin)
	} else {
		client.with_publisher(origin)
	};
	let connection = kio::clock::timeout(TIMEOUT, client.connect(listening.url.clone()))
		.await
		.unwrap()
		.unwrap();
	(connection, consumer)
}

async fn drains(stage: &str) -> String {
	let listening = listen(stage, &[], &[]).await;
	let (connection, _origin) = connects(&listening, stage).await;
	let draining = connection.draining().unwrap();
	listening.signal();
	let goaway = kio::clock::timeout(TIMEOUT, kio::wait(|waiter| draining.poll(waiter)))
		.await
		.expect("no GOAWAY after SIGTERM")
		.expect("CLI closed the session without GOAWAY");
	assert_eq!(goaway.uri(), "");
	connection.closed().await.unwrap();
	listening.stopped().await
}

#[tokio::test]
async fn listening_import_drains_viewers_on_sigterm() {
	drains("import").await;
}

#[tokio::test]
async fn listening_export_drains_publishers_on_sigterm() {
	// Nothing was dialed, so no peer was ever expected to announce the broadcast.
	let errors = drains("export").await;
	assert!(!errors.contains("not announced"), "{errors}");
}

/// A viewer publishing the feedback the catalog solicits stays connected, though a stdin import
/// never reads it: the grant covers it, and a viewer publishing outside its grant closes. It is
/// shared with no other session, where it could fall outside that session's own grant.
#[tokio::test]
async fn listening_import_accepts_the_feedback_it_solicits() {
	let listening = listen("import", &[], &["--echo-path", "viewers"]).await;
	moq_tokio::crypto::install_default();
	let origin = moq_tokio::origin::spawn();
	let feedback = origin
		.route("viewers/alice.echo", moq_net::origin::RouteOptions::default())
		.unwrap();
	feedback.announce().unwrap();
	let connection = moq_tokio::connect::Config::default()
		.init(Default::default())
		.unwrap()
		.with_reconnect(false)
		.with_publisher(origin)
		.connect(listening.url.clone())
		.await
		.unwrap();
	let mut watch = connection.auth().grant();
	let grant = match watch.read() {
		Some(grant) => grant,
		None => kio::clock::timeout(TIMEOUT, watch.changed())
			.await
			.unwrap()
			.unwrap()
			.unwrap(),
	};
	assert!(grant.publish.matches("viewers/alice.echo"), "{grant:?}");
	assert!(!grant.publish.matches("demo.hang"), "{grant:?}");
	let (_other, listed) = connects(&listening, "import").await;
	let mut listed = listed.announced();
	let synced = kio::wait(|waiter| {
		while let Poll::Ready(event) = listed.poll_next(waiter) {
			if let moq_net::announce::Event::Present(route) = event.expect("the listing ended") {
				assert_ne!(route.prefix.as_str(), "viewers/alice.echo", "relayed to another viewer");
			}
		}
		listed.poll_synced(waiter)
	});
	kio::clock::timeout(TIMEOUT, synced).await.unwrap();
	// The grant is judged before a second exchange on the session could complete.
	let draining = connection.draining().unwrap();
	listening.signal();
	kio::clock::timeout(TIMEOUT, kio::wait(|waiter| draining.poll(waiter)))
		.await
		.unwrap()
		.expect("the session closed over its feedback");
	drop(connection);
	listening.stopped().await;
}

/// An export of a mistyped name says so, naming the live one, rather than sitting silent.
#[tokio::test]
async fn an_export_names_what_is_announced_nearby() {
	moq_tokio::crypto::install_default();
	let fixture = moq_relay::test_relay().await.unwrap();
	let live = fixture
		.relay
		.cluster()
		.origin
		.route("demo.hang", moq_net::origin::RouteOptions::default())
		.unwrap();
	live.announce().unwrap();
	let ready = fixture.relay.ready();
	tokio::spawn(fixture.relay.run());
	ready.wait().await.unwrap();

	for (name, expected) in [
		("demo", "`demo` is not announced; waiting (nearby: `demo.hang`)"),
		("absent", "`absent` is not announced; waiting"),
	] {
		let mut child = super::moq()
			.env_remove("KIO_DENY_HOST_TIMERS")
			.env_remove("KIO_DENY_HOST_WALL")
			.env("RUST_LOG", "info")
			.args(["--connect", fixture.url.as_str()])
			.args(["--connect-tls-fingerprint", &fixture.fingerprint])
			.args(["--broadcast", name, "export", "ts"])
			.stdout(Stdio::null())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.unwrap();
		let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
		let warned = async {
			let mut output = String::new();
			while let Some(line) = lines.next_line().await.unwrap() {
				if line.contains("not announced") {
					return line;
				}
				output.push_str(&line);
			}
			panic!("the export exited: {output}");
		};
		let line = kio::clock::timeout(TIMEOUT, warned).await.expect("no diagnostic");
		assert!(line.trim_end().ends_with(expected), "{line}");
	}
}

/// A publisher leaving on GOAWAY can finish the export stage while another
/// accepted peer is still draining; the stage must not cut that peer off.
#[tokio::test]
async fn an_export_stage_ending_during_drain_waits_for_every_session() {
	let window = Duration::from_secs(3);
	let listening = listen("export", &["--drain-timeout", "3s"], &[]).await;
	moq_tokio::crypto::install_default();
	let origin = moq_tokio::origin::spawn();
	let source = origin
		.route("demo.hang", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let catalog = source.broadcast().create_track("catalog.json", None).unwrap();
	source.announce().unwrap();
	let publisher = moq_tokio::connect::Config::default()
		.init(Default::default())
		.unwrap()
		.with_reconnect(false)
		.with_publisher(origin)
		.connect(listening.url.clone())
		.await
		.unwrap();
	let mut demand = catalog.demand();
	let wanted = async {
		while !demand.wanted_changed().await? {}
		moq_net::Result::Ok(())
	};
	kio::clock::timeout(TIMEOUT, wanted).await.unwrap().unwrap();
	let mut legacy = moq_tokio::connect::Config::default();
	legacy.version = vec!["moq-lite-03".parse().unwrap()];
	let legacy = legacy
		.init(Default::default())
		.unwrap()
		.with_reconnect(false)
		.connect(listening.url.clone())
		.await
		.unwrap();
	let draining = publisher.draining().unwrap();
	let signalled = kio::clock::now();
	listening.signal();
	kio::clock::timeout(TIMEOUT, kio::wait(|waiter| draining.poll(waiter)))
		.await
		.unwrap()
		.unwrap();
	publisher.closed().await.unwrap();
	kio::clock::timeout(TIMEOUT, legacy.closed())
		.await
		.unwrap()
		.expect_err("legacy peer was force-closed");
	listening.stopped().await;
	assert!(signalled.elapsed() >= window, "stage completion cut the drain short");
}
