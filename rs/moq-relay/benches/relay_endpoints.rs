//! The relay's public HTTP reads (`/announced`, `/fetch/*`) and internal ops scrapes
//! (`/metrics`, `/sessions`, `/nodes`, `POST /sessions/revalidate`), swept over what each
//! one walks: announced broadcasts, concurrent fetchers and payload size, live sessions.
//! A slope over broadcasts or sessions is a handler whose cost grows with the node's load.
//!
//! The real routers run in-process, called as a service with no socket, so timings are
//! the handlers, admission, and body rendering alone. Each fixture checks the exact
//! response once before it is timed; rounds check the status.
//!
//! Run with `cargo bench -p moq-relay --features _test --bench relay_endpoints`.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

use std::fmt;
use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use moq_auth::{Grant, lease};
use moq_net::stats::{Registry, SessionInfo, Tier};
use moq_relay::{auth, cluster, internal, session, web};
use swole::bench;
use tower_service::Service;

/// Sessions and broadcasts spread over this many groups; a scoped query selects one.
const GROUPS: usize = 4;

/// Configured outbound peers `/nodes` lists, a large cluster's dial set.
const PEERS: usize = 32;

/// The largest response body a round reads.
const BODY_LIMIT: usize = 64 << 20;

fn runtime() -> tokio::runtime::Runtime {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap()
}

/// Send `request` through `router`, returning the status and the whole body.
async fn call(router: &Router, request: Request<Body>) -> (StatusCode, bytes::Bytes) {
	call_from(router, request, SocketAddr::from(([127, 0, 0, 1], 1234))).await
}

async fn call_from(router: &Router, mut request: Request<Body>, source: SocketAddr) -> (StatusCode, bytes::Bytes) {
	request.extensions_mut().insert(ConnectInfo(source));
	let response = router.clone().call(request).await.unwrap();
	let status = response.status();
	let body = axum::body::to_bytes(response.into_body(), BODY_LIMIT).await.unwrap();
	(status, body)
}

fn request(method: Method, uri: &str) -> Request<Body> {
	Request::builder().method(method).uri(uri).body(Body::empty()).unwrap()
}

/// Send `concurrency` copies of one request at once and require `status` from each.
///
/// Each request runs as its own task, as `axum_server` serves each connection. Polled inside
/// `block_on` instead, every wake from a spawned task (the decider, the cluster driver) would
/// cost the current-thread runtime a zero-timeout driver poll before it reached the request:
/// three per `/fetch`, which macOS answers by descheduling the thread.
async fn round(router: &Router, method: &Method, uri: &str, concurrency: usize, status: StatusCode) {
	let requests: Vec<_> = (0..concurrency)
		.map(|i| {
			let router = router.clone();
			let request = request(method.clone(), uri);
			let source = SocketAddr::from(([127, 0, 0, (1 + (i % 254)) as u8], 1234));
			tokio::spawn(async move { call_from(&router, request, source).await.0 })
		})
		.collect();
	for got in futures_util::future::join_all(requests).await {
		assert_eq!(got.unwrap(), status, "{method} {uri}");
	}
}

/// The public web router over a cluster, with an embedded decider granting every request.
struct Web {
	router: Router,
	cluster: cluster::Cluster,
	tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Web {
	fn drop(&mut self) {
		for task in &self.tasks {
			task.abort();
		}
	}
}

impl Web {
	fn new() -> Self {
		let _ = rind_rustls::default_provider().install_default();
		let (auth, mut admissions) = auth::Auth::embedded("bench");
		let decider = tokio::spawn(async move {
			while let Some(admission) = admissions.next().await {
				admission.grant(lease::Consumer::fixed(Grant::new(
					moq_auth::Prefixes::new(),
					moq_auth::Prefix::all(),
				)));
			}
		});
		let pem = (|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap()
		.cert
		.pem();
		let certificates = moq_tokio::tls::Certificates::from_pem(pem.as_bytes()).unwrap();
		let (cluster, driver) = cluster::Cluster::new(Default::default()).unwrap();
		let driver = tokio::spawn(async move { driver.run().await.unwrap() });
		let router = web::Builder::new(auth, cluster.clone(), certificates, web::Config::default())
			.build()
			.routes();
		Self {
			router,
			cluster,
			tasks: vec![decider, driver],
		}
	}
}

/// Whether `/announced` lists the whole node or one group's prefix.
#[derive(Clone, Copy)]
enum Scope {
	Root,
	Prefix,
}

/// Announced broadcasts, concurrent requests, and the query's scope, named
/// `broadcasts=<broadcasts>/<concurrency>/<scope>`.
#[derive(Clone, Copy)]
struct Announced {
	broadcasts: usize,
	concurrency: usize,
	scope: Scope,
}

impl fmt::Display for Announced {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		let scope = match self.scope {
			Scope::Root => "root",
			Scope::Prefix => "prefix",
		};
		write!(f, "broadcasts={}/{}/{scope}", self.broadcasts, self.concurrency)
	}
}

fn announced() -> Vec<Announced> {
	let mut args = Vec::new();
	for broadcasts in [64, 1024, 4096] {
		for concurrency in [1, 16] {
			for scope in [Scope::Root, Scope::Prefix] {
				args.push(Announced {
					broadcasts,
					concurrency,
					scope,
				});
			}
		}
	}
	args
}

/// A fixture beside the runtime it runs on, declared first so it drops before the runtime.
struct Listing {
	web: Web,
	_broadcasts: Vec<moq_net::origin::Route>,
	uri: String,
	concurrency: usize,
	runtime: tokio::runtime::Runtime,
}

impl Listing {
	fn new(args: Announced) -> Self {
		let runtime = runtime();
		let _guard = runtime.enter();
		let web = Web::new();
		let broadcasts: Vec<_> = (0..args.broadcasts)
			.map(|i| {
				web.cluster
					.origin
					.route(format!("g{}/b{i}", i % GROUPS), Default::default())
					.unwrap()
			})
			.collect();
		let (uri, mut expected): (_, Vec<_>) = match args.scope {
			Scope::Root => (
				"/announced".to_string(),
				(0..args.broadcasts).map(|i| format!("g{}/b{i}", i % GROUPS)).collect(),
			),
			Scope::Prefix => (
				"/announced/g0".to_string(),
				(0..args.broadcasts).step_by(GROUPS).map(|i| format!("b{i}")).collect(),
			),
		};
		let (status, body) = runtime.block_on(call(&web.router, request(Method::GET, &uri)));
		assert_eq!(status, StatusCode::OK);
		let mut listed: Vec<_> = std::str::from_utf8(&body).unwrap().lines().map(String::from).collect();
		listed.sort();
		expected.sort();
		assert_eq!(listed, expected, "GET {uri}");
		drop(_guard);
		Self {
			web,
			_broadcasts: broadcasts,
			uri,
			concurrency: args.concurrency,
			runtime,
		}
	}
}

/// `concurrency` simultaneous `/announced` reads, root or scoped to one group.
#[bench(args = announced(), setup = Listing::new)]
fn web_announced(listing: &mut Listing) {
	let Listing {
		web, uri, concurrency, ..
	} = listing;
	listing
		.runtime
		.block_on(round(&web.router, &Method::GET, uri, *concurrency, StatusCode::OK));
}

/// Concurrent fetchers and the cached group's payload size, named
/// `fetchers=<fetchers>/<payload>`.
#[derive(Clone, Copy)]
struct Fetched {
	fetchers: usize,
	payload: usize,
}

impl fmt::Display for Fetched {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "fetchers={}/{}KiB", self.fetchers, self.payload >> 10)
	}
}

fn fetched() -> Vec<Fetched> {
	[1, 16, 64]
		.into_iter()
		.flat_map(|fetchers| [4 << 10, 256 << 10].map(|payload| Fetched { fetchers, payload }))
		.collect()
}

struct Fetching {
	web: Web,
	_broadcast: moq_net::origin::Route,
	_track: moq_net::track::Producer,
	fetchers: usize,
	runtime: tokio::runtime::Runtime,
}

const FETCH: &str = "/fetch/live/video";

impl Fetching {
	fn new(args: Fetched) -> Self {
		let runtime = runtime();
		let _guard = runtime.enter();
		let web = Web::new();
		let broadcast = web.cluster.origin.route("live", Default::default()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track(
				"video",
				moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		let payload: Vec<u8> = (0..args.payload).map(|i| i as u8).collect();
		let group = track
			.append_group(moq_net::frame::Frame::new(
				moq_net::Timestamp::from_millis(0).unwrap(),
				bytes::Bytes::from(payload.clone()),
			))
			.unwrap();
		group.finish().unwrap();
		let (status, body) = runtime.block_on(call(&web.router, request(Method::GET, FETCH)));
		assert_eq!(status, StatusCode::OK);
		assert!(
			body == payload,
			"GET {FETCH} returned {} of {} bytes",
			body.len(),
			payload.len()
		);
		drop(_guard);
		Self {
			web,
			_broadcast: broadcast,
			_track: track,
			fetchers: args.fetchers,
			runtime,
		}
	}
}

/// `fetchers` simultaneous reads of the latest cached group, each streaming it whole.
#[bench(args = fetched(), setup = Fetching::new)]
fn web_fetch(fetching: &mut Fetching) {
	let Fetching { web, fetchers, .. } = fetching;
	fetching
		.runtime
		.block_on(round(&web.router, &Method::GET, FETCH, *fetchers, StatusCode::OK));
}

/// One internal ops route.
#[derive(Clone, Copy)]
enum Endpoint {
	Metrics,
	Sessions,
	Nodes,
	Revalidate,
}

impl Endpoint {
	fn request(self) -> (Method, &'static str, StatusCode) {
		match self {
			Self::Metrics => (Method::GET, "/metrics", StatusCode::OK),
			Self::Sessions => (Method::GET, "/sessions?prefix=g0", StatusCode::OK),
			Self::Nodes => (Method::GET, "/nodes", StatusCode::OK),
			Self::Revalidate => (Method::POST, "/sessions/revalidate?prefix=g0", StatusCode::ACCEPTED),
		}
	}
}

/// Live sessions and the route scraped, named `sessions=<sessions>/<endpoint>`.
#[derive(Clone, Copy)]
struct Ops {
	sessions: usize,
	endpoint: Endpoint,
}

impl fmt::Display for Ops {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		let endpoint = match self.endpoint {
			Endpoint::Metrics => "metrics",
			Endpoint::Sessions => "sessions",
			Endpoint::Nodes => "nodes",
			Endpoint::Revalidate => "revalidate",
		};
		write!(f, "sessions={}/{endpoint}", self.sessions)
	}
}

fn ops() -> Vec<Ops> {
	[128, 1024, 4096]
		.into_iter()
		.flat_map(|sessions| {
			[
				Endpoint::Metrics,
				Endpoint::Sessions,
				Endpoint::Nodes,
				Endpoint::Revalidate,
			]
			.map(|endpoint| Ops { sessions, endpoint })
		})
		.collect()
}

struct Operating {
	router: Router,
	endpoint: Endpoint,
	_registrations: Vec<session::Registration>,
	_presence: Vec<moq_net::stats::Session>,
	_dials: moq_tokio::sim::Dials,
	_cluster: cluster::Cluster,
	tasks: Vec<tokio::task::JoinHandle<()>>,
	runtime: tokio::runtime::Runtime,
}

impl Drop for Operating {
	fn drop(&mut self) {
		for task in &self.tasks {
			task.abort();
		}
	}
}

fn session_id(i: usize) -> String {
	format!("{i:032x}")
}

impl Operating {
	fn new(args: Ops) -> Self {
		let runtime = runtime();
		let _guard = runtime.enter();

		// Each session sits in one of a few tiers under its own label, as per-user labels do,
		// and dialed a path in one of the groups the scoped queries select from.
		let stats = Registry::new(Default::default());
		let registry = session::Registry::new();
		let mut registrations = Vec::new();
		let mut presence = Vec::new();
		for i in 0..args.sessions {
			let mut request =
				moq_auth::Request::new("bench", moq_auth::Transport::Quic, format!("g{}/s{i}", i % GROUPS));
			request.id = session_id(i);
			request.remote = Some(SocketAddr::from(([10, 0, (i >> 8) as u8, i as u8], 4443)));
			registrations.push(registry.register(request));
			presence.push(
				stats
					.tier(Tier::new(moq_net::Path::new(&format!("tier{}", i % GROUPS)).unwrap()))
					.session(SessionInfo::new(moq_net::Path::new(&format!("user{i}")).unwrap())),
			);
		}

		// Peers dialed into a simulated network nobody answers, so each stays listed and
		// connecting, with no sockets or redials running beside the scrape.
		let (network, dials) = moq_tokio::sim::Network::new();
		let mut config = cluster::Config::default();
		config.connect = (0..PEERS)
			.map(|i| format!("https://peer{i}.example/").parse().unwrap())
			.collect();
		let mut options = cluster::Options::new(config);
		options.sim = Some(moq_tokio::client::Sim::Network(network));
		// No cache governor sampling memory beside the scrape either.
		options.cache = Some(moq_relay::cache::Cache::unbounded());
		let (cluster, driver) = cluster::Cluster::new(options).unwrap();
		// No dial deadline, so an unanswered dial never times out into a redial.
		let mut connect = moq_tokio::connect::Config::default();
		connect.timeout = Some(moq_tokio::cli::Bound::NONE);
		let cluster = cluster.with_connect(connect.into());
		let driver = tokio::spawn(async move { driver.run().await.unwrap() });
		let started = runtime.block_on(cluster.clone().start()).unwrap();
		let mesh = tokio::spawn(async move { started.run().await.unwrap() });

		let router = internal::Internal::new(Default::default(), stats)
			.with_cluster(&cluster)
			.with_sessions(registry)
			.routes();

		let selected: Vec<_> = (0..args.sessions).step_by(GROUPS).map(session_id).collect();
		runtime.block_on(async {
			// The mesh registers its peers once the driver first runs.
			let mut nodes = serde_json::Value::Null;
			for _ in 0..1000 {
				let (status, body) = call(&router, request(Method::GET, "/nodes")).await;
				assert_eq!(status, StatusCode::OK);
				nodes = serde_json::from_slice(&body).unwrap();
				if nodes["nodes"].as_array().unwrap().len() == PEERS {
					break;
				}
				tokio::task::yield_now().await;
			}
			let mut listed: Vec<_> = nodes["nodes"]
				.as_array()
				.unwrap()
				.iter()
				.map(|node| node["node"].as_str().unwrap().to_string())
				.collect();
			listed.sort();
			let mut expected: Vec<_> = (0..PEERS).map(|i| format!("https://peer{i}.example/")).collect();
			expected.sort();
			assert_eq!(listed, expected, "GET /nodes");

			let (method, uri, status) = args.endpoint.request();
			let (got, body) = call(&router, request(method.clone(), uri)).await;
			assert_eq!(got, status, "{method} {uri}");
			match args.endpoint {
				Endpoint::Metrics => {
					let body = std::str::from_utf8(&body).unwrap();
					for tier in 0..GROUPS {
						let opened = (0..args.sessions).filter(|i| i % GROUPS == tier).count();
						let line = format!("moq_relay_sessions_opened_total{{tier=\"tier{tier}\"}} {opened}\n");
						assert!(body.contains(&line), "GET /metrics lacks {line:?}");
					}
				}
				Endpoint::Sessions => {
					let list: session::List = serde_json::from_slice(&body).unwrap();
					let mut ids: Vec<_> = list.sessions.into_iter().map(|view| view.id).collect();
					ids.sort();
					assert_eq!(ids, selected, "GET {uri}");
				}
				Endpoint::Nodes => {}
				Endpoint::Revalidate => {
					let nudged: session::Nudged = serde_json::from_slice(&body).unwrap();
					let mut ids = nudged.ids;
					ids.sort();
					assert_eq!(ids, selected, "POST {uri}");
				}
			}
		});
		drop(_guard);

		Self {
			router,
			endpoint: args.endpoint,
			_registrations: registrations,
			_presence: presence,
			_dials: dials,
			_cluster: cluster,
			tasks: vec![driver, mesh],
			runtime,
		}
	}
}

/// One scrape of an internal ops route over the node's live sessions.
#[bench(args = ops(), setup = Operating::new)]
fn internal_ops(operating: &mut Operating) {
	let (method, uri, status) = operating.endpoint.request();
	operating
		.runtime
		.block_on(round(&operating.router, &method, uri, 1, status));
}

fn main() {
	swole::main();
}
