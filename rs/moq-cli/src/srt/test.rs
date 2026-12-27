use super::*;

// Numeric hosts resolve without touching DNS, so these stay offline.
async fn parse(url: &str) -> anyhow::Result<(SocketAddr, String)> {
	parse_url(&Url::parse(url).unwrap()).await
}

#[tokio::test]
async fn resource_from_streamid() {
	let (addr, resource) = parse("srt://127.0.0.1:9000?streamid=live/cam").await.unwrap();
	assert_eq!(addr.port(), 9000);
	assert_eq!(resource, "live/cam");
}

#[tokio::test]
async fn resource_from_path() {
	let (_, resource) = parse("srt://127.0.0.1:9000/live/cam").await.unwrap();
	assert_eq!(resource, "live/cam");
}

#[tokio::test]
async fn rejects_non_srt_scheme() {
	let err = parse("udp://127.0.0.1:9000?passphrase=shared-secret")
		.await
		.unwrap_err();
	assert!(!err.to_string().contains("secret"), "{err}");
}

/// A multiplex refusal names the flag that resolves it; other errors pass through unchanged.
#[test]
fn a_multiplex_suggests_the_program_flag() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut import = moq_mux::container::ts::Import::new(broadcast, catalog.reserve());
	let refused = import
		.decode_at(&crate::publish::tests::two_programs(), None)
		.unwrap_err();
	let err = suggest_program(moq_srt::Error::Mux(refused.into()));
	let err = format!("{err:#}");
	assert!(err.contains("--program") && err.contains("programs (1, 2)"), "{err}");

	let err = format!("{:#}", suggest_program(moq_srt::Error::InvalidResource("a=b".into())));
	assert!(!err.contains("--program"), "{err}");
}

#[tokio::test]
async fn requires_port_and_resource() {
	assert!(parse("srt://127.0.0.1").await.is_err());
	assert!(parse("srt://127.0.0.1:9000").await.is_err());
}

const SRT_ENV: &[&str] = &["MOQ_SRT_PASSPHRASE", "MOQ_SRT_PBKEYLEN"];

#[test]
fn passphrase_sources() {
	if !test_env::Env::without(SRT_ENV).isolate() {
		return;
	}
	use crate::args::{Command, ExportSink, ImportSource, Invocation};
	let cli = Invocation::try_parse_from([
		"moq",
		"import",
		"srt",
		"--listen",
		"[::]:9000",
		"--passphrase",
		"shared-secret",
		"--",
		"export",
		"srt",
		"--connect",
		"srt://localhost:9000/live?passphrase=123456789%2B",
	])
	.unwrap();
	let [Command::Import(import), Command::Export(export)] = cli.stages.as_slice() else {
		panic!()
	};
	let (ImportSource::Srt(input), ExportSink::Srt(output)) = (&import.source, &export.sink) else {
		panic!()
	};
	assert_eq!(input.endpoint.encryption().unwrap().key_size, KeySize::Aes128);
	assert_eq!(output.endpoint.encryption().unwrap().key_size, KeySize::Aes128);
	assert_eq!(
		RedactedUrl::new(output.endpoint.connect.as_ref().unwrap()).to_string(),
		"srt://localhost:9000/live"
	);
}

#[test]
fn invalid_passphrases_do_not_echo_secrets() {
	if !test_env::Env::without(SRT_ENV).isolate() {
		return;
	}
	for args in [
		vec!["--listen", "[::]:9000", "--passphrase", "secret"],
		vec!["--connect", "srt://localhost:9000/live?passphrase=secret"],
		vec![
			"--connect",
			"srt://localhost:9000/live?passphrase=shared-secret&passphrase=other-secret",
		],
		vec![
			"--connect",
			"srt://localhost:9000/live?passphrase=shared-secret",
			"--passphrase",
			"other-secret",
		],
		vec!["--connect", "srt://localhost:bad/live?passphrase=shared-secret"],
		vec![
			"--connect",
			"srt://localhost:9000/live?passphrase=shared-secret&pbkeylen=128",
		],
		vec![
			"--connect",
			"srt://localhost:9000/live?pbkeylen=32?passphrase=shared-secret",
		],
	] {
		let err = crate::args::Invocation::try_parse_from(["moq", "import", "srt"].into_iter().chain(args))
			.err()
			.expect("invalid arguments");
		assert!(!err.to_string().contains("secret"), "{err}");
	}
}

#[test]
fn environment_passphrase_conflicts_with_query() {
	if !test_env::Env::without(&["MOQ_SRT_PBKEYLEN"])
		.set("MOQ_SRT_PASSPHRASE", "environment-secret")
		.isolate()
	{
		return;
	}
	let err = crate::args::Invocation::try_parse_from([
		"moq",
		"export",
		"srt",
		"--connect",
		"srt://localhost:9000/live?passphrase=query-secret",
	])
	.err()
	.expect("two passphrases");
	assert!(err.to_string().contains("MOQ_SRT_PASSPHRASE"), "{err}");
	assert!(!err.to_string().contains("secret"), "{err}");
}

#[cfg(unix)]
#[test]
fn non_utf8_environment_cannot_disable_encryption() {
	use std::os::unix::ffi::OsStrExt;
	if !test_env::Env::without(&["MOQ_SRT_PBKEYLEN"])
		.set("MOQ_SRT_PASSPHRASE", std::ffi::OsStr::from_bytes(b"shared-secret\xff"))
		.isolate()
	{
		return;
	}
	let err = crate::args::Invocation::try_parse_from(["moq", "import", "srt", "--listen", "[::]:9000"])
		.err()
		.expect("invalid environment must not select plaintext");
	assert!(err.to_string().contains("MOQ_SRT_PASSPHRASE"), "{err}");
	assert!(!err.to_string().contains("secret"), "{err}");
}

#[test]
fn pbkeylen_flag_and_query_sources() {
	if !test_env::Env::without(SRT_ENV).isolate() {
		return;
	}
	use crate::args::{Command, ExportSink, ImportSource, Invocation};
	for (raw, expected) in [
		("16", KeySize::Aes128),
		("24", KeySize::Aes192),
		("32", KeySize::Aes256),
	] {
		let cli = Invocation::try_parse_from([
			"moq",
			"import",
			"srt",
			"--connect",
			"srt://localhost:9000/live",
			"--passphrase",
			"shared-secret",
			"--pbkeylen",
			raw,
			"--",
			"export",
			"srt",
			"--connect",
			&format!("srt://localhost:9000/live?passphrase=shared-secret&pbkeylen={raw}"),
		])
		.unwrap();
		let [Command::Import(import), Command::Export(export)] = cli.stages.as_slice() else {
			panic!()
		};
		let (ImportSource::Srt(input), ExportSink::Srt(output)) = (&import.source, &export.sink) else {
			panic!()
		};
		assert_eq!(input.endpoint.encryption().unwrap().key_size, expected);
		assert_eq!(output.endpoint.encryption().unwrap().key_size, expected);
	}
}

#[test]
fn pbkeylen_from_environment_and_flag_override() {
	if !test_env::Env::default()
		.set("MOQ_SRT_PASSPHRASE", "shared-secret")
		.set("MOQ_SRT_PBKEYLEN", "24")
		.isolate()
	{
		return;
	}
	use crate::args::{Command, ExportSink, ImportSource, Invocation};
	let cli = Invocation::try_parse_from([
		"moq",
		"import",
		"srt",
		"--connect",
		"srt://localhost:9000/live",
		"--",
		"export",
		"srt",
		"--connect",
		"srt://localhost:9000/live",
		"--pbkeylen",
		"32",
	])
	.unwrap();
	let [Command::Import(import), Command::Export(export)] = cli.stages.as_slice() else {
		panic!()
	};
	let (ImportSource::Srt(input), ExportSink::Srt(output)) = (&import.source, &export.sink) else {
		panic!()
	};
	assert_eq!(input.endpoint.encryption().unwrap().key_size, KeySize::Aes192);
	assert_eq!(output.endpoint.encryption().unwrap().key_size, KeySize::Aes256);
}

#[test]
fn pbkeylen_conflicts_invalid_and_missing_passphrase() {
	if !test_env::Env::without(SRT_ENV).isolate() {
		return;
	}
	for args in [
		// Invalid values via flag and URL query.
		vec![
			"--connect",
			"srt://localhost:9000/live",
			"--passphrase",
			"shared-secret",
			"--pbkeylen",
			"128",
		],
		vec![
			"--connect",
			"srt://localhost:9000/live",
			"--passphrase",
			"shared-secret",
			"--pbkeylen",
			"0",
		],
		vec![
			"--connect",
			"srt://localhost:9000/live?passphrase=shared-secret&pbkeylen=64",
		],
		vec![
			"--connect",
			"srt://localhost:9000/live?passphrase=shared-secret&pbkeylen=",
		],
		// Duplicate / conflicting sources.
		vec![
			"--connect",
			"srt://localhost:9000/live?passphrase=shared-secret&pbkeylen=24&pbkeylen=32",
		],
		vec![
			"--connect",
			"srt://localhost:9000/live?passphrase=shared-secret&pbkeylen=24&pbkeylen=24",
		],
		vec![
			"--connect",
			"srt://localhost:9000/live?passphrase=shared-secret&pbkeylen=24",
			"--pbkeylen",
			"24",
		],
		vec![
			"--connect",
			"srt://localhost:9000/live",
			"--passphrase",
			"shared-secret",
			"--pbkeylen",
			"24",
			"--pbkeylen",
			"32",
		],
		// Missing passphrase.
		vec!["--connect", "srt://localhost:9000/live", "--pbkeylen", "24"],
		vec!["--connect", "srt://localhost:9000/live", "--pbkeylen", "16"],
		vec!["--connect", "srt://localhost:9000/live?pbkeylen=24"],
		vec!["--connect", "srt://localhost:9000/live?pbkeylen=16"],
		vec!["--listen", "[::]:9000", "--pbkeylen", "32"],
	] {
		let err = crate::args::Invocation::try_parse_from(["moq", "import", "srt"].into_iter().chain(args.clone()))
			.err()
			.unwrap_or_else(|| panic!("expected error for {args:?}"));
		assert!(!err.to_string().contains("secret"), "{args:?}: {err}");
	}
}

#[test]
fn environment_pbkeylen_conflicts_with_query() {
	if !test_env::Env::default()
		.set("MOQ_SRT_PASSPHRASE", "shared-secret")
		.set("MOQ_SRT_PBKEYLEN", "24")
		.isolate()
	{
		return;
	}
	let err = crate::args::Invocation::try_parse_from([
		"moq",
		"export",
		"srt",
		"--connect",
		"srt://localhost:9000/live?pbkeylen=32",
	])
	.err()
	.expect("two pbkeylens");
	assert!(err.to_string().contains("MOQ_SRT_PBKEYLEN"), "{err}");
}

/// A listener takes the key length as its minimum, from the flag or the environment.
#[test]
fn pbkeylen_sets_the_listener_minimum() {
	if !test_env::Env::default()
		.set("MOQ_SRT_PASSPHRASE", "shared-secret")
		.set("MOQ_SRT_PBKEYLEN", "24")
		.isolate()
	{
		return;
	}
	use crate::args::{Command, ExportSink, ImportSource, Invocation};
	let cli = Invocation::try_parse_from([
		"moq",
		"import",
		"srt",
		"--listen",
		"[::]:9000",
		"--",
		"export",
		"srt",
		"--listen",
		"[::]:9001",
		"--pbkeylen",
		"32",
	])
	.unwrap();
	let [Command::Import(import), Command::Export(export)] = cli.stages.as_slice() else {
		panic!()
	};
	let (ImportSource::Srt(input), ExportSink::Srt(output)) = (&import.source, &export.sink) else {
		panic!()
	};
	assert_eq!(input.endpoint.encryption().unwrap().key_size, KeySize::Aes192);
	assert_eq!(output.endpoint.encryption().unwrap().key_size, KeySize::Aes256);
}

#[test]
fn environment_pbkeylen_rejected_without_passphrase() {
	if !test_env::Env::without(&["MOQ_SRT_PASSPHRASE"])
		.set("MOQ_SRT_PBKEYLEN", "24")
		.isolate()
	{
		return;
	}
	for endpoint in [["--connect", "srt://localhost:9000/live"], ["--listen", "[::]:9000"]] {
		let err = crate::args::Invocation::try_parse_from(["moq", "import", "srt"].into_iter().chain(endpoint))
			.err()
			.expect("MOQ_SRT_PBKEYLEN without passphrase");
		assert!(err.to_string().contains("passphrase"), "{endpoint:?}: {err}");
	}
}

#[cfg(unix)]
#[test]
fn non_utf8_pbkeylen_environment_is_rejected() {
	use std::os::unix::ffi::OsStrExt;
	if !test_env::Env::default()
		.set("MOQ_SRT_PASSPHRASE", "shared-secret")
		.set("MOQ_SRT_PBKEYLEN", std::ffi::OsStr::from_bytes(b"24\xff"))
		.isolate()
	{
		return;
	}
	let err =
		crate::args::Invocation::try_parse_from(["moq", "import", "srt", "--connect", "srt://localhost:9000/live"])
			.err()
			.expect("invalid MOQ_SRT_PBKEYLEN must not fall back to default");
	assert!(err.to_string().contains("MOQ_SRT_PBKEYLEN"), "{err}");
}

/// `moq` as a process on the broadcast `demo`, with the `relay` arguments that dial one.
#[cfg(unix)]
fn moq(relay: &[String], args: &[&str]) -> tokio::process::Command {
	let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
	// A `MOQ_*` variable in the developer's shell must not reconfigure the child, and the guards on
	// the host clock are for tests, not the binaries they run.
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(name);
		}
	}
	command
		.env_remove("KIO_DENY_HOST_TIMERS")
		.env_remove("KIO_DENY_HOST_WALL")
		.env(crate::integration::EXEC, "1")
		.env("RUST_LOG", "info")
		.args(relay)
		.args(["--broadcast", "demo"])
		.args(args)
		.stdin(std::process::Stdio::null())
		.kill_on_drop(true);
	command
}

/// `moq import --report srt` reports both legs, read back through `moq export report`: its MoQ
/// uplink as `transport`, and the SRT connection feeding it as `ingest`.
#[cfg(unix)]
#[tokio::test]
async fn import_reports_the_srt_link() -> anyhow::Result<()> {
	use std::process::Stdio;
	use tokio::io::{AsyncBufReadExt, BufReader};

	const TIMEOUT: Duration = Duration::from_secs(30);
	const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");
	const PAYLOAD: usize = 7 * 188;

	kio::clock::host_time(); // real sockets and processes
	moq_tokio::crypto::install_default();
	let fixture = moq_relay::test_relay().await.unwrap();
	let ready = fixture.relay.ready();
	tokio::spawn(fixture.relay.run());
	ready.wait().await.expect("relay ready");
	let relay = [
		format!("--connect={}", fixture.url),
		format!("--connect-tls-fingerprint={}", fixture.fingerprint),
	];

	let mut import = moq(&relay, &["import", "--report", "srt", "--listen", "127.0.0.1:0"])
		.stderr(Stdio::piped())
		.spawn()?;
	let mut sink = match moq(&relay, &["export", "report"]).stdout(Stdio::piped()).spawn() {
		Ok(sink) => sink,
		Err(err) => {
			import.kill().await?;
			return Err(err.into());
		}
	};
	let mut stderr_task = None;
	let report = async {
		let mut lines = BufReader::new(sink.stdout.take().unwrap()).lines();
		let mut stderr = BufReader::new(import.stderr.take().unwrap()).lines();
		let addr: SocketAddr = loop {
			let line = stderr.next_line().await?.context("the import exited")?;
			if line.contains("SRT listening (import)") {
				// The formatter may color each field's name and `=`.
				let at = line.find("127.0.0.1:").context("the bound address")?;
				let end = line[at..].find(' ').map_or(line.len(), |end| at + end);
				break line[at..end].parse()?;
			}
		};
		// Drained so the import never blocks on a full pipe.
		stderr_task = Some(tokio::spawn(async move {
			while let Ok(Some(_)) = stderr.next_line().await {}
		}));

		let mut caller = moq_srt::Config::default();
		caller.latency = Duration::from_millis(100);
		let client = moq_srt::Client::new(addr, "demo", caller)?;
		let mut caller = moq_srt::sim::Caller::publish(&client).await?;
		for payload in CLIP.chunks(PAYLOAD) {
			caller.send(bytes::Bytes::copy_from_slice(payload)).await?;
			kio::clock::sleep(Duration::from_millis(5)).await;
		}

		// The caller stays connected until both legs were measured.
		loop {
			let line = lines.next_line().await?.context("the sink exited")?;
			let report: hang::stats::Snapshot = serde_json::from_str(&line)?;
			if report.transport.rtt.is_some() && report.ingest.rtt.is_some() {
				break anyhow::Ok(report);
			}
		}
	};
	let report = kio::clock::timeout(TIMEOUT, report).await;
	// Reap both children before surfacing a timeout or report error to nextest.
	if let Some(stderr_task) = stderr_task {
		stderr_task.abort();
		let _ = stderr_task.await;
	}
	let stop_import = import.start_kill();
	let stop_sink = sink.start_kill();
	let (import_status, sink_status) = tokio::join!(import.wait(), sink.wait());
	stop_import?;
	stop_sink?;
	import_status?;
	sink_status?;
	let report = report.expect("no report of both legs")?;
	let hang::stats::Ingest {
		lost_packets,
		retransmitted_packets,
		dropped_packets,
		buffer,
		..
	} = report.ingest;
	assert!(lost_packets.is_some() && retransmitted_packets.is_some() && dropped_packets.is_some());
	assert!(buffer.is_some());
	assert!(report.transport.sent_bytes > Some(0), "{:?}", report.transport);
	Ok(())
}
