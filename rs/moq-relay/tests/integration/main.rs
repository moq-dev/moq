//! Every integration test, linked into one binary.
//!
//! Each `tests/*.rs` file is its own crate that links this package and its
//! dependencies again, so add new integration tests here as a module.
//! `drills.rs` stays apart so `just test drill` builds only the drills.
//! Relay fixtures opt out of process signals with `with_signals(false)`: only
//! `shutdown_signal` owns those signals, which reach every listener in this process.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

mod activity;
mod auth_lifetime;
// Its listeners are the simulator (`_test`) and the io_uring workers.
#[cfg(any(feature = "_test", uring))]
mod bitrate_caps;
#[cfg(feature = "_test")]
mod cache_pins;
mod certificate_chain;
mod cluster_close;
#[cfg(feature = "_test")]
mod cluster_drain;
mod cluster_idle;
mod cluster_one_socket;
#[cfg(feature = "_test")]
mod cluster_peers;
mod cluster_reset;
#[cfg(feature = "_test")]
mod cluster_two_sessions;
#[cfg(feature = "_test")]
mod cluster_unknown;
#[cfg(feature = "_test")]
mod connection;
mod docs;
#[cfg(feature = "_test")]
mod drain;
mod drain_dialed;
mod drain_http;
mod egress;
mod embed;
// `kio::clock::sim::Replay` seeds each case through glibc's `getrandom`.
#[cfg(all(feature = "_test", target_os = "linux", target_env = "gnu"))]
mod fault_schedules;
#[cfg(feature = "_test")]
mod federation;
#[cfg(feature = "_test")]
mod goaway_cluster;
mod handoff;
mod hidden_cluster;
mod implementation;
mod js_links;
mod lan_mesh;
mod logs;
mod memory;
mod peer_limits;
#[cfg(feature = "_test")]
mod peer_link;
mod public_rules;
#[cfg(feature = "_test")]
mod publisher_cap;
#[cfg(feature = "_test")]
mod quic_sim;
mod refusals;
mod released_cli;
mod runtime_uring;
mod runtime_workers;
mod session_revalidate;
mod shutdown_signal;
mod smoke;
mod stack;
#[cfg(feature = "_test")]
mod stalled_reader;
mod startup;
#[cfg(feature = "_test")]
mod stats_cache;
mod supplied_sockets;
mod tenant_matrix;
// Rotations are awaited through the OS file watcher, whose timing only Linux keeps short.
#[cfg(target_os = "linux")]
mod tls_metrics;
#[cfg(feature = "_test")]
mod transport_peer_history;
mod tunnels;
mod upstream_links;
mod wire_stats;

#[cfg(all(feature = "_test", target_os = "linux", target_env = "gnu"))]
kio::clock::sim::replayable!();

/// A registry shared by the relay and one external stats publisher.
fn stats_registry() -> moq_net::stats::Registry {
	stats_registry_with_depth(0)
}

fn stats_registry_with_depth(depth: usize) -> moq_net::stats::Registry {
	moq_net::stats::Registry::new(
		moq_net::stats::Config::new()
			.with_exclude(".stats".parse().unwrap())
			.with_bucket_depth(depth),
	)
}

/// Run an embedder's publisher alongside its relay. The guard keeps the origin
/// alive while the final frames are written, even with no dialed links.
fn run_with_stats(
	relay: moq_relay::Relay,
	node: &str,
	interval: std::time::Duration,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
	let cluster = relay.cluster();
	let config = moq_stats::produce::Config::new(cluster.origin.clone(), cluster.stats.clone())
		.with_node(moq_net::Path::new(node).unwrap())
		.with_interval(interval);
	let (producer, publisher) = moq_stats::Producer::new(config).unwrap();
	let left = relay.accepted_left();
	tokio::spawn(async move {
		let publish = async move {
			let mut running = std::pin::pin!(publisher.run());
			let _guard = tokio::select! {
				biased;
				() = &mut running => panic!("publisher stopped before the drain"),
				guard = left => guard,
			};
			producer.finish();
			running.await;
		};
		let mut run = std::pin::pin!(relay.run());
		tokio::select! {
			result = &mut run => result,
			() = publish => run.await,
		}
	})
}

/// Keep small loopback fixtures independent of host memory and cgroup pressure.
/// Fixed pin sizing also avoids probing system memory at every startup.
fn relay_config() -> moq_relay::Config {
	let mut config = moq_relay::Config::default();
	config.cache.headroom = Some(moq_relay::Size::NONE);
	config.cache.pins = Some((1u64 << 20).into());
	config
}

/// A certificate handle for a web stack, which only reads it to publish fingerprints.
fn certificates() -> moq_tokio::tls::Certificates {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
	let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).expect("cert params");
	params.serial_number = Some(1u64.into());
	let cert = params.self_signed(&key).expect("self-signed cert");
	moq_tokio::tls::Certificates::from_pem(cert.pem().as_bytes()).expect("certificates")
}

/// Make the test runtime's clock one that only the test moves, wall time included, so
/// the relay's timers fire only on `advance` while its sockets stay real. Call it before
/// anything reads the clock.
fn manual() -> kio::clock::Installed {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current())
}

/// Build a cluster and spawn its driver, the way an embedding edge runs one. A
/// failed driver panics its task.
fn spawn_cluster(mut options: moq_relay::cluster::Options) -> moq_relay::cluster::Cluster {
	// Unbounded unless the test brings a cache, so evictions never depend on host memory.
	options.cache.get_or_insert_with(moq_relay::cache::Cache::unbounded);
	let (cluster, driver) = moq_relay::cluster::Cluster::new(options).expect("cluster init");
	tokio::spawn(async move {
		if let Err(err) = driver.run().await {
			panic!("cluster driver failed: {err:#}");
		}
	});
	cluster
}

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// A self-signed `localhost` certificate on disk, returning its certificate and key paths.
///
/// Ed25519, whose signatures never vary in length as ECDSA's do: a handshake a byte longer moves
/// a simulated schedule, which then no longer replays.
fn certificate(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("keypair");
	let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("cert params");
	params.serial_number = Some(1u64.into());
	let cert = params.self_signed(&key).expect("self-signed cert");
	let cert_path = dir.join("cert.pem");
	let key_path = dir.join("key.pem");
	std::fs::write(&cert_path, cert.pem()).expect("write cert");
	std::fs::write(
		&key_path,
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)
	.expect("write key");
	(cert_path, key_path)
}

/// A CA on disk plus a client certificate it signed, for mTLS. Returns the
/// root, the client's certificate, and its key.
fn signed_client(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
	let ca_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("ca keypair");
	let mut ca_params = rcgen::CertificateParams::new(Vec::new()).expect("ca params");
	ca_params.serial_number = Some(1u64.into());
	ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
	ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign, rcgen::KeyUsagePurpose::CrlSign];
	ca_params
		.distinguished_name
		.push(rcgen::DnType::CommonName, "moq test ca");
	let ca = rcgen::CertifiedIssuer::self_signed(ca_params, ca_key).expect("self-signed ca");

	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("client keypair");
	let mut params = rcgen::CertificateParams::new(vec!["client.localhost".to_string()]).expect("client params");
	params.serial_number = Some(0xabcdu64.into());
	params.use_authority_key_identifier_extension = true;
	params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
	let cert = params.signed_by(&key, &ca).expect("signed client cert");

	let root_path = dir.join("ca.pem");
	let cert_path = dir.join("client.pem");
	let key_path = dir.join("client.key.pem");
	std::fs::write(&root_path, ca.pem()).expect("write ca");
	std::fs::write(&cert_path, cert.pem()).expect("write client cert");
	std::fs::write(
		&key_path,
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)
	.expect("write client key");
	(root_path, cert_path, key_path)
}

/// A one-shot client that trusts any certificate and dials from IPv4 loopback.
fn client() -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().expect("parse bind"));
	config
		.init(Default::default())
		.expect("client init")
		.with_reconnect(false)
}

/// A client TLS config that trusts any certificate, for dialing the transport directly.
fn insecure_tls() -> rustls::ClientConfig {
	let mut tls = moq_tokio::tls::Connect::default();
	tls.trust = moq_tokio::tls::Trust::Insecure;
	tls.build().expect("tls config")
}

/// The next route and whether it is active.
async fn next_update(announced: &mut moq_net::origin::Routes) -> Option<(moq_net::announce::Announce, bool)> {
	match announced.next().await? {
		moq_net::origin::RouteEvent {
			kind:
				moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update | moq_net::origin::RouteKind::Restart,
			announce: route,
			..
		} => Some((route, true)),
		moq_net::origin::RouteEvent {
			kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
			announce: route,
			..
		} => Some((route, false)),
		other => panic!("unexpected route event {other:?}"),
	}
}

/// What each custom generator was built for and how many IDs it issued.
pub(crate) type Issued = std::sync::Arc<std::sync::Mutex<Vec<((u16, Option<moq_relay::Shard>), usize)>>>;

pub(crate) fn counting_cids() -> (moq_relay::Cids, Issued) {
	struct Counting {
		inner: moq_relay::RandomConnectionIdGenerator,
		issued: Issued,
		index: usize,
	}
	impl moq_relay::CidGenerator for Counting {
		fn generate_cid(&self) -> moq_relay::ConnectionId {
			self.issued.lock().unwrap()[self.index].1 += 1;
			self.inner.generate_cid()
		}
		fn validate(&self, cid: moq_relay::ConnectionId) -> bool {
			self.inner.validate(cid)
		}
		fn cid_len(&self) -> usize {
			self.inner.cid_len()
		}
		fn entropy_bits(&self) -> u32 {
			self.inner.entropy_bits()
		}
	}
	let issued = Issued::default();
	let built = issued.clone();
	let cids = moq_relay::Cids::new(move |worker, shard| {
		let mut inner = moq_relay::RandomConnectionIdGenerator::default();
		if let Some(shard) = &shard {
			inner.set_shard(shard.index(), shard.count(), shard.handoff());
		}
		let mut list = built.lock().unwrap();
		list.push(((worker, shard), 0));
		std::sync::Arc::new(Counting {
			inner,
			issued: built.clone(),
			index: list.len() - 1,
		})
	});
	(cids, issued)
}
