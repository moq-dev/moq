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
