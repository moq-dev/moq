//! Revalidate one token while sweeping unrelated sessions and held credentials, and
//! drain token batches while sweeping offered concurrency and payload size. Present the
//! connection's own credential again while sweeping the streams and tokens already held.
//! The real relay/controller runs over loopback TCP; timings include one AUTH round trip.
//!
//! Run with `cargo bench -p moq-relay --bench auth`.

use std::fmt;

use moq_auth::{Grant, lease};
use moq_relay::{Connection, auth, cluster};
use swole::bench;

fn grant(prefix: &str) -> Grant {
	Grant::new(prefix.parse::<moq_auth::Prefix>().unwrap(), moq_auth::Prefixes::new())
}

struct Fixture {
	connections: Vec<moq_tokio::Connection>,
	_tokens: Vec<moq_net::auth::Credential>,
	producers: Vec<lease::Producer>,
	selected: usize,
	watch: moq_net::auth::Watch,
	tasks: Vec<tokio::task::JoinHandle<()>>,
	alternate: bool,
}

impl Drop for Fixture {
	fn drop(&mut self) {
		for task in &self.tasks {
			task.abort();
		}
	}
}

impl Fixture {
	async fn new(sessions: usize, tokens: usize) -> Self {
		let _ = rind_rustls::default_provider().install_default();
		let (auth, mut admissions) = auth::Auth::embedded("bench");
		let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
		let decider = tokio::spawn(async move {
			while let Some(admission) = admissions.next().await {
				// An in-band token arrives as the request's token; the connection has none.
				let prefix = match &admission.request.token {
					Some(token) => String::from_utf8(token.value.clone()).unwrap(),
					None => "initial".to_owned(),
				};
				let (producer, consumer) = lease::Producer::new(grant(&prefix));
				admission.grant(consumer);
				if send.send((prefix, producer)).is_err() {
					break;
				}
			}
		});
		let mut config = moq_tokio::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		// Only moq-lite-07 speaks AUTH, and no version offers it by default.
		config.version = vec!["moq-lite-07".parse().unwrap()];
		let mut server = config.init(Default::default()).unwrap().listen().await.unwrap();
		let port = server.tcp_local_addr().unwrap().port();
		let (cluster, driver) = cluster::Cluster::new(Default::default()).unwrap();
		tokio::spawn(driver.run());
		let listener = tokio::spawn(async move {
			let mut serving = tokio::task::JoinSet::new();
			while let Ok(request) = server.accept().await {
				let connection = Connection::new(request, cluster.clone(), auth.clone());
				serving.spawn(async move {
					connection.run().await;
				});
			}
		});
		let mut config = moq_tokio::connect::Config::default();
		config.bind = Some("127.0.0.1:0".parse().unwrap());
		config.version = vec!["moq-lite-07".parse().unwrap()];
		let client = config.init(Default::default()).unwrap().with_reconnect(false);
		let url: url::Url = format!("tcp://127.0.0.1:{port}/").parse().unwrap();
		let mut connections = Vec::new();
		let mut retained = Vec::new();
		let mut producers = Vec::new();
		let mut selected = 0;
		let mut watch = None;
		for session in 0..sessions {
			let connection = client.clone().connect(url.clone()).await.unwrap();
			producers.push(receive.recv().await.unwrap().1);
			let auth = connection.auth();
			let added =
				futures_util::future::join_all((0..tokens).map(|index| added(&auth, format!("token{index}")))).await;
			let added: Vec<_> = added.into_iter().map(|added| added.unwrap()).collect();
			if session == 0 {
				// `added` resolves once the peer grants the token, so its grant is already current.
				let observed = added.last().unwrap().grant();
				assert!(observed.peek().is_some());
				watch = Some(observed);
			}
			for _ in 0..tokens {
				let (prefix, producer) = receive.recv().await.unwrap();
				if session == 0 && prefix == format!("token{}", tokens - 1) {
					selected = producers.len();
				}
				producers.push(producer);
			}
			retained.extend(added);
			connections.push(connection);
		}
		Self {
			connections,
			_tokens: retained,
			producers,
			selected,
			watch: watch.unwrap(),
			tasks: vec![listener, decider],
			alternate: false,
		}
	}

	async fn round(&mut self) {
		self.alternate = !self.alternate;
		let expected = grant(if self.alternate { "changed" } else { "restored" });
		self.producers[self.selected].update(expected.clone());
		let actual = self.watch.changed().await.unwrap().unwrap();
		assert_eq!(actual.publish, expected.publish.path);
	}
}

fn runtime() -> tokio::runtime::Runtime {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap()
}

/// A fixture beside the runtime it runs on, declared first so it drops before the runtime.
struct Running<T> {
	fixture: T,
	runtime: tokio::runtime::Runtime,
}

/// Sessions on the relay and credentials each holds, named `<sessions>/<tokens>`.
#[derive(Clone, Copy)]
struct Held {
	sessions: usize,
	tokens: usize,
}

impl fmt::Display for Held {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}/{}", self.sessions, self.tokens)
	}
}

fn held() -> Vec<Held> {
	// QMux grants 100 bidirectional streams, including persistent control streams.
	[1, 16, 64]
		.into_iter()
		.flat_map(|sessions| [1, 16, 64].map(|tokens| Held { sessions, tokens }))
		.collect()
}

fn refreshing(held: Held) -> Running<Fixture> {
	let runtime = runtime();
	let fixture = runtime.block_on(Fixture::new(held.sessions, held.tokens));
	Running { fixture, runtime }
}

#[bench(args = held(), setup = refreshing)]
fn relay_auth_refresh(running: &mut Running<Fixture>) {
	running.runtime.block_on(running.fixture.round());
}

/// Tokens one session holds and streams already presenting its connection credential, named
/// `<tokens>/<streams>`.
#[derive(Clone, Copy)]
struct Repeat {
	tokens: usize,
	streams: usize,
}

impl fmt::Display for Repeat {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}/{}", self.tokens, self.streams)
	}
}

fn repeats() -> Vec<Repeat> {
	// Both fit the 100 bidirectional streams QMux grants.
	[1, 8, 32]
		.into_iter()
		.flat_map(|tokens| [1, 8, 48].map(|streams| Repeat { tokens, streams }))
		.collect()
}

struct Repeating {
	_fixture: Fixture,
	auth: moq_net::auth::Handle,
	_streams: Vec<moq_net::auth::Credential>,
}

fn repeating(repeat: Repeat) -> Running<Repeating> {
	let runtime = runtime();
	let fixture = runtime.block_on(async {
		let fixture = Fixture::new(1, repeat.tokens).await;
		let auth = fixture.connections[0].auth();
		let mut streams = Vec::new();
		for _ in 0..repeat.streams {
			streams.push(added(&auth, "").await.unwrap());
		}
		Repeating {
			_fixture: fixture,
			auth,
			_streams: streams,
		}
	});
	Running { fixture, runtime }
}

#[bench(args = repeats(), setup = repeating)]
fn relay_auth_repeat(running: &mut Running<Repeating>) {
	let auth = &running.fixture.auth;
	running.runtime.block_on(async { added(auth, "").await.unwrap() });
}

/// One real session; each measured batch offers tokens before the decider drains them,
/// so requests beyond the fixed production window wait for a verification slot.
struct Queue {
	_connection: moq_tokio::Connection,
	auth: moq_net::auth::Handle,
	admissions: auth::Admissions,
	presented: usize,
	tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Queue {
	fn drop(&mut self) {
		for task in &self.tasks {
			task.abort();
		}
	}
}

impl Queue {
	async fn new() -> Self {
		let _ = rind_rustls::default_provider().install_default();
		let (auth, mut admissions) = auth::Auth::embedded("bench");
		let mut config = moq_tokio::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		// Only moq-lite-07 speaks AUTH, and no version offers it by default.
		config.version = vec!["moq-lite-07".parse().unwrap()];
		let mut server = config.init(Default::default()).unwrap().listen().await.unwrap();
		let port = server.tcp_local_addr().unwrap().port();
		let (cluster, driver) = cluster::Cluster::new(Default::default()).unwrap();
		tokio::spawn(driver.run());
		let listener = tokio::spawn(async move {
			let mut serving = tokio::task::JoinSet::new();
			while let Ok(request) = server.accept().await {
				let connection = Connection::new(request, cluster.clone(), auth.clone());
				serving.spawn(async move {
					connection.run().await;
				});
			}
		});
		let mut config = moq_tokio::connect::Config::default();
		config.bind = Some("127.0.0.1:0".parse().unwrap());
		config.version = vec!["moq-lite-07".parse().unwrap()];
		let client = config.init(Default::default()).unwrap().with_reconnect(false);
		let url: url::Url = format!("tcp://127.0.0.1:{port}/").parse().unwrap();
		let (connection, ()) = tokio::join!(async { client.connect(url).await.unwrap() }, async {
			let admission = admissions.next().await.unwrap();
			admission.grant(lease::Consumer::fixed(grant("initial")));
		});
		Self {
			auth: connection.auth(),
			_connection: connection,
			admissions,
			presented: 0,
			tasks: vec![listener],
		}
	}

	async fn round(&mut self, offered: usize, bytes: usize) {
		let mut tasks = Vec::with_capacity(offered);
		for _ in 0..offered {
			let auth = self.auth.clone();
			let token = format!("{:0>width$}", self.presented, width = bytes);
			self.presented += 1;
			tasks.push(tokio::spawn(async move { added(&auth, token).await }));
		}
		for _ in 0..offered {
			self.admissions
				.next()
				.await
				.unwrap()
				.refuse(auth::Error::Refused(Default::default()));
		}
		for task in tasks {
			assert!(task.await.unwrap().is_err());
		}
	}
}

/// Tokens offered at once and each token's size, named `<offered>/<bytes>`.
#[derive(Clone, Copy)]
struct Offer {
	offered: usize,
	bytes: usize,
}

impl fmt::Display for Offer {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}/{}", self.offered, self.bytes)
	}
}

fn offers() -> Vec<Offer> {
	[1, 128, 256]
		.into_iter()
		.flat_map(|offered| [16, 256, 4096].map(|bytes| Offer { offered, bytes }))
		.collect()
}

fn queued(offer: Offer) -> (Offer, Running<Queue>) {
	let runtime = runtime();
	let fixture = runtime.block_on(Queue::new());
	(offer, Running { fixture, runtime })
}

#[bench(args = offers(), setup = queued, items = |offer: Offer| offer.offered)]
fn relay_auth_queue((offer, running): &mut (Offer, Running<Queue>)) {
	running
		.runtime
		.block_on(running.fixture.round(offer.offered, offer.bytes));
}

fn main() {
	swole::main();
}

/// Present `token` on `handle` and wait for its first verdict.
async fn added(
	handle: &moq_net::auth::Handle,
	token: impl Into<bytes::Bytes>,
) -> moq_net::Result<moq_net::auth::Credential> {
	let credential = handle.add(token)?;
	credential.answered().await?;
	Ok(credential)
}
