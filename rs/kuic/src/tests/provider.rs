//! A connection runs on one crypto provider: its endpoint's.

use super::*;
use crate::endpoint::ConnectError;

/// `provider` without `suite`, as a restricted module might be.
fn without(
	provider: &rustls::crypto::CryptoProvider,
	suite: rustls::CipherSuite,
) -> Arc<rustls::crypto::CryptoProvider> {
	let mut provider = provider.clone();
	provider.cipher_suites.retain(|candidate| candidate.suite() != suite);
	Arc::new(provider)
}

fn client_on(provider: Arc<rustls::crypto::CryptoProvider>) -> client::Config {
	let mut roots = RootCertStore::empty();
	roots.add(CERTIFIED_KEY.cert.der().clone()).unwrap();
	let tls = rustls::ClientConfig::builder_with_provider(provider)
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_root_certificates(roots)
		.with_no_client_auth();
	client::Config::new(Arc::new(tls))
}

fn server_on(provider: Arc<rustls::crypto::CryptoProvider>) -> server::Config {
	let tls = rustls::ServerConfig::builder_with_provider(provider)
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(
			vec![CERTIFIED_KEY.cert.der().clone()],
			PrivateKeyDer::Pkcs8(CERTIFIED_KEY.signing_key.serialize_der().into()),
		)
		.unwrap();
	server::Config::new(Arc::new(tls))
}

/// A dial whose TLS runs on another provider than the endpoint's is refused, even one with the
/// same algorithms, so its reset tokens never come from a different backend than its packets.
#[test]
fn dial_on_another_provider_is_refused() {
	let _guard = subscribe();
	let mut endpoint = Endpoint::new(endpoint::Config::default(), true).unwrap();
	let remote = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 4433);
	let dial = |config| Dial {
		config,
		remote,
		server_name: "localhost",
	};

	let other = client_on(Arc::new((**endpoint.provider()).clone()));
	let err = endpoint.connect(Instant::now(), dial(&other)).err();
	assert_matches!(err, Some(ConnectError::ProviderMismatch));

	let same = client_on(endpoint.provider().clone());
	assert!(endpoint.connect(Instant::now(), dial(&same)).is_ok());
}

/// The endpoint runs on its server config's provider unless told otherwise, and refuses to be told
/// another.
#[test]
fn endpoint_follows_its_server_provider() {
	let _guard = subscribe();
	let provider = Arc::new((*client_provider()).clone());
	let endpoint = Endpoint::new(
		endpoint::Config {
			server: Some(server_on(provider.clone())),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	assert!(Arc::ptr_eq(endpoint.provider(), &provider));

	let err = Endpoint::new(
		endpoint::Config {
			server: Some(server_on(provider)),
			provider: Some(client_provider()),
			..endpoint::Config::default()
		},
		true,
	)
	.err();
	assert_eq!(err, Some(ConfigError::ProviderMismatch));
}

/// Reset and connection ID keys need HMAC-SHA256 and HKDF-SHA256 from the Initial suite.
#[test]
fn endpoint_needs_the_initial_suite() {
	let _guard = subscribe();
	let suite = rustls::CipherSuite::TLS13_AES_128_GCM_SHA256;
	let err = Endpoint::new(
		endpoint::Config {
			provider: Some(without(&client_provider(), suite)),
			..endpoint::Config::default()
		},
		true,
	)
	.err();
	assert_eq!(err, Some(ConfigError::MissingSuite(suite)));

	// The suite without QUIC support can't protect Initial packets, so it counts as missing.
	let mut provider = (*client_provider()).clone();
	for candidate in &mut provider.cipher_suites {
		if let rustls::SupportedCipherSuite::Tls13(tls13) = candidate
			&& tls13.common.suite == suite
		{
			let common = rustls::crypto::CipherSuiteCommon {
				suite,
				hash_provider: tls13.common.hash_provider,
				confidentiality_limit: tls13.common.confidentiality_limit,
			};
			*candidate = rustls::SupportedCipherSuite::Tls13(Box::leak(Box::new(rustls::Tls13CipherSuite {
				common,
				hkdf_provider: tls13.hkdf_provider,
				aead_alg: tls13.aead_alg,
				quic: None,
			})));
		}
	}
	let err = Endpoint::new(
		endpoint::Config {
			provider: Some(Arc::new(provider)),
			..endpoint::Config::default()
		},
		true,
	)
	.err();
	assert_eq!(err, Some(ConfigError::MissingSuite(suite)));
}

/// A server whose provider cannot seal address-validation tokens is refused when its endpoint is
/// built, and a config swapped in later refuses every connection, rather than sealing them on
/// another provider. A client never seals one, so it needs no such suite.
#[test]
fn server_needs_the_token_suite() {
	let _guard = subscribe();
	let suite = rustls::CipherSuite::TLS13_AES_256_GCM_SHA384;
	let provider = without(&client_provider(), suite);
	let err = Endpoint::new(
		endpoint::Config {
			server: Some(server_on(provider.clone())),
			..endpoint::Config::default()
		},
		true,
	)
	.err();
	assert_eq!(err, Some(ConfigError::MissingSuite(suite)));

	let mut pair = Pair::default();
	pair.server.set_server_config(Some(server_on(provider)));
	pair.begin_connect(client_config());
	pair.drive();
	pair.server.assert_no_accept();
	assert!(pair.server.connections.is_empty());
}

#[test]
fn client_needs_no_token_suite() {
	let _guard = subscribe();
	let provider = without(&client_provider(), rustls::CipherSuite::TLS13_AES_256_GCM_SHA384);
	let client = Endpoint::new(
		endpoint::Config {
			provider: Some(provider.clone()),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let server = Endpoint::new(endpoint::Config::default().with_server(server_config()), true).unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	pair.connect_with(client_on(provider));
}

/// A process provider without TLS 1.3 can't build a QUIC config, and the builders say so instead
/// of panicking.
#[test]
fn builders_need_tls13() {
	let mut provider = (*moq_crypto::provider::rind()).clone();
	provider.cipher_suites.retain(|suite| suite.tls13().is_none());
	provider.install_default().unwrap();

	let key = PrivateKeyDer::Pkcs8(CERTIFIED_KEY.signing_key.serialize_der().into());
	assert!(server::Config::with_single_cert(vec![CERTIFIED_KEY.cert.der().clone()], key).is_err());
	let mut roots = RootCertStore::empty();
	roots.add(CERTIFIED_KEY.cert.der().clone()).unwrap();
	assert!(client::Config::with_root_certificates(Arc::new(roots)).is_err());
}
