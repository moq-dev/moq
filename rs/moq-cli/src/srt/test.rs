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

#[test]
fn passphrase_sources() {
	if !test_env::Env::without(&["MOQ_SRT_PASSPHRASE"]).isolate() {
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
	assert!(input.endpoint.passphrase.is_some());
	assert!(output.endpoint.passphrase.is_some());
	assert_eq!(
		RedactedUrl::new(output.endpoint.connect.as_ref().unwrap()).to_string(),
		"srt://localhost:9000/live"
	);
}

#[test]
fn invalid_passphrases_do_not_echo_secrets() {
	if !test_env::Env::without(&["MOQ_SRT_PASSPHRASE"]).isolate() {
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
	] {
		let err = crate::args::Invocation::try_parse_from(["moq", "import", "srt"].into_iter().chain(args))
			.err()
			.expect("invalid arguments");
		assert!(!err.to_string().contains("secret"), "{err}");
	}
}

#[test]
fn environment_passphrase_conflicts_with_query() {
	if !test_env::Env::default()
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
	if !test_env::Env::default()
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
