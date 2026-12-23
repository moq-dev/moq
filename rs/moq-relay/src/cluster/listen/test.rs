use super::*;

fn listen() -> Config {
	Config {
		bind: Some("127.0.0.1:0".parse().unwrap()),
		cert: vec!["cluster.crt".into()],
		key: vec!["cluster.key".into()],
		root: vec!["ca.pem".into()],
		..Default::default()
	}
}

/// Each half-configured listener is refused, naming what it lacks.
#[test]
fn check_refuses_a_partial_listener() {
	listen().check().unwrap();
	Config::default().check().unwrap();
	assert!(
		Config {
			provider: Some(moq_tokio::crypto::provider()),
			..Default::default()
		}
		.check()
		.is_err()
	);

	let refuse = |config: Config, expected: &str| {
		let error = config.check().expect_err(expected).to_string();
		assert!(error.contains(expected), "{error}");
	};
	let mut config = listen();
	config.root.clear();
	refuse(config, "needs --cluster-listen-root");
	let mut config = listen();
	config.cert.clear();
	refuse(config, "needs --cluster-listen-cert");
	let mut config = listen();
	config.key.clear();
	refuse(config, "needs --cluster-listen-cert");
	let mut config = listen();
	config.bind = None;
	refuse(config, "need --cluster-listen");
	let mut config = listen();
	config.max_handshakes_per_source = 0;
	refuse(config, "must be greater than zero");
}

/// The listener requires a certificate and drops what belongs to the public port.
#[test]
fn server_requires_a_certificate_and_drops_the_public_extras() {
	let mut public = moq_tokio::listen::Config::default();
	public.bind = Some("[::]:443".parse().unwrap());
	public.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	public.tls.cert = vec!["public.crt".into()];
	public.tls.root = vec!["public-ca.pem".into()];
	public.preferred_v4 = Some("192.0.2.1:443".parse().unwrap());
	public.version = vec!["moq-lite-06".parse().unwrap()];

	assert!(Config::default().server(&public).is_none());
	let mut cluster = listen();
	let provider = moq_tokio::crypto::provider();
	cluster.provider = Some(provider.clone());
	let server = cluster.server(&public).unwrap();
	assert!(std::sync::Arc::ptr_eq(server.tls.provider.as_ref().unwrap(), &provider));
	assert_eq!(server.bind, listen().bind);
	assert_eq!(server.tcp.bind, None);
	assert_eq!(server.preferred_v4, None);
	assert_eq!(server.version, public.version, "versions follow --listen");
	assert!(server.tls.require);
	assert_eq!(server.tls.cert, listen().cert);
	assert_eq!(server.tls.root, listen().root);
	assert_eq!(
		server.pre_handshake.as_ref().unwrap().max_per_source.get(),
		DEFAULT_MAX_HANDSHAKES_PER_SOURCE
	);
}

/// Both ports read one secret, yet each keys its resets apart, the same way on every start.
#[test]
fn the_cluster_listener_keys_its_own_resets() {
	let dir = tempfile::tempdir().unwrap();
	let secret = dir.path().join("reset.key");
	std::fs::write(&secret, "5a".repeat(32)).unwrap();
	let mut public = moq_tokio::listen::Config::default();
	public.reset.secret = Some(secret);

	let provider = moq_tokio::crypto::provider();
	let read = |config: &moq_tokio::listen::Config| config.reset.read(&provider).unwrap().unwrap();
	// The relay sets no label on the public port, but an embedder may set any.
	for label in [None, Some("edge"), Some("cluster")] {
		public.reset.label = label.map(str::to_owned);
		let cluster = || listen().server(&public).unwrap();
		assert!(read(&cluster()) != read(&public), "{label:?}");
		assert!(read(&cluster()) == read(&cluster()), "{label:?}");
	}
}
