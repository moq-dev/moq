use anyhow::Context;
use bytes::{Bytes, BytesMut};
use kio::clock::Instant;
use moq_net::loopback;
use reqwest::{StatusCode, header};
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

/// How long any single request may take.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Build a reqwest client for `url` with RFC-compliant HTTP caching (honors `Cache-Control`,
/// `ETag`, `Last-Modified`). The API uses its own server trust while presenting
/// the supplied client identity, so an mTLS-gated endpoint can identify the relay.
///
/// `localhost` is pinned to loopback instead of resolved, since plaintext HTTP
/// is accepted only on loopback. Proxies are disabled because the API endpoint is explicit
/// and a proxy would answer from another host.
///
/// Used by the cluster's peer-list polling (`--cluster-api-url`).
pub(crate) fn build(
	_url: &Url,
	tls: &rustls::ClientConfig,
	roots: &[std::path::PathBuf],
) -> anyhow::Result<CachedClient> {
	let builder = reqwest::Client::builder()
		.no_proxy()
		.timeout(REQUEST_TIMEOUT)
		.redirect(reqwest::redirect::Policy::none())
		.resolve_to_addrs(loopback::NAME, &loopback::ADDRS)
		.use_preconfigured_tls(server_tls(tls, roots)?);
	let client = builder.build().context("failed to build HTTP client")?;

	Ok(CachedClient {
		client,
		entry: Mutex::new(None),
	})
}

/// A conditional GET cache for the single cluster API endpoint.
pub(crate) struct CachedClient {
	client: reqwest::Client,
	entry: Mutex<Option<CacheEntry>>,
}

struct CacheEntry {
	url: Url,
	body: Bytes,
	etag: Option<String>,
	last_modified: Option<String>,
	max_age: Duration,
	fresh_until: Instant,
}

pub(crate) struct CachedResponse {
	pub(crate) status: StatusCode,
	pub(crate) body: Bytes,
}

impl CachedClient {
	/// Build an uncached request, used by tests for redirect and TLS behavior.
	#[cfg(test)]
	pub(crate) fn request(&self, url: &Url) -> reqwest::RequestBuilder {
		self.client.get(url.clone())
	}

	/// Fetch one URL, serving fresh content and conditionally revalidating stale content.
	pub(crate) async fn get(&self, url: Url) -> anyhow::Result<CachedResponse> {
		let previous = {
			let entry = self.entry.lock().expect("HTTP cache lock poisoned");
			entry.as_ref().filter(|entry| entry.url == url).map(|entry| {
				if entry.fresh_until > kio::clock::now() {
					return (Some(entry.body.clone()), None, None);
				}
				(None, entry.etag.clone(), entry.last_modified.clone())
			})
		};
		if let Some((Some(body), _, _)) = previous {
			return Ok(CachedResponse {
				status: StatusCode::OK,
				body,
			});
		}

		let (_, etag, last_modified) = previous.unwrap_or((None, None, None));
		let mut request = self.client.get(url.clone());
		if let Some(etag) = etag {
			request = request.header(header::IF_NONE_MATCH, etag);
		}
		if let Some(last_modified) = last_modified {
			request = request.header(header::IF_MODIFIED_SINCE, last_modified);
		}
		let mut response = request.send().await.context("cluster.api.url request failed")?;
		let status = response.status();
		let headers = response.headers().clone();
		let max_age = cache_max_age(&headers);

		if status == StatusCode::NOT_MODIFIED {
			let mut cached = self.entry.lock().expect("HTTP cache lock poisoned");
			let Some(entry) = cached.as_mut().filter(|entry| entry.url == url) else {
				anyhow::bail!("cluster.api.url returned 304 without a cached response")
			};
			if let Some(etag) = headers.get(header::ETAG).and_then(|value| value.to_str().ok()) {
				entry.etag = Some(etag.to_owned());
			}
			if let Some(last_modified) = headers.get(header::LAST_MODIFIED).and_then(|value| value.to_str().ok()) {
				entry.last_modified = Some(last_modified.to_owned());
			}
			let body = entry.body.clone();
			if cache_no_store(&headers) {
				*cached = None;
			} else {
				if headers.contains_key(header::CACHE_CONTROL) {
					entry.max_age = max_age;
				}
				entry.fresh_until = kio::clock::now().saturating_add(entry.max_age);
			}
			return Ok(CachedResponse {
				status: StatusCode::OK,
				body,
			});
		}

		const MAX_BODY: usize = 1 << 20;
		let mut body = BytesMut::new();
		while let Some(chunk) = response.chunk().await.context("failed to read cluster.api.url body")? {
			if body.len().saturating_add(chunk.len()) > MAX_BODY {
				anyhow::bail!("cluster.api.url response body exceeds {MAX_BODY} bytes");
			}
			body.extend_from_slice(&chunk);
		}
		let body = body.freeze();
		if status.is_success() && !cache_no_store(&headers) {
			*self.entry.lock().expect("HTTP cache lock poisoned") = Some(CacheEntry {
				url,
				body: body.clone(),
				etag: header_value(&headers, header::ETAG),
				last_modified: header_value(&headers, header::LAST_MODIFIED),
				max_age,
				fresh_until: kio::clock::now().saturating_add(max_age),
			});
		} else if cache_no_store(&headers) {
			*self.entry.lock().expect("HTTP cache lock poisoned") = None;
		}
		Ok(CachedResponse { status, body })
	}
}

fn header_value(headers: &reqwest::header::HeaderMap, name: header::HeaderName) -> Option<String> {
	headers
		.get(name)
		.and_then(|value| value.to_str().ok())
		.map(str::to_owned)
}

fn cache_directives(headers: &header::HeaderMap) -> impl Iterator<Item = &str> {
	headers
		.get_all(header::CACHE_CONTROL)
		.iter()
		.filter_map(|value| value.to_str().ok())
		.flat_map(|value| value.split(','))
		.map(str::trim)
}

fn cache_no_store(headers: &header::HeaderMap) -> bool {
	cache_directives(headers).any(|directive| directive.eq_ignore_ascii_case("no-store"))
}

fn cache_max_age(headers: &header::HeaderMap) -> Duration {
	if cache_directives(headers)
		.any(|directive| directive.eq_ignore_ascii_case("no-cache") || directive.eq_ignore_ascii_case("no-store"))
	{
		return Duration::ZERO;
	}
	cache_directives(headers)
		.filter_map(|directive| {
			let (name, value) = directive.split_once('=')?;
			name.trim().eq_ignore_ascii_case("max-age").then_some(value)
		})
		.find_map(|age| age.trim().parse::<u64>().ok().map(Duration::from_secs))
		.unwrap_or(Duration::ZERO)
}

/// Verify an HTTP server with its own roots, using the provider and client identity from the supplied TLS config.
pub(crate) fn server_tls(
	tls: &rustls::ClientConfig,
	roots: &[std::path::PathBuf],
) -> anyhow::Result<rustls::ClientConfig> {
	let mut config = moq_tokio::tls::Connect::default();
	config.provider = Some(tls.crypto_provider().clone());
	if !roots.is_empty() {
		config.trust = moq_tokio::tls::Trust::Roots {
			roots: roots.to_vec(),
			system: false,
		};
	}
	let mut client = config.build().context("failed to build HTTP server trust")?;
	// The mesh verifier, hostname override and pins do not apply to HTTP servers.
	// Share the identity resolver so certificate reloads reach both clients.
	client.client_auth_cert_resolver = tls.client_auth_cert_resolver.clone();
	// A resumed session would keep authenticating as the certificate it began
	// with, so a reloaded one must handshake in full, as on the dialer.
	if client.client_auth_cert_resolver.has_certs() {
		client.resumption = rustls::client::Resumption::disabled();
	}
	Ok(client)
}

#[cfg(test)]
mod tests {
	use super::*;
	use rcgen::CertificateParams;
	use rind_rcgen::KeyPair;
	use rustls::pki_types::PrivateKeyDer;
	use std::{path::PathBuf, sync::Arc};
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	async fn read_headers(stream: &mut tokio::net::TcpStream) -> String {
		let mut request = Vec::new();
		loop {
			let mut data = [0; 1024];
			let count = stream.read(&mut data).await.unwrap();
			assert!(count > 0);
			request.extend_from_slice(&data[..count]);
			if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
				return String::from_utf8_lossy(&request[..end]).into_owned();
			}
		}
	}

	async fn serve(listener: tokio::net::TcpListener, responses: &[&str]) -> Vec<String> {
		let mut requests = Vec::new();
		for response in responses {
			let (mut stream, _) = listener.accept().await.unwrap();
			requests.push(read_headers(&mut stream).await);
			stream.write_all(response.as_bytes()).await.unwrap();
			stream.shutdown().await.unwrap();
		}
		requests
	}

	fn http_client(url: &Url) -> CachedClient {
		moq_tokio::crypto::install_default();
		let tls = moq_tokio::tls::Connect::default().build().unwrap();
		build(url, &tls, &[]).unwrap()
	}

	#[tokio::test]
	async fn cache_fresh_max_age_skips_round_trip() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url: Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let server = tokio::spawn(serve(
			listener,
			&["HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]"],
		));
		let client = http_client(&url);
		assert_eq!(client.get(url.clone()).await.unwrap().body, b"[]".as_slice());
		assert_eq!(client.get(url).await.unwrap().body, b"[]".as_slice());
		assert_eq!(server.await.unwrap().len(), 1);
	}

	#[tokio::test]
	async fn cache_etag_revalidates_with_not_modified() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url: Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let server = tokio::spawn(serve(
			listener,
			&[
				"HTTP/1.1 200 OK\r\nCache-Control: max-age=0\r\nETag: \"v1\"\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
				"HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
			],
		));
		let client = http_client(&url);
		client.get(url.clone()).await.unwrap();
		let response = client.get(url).await.unwrap();
		assert_eq!(response.status, StatusCode::OK);
		assert_eq!(response.body, b"[]".as_slice());
		let requests = server.await.unwrap();
		assert!(
			requests[1].to_ascii_lowercase().contains("if-none-match: \"v1\""),
			"{}",
			requests[1]
		);
	}

	#[tokio::test]
	async fn cache_last_modified_revalidates_with_not_modified() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url: Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let server = tokio::spawn(serve(
			listener,
			&[
				"HTTP/1.1 200 OK\r\nCache-Control: max-age=0\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
				"HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
			],
		));
		let client = http_client(&url);
		client.get(url.clone()).await.unwrap();
		let response = client.get(url).await.unwrap();
		assert_eq!(response.body, b"[]".as_slice());
		let requests = server.await.unwrap();
		assert!(
			requests[1]
				.to_ascii_lowercase()
				.contains("if-modified-since: wed, 21 oct 2015 07:28:00 gmt"),
			"{}",
			requests[1]
		);
	}

	#[test]
	fn a_later_no_store_overrides_freshness() {
		let mut headers = header::HeaderMap::new();
		headers.append(header::CACHE_CONTROL, "max-age=60".parse().unwrap());
		headers.append(header::CACHE_CONTROL, "private, NO-STORE".parse().unwrap());
		assert!(cache_no_store(&headers));
		assert_eq!(cache_max_age(&headers), Duration::ZERO);
	}

	#[test]
	fn cache_control_combines_all_fields() {
		let mut headers = header::HeaderMap::new();
		headers.append(header::CACHE_CONTROL, "public".parse().unwrap());
		headers.append(header::CACHE_CONTROL, "max-age=60".parse().unwrap());
		assert_eq!(cache_max_age(&headers), Duration::from_secs(60));
		headers.append(header::CACHE_CONTROL, "no-cache".parse().unwrap());
		assert_eq!(cache_max_age(&headers), Duration::ZERO);
		assert!(!cache_no_store(&headers));
	}

	#[tokio::test]
	async fn cache_no_store_does_not_reuse_response() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url: Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let server = tokio::spawn(serve(
			listener,
			&[
				"HTTP/1.1 200 OK\r\nCache-Control: no-store, max-age=60\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
				"HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
			],
		));
		let client = http_client(&url);
		client.get(url.clone()).await.unwrap();
		client.get(url).await.unwrap();
		assert_eq!(server.await.unwrap().len(), 2);
	}

	#[tokio::test]
	async fn an_oversized_response_body_is_rejected_while_streaming() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url: Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let payload = "x".repeat((1 << 20) + 1);
		let response = format!(
			"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
			payload.len(),
			payload
		);
		let server = tokio::spawn(async move {
			let (mut stream, _) = listener.accept().await.unwrap();
			read_headers(&mut stream).await;
			stream.write_all(response.as_bytes()).await.unwrap();
		});
		assert!(http_client(&url).get(url).await.is_err());
		server.await.unwrap();
	}

	#[tokio::test]
	async fn cluster_api_refuses_redirects() {
		moq_tokio::crypto::install_default();
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server = async move {
			let (mut stream, _) = listener.accept().await.unwrap();
			let mut data = [0; 4096];
			assert!(stream.read(&mut data).await.unwrap() > 0);
			// A valid peer list in a redirect must not be accepted either.
			stream
				.write_all(
					b"HTTP/1.1 302 Found\r\nLocation: /other\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
				)
				.await
				.unwrap();
		};
		let tls = moq_tokio::tls::Connect::default().build().unwrap();
		let url: Url = format!("http://{addr}/").parse().unwrap();
		let client = build(&url, &tls, &[]).unwrap();
		let response = async { client.request(&url).send().await.unwrap() };
		let (response, ()) = tokio::join!(response, server);
		assert!(response.status().is_redirection());
	}

	/// `localhost` stays on this host even when `HTTP_PROXY` names another one.
	#[test]
	fn loopback_api_skips_proxies() {
		// Port 0 never accepts, so a proxied request fails.
		let env = test_env::Env::without(&["NO_PROXY", "no_proxy", "REQUEST_METHOD"])
			.set("HTTP_PROXY", "http://127.0.0.1:0")
			.set("http_proxy", "http://127.0.0.1:0");
		if !env.isolate() {
			return;
		}
		moq_tokio::crypto::install_default();
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap();
		runtime.block_on(async {
			let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
			let port = listener.local_addr().unwrap().port();
			let url: Url = format!("http://localhost:{port}/").parse().unwrap();
			let tls = moq_tokio::tls::Connect::default().build().unwrap();
			let client = build(&url, &tls, &[]).unwrap();
			let server = async {
				let (mut stream, _) = listener.accept().await.unwrap();
				let mut data = [0; 4096];
				assert!(stream.read(&mut data).await.unwrap() > 0);
				stream
					.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
					.await
					.unwrap();
			};
			// The request goes first, so one sent to the proxy fails instead of leaving the server waiting.
			let response = async { client.request(&url).send().await.unwrap() };
			let (response, ()) = tokio::join!(response, server);
			assert!(response.status().is_success());
		});
	}

	#[tokio::test]
	async fn auth_trust_is_independent_from_mesh_verification() {
		moq_tokio::crypto::install_default();
		let dir = tempfile::tempdir().unwrap();
		let ca = Authority::new("mesh");
		let (cert, key) = ca.leaf("127.0.0.1");
		let root = dir.path().join("mesh.pem");
		std::fs::write(&root, ca.cert.pem()).unwrap();
		let server = rustls::ServerConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_no_client_auth()
			.with_single_cert(
				vec![cert.der().clone()],
				PrivateKeyDer::Pkcs8(key.serialize_der().into()),
			)
			.unwrap();
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		for mode in ["insecure", "root", "fingerprint"] {
			let mut mesh = moq_tokio::tls::Connect::default();
			mesh.trust = match mode {
				"insecure" => moq_tokio::tls::Trust::Insecure,
				"root" => moq_tokio::tls::Trust::Roots {
					roots: vec![root.clone()],
					system: false,
				},
				"fingerprint" => moq_tokio::tls::Trust::fingerprints([hex::encode(
					rind::digest::digest(&rind::digest::SHA256, cert.der()).as_ref(),
				)])
				.unwrap(),
				_ => unreachable!(),
			};
			for trusted in [false, true] {
				let auth = crate::auth::Config {
					root: if trusted { vec![root.clone()] } else { Vec::new() },
					url: Some(format!("https://{}/", listener.local_addr().unwrap()).parse().unwrap()),
					..Default::default()
				};
				let auth = auth.init("relay", &mesh, false).unwrap();
				let admit = auth.admit(auth.request(moq_auth::Transport::Quic, "/"));
				let (admitted, request) = tokio::join!(admit, serve_auth(&listener, &server));
				assert_eq!(admitted.is_ok(), trusted, "mesh {mode}, auth root {trusted}");
				if let Ok(lease) = admitted {
					let request = request.unwrap();
					assert_eq!(request.event, moq_auth::Event::Connect);
					// Drain the lease's End before another admission uses this listener.
					let reported = lease.reported();
					drop(lease);
					let ((), ended) = tokio::join!(reported, serve_auth(&listener, &server));
					let ended = ended.unwrap();
					assert_eq!(ended.id, request.id);
					assert!(matches!(ended.event, moq_auth::Event::End { .. }));
				} else {
					assert!(request.is_none(), "untrusted TLS must fail before HTTP");
				}
			}
		}
	}

	async fn serve_auth(listener: &tokio::net::TcpListener, tls: &rustls::ServerConfig) -> Option<moq_auth::Request> {
		let (stream, _) = listener.accept().await.unwrap();
		let Ok(mut stream) = tokio_rustls::TlsAcceptor::from(Arc::new(tls.clone()))
			.accept(stream)
			.await
		else {
			return None;
		};
		let request = read_request(&mut stream).await;
		let body = r#"{"publish":[""],"subscribe":[""]}"#;
		let response = format!(
			"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
			body.len()
		);
		stream.write_all(response.as_bytes()).await.unwrap();
		stream.shutdown().await.unwrap();
		Some(request)
	}

	async fn read_request(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> moq_auth::Request {
		let mut request = Vec::new();
		loop {
			let mut data = [0; 4096];
			let count = stream.read(&mut data).await.unwrap();
			assert!(count > 0);
			request.extend_from_slice(&data[..count]);
			let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
				continue;
			};
			let headers = std::str::from_utf8(&request[..end]).unwrap();
			let length: usize = headers
				.lines()
				.filter_map(|line| line.split_once(':'))
				.find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
				.unwrap()
				.1
				.trim()
				.parse()
				.unwrap();
			if request.len() >= end + 4 + length {
				return serde_json::from_slice(&request[end + 4..end + 4 + length]).unwrap();
			}
		}
	}

	struct Authority {
		params: CertificateParams,
		key: KeyPair,
		cert: rcgen::Certificate,
	}

	impl Authority {
		fn new(name: &str) -> Self {
			let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
			let mut params = CertificateParams::new(Vec::<String>::new())
				.map(|mut params| {
					params.serial_number = Some(1u64.into());
					params
				})
				.unwrap();
			params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
			params.distinguished_name.push(rcgen::DnType::CommonName, name);
			let cert = params.self_signed(&key).unwrap();
			Self { params, key, cert }
		}

		fn leaf(&self, name: &str) -> (rcgen::Certificate, KeyPair) {
			let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
			let params = CertificateParams::new(vec![name.to_string()])
				.map(|mut params| {
					params.serial_number = Some(1u64.into());
					params
				})
				.unwrap();
			let cert = params
				.signed_by(&key, &rcgen::Issuer::from_params(&self.params, &self.key))
				.unwrap();
			(cert, key)
		}
	}

	async fn request(
		tls: rustls::ClientConfig,
		server: rustls::ServerConfig,
		host: &str,
	) -> (bool, Option<Vec<rustls::pki_types::CertificateDer<'static>>>) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server = async move {
			let (stream, _) = listener.accept().await.unwrap();
			let Ok(mut stream) = tokio_rustls::TlsAcceptor::from(Arc::new(server)).accept(stream).await else {
				return None;
			};
			let peer = stream.get_ref().1.peer_certificates().map(<[_]>::to_vec);
			let mut data = [0; 4096];
			if stream.read(&mut data).await.is_err() {
				return None;
			}
			stream
				.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
				.await
				.unwrap();
			peer
		};
		let client = reqwest::Client::builder()
			.no_proxy()
			.resolve(host, addr)
			.use_preconfigured_tls(tls)
			.build()
			.unwrap();
		let client = async {
			client
				.get(format!("https://{host}:{}/", addr.port()))
				.send()
				.await
				.is_ok()
		};
		tokio::join!(client, server)
	}

	#[tokio::test]
	async fn peer_api_trust_is_independent_and_keeps_cluster_identity() {
		moq_tokio::crypto::install_default();
		let dir = tempfile::tempdir().unwrap();
		let mesh = Authority::new("mesh");
		let api = Authority::new("API");
		let (identity, identity_key) = mesh.leaf("relay.test");
		let (server_cert, server_key) = api.leaf("api.test");
		let write = |name: &str, pem: String| -> PathBuf {
			let path = dir.path().join(name);
			std::fs::write(&path, pem).unwrap();
			path
		};
		let mut config = moq_tokio::tls::Connect::default();
		config.provider = Some(Arc::new(rind_rustls::default_provider()));
		config.trust = moq_tokio::tls::Trust::Roots {
			roots: vec![write("mesh.pem", mesh.cert.pem())],
			system: false,
		};
		config.identity = moq_tokio::tls::ClientIdentity::Files {
			cert: write("client.pem", identity.pem()),
			key: write(
				"client-key.pem",
				pem::encode(&pem::Pem::new("PRIVATE KEY", identity_key.serialized_der())),
			),
		};
		let mesh_tls = config.build().unwrap();
		let api_root = write("api.pem", api.cert.pem());
		let mut roots = rustls::RootCertStore::empty();
		roots.add(mesh.cert.der().clone()).unwrap();
		let verifier =
			rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), moq_tokio::crypto::provider())
				.build()
				.unwrap();
		let server = rustls::ServerConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_client_cert_verifier(verifier)
			.with_single_cert(
				vec![server_cert.der().clone()],
				PrivateKeyDer::Pkcs8(server_key.serialize_der().into()),
			)
			.unwrap();

		// This is the regression: the mesh CA cannot authenticate the API server.
		let tls = server_tls(&mesh_tls, std::slice::from_ref(&api_root)).unwrap();
		assert!(Arc::ptr_eq(tls.crypto_provider(), mesh_tls.crypto_provider()));
		let (ok, peer) = request(tls.clone(), server.clone(), "api.test").await;
		assert!(ok, "API CA must be independent from mesh roots");
		assert_eq!(peer.unwrap(), vec![identity.der().clone()]);
		assert!(
			!request(tls, server.clone(), "wrong.test").await.0,
			"API hostname must be verified"
		);
		assert!(
			!request(server_tls(&mesh_tls, &[]).unwrap(), server.clone(), "api.test")
				.await
				.0,
			"default API trust must not include mesh or test roots"
		);
		assert!(
			!request(mesh_tls.clone(), server.clone(), "api.test").await.0,
			"API roots must not modify mesh trust"
		);
		let (mesh_server_cert, mesh_server_key) = mesh.leaf("api.test");
		// Rebuild the same mTLS listener with a mesh-issued server certificate.
		let mut roots = rustls::RootCertStore::empty();
		roots.add(mesh.cert.der().clone()).unwrap();
		let verifier =
			rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), moq_tokio::crypto::provider())
				.build()
				.unwrap();
		let mesh_server = rustls::ServerConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_client_cert_verifier(verifier)
			.with_single_cert(
				vec![mesh_server_cert.der().clone()],
				PrivateKeyDer::Pkcs8(mesh_server_key.serialize_der().into()),
			)
			.unwrap();
		assert!(
			!request(server_tls(&mesh_tls, &[]).unwrap(), mesh_server.clone(), "api.test")
				.await
				.0,
			"API default must not inherit mesh CA"
		);
		assert!(
			!request(
				server_tls(&mesh_tls, &[api_root]).unwrap(),
				mesh_server.clone(),
				"api.test"
			)
			.await
			.0,
			"explicit API roots must not inherit mesh CA"
		);
		assert!(
			request(mesh_tls, mesh_server, "api.test").await.0,
			"mesh verification must remain intact"
		);
		assert!(
			build(
				&"https://api.test/".parse().unwrap(),
				&config.build().unwrap(),
				&[dir.path().join("missing.pem")]
			)
			.is_err(),
			"malformed API roots must fail before polling"
		);
	}
}
