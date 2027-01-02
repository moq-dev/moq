//! Relay startup, from the CLI through listener binding.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

fn relay() -> Command {
	let mut command =
		Command::new(std::env::var_os("CARGO_BIN_EXE_moq-relay").expect("cargo sets CARGO_BIN_EXE_moq-relay"));
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(name);
		}
	}
	command.env("RUST_LOG", "info");
	command
}

/// A standalone container probe bypasses relay startup and reports the endpoint's status.
#[tokio::test]
async fn healthcheck() {
	use axum::{Router, http::StatusCode, response::Redirect, routing::get};
	kio::clock::host_time(); // real sockets and child processes
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let app = Router::new()
		.route("/health", get(async || StatusCode::NO_CONTENT))
		.route("/ready", get(async || StatusCode::SERVICE_UNAVAILABLE))
		.route("/redirect", get(async || Redirect::temporary("/health")));
	let probes = async {
		for (path, expected) in [("", 0), ("/ready", 1), ("/redirect", 1)] {
			let mut probe = tokio::process::Command::from(relay());
			probe.env("HTTP_PROXY", "http://127.0.0.1:0").env("NO_PROXY", "");
			if path.is_empty() {
				probe.args(["--healthcheck", &url]);
			} else {
				probe.arg(format!("--healthcheck={url}{path}"));
			}
			let output = probe.kill_on_drop(true).output().await.unwrap();
			assert_eq!(output.status.code(), Some(expected), "{path}: {output:?}");
		}
	};
	tokio::select! {
		() = probes => {},
		result = axum::serve(listener, app) => panic!("test server stopped: {result:?}"),
	}
}

#[test]
fn healthcheck_requires_one_http_url_and_no_relay_arguments() {
	for args in [
		&["--healthcheck"][..],
		&["--healthcheck", "file:///tmp/test"],
		&["--healthcheck", "http://localhost", "--auth-public", ""],
		&["--auth-public", "", "--healthcheck", "http://localhost"],
	] {
		let output = relay().args(args).output().unwrap();
		assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
		assert!(String::from_utf8_lossy(&output.stderr).contains("healthcheck"));
	}
}

/// A usage failure is rendered once, without a second `Error:` in front, and exits 2.
#[test]
fn usage_failure_has_one_prefix() {
	for output in [
		relay().arg("--bogus").output().unwrap(),
		relay().env("MOQ_BOGUS", "1").output().unwrap(),
	] {
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(stderr.starts_with("error: "), "{stderr}");
		assert_eq!(output.status.code(), Some(2), "{stderr}");
	}
}

/// The binary refuses to start with nobody to admit sessions, before any listener is up, and
/// points at flags rather than the embedder API.
#[test]
fn missing_auth_fails_before_listening() {
	let output = relay()
		.args(["--listen", "127.0.0.1:0", "--listen-tls-generate", "localhost"])
		.args(["--web-http-listen", "127.0.0.1:0"])
		.output()
		.unwrap();
	let log = String::from_utf8(output.stderr).unwrap() + &String::from_utf8(output.stdout).unwrap();
	assert_eq!(output.status.code(), Some(1), "{log}");
	assert!(log.contains("--auth-url") && log.contains("--auth-public"), "{log}");
	assert!(!log.contains("listening") && !log.contains("admissions"), "{log}");
}

/// The internal listener logs its address, and warns only when it is not on loopback.
#[test]
fn internal_listener_warns_off_loopback() {
	for (listen, warns) in [("127.0.0.1:0", false), ("0.0.0.0:0", true)] {
		let mut child = relay()
			.args(["--listen", "127.0.0.1:0", "--listen-tls-generate", "localhost"])
			.args(["--auth-public", "", "--internal-listen", listen])
			.stdout(Stdio::null())
			.stderr(Stdio::piped())
			.spawn()
			.unwrap();
		// The QUIC line is logged after every listener is bound.
		let mut log = Vec::new();
		for line in BufReader::new(child.stderr.take().unwrap()).lines() {
			let line = line.unwrap();
			let last = line.contains("\"quic\"");
			log.push(line);
			if last {
				break;
			}
		}
		child.kill().unwrap();
		child.wait().unwrap();

		let log = log.join("\n");
		assert!(log.contains("internal") && log.contains("listening"), "{log}");
		assert_eq!(log.contains("not on loopback"), warns, "{log}");
	}
}

#[test]
fn grouped_help() {
	let help = |flag| {
		let moq_relay::Parsed::Answer(help) = moq_relay::Config::parse_and_merge(["moq-relay", flag]).unwrap() else {
			panic!("expected help for {flag}");
		};
		help
	};
	let full = help("--help");
	assert!(full.contains("--healthcheck <URL>"));
	let mut lines = full.lines();
	for title in ["Connect:", "Listen:", "Auth:", "Cluster:", "Tuning:"] {
		assert!(lines.any(|line| line == title), "{title}");
	}
	for name in [
		"lb-id",
		"lb-nonce",
		"lb-forward-bind",
		"lb-forward-key",
		"lb-forward-peers",
		"preferred-v4",
		"preferred-v6",
	] {
		assert!(full.contains(&format!("--listen-{name} ")), "{name}");
	}
	let short = help("-h");
	assert_eq!(short.lines().count(), 28, "{short}");
	let flags: Vec<_> = short
		.lines()
		.filter_map(|line| line.trim_start().strip_prefix("--")?.split_whitespace().next())
		.collect();
	assert_eq!(
		flags,
		[
			"listen",
			"listen-tls-cert",
			"listen-tls-key",
			"listen-tls-generate",
			"auth-url",
			"auth-public",
			"cluster-connect"
		]
	);
}

#[test]
fn config_errors_name_the_file() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("bad.toml");
	for exists in [false, true] {
		if exists {
			std::fs::write(&path, "[broken").unwrap();
		}
		let error = moq_relay::Config::parse_and_merge(["moq-relay", path.to_str().unwrap()]).expect_err("bad config");
		let error = format!("{error:#}");
		assert!(error.contains(path.to_str().unwrap()), "{error}");
	}
}

async fn load(args: &[&str]) -> anyhow::Result<moq_relay::Relay> {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let moq_relay::Parsed::Run(config) =
		moq_relay::Config::parse_and_merge(["moq-relay"].into_iter().chain(args.iter().copied()))?
	else {
		panic!("expected relay configuration")
	};
	moq_relay::Relay::load(*config).await
}

#[tokio::test]
async fn occupied_addresses() {
	let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = crate::certificate(dir.path());
	for flag in [
		"--web-http-listen",
		"--web-https-listen",
		"--internal-listen",
		"--listen-tcp-bind",
		"--listen",
	] {
		let addr = if flag == "--listen" {
			udp.local_addr()
		} else {
			tcp.local_addr()
		}
		.unwrap()
		.to_string();
		let mut args = vec![
			flag,
			&addr,
			"--listen-tls-cert",
			cert.to_str().unwrap(),
			"--listen-tls-key",
			key.to_str().unwrap(),
		];
		if flag != "--listen" {
			args.extend(["--listen", "127.0.0.1:0"]);
		}
		let err = load(&args).await.err().expect("busy port");
		assert!(format!("{err:#}").contains(&addr), "{flag}: {err:#}");
		// Embedders see which listener failed before the relay can report ready.
		match flag {
			"--listen-tcp-bind" => assert!(err.to_string().contains("failed to bind listeners"), "{err:#}"),
			"--internal-listen" => assert!(err.to_string().contains("failed to bind internal listener"), "{err:#}"),
			_ => {}
		}
	}
}

#[tokio::test]
async fn headless_rejects_public_listener_settings() {
	for (setting, reason) in [
		("--listen=127.0.0.1:0", "listen.enabled"),
		("--listen-tcp-bind=127.0.0.1:0", "listen.enabled"),
		("--listen-tcp-tls=false", "listen.enabled"),
		#[cfg(unix)]
		("--listen-unix-bind=relay.sock", "listen.enabled"),
		#[cfg(unix)]
		("--listen-unix-allow-uid=1", "--listen-unix-bind"),
		("--listen-tls-cert=cert.pem", "listen.enabled"),
		("--listen-tls-key=key.pem", "listen.enabled"),
		("--listen-tls-root=ca.pem", "listen.enabled"),
		("--listen-tls-generate=localhost", "listen.enabled"),
		("--listen-reset-secret=reset.key", "--listen-reset-secret"),
		("--listen-preferred-v4=127.0.0.1:443", "--listen-preferred-v4"),
		("--listen-preferred-v6=[::1]:443", "--listen-preferred-v6"),
		("--listen-lb-id=ab", "--listen-lb-id"),
	] {
		let err = load(&["--listen-enabled=false", setting]).await.err().expect(setting);
		assert!(err.to_string().contains(reason), "{setting}: {err:#}");
	}
	// Reject the contradiction before loading the identity for TCP.
	let err = load(&[
		"--listen-enabled=false",
		"--listen-tcp-bind=127.0.0.1:0",
		"--listen-tcp-tls",
	])
	.await
	.err()
	.expect("disabled TCP TLS");
	assert!(err.to_string().contains("listen.enabled"), "{err:#}");
}

#[tokio::test]
async fn headless_https_needs_its_own_identity() {
	let base = ["--listen-enabled=false", "--web-https-listen", "127.0.0.1:0"];
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = crate::certificate(dir.path());
	let mut args = base.to_vec();
	args.extend([
		"--web-https-cert",
		cert.to_str().unwrap(),
		"--web-https-key",
		key.to_str().unwrap(),
	]);
	let relay = load(&args).await.unwrap();
	assert_eq!(relay.quic_addr(), None);
	assert_eq!(relay.tcp_addr(), None);
	assert!(relay.web_addrs().https.is_some());
	assert_eq!(relay.web().https_certificates().unwrap().fingerprints().len(), 1);

	let err = load(&base).await.err().expect("no HTTPS identity");
	assert!(err.to_string().contains("--web-https-cert"), "{err:#}");
	let inherited = [&base[..], &["--listen-tls-generate", "localhost"]].concat();
	let err = load(&inherited).await.err().expect("disabled public identity");
	assert!(err.to_string().contains("listen.enabled"), "{err:#}");
}

#[tokio::test]
async fn missing_identity_names_flags() {
	let err = load(&["--listen", "127.0.0.1:0"]).await.err().unwrap();
	for name in ["--listen-tls-cert", "--listen-tls-key", "--listen-tls-generate"] {
		assert!(format!("{err:#}").contains(name), "{err:#}");
	}
}

#[tokio::test]
async fn tls_settings_inherit_only_complete_pairs() {
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = crate::certificate(dir.path());
	let mut args = vec![
		"--listen",
		"127.0.0.1:0",
		"--listen-tls-cert",
		cert.to_str().unwrap(),
		"--listen-tls-key",
		key.to_str().unwrap(),
		"--listen-tls-root",
		cert.to_str().unwrap(),
		"--cluster-listen",
		"127.0.0.1:0",
		"--web-https-listen",
		"127.0.0.1:0",
	];
	let err = load(&args)
		.await
		.err()
		.expect("public clients must not be admitted as peers");
	assert!(format!("{err:#}").contains("--cluster-listen-root"), "{err:#}");
	args.extend(["--cluster-listen-root", cert.to_str().unwrap()]);
	let relay = load(&args).await.unwrap();
	assert!(relay.cluster_addr().is_some() && relay.web_addrs().https.is_some());
	let config = relay.config();
	assert_eq!(config.web.https.cert, config.listen.config.tls.cert);
	assert_eq!(config.web.https.key, config.listen.config.tls.key);
	assert_eq!(config.cluster.listen.cert, config.listen.config.tls.cert);
	assert_eq!(config.cluster.listen.key, config.listen.config.tls.key);

	for (listen, prefix) in [
		("--web-https-listen", "--web-https"),
		("--cluster-listen", "--cluster-listen"),
	] {
		for part in ["cert", "key"] {
			let flag = format!("{prefix}-{part}");
			let mut args = vec![
				"--listen",
				"127.0.0.1:0",
				"--listen-tls-cert",
				cert.to_str().unwrap(),
				"--listen-tls-key",
				key.to_str().unwrap(),
				listen,
				"127.0.0.1:0",
				&flag,
				if part == "cert" {
					cert.to_str().unwrap()
				} else {
					key.to_str().unwrap()
				},
			];
			if listen == "--cluster-listen" {
				args.extend(["--cluster-listen-root", cert.to_str().unwrap()]);
			}
			let err = load(&args).await.err().expect("partial override");
			for suffix in ["cert", "key"] {
				assert!(format!("{err:#}").contains(&format!("{prefix}-{suffix}")), "{err:#}");
			}
		}
	}
}

/// HTTPS without a certificate of its own serves the one generated for QUIC, so one pin
/// reaches both.
#[tokio::test]
async fn https_shares_the_generated_certificate() {
	let relay = load(&[
		"--listen",
		"127.0.0.1:0",
		"--listen-tls-generate",
		"localhost",
		"--web-https-listen",
		"127.0.0.1:0",
		"--auth-public",
		"",
	])
	.await
	.unwrap()
	.with_signals(false);
	let quic = relay.quic_addr().unwrap();
	let https = relay.web_addrs().https.unwrap();
	let fingerprints = relay.web().https_certificates().unwrap().fingerprints();
	assert_eq!(fingerprints.len(), 1, "one generated certificate");

	let ready = relay.ready();
	let trigger = relay.shutdown_trigger().clone();
	let running = tokio::spawn(relay.run());
	ready.wait().await.unwrap();

	let mut config = moq_tokio::connect::Config::default();
	config.tls.fingerprint = fingerprints;
	let client = config.init(Default::default()).unwrap().with_reconnect(false);
	for (scheme, addr) in [("https", quic), ("wss", https)] {
		let url: url::Url = format!("{scheme}://{addr}/room").parse().unwrap();
		if let Err(err) = client.connect(url.clone()).await {
			panic!("{url}: {err:#}");
		}
	}
	trigger.start();
	running.await.unwrap().unwrap();
}

/// A certificate set for HTTPS alone still wins over the generated one, and half a listen pair
/// is not papered over by it.
#[tokio::test]
async fn https_shares_no_certificate_over_files() {
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = crate::certificate(dir.path());
	let (cert, key) = (cert.to_str().unwrap(), key.to_str().unwrap());
	let base = [
		"--listen",
		"127.0.0.1:0",
		"--listen-tls-generate",
		"localhost",
		"--web-https-listen",
		"127.0.0.1:0",
	];
	let own = [&base[..], &["--web-https-cert", cert, "--web-https-key", key]].concat();
	let relay = load(&own).await.unwrap();
	let file = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
	assert_eq!(
		relay.web().https_certificates().unwrap().fingerprints(),
		file.fingerprints()
	);

	let half = [&base[..], &["--listen-tls-cert", cert]].concat();
	let err = load(&half).await.err().expect("half a pair");
	assert!(format!("{err:#}").contains("--listen-tls-key"), "{err:#}");
}

/// HTTPS may be the only listener that needs the generated certificate.
#[tokio::test]
async fn https_alone_uses_the_generated_certificate() {
	let relay = load(&[
		"--listen-tcp-bind",
		"127.0.0.1:0",
		"--listen-tls-generate",
		"localhost",
		"--web-https-listen",
		"127.0.0.1:0",
	])
	.await
	.unwrap();
	assert_eq!(relay.quic_addr(), None);
	assert_eq!(relay.web().https_certificates().unwrap().fingerprints().len(), 1);
}
