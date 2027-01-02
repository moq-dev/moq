use std::sync::atomic::{AtomicUsize, Ordering};

use kongest::Factory as _;
use moq_tokio::{quic::CongestionControl, tls::ClientAuth};

use super::*;

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Resolves no certificate: only whether one is set matters here.
#[derive(Debug)]
struct NoCertificate;

impl rustls::server::ResolvesServerCert for NoCertificate {
	fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
		None
	}
}

fn identity() -> tls::Identity {
	tls::Identity::generate(["relay.test"]).unwrap()
}

fn refused(builder: Builder, needles: &[&str]) {
	let err = builder.resolve().err().expect("refused").to_string();
	for needle in needles {
		assert!(err.contains(needle), "missing {needle:?} from {err}");
	}
}

/// A listener serving QUIC on an ephemeral port with a generated certificate.
fn quic() -> Config {
	let mut config = Config::default();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.generate = vec!["localhost".into()];
	// On the test's one thread.
	config.runtime.workers = crate::runtime::Workers::Shared;
	config.drain_timeout = Some(std::time::Duration::ZERO.into());
	config
}

/// Each hook lands on the policy of the side it names, beside what the flags said.
#[test]
fn tls_hooks_join_the_flags() {
	let new_provider = || Arc::new(rind_rustls::default_provider());
	let (listen, connect) = (new_provider(), new_provider());
	let resolver: Arc<dyn rustls::server::ResolvesServerCert> = Arc::new(NoCertificate);
	let (inbound, outbound) = (identity(), identity());

	let mut config = quic();
	config.listen.config.tls.cert = vec!["edge.crt".into()];
	config.listen.config.tls.key = vec!["edge.key".into()];
	config.connect.tls.root = vec!["mesh.pem".into()];
	let resolved = Relay::builder(config)
		.with_listen_provider(listen.clone())
		.with_listen_identity(inbound.clone())
		.with_listen_resolver(resolver.clone())
		.with_listen_reload(Default::default())
		.with_listen_client_auth(ClientAuth::Any { require: true })
		.with_connect_provider(connect.clone())
		.with_connect_identity(outbound)
		.with_connect_reload(Default::default())
		.resolve()
		.unwrap();

	let tls = &resolved.tls;
	assert!(Arc::ptr_eq(tls.provider.as_ref().unwrap(), &listen));
	assert!(Arc::ptr_eq(tls.resolver.as_ref().unwrap(), &resolver));
	assert_eq!(tls.identity.as_ref().unwrap().fingerprint(), inbound.fingerprint());
	assert_eq!(tls.client_auth, ClientAuth::Any { require: true });
	assert!(tls.reload.is_some());
	assert_eq!(
		tls.cert,
		[std::path::PathBuf::from("edge.crt")],
		"the flags still apply"
	);

	let tls = &resolved.connect_tls;
	assert!(Arc::ptr_eq(tls.provider.as_ref().unwrap(), &connect));
	assert!(matches!(tls.identity, tls::ClientIdentity::Der { .. }));
	assert!(tls.reload.is_some());
	assert_eq!(
		tls.trust,
		tls::Trust::Roots {
			roots: vec!["mesh.pem".into()],
			system: false
		}
	);
}

/// A hook the relay would never use is refused by name, as an unused flag is.
#[test]
fn a_hook_without_its_listener_is_refused() {
	type Set = fn(Builder) -> Builder;
	let listen: [(&str, Set); 5] = [
		("with_listen_provider", |relay| {
			relay.with_listen_provider(moq_tokio::crypto::provider())
		}),
		("with_listen_reload", |relay| {
			relay.with_listen_reload(Default::default())
		}),
		("with_listen_identity", |relay| relay.with_listen_identity(identity())),
		("with_listen_resolver", |relay| {
			relay.with_listen_resolver(Arc::new(NoCertificate))
		}),
		("with_listen_client_auth", |relay| {
			relay.with_listen_client_auth(ClientAuth::Any { require: true })
		}),
	];
	let mut headless = Config::default();
	headless.listen.config.enabled = Some(false);
	for (name, set) in listen {
		refused(set(headless.clone().into()), &[name, "--listen"]);
		let mut config = Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.config.tcp.tls = Some(false);
		refused(set(config.clone().into()), &[name, "--listen"]);
		// The same port with TLS serves it.
		config.listen.config.tcp.tls = Some(true);
		set(config.into()).resolve().unwrap();
		set(quic().into()).resolve().unwrap();
	}

	let cids = moq_tokio::quic::Cids::new(|_, _| Arc::new(moq_tokio::quic::RandomConnectionIdGenerator::default()));
	refused(
		Relay::builder(headless.clone()).with_listen_cids(cids.clone()),
		&["with_listen_cids"],
	);
	#[cfg(target_os = "linux")]
	refused(
		Relay::builder(headless)
			.with_quic_worker_sockets(vec![udp()])
			.with_listen_cids(cids),
		&["runtime.workers", "listen.enabled"],
	);

	let provider = moq_tokio::crypto::provider();
	refused(
		Relay::builder(quic()).with_cluster_provider(provider),
		&["with_cluster_provider", "--cluster-listen"],
	);
}

/// Two answers to one question are refused rather than ranked.
#[test]
fn a_hook_never_overrides_a_flag() {
	let mut config = quic();
	config.listen.config.tls.root = vec!["ca.pem".into()];
	let policy = ClientAuth::Roots {
		roots: vec!["ca.pem".into()],
		require: true,
	};
	refused(
		Relay::builder(config).with_listen_client_auth(policy),
		&["with_listen_client_auth", "listen.tls.root"],
	);

	let mut config = quic();
	config.connect.tls.cert = Some("relay.crt".into());
	config.connect.tls.key = Some("relay.key".into());
	refused(
		Relay::builder(config).with_connect_identity(identity()),
		&["with_connect_identity", "connect.tls.cert"],
	);
}

/// An auth server reads a presented certificate as CA-verified, so a listener that verifies none
/// leaves admission to the embedder.
#[test]
fn unverified_client_certificates_need_embedded_admission() {
	let any = || ClientAuth::Any { require: false };
	Relay::builder(quic()).with_listen_client_auth(any()).resolve().unwrap();
	let mut config = quic();
	config.auth.url = Some("http://localhost/".parse().unwrap());
	refused(
		Relay::builder(config).with_listen_client_auth(any()),
		&["ClientAuth::Any", "embedded admission"],
	);
}

/// The embedder's controller is a default the config may replace, and never joins the config.
#[test]
fn a_named_controller_wins() {
	let custom = CongestionControl::Custom(Arc::new(kongest::Unlimited));
	let resolve = |config: Config| {
		let builder = Relay::builder(config).with_congestion_control(custom.clone());
		builder.resolve().unwrap()
	};
	let resolved = resolve(quic());
	assert_eq!(resolved.quic.congestion_control, Some(custom.clone()));
	assert_eq!(resolved.config.quic.congestion_control, None);

	let mut config = quic();
	config.quic.congestion_control = Some(CongestionControl::Cubic);
	assert_eq!(resolve(config).quic.congestion_control, Some(CongestionControl::Cubic));
}

/// What a relay loaded with hooks reports as its config is still plain data.
#[test]
fn the_resolved_config_round_trips() {
	let resolved = Relay::builder(quic())
		.with_listen_provider(moq_tokio::crypto::provider())
		.with_implementation("edge/1")
		.resolve()
		.unwrap();
	assert_eq!(resolved.implementation, "edge/1");
	let read: Config = toml::from_str(&toml::to_string(&resolved.config).unwrap()).unwrap();
	assert_eq!(read.listen.config.tls, resolved.config.listen.config.tls);
	assert_eq!(read.quic, resolved.config.quic);
}

/// One relay dials another, each running on what only its builder was told: the accepting side
/// demands a certificate, the dialing side presents its in-memory one and names itself, and both
/// controllers and the shared stats registry run.
#[tokio::test]
async fn hooks_reach_the_running_relay() {
	kio::clock::host_time();
	let counting = || {
		let built = Arc::new(AtomicUsize::new(0));
		let seen = built.clone();
		let control = CongestionControl::custom(move |init| {
			seen.fetch_add(1, Ordering::Relaxed);
			Arc::new(kongest::cubic::Config::default()).build(init)
		});
		(control, built)
	};

	let (control, accepted) = counting();
	let mut upstream = Relay::builder(quic())
		.with_listen_client_auth(ClientAuth::Any { require: true })
		.with_congestion_control(control)
		.load()
		.await
		.unwrap()
		.with_signals(false);
	let addr = upstream.quic_addr().unwrap();
	let mut admissions = upstream.admissions().unwrap();
	let upstream_stop = upstream.shutdown_trigger().clone();
	let upstream = tokio::spawn(crate::task::boxed(upstream.run()));

	let certificate = identity();
	let (control, dialed) = counting();
	let mut config = quic();
	config.connect.tls.insecure = Some(true);
	config.cluster.connect = vec![crate::cluster::Peer::new(format!("moqt://{addr}"))];
	let stats = moq_net::stats::Registry::new(Default::default());
	let edge = Relay::builder(config)
		.with_connect_identity(certificate.clone())
		.with_implementation("edge/1")
		.with_congestion_control(control)
		.with_stats(stats.clone())
		.load()
		.await
		.unwrap()
		.with_signals(false);
	// The edge has no auth source either, and nobody dials it.
	let mut edge = edge;
	let _edge_admissions = edge.admissions().unwrap();
	let edge_stop = edge.shutdown_trigger().clone();
	let edge = tokio::spawn(crate::task::boxed(edge.run()));

	let admission = kio::clock::timeout(TIMEOUT, admissions.next())
		.await
		.expect("the edge dials")
		.expect("an admission");
	let request = &admission.request;
	assert_eq!(
		request.tls.as_ref().map(|peer| peer.fingerprint.as_ref()),
		Some(certificate.fingerprint())
	);
	assert_eq!(request.implementation.as_deref(), Some("edge/1"));
	assert!(accepted.load(Ordering::Relaxed) > 0, "the listener paces with its own");
	assert!(dialed.load(Ordering::Relaxed) > 0, "the dialer paces with its own");
	assert_eq!(stats.snapshot().sessions()[0].1.active(), 1);

	// A client with no certificate never reaches admission.
	let mut anonymous = moq_tokio::connect::Config::default();
	anonymous.tls.insecure = Some(true);
	let client = anonymous.init(Default::default()).unwrap().with_reconnect(false);
	let url: url::Url = format!("moqt://{addr}").parse().unwrap();
	let refused = kio::clock::timeout(TIMEOUT, client.connect(url)).await.unwrap();
	assert!(refused.is_err(), "the policy requires a certificate");

	drop(admission);
	edge_stop.start();
	upstream_stop.start();
	edge.await.unwrap().unwrap();
	upstream.await.unwrap().unwrap();
}

#[test]
fn cid_hooks_stay_out_of_serialized_config() {
	let generator: Arc<dyn moq_tokio::quic::CidGenerator> =
		Arc::new(moq_tokio::quic::RandomConnectionIdGenerator::default());
	let resolved = Relay::builder(quic()).with_listen_cids(generator).resolve().unwrap();
	assert!(resolved.listen_cids.is_some());
	assert!(resolved.config.listen.config.cids.is_none());
}

#[test]
fn cid_fields_on_relay_config_are_refused() {
	let generator = Arc::new(moq_tokio::quic::RandomConnectionIdGenerator::default());
	let cids = moq_tokio::quic::Cids::new(move |_, _| generator.clone());
	let mut config = quic();
	config.listen.config.cids = Some(cids);
	refused(
		Relay::builder(config),
		["Relay::builder(config).with_listen_cids"].as_slice(),
	);
}

#[test]
fn cid_hooks_reject_quic_lb_ids() {
	let mut config = quic();
	config.listen.routing.lb.id = Some("ab".parse().unwrap());
	let generator = Arc::new(moq_tokio::quic::RandomConnectionIdGenerator::default());
	let cids = moq_tokio::quic::Cids::new(move |_, _| generator.clone());
	refused(
		Relay::builder(config).with_listen_cids(cids),
		&["with_listen_cids", "listen.lb.id"],
	);
}

#[test]
fn cluster_cid_hooks_are_carried_separately() {
	let mut config = quic();
	config.cluster.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.cluster.listen.cert = vec!["cluster.crt".into()];
	config.cluster.listen.key = vec!["cluster.key".into()];
	config.cluster.listen.root = vec!["cluster-ca.pem".into()];
	let generator = Arc::new(moq_tokio::quic::RandomConnectionIdGenerator::default());
	let cids = moq_tokio::quic::Cids::new(move |_, _| generator.clone());
	let resolved = Relay::builder(config).with_cluster_cids(cids).resolve().unwrap();
	assert!(resolved.cluster_cids.is_some());
	assert!(resolved.config.cluster.listen.bind.is_some());
}

fn udp() -> std::net::UdpSocket {
	std::net::UdpSocket::bind("127.0.0.1:0").unwrap()
}

/// A lone socket is served from the shared runtime, and refused where workers were asked for.
#[test]
fn a_quic_socket_settles_on_the_shared_runtime() {
	use crate::runtime::Workers;

	let mut config = quic();
	config.runtime.workers = Workers::Auto;
	let resolved = Relay::builder(config.clone())
		.with_quic_socket(udp())
		.resolve()
		.unwrap();
	assert_eq!(resolved.config.runtime.workers, Workers::Shared);

	let mut counted = config.clone();
	counted.runtime.workers = Workers::Count(std::num::NonZeroU16::MIN);
	refused(
		Relay::builder(counted).with_quic_socket(udp()),
		&["with_quic_socket", "runtime.workers"],
	);
	config.runtime.io_uring = Some(true);
	refused(
		Relay::builder(config).with_quic_socket(udp()),
		&["with_quic_socket", "runtime.io_uring"],
	);
}

/// Any supplied socket conflicts with taking them all from a predecessor.
#[test]
fn supplied_sockets_are_refused_beside_handoff() {
	let mut config = quic();
	config.runtime.workers = crate::runtime::Workers::Auto;
	config.handoff.socket = Some("/nonexistent/handoff.sock".into());
	refused(
		Relay::builder(config.clone()).with_quic_socket(udp()),
		&["handoff.socket", "with_quic_socket"],
	);
	#[cfg(target_os = "linux")]
	refused(
		Relay::builder(config).with_quic_worker_sockets(vec![udp()]),
		&["handoff.socket", "with_quic_worker_sockets"],
	);
}

/// A list of sockets sets the worker count, or has to match the one configured.
#[cfg(target_os = "linux")]
#[test]
fn worker_sockets_set_the_worker_count() {
	use crate::runtime::Workers;

	let cids = || moq_tokio::quic::Cids::new(|_, _| Arc::new(moq_tokio::quic::RandomConnectionIdGenerator::default()));
	let count = |count| Workers::Count(std::num::NonZeroU16::new(count).unwrap());
	let relay = |workers, sockets| {
		let mut config = quic();
		config.runtime.workers = workers;
		Relay::builder(config).with_quic_worker_sockets((0..sockets).map(|_| udp()).collect())
	};

	for workers in [Workers::Shared, Workers::Auto, count(2)] {
		let resolved = relay(workers, 2).with_listen_cids(cids()).resolve().unwrap();
		assert_eq!(resolved.config.runtime.workers, count(2));
	}
	refused(
		relay(count(3), 2).with_listen_cids(cids()),
		&["runtime.workers", "3 workers", "2 sockets"],
	);
	refused(
		relay(Workers::Auto, 0).with_listen_cids(cids()),
		&["at least one socket"],
	);
	refused(relay(Workers::Auto, 2), &["with_listen_cids"]);
	refused(
		relay(Workers::Auto, 2).with_listen_cids(cids()).with_quic_socket(udp()),
		&["with_quic_socket", "with_quic_worker_sockets"],
	);
}

#[cfg(feature = "web")]
#[tokio::test]
async fn headless_https_can_use_a_resolver() {
	let mut config = Config::default();
	config.listen.config.enabled = Some(false);
	config.web.https.listen = Some("127.0.0.1:0".parse().unwrap());
	let relay = Relay::builder(config)
		.with_https_resolver(Arc::new(NoCertificate))
		.load()
		.await
		.unwrap();
	assert!(relay.web_addrs().https.is_some());
	assert!(relay.quic_addr().is_none());
}

#[cfg(feature = "web")]
#[test]
fn standalone_metrics_count_hidden_stats_paths() {
	let mut config = quic();
	config.internal.listen = Some("127.0.0.1:0".parse().unwrap());
	let stats = Relay::builder(config).resolve().unwrap().stats;
	assert!(!stats.is_full());
	moq_net::fuzz::bump_publisher_bytes(
		&stats,
		moq_net::Path::from_static(".stats/node/test"),
		&Default::default(),
		17,
	);
	assert_eq!(stats.snapshot().traffic()[0].2.bytes, 17);
}

#[tokio::test]
async fn an_injected_registry_refuses_an_explicit_mode() {
	for mode in [crate::stats::Mode::Aggregate, crate::stats::Mode::Off] {
		let mut config = quic();
		config.stats.mode = Some(mode);
		let result = Relay::builder(config)
			.with_stats(moq_net::stats::Registry::disabled())
			.load()
			.await;
		let error = result.err().expect("conflicting stats choices").to_string();
		assert!(error.contains("with_stats") && error.contains("stats.mode"), "{error}");
	}
}
