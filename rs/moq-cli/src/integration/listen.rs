//! Listening imports and exports drain accepted sessions on SIGTERM.
#![cfg(unix)]

use std::{process::Stdio, time::Duration};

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

async fn listen(stage: &str, flags: &[&str]) -> Listening {
	kio::clock::host_time(); // real sockets and processes
	let directory = tempfile::tempdir().unwrap();
	let socket = directory.path().join("moq.sock");
	let mut command = super::moq();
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
		.args([stage, "ts"])
		.env("RUST_LOG", "info")
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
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

	async fn stopped(mut self) {
		let status = kio::clock::timeout(TIMEOUT, self.child.wait())
			.await
			.expect("listening CLI did not stop after its sessions left")
			.unwrap();
		let errors = self.errors.await.unwrap();
		assert!(status.success(), "CLI exited with {status}: {errors}");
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

async fn drains(stage: &str) {
	let listening = listen(stage, &[]).await;
	let (connection, _origin) = connects(&listening, stage).await;
	let draining = connection.live().unwrap().draining;
	listening.signal();
	let goaway = kio::clock::timeout(TIMEOUT, kio::wait(|waiter| draining.poll(waiter)))
		.await
		.expect("no GOAWAY after SIGTERM")
		.expect("CLI closed the session without GOAWAY");
	assert_eq!(goaway.uri(), "");
	connection.closed().await.unwrap();
	listening.stopped().await;
}

/// Start a process with the public listener and return the TCP port from its web-listener log.
/// The client below deliberately dials `ws://` or `wss://`, so these tests exercise the fallback
/// without allowing a QUIC connection to hide a broken WebSocket route.
async fn web_listen(file_tls: bool) -> Listening {
	kio::clock::host_time(); // real sockets and processes
	moq_tokio::crypto::install_default();
	let directory = tempfile::tempdir().unwrap();
	let mut command = super::moq();
	let mut args = vec![
		"--listen",
		"127.0.0.1:0",
		"--auth-public",
		"",
		"--broadcast",
		"demo.hang",
	];
	let paths;
	if file_tls {
		let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&key).unwrap();
		let cert_path = directory.path().join("cert.pem");
		let key_path = directory.path().join("key.pem");
		std::fs::write(&cert_path, cert.pem()).unwrap();
		std::fs::write(
			&key_path,
			pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
		)
		.unwrap();
		paths = [cert_path, key_path];
		args.extend([
			"--listen-tls-cert",
			paths[0].to_str().unwrap(),
			"--listen-tls-key",
			paths[1].to_str().unwrap(),
		]);
	} else {
		args.extend(["--listen-tls-generate", "localhost"]);
	}
	let mut child = command
		.args(args)
		.args(["import", "ts"])
		.env("RUST_LOG", "info")
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	let stdin = child.stdin.take().unwrap();
	let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
	let port = kio::clock::timeout(TIMEOUT, async {
		loop {
			let line = stderr.next_line().await.unwrap().expect("moq stopped before listening");
			let kind = if file_tls { "https" } else { "http" };
			if line.contains(" listening")
				&& line.contains(&format!("\"{kind}\""))
				&& let Some((_, port)) = line.split_once("127.0.0.1:")
			{
				break port
					.chars()
					.take_while(char::is_ascii_digit)
					.collect::<String>()
					.parse::<u16>()
					.unwrap();
			}
		}
	})
	.await
	.expect("web listener never bound");
	let errors = tokio::spawn(async move {
		let mut output = String::new();
		while let Some(line) = stderr.next_line().await.unwrap() {
			output.push_str(&line);
			output.push('\n');
		}
		output
	});
	Listening {
		child,
		_stdin: stdin,
		url: format!("{}://127.0.0.1:{port}/", if file_tls { "wss" } else { "ws" })
			.parse()
			.unwrap(),
		errors,
		_directory: directory,
	}
}

async fn websocket_fallback(file_tls: bool) {
	let listening = web_listen(file_tls).await;
	let origin = moq_tokio::origin::spawn();
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	let client = config
		.init(Default::default())
		.unwrap()
		.with_reconnect(false)
		.with_subscriber(origin);
	let connection = kio::clock::timeout(TIMEOUT, client.connect(listening.url.clone()))
		.await
		.expect("WebSocket fallback timed out")
		.expect("WebSocket fallback failed");
	assert_eq!(connection.live().unwrap().transport, moq_tokio::Transport::WebSocket);
	drop(connection);
	listening.signal();
	listening.stopped().await;
}

#[tokio::test]
async fn generated_tls_listener_accepts_plain_websocket() {
	websocket_fallback(false).await;
}

#[tokio::test]
async fn file_tls_listener_accepts_secure_websocket() {
	websocket_fallback(true).await;
}

#[tokio::test]
async fn listening_import_drains_viewers_on_sigterm() {
	drains("import").await;
}

#[tokio::test]
async fn listening_export_drains_publishers_on_sigterm() {
	drains("export").await;
}

/// A publisher leaving on GOAWAY can finish the export stage while another
/// accepted peer is still draining; the stage must not cut that peer off.
#[tokio::test]
async fn an_export_stage_ending_during_drain_waits_for_every_session() {
	let window = Duration::from_millis(250);
	let listening = listen("export", &["--drain-timeout", &format!("{}ms", window.as_millis())]).await;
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
	let draining = publisher.live().unwrap().draining;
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

/// Port 0 picks the certificate endpoint's own port, which only the log tells.
#[tokio::test]
async fn the_log_names_the_bound_certificate_endpoint() {
	kio::clock::host_time(); // real sockets and processes
	moq_tokio::crypto::install_default();
	let mut command = super::moq();
	let mut child = command
		.args(["--listen", "127.0.0.1:0", "--listen-tls-generate", "localhost"])
		.args(["--auth-public", "", "--broadcast", "demo.hang", "import", "ts"])
		.env("RUST_LOG", "info")
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
	let fetch = async {
		loop {
			let line = stderr.next_line().await.unwrap().expect("moq stopped before listening");
			// The log may be colored, so match the values rather than their field names.
			if line.contains(" listening")
				&& line.contains("\"http\"")
				&& let Some((_, port)) = line.split_once("127.0.0.1:")
			{
				let port: String = port.chars().take_while(char::is_ascii_digit).collect();
				let url = format!("http://127.0.0.1:{port}/certificate.sha256");
				let response = reqwest::get(url).await.unwrap().error_for_status().unwrap();
				return response.text().await.unwrap();
			}
		}
	};
	let fingerprint = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("the certificate endpoint was never logged");
	assert_eq!(fingerprint.trim().len(), 64, "{fingerprint}");
}
