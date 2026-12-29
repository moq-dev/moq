//! Client and server configuration checks and defaults.

use super::*;

#[test]
fn session_origins_default_is_isolated_and_shared_is_explicit() {
	assert!(matches!(
		MoqSessionOrigins::default(),
		MoqSessionOrigins::Separate {
			publish: None,
			consume: None
		}
	));

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let shared = MoqSessionOrigins::Shared { origin: origin.clone() };
	match shared {
		MoqSessionOrigins::Shared { origin: shared } => assert!(Arc::ptr_eq(&origin, &shared)),
		MoqSessionOrigins::Separate { .. } => unreachable!(),
	}
}

#[tokio::test]
async fn server_new_validates_the_config() {
	let server = |bind: &str| {
		MoqServer::listen(MoqServerConfig {
			bind: Some(bind.into()),
			..localhost_server()
		})
	};
	assert!(server("127.0.0.1:0").await.is_ok());
	assert!(server("[::1]:0").await.is_ok());
	assert!(server("localhost:0").await.is_ok());
	assert!(matches!(
		server("localhost:443:8443").await,
		Err(MoqError::Config { .. })
	));
	assert!(matches!(server("not-an-address").await, Err(MoqError::Config { .. })));

	let version = MoqServer::listen(MoqServerConfig {
		versions: vec!["moq-lite-99".into()],
		..localhost_server()
	})
	.await;
	assert!(matches!(version, Err(MoqError::Config { .. })));
}

/// The defaults convert back to moq-net's own, so they mean the same as no subscription.
#[test]
fn subscription_defaults_are_moq_net_defaults() {
	let defaults = moq_net::track::Subscription::try_from(moq_subscription_defaults()).unwrap();
	assert_eq!(defaults, moq_net::track::Subscription::default());
	assert_eq!(moq_subscription_defaults().delay.min, None);
	assert_eq!(
		defaults.ranges,
		[moq_net::track::Range::from(moq_net::track::Start::LATEST)]
	);
}

/// A settings UI shows these, so each must be what an unset knob actually dials with.
#[tokio::test]
async fn client_defaults_are_what_an_unset_config_dials_with() {
	let defaults = moq_client_defaults();

	let connect = moq_tokio::connect::Config::default().resolve();
	assert_eq!(
		defaults.timeout,
		connect
			.timeout
			.map(|value| MoqBound::Duration { value })
			.unwrap_or(MoqBound::Unlimited)
	);
	assert_eq!(defaults.race, Some(connect.race));
	assert_eq!(defaults.resolution_delay, Some(connect.resolution_delay));

	// Reading the defaults back through the conversion `new` uses lands on the same values.
	let quic = moq_tokio::quic::Config::try_from(defaults.quic.clone())
		.unwrap()
		.resolve();
	let unset = moq_tokio::quic::Config::default().resolve();
	assert_eq!(quic.max_streams, unset.max_streams);
	// Passed back, the defaults leave each transport at its own idle timeout, which
	// `moq_idle_timeout_defaults` reports.
	assert_eq!(defaults.quic.idle_timeout, MoqBound::Default);
	let idle = crate::session::moq_idle_timeout_defaults();
	assert_eq!(quic.idle_timeout, Some(idle.quic));
	assert_eq!(idle.qmux, Duration::from_secs(30));
	assert_eq!(quic.ping_interval, unset.ping_interval);
	assert_eq!(
		defaults.websocket,
		MoqWebSocketConfig::Enabled {
			delay: Some(moq_tokio::websocket::Config::default().resolve().delay)
		}
	);
	let backoff = moq_tokio::connection::Backoff::default();
	let crate::session::MoqReconnectMode::Redial {
		backoff: configured, ..
	} = defaults.mode.clone()
	else {
		panic!("default mode is once")
	};
	assert_eq!(configured.initial, Some(backoff.initial()));
	assert_eq!(
		configured.max,
		backoff
			.max()
			.map(|value| MoqBound::Duration { value })
			.unwrap_or(MoqBound::Unlimited)
	);
	assert_eq!(configured.timeout, backoff.timeout());
	let mut reapplied = moq_tokio::connection::Backoff::default();
	configured.apply(&mut reapplied).unwrap();
	assert_eq!(
		(reapplied.initial(), reapplied.max(), reapplied.timeout()),
		(backoff.initial(), backoff.max(), backoff.timeout())
	);

	// The backend picks these, so there is no single value to report.
	assert!(matches!(defaults.tls.trust, MoqClientTrust::System));
	assert_eq!(defaults.quic.gso, None);
	assert_eq!(defaults.quic.mtu_discovery, None);
	assert_eq!(defaults.quic.congestion_control, None);
	assert_eq!(defaults.quic.qlog, None);
	assert_eq!(defaults.quic.keylog, None);

	assert!(MoqClient::new(defaults).is_ok());
}

/// `max` and `timeout` each read unset as the default, off as no bound, and zero as zero,
/// resolving to what moq-tokio's flags `none` and `0s` do.
#[test]
fn a_backoff_bound_is_unset_off_zero_or_a_value() {
	let resolve = |backoff: MoqBackoff| {
		let mut out = moq_tokio::connection::Backoff::default();
		backoff.apply(&mut out).map(|()| (out.max(), out.timeout()))
	};
	let defaults = moq_tokio::connection::Backoff::default();
	let three = Duration::from_secs(3);
	for (backoff, expected) in [
		(MoqBackoff::default(), (defaults.max(), defaults.timeout())),
		(
			MoqBackoff {
				max: MoqBound::Unlimited,
				..Default::default()
			},
			(None, None),
		),
		(
			MoqBackoff {
				max: MoqBound::Duration { value: Duration::ZERO },
				timeout: Some(Duration::ZERO),
				..Default::default()
			},
			(Some(Duration::ZERO), Some(Duration::ZERO)),
		),
		(
			MoqBackoff {
				max: MoqBound::Duration { value: three },
				timeout: Some(three),
				..Default::default()
			},
			(Some(three), Some(three)),
		),
	] {
		assert_eq!(resolve(backoff.clone()).unwrap(), expected, "{backoff:?}");
	}
	assert!(defaults.timeout().is_none(), "unset is already off");

	let explicit_default = MoqBackoff {
		max: MoqBound::Default,
		..Default::default()
	};
	assert_eq!(resolve(explicit_default).unwrap().0, defaults.max());
}

/// The connect timeout and QUIC idle timeout use an explicit default, duration, or unlimited
/// bound without a runtime conflict bag.
#[test]
fn a_timeout_is_unset_unlimited_or_a_nonzero_value() {
	let quic = |quic: MoqQuicConfig| {
		moq_tokio::quic::Config::try_from(quic).map(|config| config.validate().map(|()| config.resolve().idle_timeout))
	};
	let unset = moq_tokio::quic::Config::default().resolve().idle_timeout;
	assert_eq!(quic(MoqQuicConfig::default()).unwrap().unwrap(), unset);
	let off = MoqQuicConfig {
		idle_timeout: MoqBound::Unlimited,
		..Default::default()
	};
	assert_eq!(quic(off).unwrap().unwrap(), None);
	let zero = MoqQuicConfig {
		idle_timeout: MoqBound::Duration { value: Duration::ZERO },
		..Default::default()
	};
	assert!(quic(zero).unwrap().is_err());
	let zero_ping = MoqQuicConfig {
		ping_interval: Some(Duration::ZERO),
		..Default::default()
	};
	assert!(quic(zero_ping).unwrap().is_err());
	let explicit = MoqQuicConfig {
		idle_timeout: MoqBound::Duration {
			value: Duration::from_secs(1),
		},
		..Default::default()
	};
	assert!(quic(explicit).unwrap().is_ok());

	let client = |timeout| {
		MoqClient::new(MoqClientConfig {
			timeout,
			..Default::default()
		})
	};
	assert!(client(MoqBound::Unlimited).is_ok());
	assert!(
		client(MoqBound::Duration {
			value: Duration::from_secs(1)
		})
		.is_ok()
	);
	assert!(matches!(
		client(MoqBound::Duration { value: Duration::ZERO }),
		Err(MoqError::Config { .. })
	));
}

/// Every listed version is one `versions` accepts.
#[tokio::test]
async fn versions_are_accepted_by_the_client() {
	let versions = moq_versions();
	assert!(!versions.is_empty());
	let client = MoqClient::new(MoqClientConfig {
		versions,
		..Default::default()
	});
	assert!(client.is_ok());
}

#[tokio::test]
async fn client_new_validates_the_connection_knobs() {
	let client = |tls: MoqClientTls, quic: MoqQuicConfig| {
		MoqClient::new(MoqClientConfig {
			tls,
			quic,
			..Default::default()
		})
	};

	let host_name = MoqClientTls {
		host_name: Some("not a host".into()),
		..Default::default()
	};
	assert!(matches!(
		client(host_name, MoqQuicConfig::default()),
		Err(MoqError::Config { .. })
	));

	let qlog = MoqQuicConfig {
		qlog: Some(std::env::temp_dir().display().to_string()),
		..Default::default()
	};
	assert!(client(MoqClientTls::default(), qlog).is_ok());
}

/// A client with `quic.keylog` on, dialing `localhost` pinned to `fingerprints`.
fn keylog_client(fingerprints: Vec<String>) -> Result<Arc<MoqClient>, MoqError> {
	MoqClient::new(MoqClientConfig {
		tls: MoqClientTls {
			trust: MoqClientTrust::Fingerprints { hashes: fingerprints },
			host_name: Some("localhost".into()),
			..Default::default()
		},
		quic: MoqQuicConfig {
			keylog: Some(true),
			..Default::default()
		},
		websocket: MoqWebSocketConfig::Disabled,
		..Default::default()
	})
}

/// `quic.keylog` reaches the backend, which refuses it without `SSLKEYLOGFILE`.
#[test]
fn client_keylog_requires_sslkeylogfile() {
	if !test_env::Env::without(&["SSLKEYLOGFILE"]).isolate() {
		return;
	}
	assert!(matches!(
		keylog_client(vec!["00".repeat(32)]),
		Err(MoqError::Config { .. })
	));
}

/// `quic.keylog` writes the client's session secrets to the file `SSLKEYLOGFILE` names.
#[tokio::test]
async fn client_keylog_writes_session_keys() {
	crate::ffi::start_host_clock();
	let path = std::env::temp_dir().join(format!("moq-ffi-keylog-{}.log", std::process::id()));
	if !test_env::Env::default().set("SSLKEYLOGFILE", &path).isolate() {
		return;
	}
	// A child's process id, and so the path it would pick, is not its parent's.
	let path = std::env::var_os("SSLKEYLOGFILE").expect("isolate sets SSLKEYLOGFILE");
	let _ = std::fs::remove_file(&path);

	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();
	let addr = server.local_addr();
	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});

	let client = keylog_client(server.cert_fingerprints()).unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(format!("https://{addr}")))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	let log = std::fs::read_to_string(&path).unwrap_or_default();
	let _ = std::fs::remove_file(&path);
	assert!(
		log.lines().any(|line| line.starts_with("CLIENT_TRAFFIC_SECRET_0 ")),
		"quic.keylog wrote no session keys: {log:?}"
	);

	session.cancel(0);
	server_session.cancel(0);
	client.cancel();
	server.cancel();
}

#[tokio::test]
async fn empty_tls_selections_never_fall_back_to_defaults() {
	for trust in [
		MoqClientTrust::Roots {
			roots: vec![],
			system: true,
		},
		MoqClientTrust::Roots {
			roots: vec![],
			system: false,
		},
		MoqClientTrust::Fingerprints { hashes: vec![] },
	] {
		let result = MoqClient::new(MoqClientConfig {
			tls: MoqClientTls {
				trust,
				..Default::default()
			},
			..Default::default()
		});
		assert!(matches!(result, Err(MoqError::Config { .. })));
	}
	for tls in [
		MoqServerTls::Files { certs: vec![] },
		MoqServerTls::Generate { hostnames: vec![] },
	] {
		let result = MoqServer::listen(MoqServerConfig {
			tls,
			bind: Some("127.0.0.1:0".into()),
			..localhost_server()
		})
		.await;
		assert!(matches!(result, Err(MoqError::Config { .. })));
	}
}
