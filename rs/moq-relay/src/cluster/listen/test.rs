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

	assert!(Config::default().server(&public, None, None).is_none());
	let provider = moq_tokio::crypto::provider();
	let (server, tls) = listen().server(&public, Some(provider.clone()), None).unwrap();
	assert!(std::sync::Arc::ptr_eq(tls.provider.as_ref().unwrap(), &provider));
	assert_eq!(
		server.tls,
		Default::default(),
		"the public identity stays off this port"
	);
	assert_eq!(server.bind, listen().bind);
	assert_eq!(server.tcp.bind, None);
	assert_eq!(server.preferred_v4, None);
	assert_eq!(server.version, public.version, "versions follow --listen");
	assert_eq!(tls.cert, listen().cert);
	assert_eq!(
		tls.client_auth,
		moq_tokio::tls::ClientAuth::Roots {
			roots: listen().root,
			require: true
		}
	);
	assert_eq!(
		server.pre_handshake.as_ref().unwrap().max_per_source.get(),
		DEFAULT_MAX_HANDSHAKES_PER_SOURCE
	);
}

/// Both ports read one secret, yet the cluster listener tags its reset key with its own role.
#[test]
fn the_cluster_listener_keys_its_own_resets() {
	let mut public = moq_tokio::listen::Config::default();
	public.reset.secret = Some("reset.key".into());
	let (cluster, _) = listen().server(&public, None, None).unwrap();
	assert_eq!(cluster.reset.secret, public.reset.secret);
	assert_eq!(public.reset.label, None);
	assert_eq!(cluster.reset.label.as_deref(), Some("cluster"));
}
