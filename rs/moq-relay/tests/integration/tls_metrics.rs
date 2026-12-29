//! Served certificate expiry and failed reloads reach `/metrics`, per TLS listener.

use std::path::{Path, PathBuf};
use std::time::Duration;

use moq_relay::{Config, Relay};

use crate::signed_client;

/// A `localhost` certificate and key on disk, whose certificate can be rotated.
struct Pair {
	cert: PathBuf,
	key: PathBuf,
	signer: rind_rcgen::KeyPair,
}

impl Pair {
	fn new(dir: &Path, name: &str, year: i32) -> Self {
		let signer = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
		let pair = Self {
			cert: dir.join(format!("{name}.pem")),
			key: dir.join(format!("{name}.key.pem")),
			signer,
		};
		let key = pem::encode(&pem::Pem::new("PRIVATE KEY", pair.signer.serialized_der()));
		std::fs::write(&pair.key, key).expect("write key");
		pair.rotate(year);
		pair
	}

	/// Replace the certificate, for the same key, with one that expires as `year` starts.
	fn rotate(&self, year: i32) {
		let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("cert params");
		params.serial_number = Some(1u64.into());
		params.not_after = rcgen::date_time_ymd(year, 1, 1);
		self.install(&params.self_signed(&self.signer).expect("self-signed cert").pem());
	}

	/// Rename the new certificate into place, so a reload never reads half of one.
	fn install(&self, pem: &str) {
		let staged = self.cert.with_extension("staged");
		std::fs::write(&staged, pem).expect("write cert");
		std::fs::rename(&staged, &self.cert).expect("install cert");
	}
}

/// The unix time `year` starts at, as a sample prints it.
fn unix(year: i32) -> String {
	rcgen::date_time_ymd(year, 1, 1).unix_timestamp().to_string()
}

async fn load(mut config: Config) -> Relay {
	let _ = rind_rustls::default_provider().install_default();
	config.drain_timeout = Some(Duration::ZERO.into());
	Relay::load(config).await.expect("load relay").with_signals(false)
}

/// Every `moq_relay_tls_*` sample in a scrape, by series.
async fn scrape(relay: &Relay) -> Vec<(String, String)> {
	use axum::{body, http::Request};
	use tower_service::Service;

	let request = Request::get("/metrics").body(body::Body::empty()).unwrap();
	let response = relay.internal().routes().call(request).await.unwrap();
	let bytes = body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	std::str::from_utf8(&bytes)
		.unwrap()
		.lines()
		.filter_map(|line| line.strip_prefix("moq_relay_tls_")?.rsplit_once(' '))
		.map(|(series, value)| (series.to_string(), value.to_string()))
		.collect()
}

fn expiry(listener: &str, index: usize) -> String {
	format!(r#"certificate_not_after_seconds{{listener="{listener}",index="{index}",name="localhost"}}"#)
}

fn failures(listener: &str) -> String {
	format!(r#"reload_failures_total{{listener="{listener}"}}"#)
}

/// Scrape until `series` satisfies `done`, then return every sample. The files are watched
/// by the OS, which reports on its own thread, so this waits on the host clock.
async fn until(relay: &Relay, series: &str, done: impl Fn(&str) -> bool) -> Vec<(String, String)> {
	let start = kio::clock::now();
	loop {
		let samples = scrape(relay).await;
		let (_, value) = samples.iter().find(|(name, _)| name == series).expect("series");
		if done(value) {
			return samples;
		}
		assert!(start.elapsed() < Duration::from_secs(30), "{series} stuck at {value}");
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
}

/// Every listener reports its own certificates from the first scrape, including two for one
/// name, then follows a good rotation and counts a bad one without losing the expiry.
#[tokio::test]
async fn each_listener_reports_its_certificates() {
	kio::clock::host_time(); // Real sockets and a real OS file watcher.
	let dir = tempfile::tempdir().expect("tempdir");
	let (root, ..) = signed_client(dir.path());
	let quic = [
		Pair::new(dir.path(), "quic-0", 2030),
		// Expired, which must not stop the relay from starting.
		Pair::new(dir.path(), "quic-1", 2001),
	];
	let https = Pair::new(dir.path(), "https", 2032);
	let cluster = Pair::new(dir.path(), "cluster", 2033);

	let mut config = crate::relay_config();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.cert = quic.iter().map(|pair| pair.cert.clone()).collect();
	config.listen.config.tls.key = quic.iter().map(|pair| pair.key.clone()).collect();
	config.web.https.listen = Some("127.0.0.1:0".parse().unwrap());
	config.web.https.cert = vec![https.cert.clone()];
	config.web.https.key = vec![https.key.clone()];
	config.cluster.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.cluster.listen.cert = vec![cluster.cert.clone()];
	config.cluster.listen.key = vec![cluster.key.clone()];
	config.cluster.listen.root = vec![root];
	let relay = load(config).await;

	let mut expected = vec![
		(expiry("quic", 0), unix(2030)),
		(expiry("quic", 1), unix(2001)),
		(expiry("https", 0), unix(2032)),
		(expiry("cluster", 0), unix(2033)),
		(failures("quic"), "0".to_string()),
		(failures("https"), "0".to_string()),
		(failures("cluster"), "0".to_string()),
	];
	assert_eq!(scrape(&relay).await, expected);

	for (row, pair, listener) in [(1, &quic[1], "quic"), (2, &https, "https"), (3, &cluster, "cluster")] {
		let year = 2040 + row as i32;
		pair.rotate(year);
		expected[row].1 = unix(year);
		let series = expected[row].0.clone();
		let samples = until(&relay, &series, |value| value == unix(year)).await;
		assert_eq!(samples[..4], expected[..4], "the rotation changed another certificate");
		assert!(
			samples.contains(&(failures(listener), "0".to_string())),
			"another listener's bad rotation was counted here: {samples:?}"
		);

		// The OS may report one rename several times, so only a nonzero count is certain.
		pair.install("broken");
		let samples = until(&relay, &failures(listener), |value| value != "0").await;
		assert_eq!(samples[..4], expected[..4], "a failed reload changed what is served");
	}
}

/// A stream-only relay reports TLS over TCP under its own name, and nothing without TLS.
#[tokio::test]
async fn a_stream_only_relay_reports_only_the_tls_it_serves() {
	kio::clock::host_time(); // Real sockets.
	let dir = tempfile::tempdir().expect("tempdir");
	let pair = Pair::new(dir.path(), "tcp", 2030);
	let mut config = crate::relay_config();
	config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.runtime.workers = moq_relay::runtime::Workers::Auto;
	config.auth.public = vec![moq_auth::Prefix::all()];
	let plain = load(config.clone()).await;
	assert_eq!(plain.quic_addr(), None, "auto workers must not open a QUIC port");
	assert_eq!(scrape(&plain).await, []);

	config.listen.config.tcp.tls = Some(true);
	config.listen.config.tls.cert = vec![pair.cert.clone()];
	config.listen.config.tls.key = vec![pair.key.clone()];
	let expected = [(expiry("tcp", 0), unix(2030)), (failures("tcp"), "0".to_string())];
	assert_eq!(scrape(&load(config).await).await, expected);
}
