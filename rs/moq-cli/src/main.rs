//! moq-cli: a media router that wires endpoints onto a shared MoQ Origin.
//!
//! The binary is `moq`. See [`args`] for the `import`/`export`/`play` command
//! grammar; this module orchestrates the shared Origin and spawns the MoQ side
//! plus every stage's endpoint.

#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

mod announced;
mod archive;
mod args;
mod auth;
mod complete;
#[cfg(feature = "capture")]
mod devices;
// Everything the pages cite is in the spec only on Unix (`--listen-unix-bind`) with both
// features, which the gate's test build turns on (sh/rs/select.sh).
#[cfg(all(test, unix, feature = "capture", feature = "transcode"))]
mod docs_test;
mod fetch;
mod follow;
mod hls;
mod inbound;
#[cfg(test)]
mod integration;
#[cfg(test)]
mod listen_test;
mod metrics;
mod moq;
mod play;
#[cfg(all(feature = "capture", target_os = "linux", feature = "pipewire"))]
mod portal;
mod publish;
mod repair;
mod report;
mod rtmp;
mod rtsp;
mod srt;
mod subscribe;
#[cfg(feature = "transcode")]
mod transcode;
mod wav;
mod web;
mod webrtc;
mod y4m;

use args::{Command, Export, ExportSink, Import, ImportSource, Invocation, MoqSide, TsImport, TsProgram};
use publish::Publish;
use subscribe::{ExportMode, Subscribe, SubscribeArgs, TsMode};

use anyhow::Context;
use moq_relay::shutdown::Signals;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static ALLOC: moq_tokio::jemalloc::Allocator = moq_tokio::jemalloc::Allocator;

/// The device a render node flag (`--vaapi-device`) and a V4L2 node flag name.
/// Each command declares the two in conflict, so at most one is set.
fn device(render: &Option<std::path::PathBuf>, video: &Option<std::path::PathBuf>) -> moq_video::Device {
	match (render, video) {
		(Some(node), _) => moq_video::Device::Render(node.clone()),
		(None, Some(node)) => moq_video::Device::Video(node.clone()),
		(None, None) => moq_video::Device::Auto,
	}
}

/// The decoder backend a `--decoder` names.
fn decoder(name: &str) -> moq_video::decode::Backend {
	use moq_video::decode::Backend;

	match name {
		"auto" => Backend::Auto,
		"hardware" => Backend::Hardware,
		"software" => Backend::Software,
		name => Backend::Named(name.to_string()),
	}
}

/// Everything needed to build MoQ clients/servers.
#[derive(Clone, Default)]
struct Net {
	/// The shared QUIC tuning, handed to whichever roles this process builds.
	quic: moq_tokio::quic::Config,
	/// What clients dial from in place of real sockets.
	#[cfg(test)]
	sim: Option<moq_tokio::client::Sim>,
}

impl Net {
	/// A client dialing with `moq`'s template and presenting its `--connect-token`s.
	fn client(&self, moq: &MoqSide) -> anyhow::Result<moq_tokio::Client> {
		let mut config = moq_tokio::client::Config::default();
		config.connect = moq.client.clone();
		config.quic = self.quic.clone();
		#[cfg(test)]
		{
			config.sim = self.sim.clone();
		}
		Ok(config.init()?.with_credentials(moq.target.tokens.clone()))
	}

	fn server(
		&self,
		config: moq_tokio::listen::Config,
		admission: moq_tokio::server::Admission,
	) -> anyhow::Result<moq_tokio::Server> {
		let mut server = moq_tokio::server::Config::default();
		server.listen = config;
		let listen = &mut server.listen;
		if listen.serves_quic() || (listen.tcp.bind.is_some() && listen.tcp.tls == Some(true)) {
			let tls = moq_tokio::tls::Listen::try_from(std::mem::take(&mut listen.tls))
				.and_then(|tls| tls.load())
				.context("check --listen-tls-cert, --listen-tls-key, --listen-tls-generate and --listen-tls-root")?;
			server.tls = Some(tls);
		}
		server.admission = admission;
		server.quic = self.quic.clone();
		Ok(server.init()?)
	}
}

/// Bind the MoQ listener and spawn everything that serves on it: ordinary
/// clients, the LAN mesh when `--cluster-lan` is on, and the web
/// listener for an explicit `--listen`. A no-op with no listener configured.
async fn spawn_server(
	tasks: &mut JoinSet<anyhow::Result<()>>,
	moq: &MoqSide,
	cluster: &moq_relay::cluster::Cluster,
	net: &Net,
	directions: Directions,
	inbound: Option<inbound::Inbound>,
	accepted: Accepted,
) -> anyhow::Result<(moq_relay::cluster::Started, Option<Shutdown>)> {
	if !moq.serves() {
		let started = boxed(|| cluster.clone().start())
			.await
			.context("cluster failed to start")?;
		return Ok((started, None));
	}

	let window = moq
		.drain_timeout
		.map(Into::into)
		.unwrap_or(moq_relay::DEFAULT_DRAIN_TIMEOUT);
	let (trigger, shutdown) = moq_relay::shutdown::Observer::new(window);
	let server = net.server(moq.server_config(), shutdown.admission().clone())?;
	let mut cluster = attach_lan(cluster.clone(), moq, &server)?;
	// Cluster dials leave from the listening socket, the address peers reach this process at.
	if let Some(dialer) = server.dialer() {
		cluster = cluster.with_dialer(dialer);
	}
	// The auth server or public grant a `--listen` endpoint admits through. A
	// LAN-mesh listener with neither admits its peers alone; any other config
	// `init` refuses stops startup.
	let node = moq.cluster.node.clone().unwrap_or_default();
	let auth = match moq.auth.is_empty() && !moq.server.has_explicit_bind() {
		true => moq_relay::auth::Auth::refuse(node),
		false => {
			let tls = moq.client.tls.clone().try_into()?;
			moq.auth.init(node, &tls, moq.client_ca())?
		}
	};
	// Advertise before accepting, so a `/.cluster` dial is verified against a
	// live credential rather than refused as "LAN discovery is not enabled".
	let started = boxed(|| cluster.clone().start())
		.await
		.context("cluster failed to start")?;

	// Stream sockets bind asynchronously in `listen`, so this must finish before
	// readiness is reported. The serve task only owns an already-bound
	// listener and cannot discover a late bind failure.
	let listener = boxed(|| server.listen()).await.context("failed to bind listeners")?;
	let serving = Serving {
		cluster,
		auth,
		directions,
		shutdown: shutdown.clone(),
		lan: moq.lan(),
		public_quic: moq.server.bind.is_some(),
		inbound,
		accepted,
	};
	// Keep the MoQ address first in the log. Port zero asks each transport for
	// a free port independently, since a free UDP port may be busy on TCP.
	if let Some(mut addr) = listener.local_addr() {
		tracing::info!(%addr, "listening");
		if let Some(bind) = &moq.server.bind {
			use moq_tokio::listen::Bind;
			match bind {
				Bind::Addr(requested) => addr.set_port(requested.port()),
				Bind::Host(_, port) => addr.set_port(*port),
				_ => {}
			}
			let web = web::bind(addr, listener.certificates(), moq, serving.clone())?;
			tasks.spawn(web);
		}
	}
	spawn_serve(tasks, listener, serving);

	Ok((
		started,
		Some(Shutdown {
			trigger,
			observer: shutdown,
		}),
	))
}

/// Advertise the bound listener on the LAN when `--cluster-lan` is on.
fn attach_lan(
	cluster: moq_relay::cluster::Cluster,
	moq: &MoqSide,
	server: &moq_tokio::Server,
) -> anyhow::Result<moq_relay::cluster::Cluster> {
	if !moq.lan() {
		return Ok(cluster);
	}
	let port = server
		.local_addr()
		.context("--cluster-lan needs a QUIC listener")?
		.port();
	let mut advertise = moq_relay::cluster::LanAdvertise::new(port);
	if !moq.server_config().tls.generate.is_empty()
		&& let Some(fingerprint) = server.certificates().fingerprints().into_iter().next()
	{
		advertise = advertise.with_fingerprint(fingerprint);
	}
	Ok(cluster.with_advertise(advertise))
}

/// The admission and shutdown context shared by one listener.
#[derive(Clone)]
struct Serving {
	cluster: moq_relay::cluster::Cluster,
	auth: moq_relay::auth::Auth,
	directions: Directions,
	shutdown: moq_relay::shutdown::Observer,
	lan: bool,
	public_quic: bool,
	/// The sessions the local publishers follow, when they follow this listener's.
	inbound: Option<inbound::Inbound>,
	accepted: Accepted,
}

/// The clients' sessions a listener accepted, closed together once the stages end.
#[derive(Clone, Default)]
struct Accepted {
	leaving: CancellationToken,
	sessions: TaskTracker,
}

impl Accepted {
	/// Close every session once it has delivered what it queued, such as the finished tracks,
	/// which each close bounds. Clients still connecting are dropped, so none can hold this up.
	async fn close(&self) {
		self.leaving.cancel();
		self.sessions.close();
		self.sessions.wait().await;
	}
}

/// Admit one ordinary client through its lease and serve it until it closes.
///
/// The cluster scopes the process's origin as the relay does, within the directions
/// the stages use, so a client hears only what this endpoint serves it.
impl Serving {
	async fn serve(self, request: moq_tokio::server::Request) {
		let result = if self.lan && moq_relay::cluster::Cluster::is_lan_path(request.path()) {
			// Logs its own close.
			moq_relay::Connection::new(request, self.cluster.clone(), self.auth.clone())
				.with_id(self.cluster.next_connection_id())
				.with_shutdown(self.shutdown.clone())
				.run()
				.await;
			return;
		} else if self.lan && !is_public_transport(request.transport(), self.public_quic) {
			tracing::debug!(path = %request.path(), "refusing a non-peer request on the LAN mesh listener");
			request.reject(moq_net::SessionError::App(404));
			return;
		} else {
			match moq_tokio::panic::isolate(self.serve_client(request)).await {
				Some(result) => result,
				None => return,
			}
		};
		if let Err(err) = result {
			tracing::warn!(%err, "session ended with error");
		}
	}

	async fn serve_client(&self, mut request: moq_tokio::server::Request) -> anyhow::Result<()> {
		let auth_request = moq_relay::auth::request_for(&self.auth, &request);
		// The listener's handshake deadline covers admission; `expired` closes a session
		// it gives up on with the timeout code.
		let admitted = tokio::select! {
			biased;
			admitted = self.auth.admit(auth_request) => admitted,
			() = request.expired() => return Err(anyhow::Error::new(moq_net::Error::Timeout).context("admission timed out")),
		};
		// Nothing reads its counters, but the lease learns from it when the client publishes.
		let stats = moq_net::stats::Registry::disabled()
			.tier(Default::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::empty()));
		request = request.with_stats(stats.clone());
		let mut lease = match admitted {
			Ok(lease) => lease.with_stats(stats),
			Err(err) => {
				request.reject(moq_net::SessionError::from(&err));
				return Err(anyhow::Error::new(err).context("session refused"));
			}
		};

		let (publish, subscribe) = self
			.cluster
			.scope_within(&mut lease, &request.auth(), self.directions.serves());
		if publish.is_none() && subscribe.is_none() {
			request.reject(moq_net::SessionError::Unauthorized);
			anyhow::bail!("grant allows nothing this endpoint serves at {}", lease.granted().root);
		}

		// Only a session this endpoint publishes to carries the encoders' media, so only it
		// feeds them its estimate and probes for their reservations.
		let inbound = self.inbound.as_ref().filter(|_| publish.is_some());
		if let Some(publish) = publish {
			request = request.with_publisher(publish);
		}
		if let Some(subscribe) = subscribe {
			request = request.with_subscriber(subscribe);
		}
		if let Some(inbound) = inbound {
			request = request.with_allocator(inbound.allocator());
		}
		let _accepted = self.accepted.sessions.token();
		let serving = self.shutdown.serve();
		let session = tokio::select! {
			biased;
			// Nothing was served yet, so there is no tail to deliver.
			() = self.accepted.leaving.cancelled() => return Ok(()),
			session = self.shutdown.until_deadline(request.ok()) => session
				.ok_or_else(|| anyhow::anyhow!("the SETUP reply was still pending at the drain deadline"))??,
		};

		let _joined = inbound.map(|inbound| inbound.join(session.clone()));
		let leaving = session.clone();
		tokio::select! {
			biased;
			closed = async {
				self.accepted.leaving.cancelled().await;
				leaving.close().await
			} => closed.context("closed before delivering everything"),
			ended = moq_relay::supervise(session, lease, serving, None) => ended,
		}
	}
}

/// Whether ordinary clients may use this transport on the shared LAN server. A TLS stream link is
/// public the same way plaintext TCP is.
fn is_public_transport(transport: moq_tokio::Transport, public_quic: bool) -> bool {
	match transport {
		moq_tokio::Transport::Tcp | moq_tokio::Transport::Tls | moq_tokio::Transport::Unix => true,
		_ => public_quic,
	}
}

/// Serve ordinary clients from an already-bound listener, each through its lease.
fn spawn_serve(tasks: &mut JoinSet<anyhow::Result<()>>, mut listener: moq_tokio::Listener, serving: Serving) {
	tasks.spawn(async move {
		let mut sessions = JoinSet::new();
		loop {
			let request = listener.accept().await.context("the MoQ listener stopped accepting")?;
			while sessions.try_join_next().is_some() {}
			sessions.spawn(serving.clone().serve(request));
		}
	});
}

/// The listener's shared drain window, owned by the process driver.
struct Shutdown {
	trigger: moq_relay::shutdown::Trigger,
	observer: moq_relay::shutdown::Observer,
}

/// Stages that must finish their tracks or files before the connection detaches: imports and
/// recordings.
#[derive(Default)]
struct Finishing {
	/// Cancelled to tell every recording to finish its file.
	finish: CancellationToken,
	/// Fired to tell every import to finish its tracks, skipping the linger.
	stop: moq_mux::Stop,
	/// Cancelled before the MoQ side detaches, after any drain, telling every follower to stop
	/// waiting for its broadcast: the origin closing next fails each wait at once.
	detach: CancellationToken,
	/// Shared result state for metrics wrappers. A sibling stage must not report
	/// `ok` after this invocation was aborted or failed elsewhere.
	lifecycle: metrics::Lifecycle,
	tasks: JoinSet<anyhow::Result<()>>,
}

impl Finishing {
	/// Finish every import and recording and wait for them, or `None` when a signal cuts that
	/// short and leaves the unfinished tracks and files as they are.
	async fn finish(&mut self, signals: &mut Signals) -> Option<anyhow::Result<()>> {
		self.finish.cancel();
		self.stop.stop();
		if !self.tasks.is_empty() {
			tracing::info!("finishing imports and recordings (signal again to exit immediately)");
		}
		let mut result = Ok(());
		loop {
			tokio::select! {
				biased;
				() = signals.recv() => {
					self.lifecycle.abort();
					tracing::warn!("second shutdown signal; leaving imports and recordings unfinished");
					self.tasks.abort_all();
					return None;
				}
				joined = self.tasks.join_next() => match joined {
					Some(joined) => {
						let joined = joined.map_err(anyhow::Error::from).and_then(|ended| ended);
						// Before the next stage ends, so its summary says so.
						if joined.is_err() {
							self.lifecycle.fail();
						}
						result = result.and(joined);
					}
					None => return Some(result),
				},
			}
		}
	}
}

/// Keep all stages and listener tasks alive while admitted sessions drain, the way
/// the relay does, or until a second signal.
async fn drain(shutdown: Shutdown, signals: &mut Signals) {
	shutdown.trigger.start();
	tracing::info!(window = ?shutdown.observer.drain_timeout, "shutdown requested; draining sessions (signal again to exit immediately)");
	tokio::select! {
		() = signals.recv() => tracing::warn!("second shutdown signal; exiting immediately"),
		drained = shutdown.observer.drained() => match drained.forced {
			0 => tracing::info!(elapsed = ?drained.elapsed, "drain ended with every session gone; exiting"),
			forced => tracing::warn!(elapsed = ?drained.elapsed, forced, "drain deadline force-closed sessions; exiting"),
		},
	}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Runtime {
	CurrentThread,
	MultiThread,
}

fn run_async<F: std::future::Future<Output = anyhow::Result<()>>>(
	mode: Runtime,
	make: impl FnOnce() -> F,
) -> anyhow::Result<()> {
	let runtime = match mode {
		Runtime::CurrentThread => tokio::runtime::Builder::new_current_thread().enable_all().build()?,
		Runtime::MultiThread => tokio::runtime::Builder::new_multi_thread().enable_all().build()?,
	};
	let result = runtime.block_on(boxed(make));
	// Tokio's stdin read cannot be cancelled. Async cleanup has finished, so
	// runtime teardown must not wait for a pipe its producer still holds open.
	runtime.shutdown_background();
	result
}

fn runtime_for_network_stages(stages: &[Command]) -> Runtime {
	match stages {
		[Command::Fetch(_)] | [Command::Announced(_)] => Runtime::CurrentThread,
		_ => Runtime::MultiThread,
	}
}

fn main() -> anyhow::Result<()> {
	let args: Vec<std::ffi::OsString> = std::env::args_os().collect();

	// `#[usage(completion)]` installs the `__complete_word__` interception in the
	// generated `Cli::parse()`, which the stage grammar cannot use: without this
	// the request reaches the ordinary grammar and is refused. Recognized before
	// the split on `--`, because a completion is not a command this binary runs.
	if let Some(request) = complete::parse(args.get(1..).unwrap_or_default()) {
		run_async(Runtime::CurrentThread, || async move {
			print!("{}", complete::answer_request(&request).await);
			Ok(())
		})?;
		std::process::exit(0);
	}

	// Parse synchronously before building any Tokio runtime or initializing rustls,
	// so `--version`, `--help`, parse errors, and local verbs spawn zero worker threads.
	let mut cli = Invocation::parse_from(args);

	// Tracing into the alternate screen corrupts both image placement and the cell diff.
	let drawing = matches!(cli.stages.as_slice(), [Command::Play(args)] if args.terminal() && !args.files())
		&& std::io::IsTerminal::is_terminal(&std::io::stderr());
	if !drawing {
		cli.log.init()?;
	}
	cli.validate()?;

	// The local verbs never touch the network, so answer them before binding any
	// transport. `validate` has already refused to pair them with another stage, so
	// the single stage here is the whole invocation.
	// Taken rather than moved out: the local verbs below still ask `cli` whether the
	// command line named a MoQ side.
	let mut stages = std::mem::take(&mut cli.stages);
	if stages.len() == 1 {
		match stages.remove(0) {
			Command::Auth(auth) => {
				cli.reject("auth")?;
				let Some(auth) = auth.try_run_sync()? else {
					return Ok(());
				};
				moq_tokio::crypto::install_default();
				let mode = match auth.needs_multi_thread() {
					true => Runtime::MultiThread,
					false => Runtime::CurrentThread,
				};
				let settings = &cli.settings;
				return run_async(mode, || auth.run(settings));
			}
			Command::Completion(completion) => {
				cli.reject("completion")?;
				return completion.run();
			}
			Command::Repair(repair) => {
				cli.reject("repair")?;
				return repair.run();
			}
			#[cfg(feature = "capture")]
			Command::Devices => {
				cli.reject("devices")?;
				return run_async(Runtime::CurrentThread, devices::run);
			}
			// Put it back: it needs the transport bound below.
			other => stages.push(other),
		}
	}

	// `fetch` and `announced` only dial, so an ambient listener or cluster setting they
	// never use is not validated either.
	if let [Command::Fetch(_)] = stages.as_slice() {
		cli.one_shot("fetch")?;
		cli.dial_only("fetch", &["--broadcast"])?;
	} else if let [Command::Announced(_)] = stages.as_slice() {
		cli.one_shot("announced")?;
		cli.dial_only("announced", &[])?;
	} else {
		cli.unserved()?;
		cli.moq.validate()?;
	}

	// The transport, reqwest, the HTTP listeners, and object_store all read rustls's process default.
	moq_tokio::crypto::install_default();

	let mode = runtime_for_network_stages(&stages);
	let net = Net {
		quic: cli.moq.quic.clone(),
		#[cfg(test)]
		sim: None,
	};
	let moq = cli.moq;

	run_async(mode, move || run_network(moq, stages, net))
}

#[cfg(test)]
mod grant_tests {
	use super::{ExplicitPublish, check_publish_grant, explicit_publish};
	use crate::args::Invocation;

	fn grant(paths: &[&str]) -> moq_net::auth::Grant {
		let mut grant = moq_net::auth::Grant::default();
		grant.publish = paths
			.iter()
			.map(|path| moq_net::Prefix::try_from(*path).unwrap())
			.collect();
		grant
	}

	#[test]
	fn explicit_publish_is_an_error() {
		let path = moq_net::Path::try_from("camera").unwrap();
		assert!(check_publish_grant(&grant(&["room"]), &[ExplicitPublish::Broadcast(path)]).is_err());
	}

	#[test]
	fn covered_publish_is_allowed() {
		let path = moq_net::Path::try_from("room/viewer.echo").unwrap();
		assert!(check_publish_grant(&grant(&["room"]), &[ExplicitPublish::Broadcast(path)]).is_ok());
	}

	#[test]
	fn a_refused_root_broadcast_is_named() {
		let root = moq_net::Path::try_from("").unwrap();
		let error = check_publish_grant(&grant(&["room"]), &[ExplicitPublish::Broadcast(root)]).unwrap_err();
		assert_eq!(error.to_string(), "publishing outside our grant: broadcast=<root>");
	}

	#[test]
	fn program_all_checks_the_published_subtree() {
		let cases: &[(&[&str], &[&str])] = &[
			(
				&["moq", "--broadcast", "event.hang", "import", "ts", "--program", "all"][..],
				&["event.hang", "event", "event/1.hang", "other"][..],
			),
			(
				&[
					"moq",
					"--broadcast",
					"event.hang",
					"import",
					"srt",
					"--listen",
					"[::]:9000",
					"--program",
					"all",
				][..],
				&["event.hang", "event", "event/1.hang", "other"][..],
			),
			(
				&["moq", "--broadcast", "event.hang", "import", "ts"][..],
				&["event.hang", "event", "event/1.hang"][..],
			),
		];

		for &(argv, grants) in cases {
			let invocation = Invocation::try_parse_from(argv).unwrap();
			let entries = invocation
				.stages
				.iter()
				.filter_map(|stage| explicit_publish(stage, &invocation.moq))
				.collect::<Result<Vec<_>, _>>()
				.unwrap();
			assert_eq!(entries.len(), 1);
			for &path in grants {
				let result = check_publish_grant(&grant(&[path]), &entries);
				let should_pass = match entries[0] {
					ExplicitPublish::Programs { .. } => path == "event" || path == "event/1.hang",
					ExplicitPublish::Broadcast(_) => path == "event.hang",
				};
				assert_eq!(result.is_ok(), should_pass, "argv={argv:?}, grant={path}");
				if !should_pass {
					assert!(result.unwrap_err().to_string().contains("event.hang"));
				}
			}
		}
	}
}

/// Build a future straight onto the heap, outside the awaiting frame.
///
/// A debug build gives each temporary its own stack slot, so an async fn that builds a
/// large future inline keeps a copy of it in its poll frame for as long as it is polled.
/// The frames stack up to the capture encoders, which on Windows run on the main
/// thread's 1 MiB. Built inside this synchronous call, the future costs the poll frame
/// only a pointer.
pub(crate) fn boxed<F: std::future::Future>(make: impl FnOnce() -> F) -> std::pin::Pin<Box<F>> {
	Box::pin(make())
}

async fn run_network(moq: MoqSide, mut stages: Vec<Command>, net: Net) -> anyhow::Result<()> {
	#[cfg(all(feature = "jemalloc", unix))]
	let jemalloc = moq_tokio::jemalloc::run();
	#[cfg(not(all(feature = "jemalloc", unix)))]
	let jemalloc = std::future::pending::<anyhow::Result<()>>();

	let run = boxed(move || async move {
		// The verbs that own the process were refused alongside another stage, so a
		// lone one of those runs by itself; everything else is a list of stages.
		if stages.len() == 1 && !stages[0].is_stageable() {
			match stages.remove(0) {
				Command::Fetch(args) => return boxed(|| fetch::run(moq, args, net)).await,
				Command::Announced(args) => return boxed(|| announced::run(moq, args, net)).await,
				Command::Play(args) => return boxed(|| run_play(moq, args, net)).await,
				#[cfg(feature = "transcode")]
				Command::Transcode(args) => return boxed(|| transcode::run(moq, args, net)).await,
				_ => unreachable!("the local verbs returned before the transport was bound"),
			}
		}

		boxed(|| run_stages(moq, stages, net)).await
	});

	tokio::select! {
		result = run => result,
		Err(err) = jemalloc => Err(err).context("jemalloc profiler failed"),
	}
}

/// Which directions the stages need on the shared MoQ attachment.
#[derive(Clone, Copy, Default)]
pub struct Directions {
	/// Any `import`, or an `export --echo`: the Origin is published outward.
	pub publish: bool,
	/// Any `export` or `play`: the Origin is filled from the network.
	pub consume: bool,
}

impl Directions {
	/// The union of what the stages need, so one attachment serves them all.
	fn of(stages: &[Command]) -> Self {
		let publishes = |stage: &Command| match stage {
			Command::Import(_) => true,
			Command::Export(export) => export.echo.is_some(),
			_ => false,
		};
		Self {
			publish: stages.iter().any(publishes),
			consume: stages.iter().any(|stage| matches!(stage, Command::Export(_))),
		}
	}

	/// The most a listener serves its clients: they read what we publish, and publish what
	/// we consume.
	fn serves(self) -> moq_net::auth::Grant {
		let side = |used| match used {
			true => moq_net::Prefixes::all(),
			false => moq_net::Prefixes::default(),
		};
		moq_net::auth::Grant::default()
			.with_publish(side(self.consume))
			.with_subscribe(side(self.publish))
	}
}

/// Attach the shared Origin to the MoQ network: dial a relay, accept inbound
/// sessions, mesh with the LAN, or any combination.
///
/// An invocation that both imports and exports attaches both directions to the
/// same session rather than opening two, which is how a relay peers with another
/// relay. Loops are the network's problem, not ours: an announcement carries the
/// hops it crossed, and our own Hop ID is one of them, so a broadcast we
/// publish is never announced back to us.
///
/// Every attachment is set up once this returns, so the caller reports readiness then;
/// a `--connect` dial may still be running.
///
/// Returns the dial's [`Connecting`](moq_tokio::Connecting), if any, which may still be
/// dialing, for a graceful close, and an allocator over the uplink's bandwidth estimate, for the sources that
/// share it. Capture encoders follow their slice; passthrough imports reserve
/// their peak-hold bitrate so the encoder sees what is left. A `--listen`
/// publisher follows the highest send estimate among the inbound sessions
/// reading its media (see [`inbound`]). One that also dials follows its uplink
/// instead while the relay reads that media, so no direct viewer changes what
/// the relay's audience gets.
/// With neither, the allocator is
/// [`unlimited`](moq_net::bandwidth::Allocator::unlimited) and those sources encode
/// at their configured rate.
///
/// One allocator per connection, minted here rather than per stage, since dividing
/// the estimate is only meaningful across everything sharing it. A stage that built
/// its own would split its own tracks correctly and still oversubscribe every other
/// stage on the same connection, which is the whole problem.
async fn spawn_moq(
	moq: &MoqSide,
	net: &Net,
	cluster: moq_relay::cluster::Cluster,
	directions: Directions,
	tasks: &mut JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<Attached> {
	let mut template = moq_tokio::client::Config::from(moq.client.clone());
	template.quic = moq.quic.clone();
	let cluster = cluster.with_connect(template);
	let origin = cluster.origin.clone();

	// Built only to dial `--connect`: the cluster binds its own client from the
	// same `[connect]` config, so a second one would contend for a fixed bind port.
	// Built before the listener so a bad config fails before readiness, but dialed
	// only after it: a later startup failure would drop a live dial unclosed.
	let dialer = match moq.target.url.clone() {
		Some(url) => Some((url, net.client(moq)?)),
		None => None,
	};

	// Only a listener that publishes has encoders to follow its viewers.
	let mut inbound = (moq.serves() && directions.publish).then(inbound::Inbound::default);
	let accepted = Accepted::default();
	let (started, shutdown) =
		boxed(|| spawn_server(tasks, moq, &cluster, net, directions, inbound.clone(), accepted.clone())).await?;
	// Even standalone: it is what reports a panic in a critical task.
	tasks.spawn(boxed(|| started.run()));

	let mut bandwidth = match &inbound {
		Some(inbound) => inbound.allocator(),
		None => moq_net::bandwidth::Allocator::unlimited(),
	};
	let mut connection = None;
	let mut client = None;
	if let Some((url, mut dialer)) = dialer {
		client = Some(dialer.clone());
		if directions.publish {
			dialer = dialer.with_publisher(origin.consume());
		}
		if directions.consume {
			dialer = dialer.with_subscriber(origin.clone());
		}
		// A report describes the uplink whenever there is one.
		if let Some(inbound) = inbound.take() {
			dialer = dialer.with_allocator(inbound.allocator());
		}

		// Both directions ride one connection.
		let reconnect = dialer.connect(url);
		// Read before the handle moves into the task. This allocator is persistent: it
		// survives reconnects, granting `None` while down, so it can be wired up before
		// anything connects, and every session probes for its reservations.
		bandwidth = reconnect.allocator();
		let closed = reconnect.clone();
		tasks.spawn(boxed(|| async move { Ok(closed.await?.closed().await?) }));
		connection = Some(reconnect);
	}

	Ok(Attached {
		bandwidth,
		inbound,
		origin,
		client,
		connection,
		accepted,
		shutdown,
	})
}

/// What [`spawn_moq`] attached to the MoQ network.
struct Attached {
	bandwidth: moq_net::bandwidth::Allocator,
	/// The listener's inbound sessions, for its reports when nothing is dialed.
	inbound: Option<inbound::Inbound>,
	origin: moq_net::origin::Producer,
	/// The client that dialed `--connect`, to close its endpoint on exit.
	client: Option<moq_tokio::Client>,
	/// The relay connection, when `--connect` dialed one.
	connection: Option<moq_tokio::Connecting>,
	/// The listener's sessions, none without one.
	accepted: Accepted,
	shutdown: Option<Shutdown>,
}

/// Fill the shared Origin from MoQ, then play one broadcast locally.
///
/// The playback event loop runs on this task's thread rather than a spawned one:
/// winit can only build an event loop on the process main thread, which is where
/// the runtime polls this future.
async fn run_play(moq: MoqSide, args: play::Args, net: Net) -> anyhow::Result<()> {
	// Before anything dials: a codec we can't decode is a blank window otherwise.
	args.validate()?;
	args.supported()?;
	anyhow::ensure!(
		!args.terminal() || std::io::IsTerminal::is_terminal(&std::io::stdout()),
		"terminal rendering requires a TTY on stdout"
	);

	let name = moq.broadcast.clone().unwrap_or_default();
	anyhow::ensure!(
		args.echo.is_none() || args.catalog_format(&name) != moq_mux::catalog::CatalogFormat::Msf,
		"--echo follows the hang catalog’s echo section, which the MSF catalog does not carry"
	);
	let (cluster, driver) = moq.cluster(&[])?;
	let mut tasks: JoinSet<anyhow::Result<()>> = JoinSet::new();
	tasks.spawn(driver.run());

	let directions = Directions {
		consume: true,
		publish: args.echo.is_some(),
	};
	let Attached {
		origin,
		client,
		connection,
		accepted,
		..
	} = spawn_moq(&moq, &net, cluster.clone(), directions, &mut tasks).await?;
	moq::notify_ready();

	let echo = args.echo.clone().map(|name| report::EchoTarget {
		origin: origin.clone(),
		name,
		connection: connection.as_ref().map(moq_tokio::Connecting::monitor),
		grant: connection
			.as_ref()
			.map(|connection| report::echo_grant(connection, &moq.target.tokens)),
	});
	let playing = play::Connection {
		monitor: connection.as_ref().map(moq_tokio::Connecting::monitor),
		network: tasks,
		viewers: connection.as_ref().map(moq_tokio::Connecting::viewers),
	};
	let result = play::run(origin.consume(), name, args, echo, playing).await;
	detach(connection, client, &accepted, &cluster).await;
	result
}

/// Run every stage over one Origin and one MoQ attachment.
///
/// Stages are independent: each names its own broadcast and owns its own endpoint,
/// and the first endpoint to finish ends the process. A shutdown signal keeps
/// accepted sessions serving through the configured drain window.
async fn run_stages(moq: MoqSide, stages: Vec<Command>, net: Net) -> anyhow::Result<()> {
	let (cluster, driver) = moq.cluster(&stages)?;
	let mut tasks: JoinSet<anyhow::Result<()>> = JoinSet::new();
	tasks.spawn(boxed(|| driver.run()));
	let mut finishing = Finishing::default();

	// Before anything listens: a client can count its session established as soon
	// as the listener is up, and a signal then must drain it, not kill the process.
	let mut signals = Signals::new()?;

	// The stage combinations were refused up front by `Invocation::validate`, before
	// anything bound a port or dialed out.
	let mut client = None;
	let mut connection = None;
	let mut accepted = Accepted::default();
	let mut transport_task = None;
	let local = tokio::task::LocalSet::new();
	let result = boxed(|| async {
		let Attached {
			bandwidth,
			inbound,
			origin,
			client: dialer,
			connection: attached,
			accepted: sessions,
			shutdown,
		} = boxed(|| spawn_moq(&moq, &net, cluster.clone(), Directions::of(&stages), &mut tasks)).await?;
		client = dialer;
		connection = attached;
		accepted = sessions;
		finishing
			.lifecycle
			.set_monitor(connection.as_ref().map(moq_tokio::Connecting::monitor));
		if let Some(connection) = &connection {
			let monitor = connection.monitor();
			let lifecycle = finishing.lifecycle.clone();
			transport_task = Some(tokio::spawn(async move {
				let mut changes = monitor.lifecycle();
				let mut observation = changes.current();
				loop {
					if let Some(transport) = metrics::transport(&monitor) {
						lifecycle.set_transport(Some(transport));
					}
					if matches!(observation.phase, moq_tokio::connection::Phase::Closed { .. }) {
						break;
					}
					observation = match changes.changed().await {
						Ok(observation) => observation,
						Err(_) => break,
					};
				}
			}));
		}
		if let Some(connection) = &connection {
			let explicit = stages
				.iter()
				.filter_map(|stage| explicit_publish(stage, &moq))
				.collect::<Result<Vec<_>, _>>()?;
			if !explicit.is_empty() {
				tasks.spawn(enforce_publish_grant(
					connection.clone(),
					moq.target.tokens.clone(),
					explicit,
				));
			}
		}
		// A signal while attaching drains once `drive` takes it, with no READY first.
		if signals.pending() {
			moq::stop();
		}
		moq::notify_ready();

		let locals = spawn_stages(
			&moq,
			stages,
			&origin,
			&bandwidth,
			Attachment {
				connection: connection.as_ref(),
				inbound,
			},
			&mut tasks,
			&mut finishing,
		)?;
		finishing.lifecycle.started();

		if locals.is_empty() {
			boxed(|| drive(&mut tasks, &mut finishing, signals, shutdown)).await
		} else {
			let pipelines = locals.into_iter().map(|(publish, metrics)| {
				let stop = finishing.stop.clone();
				with_metrics(metrics, "import", finishing.lifecycle.clone(), async move {
					publish.run(stop).await
				})
			});
			supervise(&local, pipelines, &mut finishing.tasks);
			boxed(|| local.run_until(drive(&mut tasks, &mut finishing, signals, shutdown))).await
		}
	})
	.await;

	// Even on a setup error.
	if let Some(connection) = &connection
		&& let Some(transport) = metrics::transport(&connection.monitor())
	{
		finishing.lifecycle.set_transport(Some(transport));
	}
	if let Some(task) = transport_task {
		task.abort();
		let _ = task.await;
	}
	finishing.detach.cancel();
	boxed(|| stop(detach(connection, client, &accepted, &cluster), &mut tasks, local)).await;
	result
}

/// The connections the stages' media crosses.
struct Attachment<'a> {
	/// The relay connection, when `--connect` dialed one.
	connection: Option<&'a moq_tokio::Connecting>,
	/// The listener's inbound sessions, for its reports when nothing is dialed.
	inbound: Option<inbound::Inbound>,
}

/// Start each stage's endpoint on the attached Origin, returning the stdin/capture pipelines.
///
/// Keep setup synchronous so its temporaries stay out of the poll frames of the pipelines.
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
fn spawn_stages(
	moq: &MoqSide,
	stages: Vec<Command>,
	origin: &moq_net::origin::Producer,
	bandwidth: &moq_net::bandwidth::Allocator,
	Attachment { connection, inbound }: Attachment,
	tasks: &mut JoinSet<anyhow::Result<()>>,
	finishing: &mut Finishing,
) -> anyhow::Result<Vec<(Publish, Option<std::path::PathBuf>)>> {
	let uplink = report::Uplink {
		connection: connection.map(moq_tokio::Connecting::monitor),
		inbound,
	};
	let mut locals = Vec::new();
	// stdin and stdout are one resource each, so two stages can't share them.
	let mut stdin = None;
	let mut stdout = None;

	// Each run publishes its own content and therefore mints its own identity.
	let identity = moq_net::Identity::random();
	tracing::info!(%identity, "publisher identity");

	for stage in stages {
		let name = stage.broadcast(moq);
		match stage {
			Command::Import(import) => {
				// Raw file imports write their start record from the pacing boundary in
				// `publish::file`. Other local imports use the shared lifecycle below.
				let local_metrics = (!matches!(&import.source, ImportSource::Raw(_)))
					.then(|| import.metrics.clone())
					.flatten();
				if import.source.stdin_format().is_some() {
					claim("stdin", &mut stdin, &name)?;
				}
				let report = import.report.unwrap_or_default();
				let mut ingest = moq_mux::Ingest::default();
				ingest.bandwidth = bandwidth.clone();
				let echo = import
					.echo_path
					.as_deref()
					.map(moq_net::path::Relative::new)
					.transpose()?
					.map(hang::catalog::Echo::new);
				if import.source.stdin_format().is_none() && !import.source.is_local_encode() {
					ingest.echo = echo.clone();
					if report {
						let reports = moq_mux::report::Reports::default();
						tasks.spawn(crate::report::gateway(reports.clone(), uplink.clone()));
						ingest.report = Some(reports);
					}
				}
				if let Some(mut publish) =
					spawn_import(origin, import, name, identity.clone(), ingest, tasks, finishing)?
				{
					// Before `run` declares a track, so the `stats` and `echo` sections ride the
					// first catalog.
					if report {
						publish = publish.with_report(uplink.clone())?;
					}
					if let Some(echo) = echo {
						publish = publish.with_echo(echo)?;
					}
					locals.push((publish, local_metrics));
				}
			}
			Command::Export(export) => {
				if export.sink.is_stdout() {
					claim("stdout", &mut stdout, &name)?;
				}
				spawn_export(origin, export, name, &moq.target, connection, tasks, finishing)?;
			}
			other => unreachable!("`{}` is not a stage", other.name()),
		}
	}
	Ok(locals)
}

/// Leave the MoQ network, then stop the stages.
///
/// In this order an interrupted stage's open tracks end with the session that served them,
/// which a relay reports as a lost route and a reader follows. Stopping the stages first would
/// end them unfinished, which a reader takes for the publisher failing.
async fn stop(
	leave: impl std::future::Future<Output = ()>,
	tasks: &mut JoinSet<anyhow::Result<()>>,
	local: tokio::task::LocalSet,
) {
	leave.await;
	tasks.shutdown().await;
	drop(local);
}

/// What an explicit publisher announces for the grant check.
#[derive(Clone, Debug)]
pub(crate) enum ExplicitPublish {
	/// An import whose configured name is the broadcast it publishes.
	Broadcast(moq_net::Path),
	/// An MPEG-TS/SRT multiplex whose programs publish below `stem`.
	Programs { name: moq_net::Path, stem: String },
}

/// Build the grant check entry for an import stage.
pub(crate) fn explicit_publish(stage: &Command, moq: &MoqSide) -> Option<anyhow::Result<ExplicitPublish>> {
	let Command::Import(import) = stage else {
		return None;
	};
	let name = stage.broadcast(moq);
	let path = match moq_net::Path::try_from(name.as_str()) {
		Ok(path) => path,
		Err(err) => return Some(Err(err.into())),
	};
	if import.source.is_program_all() {
		let stem = match moq_mux::catalog::CatalogFormat::detect(&name) {
			Some(format) => &name[..name.len() - format.extension().len()],
			None => name.as_str(),
		};
		// Keep this derivation in step with `program_broadcast` in moq-mux's TS importer.
		let stem = stem.strip_suffix('/').unwrap_or(stem).to_string();
		Some(Ok(ExplicitPublish::Programs { name: path, stem }))
	} else {
		Some(Ok(ExplicitPublish::Broadcast(path)))
	}
}

/// Fail explicit publishers whose local broadcast is outside the settled session grant.
pub(crate) async fn enforce_publish_grant(
	connection: moq_tokio::Connecting,
	tokens: Vec<moq_net::auth::Token>,
	explicit: Vec<ExplicitPublish>,
) -> anyhow::Result<()> {
	if let Some(grant) = settled_grant(connection, tokens).await.peek() {
		check_publish_grant(&grant, &explicit)?;
	}
	std::future::pending().await
}

/// The session's grant once it connects and every token has its answer, or never if either fails:
/// the connection reports that itself.
pub(crate) async fn settled_grant(
	connection: moq_tokio::Connecting,
	tokens: Vec<moq_net::auth::Token>,
) -> moq_net::auth::Watch {
	let connected = match connection.await {
		Ok(connection) => connection,
		Err(_) => std::future::pending().await,
	};
	for token in tokens {
		let mut watch = connected.tokens().watch(&token);
		while watch.peek().verdict.is_none() {
			if watch.changed().await.is_err() {
				std::future::pending::<()>().await;
			}
		}
	}
	let mut grant = connected.auth().grant();
	while grant.peek().is_none() {
		if grant.changed().await.is_err() {
			std::future::pending::<()>().await;
		}
	}
	grant
}

fn check_publish_grant(grant: &moq_net::auth::Grant, publishes: &[ExplicitPublish]) -> anyhow::Result<()> {
	for publish in publishes {
		match publish {
			ExplicitPublish::Broadcast(path) if !grant.publish.matches(path.as_str()) => {
				anyhow::bail!(
					"publishing outside our grant: broadcast={}",
					display_name(path.as_str())
				);
			}
			ExplicitPublish::Programs { name, stem } if !grant.publish.overlaps(stem) => {
				anyhow::bail!(
					"publishing outside our grant: broadcast={name} (programs publish under {stem}/<number>)"
				);
			}
			// A partly covered multiplex keeps running on purpose. moq-net withholds and logs
			// each uncovered program by its actual broadcast name.
			_ => {}
		}
	}
	Ok(())
}

/// Close everything [`spawn_moq`] attached. The process exits next, so the relay
/// and cluster peers only hear we left if the closes go out now. The connection
/// and the accepted sessions first deliver what they queued, such as the finished
/// tracks at stdin EOF, since the client's close and the listener's end discard it.
async fn detach(
	connection: Option<moq_tokio::Connecting>,
	client: Option<moq_tokio::Client>,
	accepted: &Accepted,
	cluster: &moq_relay::cluster::Cluster,
) {
	tokio::join!(accepted.close(), async {
		// Stops a first dial still running, for every clone, so the endpoint's close never cuts
		// off a session it establishes.
		if let Some(connecting) = connection
			&& let Err(err) = connecting.close().await
		{
			tracing::warn!(%err, "closed before delivering everything");
		}
	});
	if let Some(client) = client {
		client.close().await;
	}
	cluster.close().await;
}

/// Run the pipelines on `local`, reporting each into `tasks`.
///
/// The report is what makes a local pipeline end the process on the same terms as a
/// spawned stage: it returns on stdin EOF, and a panic surfaces as an error instead
/// of leaving the other stages running without it.
fn supervise<F>(
	local: &tokio::task::LocalSet,
	pipelines: impl IntoIterator<Item = F>,
	tasks: &mut JoinSet<anyhow::Result<()>>,
) where
	F: std::future::Future<Output = anyhow::Result<()>> + 'static,
{
	for pipeline in pipelines {
		let pipeline = local.spawn_local(pipeline);
		tasks.spawn(async move { pipeline.await.context("pipeline panicked")? });
	}
}

/// Run a stage with a shared metrics lifecycle.  The summary is written before
/// the stage reports its result, including when the stage is cancelled or fails.
async fn with_metrics<F>(
	path: Option<std::path::PathBuf>,
	command: &'static str,
	lifecycle: metrics::Lifecycle,
	work: F,
) -> anyhow::Result<()>
where
	F: std::future::Future<Output = anyhow::Result<()>>,
{
	let Some(path) = path else {
		return work.await;
	};
	let mut writer = metrics::Writer::create(&path, command)?;
	writer.set_lifecycle(lifecycle.clone());
	let result = work.await;
	let status = lifecycle.status(&result);
	result.and(writer.finish(status))
}

/// Refuse a second stage on a stream there is only one of.
fn claim(stream: &str, held: &mut Option<String>, name: &str) -> anyhow::Result<()> {
	if let Some(first) = held {
		anyhow::bail!(
			"only one stage can use {stream}, but both `{}` and `{}` do",
			display_name(first),
			display_name(name),
		);
	}

	*held = Some(name.to_string());
	Ok(())
}

/// The broadcast name for an error message; the root broadcast has none.
fn display_name(name: &str) -> &str {
	if name.is_empty() { "<root>" } else { name }
}

/// Route one stage's source INTO the shared Origin, exposing it to the MoQ network.
///
/// The sources announced once per run take `identity`; the ingest gateways and
/// `ts --program all` mint their own per connection or program.
///
/// Returns the pipeline that has to run on the caller's thread, for the sources
/// that have one (the stdin containers and capture).
fn spawn_import(
	origin: &moq_net::origin::Producer,
	import: Import,
	name: String,
	identity: moq_net::Identity,
	mut ingest: moq_mux::Ingest,
	tasks: &mut JoinSet<anyhow::Result<()>>,
	finishing: &mut Finishing,
) -> anyhow::Result<Option<Publish>> {
	let metrics_path = import.metrics.clone();
	if let ImportSource::Webrtc(webrtc) | ImportSource::Rtc(webrtc) = &import.source
		&& webrtc.connect.is_some()
	{
		reject_listener_cors(&webrtc.cors, "import webrtc")?;
	}

	if let Some(max_age) = import.max_age {
		ingest.max_age = Some(max_age.into());
	}
	if let Some(linger) = import.linger {
		ingest.linger = linger.into();
	}
	ingest.stop = finishing.stop.clone();
	// The MoQ side every gateway publishes into, minted per source since each takes it
	// by value onto its own task.
	let target = |name: String| crate::moq::ImportTarget {
		origin: origin.clone(),
		name,
		ingest: ingest.clone(),
	};
	// Gateways that honour the stop finish their tracks on the first signal, so the driver waits
	// for them before the MoQ side detaches. The rest stay in `tasks` and end with the session.
	let gateways = &mut finishing.tasks;

	let mut local = None;

	if let Some(format) = import.source.stdin_format() {
		warn_if_missing_format(&name);
		let config = ingest.catalog();
		let mut publish = if let ImportSource::Ts(TsImport {
			program: Some(TsProgram::All),
			..
		}) = &import.source
		{
			let name = require_broadcast(name, "import ts --program all")?;
			Publish::ts_programs(origin.clone(), moq_net::Path::new(&name)?, config)
		} else {
			Publish::stdin(origin, &name, identity, &format, config)?
		}
		.with_linger(ingest.linger);
		publish.announce()?;
		local = Some(publish);
	} else {
		match import.source {
			ImportSource::Hls(hls) => {
				warn_if_missing_format(&name);
				gateways.spawn(with_metrics(
					metrics_path.clone(),
					"import",
					finishing.lifecycle.clone(),
					hls::import(target(name), hls, identity),
				));
			}
			ImportSource::Rtmp(rtmp) => {
				if let Some(addr) = rtmp.listen {
					let name = require_broadcast(name, "import rtmp --listen")?;
					gateways.spawn(with_metrics(
						metrics_path.clone(),
						"import",
						finishing.lifecycle.clone(),
						rtmp::listen_import(target(name), addr),
					));
				} else if let Some(url) = rtmp.connect {
					gateways.spawn(with_metrics(
						metrics_path.clone(),
						"import",
						finishing.lifecycle.clone(),
						rtmp::connect_import(target(name), url),
					));
				}
			}
			ImportSource::Srt(srt) => {
				if let Some(addr) = srt.endpoint.listen {
					let name = require_broadcast(name, "import srt --listen")?;
					gateways.spawn(with_metrics(
						metrics_path.clone(),
						"import",
						finishing.lifecycle.clone(),
						srt::listen_import(target(name), addr, srt),
					));
				} else if let Some(url) = srt.endpoint.connect.clone() {
					gateways.spawn(with_metrics(
						metrics_path.clone(),
						"import",
						finishing.lifecycle.clone(),
						srt::connect_import(target(name), url, srt),
					));
				}
			}
			ImportSource::Rtsp(rtsp) => {
				gateways.spawn(with_metrics(
					metrics_path.clone(),
					"import",
					finishing.lifecycle.clone(),
					rtsp::connect_import(target(name), rtsp.connect),
				));
			}
			ImportSource::Webrtc(webrtc) | ImportSource::Rtc(webrtc) => {
				if let Some(addr) = webrtc.listen {
					let name = require_broadcast(name, "import webrtc --listen")?;
					gateways.spawn(with_metrics(
						metrics_path.clone(),
						"import",
						finishing.lifecycle.clone(),
						webrtc::listen_import(
							target(name),
							webrtc::Listen {
								addr,
								udp_bind: webrtc.udp_bind,
								public_addr: webrtc.public_addr,
								max_sessions: webrtc.max_sessions,
								cors: webrtc.cors,
							},
						),
					));
				} else if let Some(url) = webrtc.connect {
					gateways.spawn(with_metrics(
						metrics_path.clone(),
						"import",
						finishing.lifecycle.clone(),
						webrtc::connect_import(target(name), url, identity),
					));
				}
			}
			ImportSource::Archive(args) => {
				// A replay advertises no max age: the archive's retention bounds what it serves. A
				// stopped replay is a lost route, not the recording's end, so it ends with the session.
				anyhow::ensure!(
					import.max_age.is_none(),
					"`--max-age` does not apply to `import archive`"
				);
				tasks.spawn(with_metrics(
					metrics_path.clone(),
					"import",
					finishing.lifecycle.clone(),
					archive::import(origin.clone(), name, args, identity),
				));
			}
			#[cfg(feature = "capture")]
			ImportSource::Capture(capture) => {
				warn_if_missing_format(&name);
				let route = origin
					.route(
						&name,
						moq_net::origin::RouteOptions::hidden().with_identity(identity, 0),
					)
					.context("failed to create broadcast")?;
				let mut publish = Publish::capture(route, &capture, ingest.bandwidth.clone(), ingest.max_age)?;
				publish.announce()?;
				local = Some(publish);
			}
			ImportSource::Raw(mut raw) => {
				if raw.metrics.is_none() {
					raw.metrics = metrics_path;
				}
				warn_if_missing_format(&name);
				let route = origin
					.route(
						&name,
						moq_net::origin::RouteOptions::hidden().with_identity(identity, 0),
					)
					.context("failed to create broadcast")?;
				let mut publish = Publish::raw(
					route,
					&raw,
					ingest.bandwidth.clone(),
					ingest.max_age,
					finishing.lifecycle.clone(),
				)?
				.with_linger(ingest.linger);
				publish.announce()?;
				local = Some(publish);
			}
			ImportSource::Testsrc(testsrc) => {
				warn_if_missing_format(&name);
				let route = origin
					.route(
						&name,
						moq_net::origin::RouteOptions::hidden().with_identity(identity, 0),
					)
					.context("failed to create broadcast")?;
				let mut publish = Publish::testsrc(route, &testsrc, ingest.bandwidth.clone(), ingest.max_age)?
					.with_linger(ingest.linger);
				publish.announce()?;
				local = Some(publish);
			}
			_ => unreachable!("container formats are handled by stdin_format above"),
		}
	}

	Ok(local)
}

/// The SSRC every leg exporting one broadcast over RTP derives alike: a hash of its path from
/// the relay's root, however each leg splits that path between `--connect` and `--broadcast`.
/// A `unix://` URL names that path in its `path` query, its own path being the socket's.
fn default_ssrc(url: Option<&url::Url>, name: &str) -> u32 {
	let root = match url {
		Some(url) if url.scheme() == "unix" => url
			.query_pairs()
			.find(|(key, _)| key == "path")
			.map(|(_, target)| target.split('?').next().unwrap_or_default().to_owned())
			.unwrap_or_default(),
		Some(url) => url.path().to_owned(),
		None => String::new(),
	};
	let path: Vec<&str> = root
		.split('/')
		.chain(name.split('/'))
		.filter(|part| !part.is_empty())
		.collect();
	moq_mux::container::ts::rtp::ssrc(&path.join("/"))
}

/// Route the shared Origin OUT to one stage's sink, filling it from the MoQ network.
/// `target` gives an RTP export its default SSRC, and an `--echo` report the tokens to wait for
/// before judging its grant. `connection` supplies that report's transport measurements and grant.
/// A recording to a file joins `finishing`, the rest `tasks`.
fn spawn_export(
	origin: &moq_net::origin::Producer,
	export: Export,
	name: String,
	target: &moq_tokio::connect::Target,
	connection: Option<&moq_tokio::Connecting>,
	tasks: &mut JoinSet<anyhow::Result<()>>,
	finishing: &mut Finishing,
) -> anyhow::Result<()> {
	if let ExportSink::Webrtc(webrtc) | ExportSink::Rtc(webrtc) = &export.sink
		&& webrtc.connect.is_some()
	{
		reject_listener_cors(&webrtc.cors, "export webrtc")?;
	}
	let metrics_path = export.metrics.clone();

	if let Some(mut args) = export.sink.subscribe(export.catalog_format, export.select) {
		let stop = finishing.detach.clone();
		let (tasks, finish) = match args.mode {
			ExportMode::Mp4 { .. } => (&mut finishing.tasks, finishing.finish.clone()),
			_ => (tasks, CancellationToken::new()),
		};
		if let ExportMode::Ts {
			mode: TsMode::Passthrough { rtp: Some(rtp) },
			..
		} = &mut args.mode
		{
			rtp.ssrc.get_or_insert_with(|| default_ssrc(target.url.as_ref(), &name));
		}
		let consumer = origin.consume();
		let echo = export.echo.map(|name| report::EchoTarget {
			origin: origin.clone(),
			name,
			connection: connection.map(moq_tokio::Connecting::monitor),
			grant: connection.map(|connection| report::echo_grant(connection, &target.tokens)),
		});
		tasks.spawn(with_metrics(
			metrics_path,
			"export",
			finishing.lifecycle.clone(),
			async move { run_container(consumer, name, args, echo, finish, stop).await },
		));
	} else {
		let stop = finishing.detach.clone();
		match export.sink {
			ExportSink::Hls(args) => {
				let name = require_broadcast(name, "export hls")?;
				let catalog = export.catalog_format.map(Into::into);
				tasks.spawn(with_metrics(
					metrics_path.clone(),
					"export",
					finishing.lifecycle.clone(),
					hls::export(origin.consume(), args, name, catalog, stop),
				));
			}
			ExportSink::Rtmp(rtmp) => {
				let delay = rtmp.delay.map(Into::into);
				if let Some(addr) = rtmp.endpoint.listen {
					let name = require_broadcast(name, "export rtmp --listen")?;
					tasks.spawn(with_metrics(
						metrics_path.clone(),
						"export",
						finishing.lifecycle.clone(),
						rtmp::listen_export(origin.consume(), addr, name, delay),
					));
				} else if let Some(url) = rtmp.endpoint.connect {
					tasks.spawn(with_metrics(
						metrics_path.clone(),
						"export",
						finishing.lifecycle.clone(),
						rtmp::connect_export(origin.consume(), url, name, delay, stop),
					));
				}
			}
			ExportSink::Srt(srt) => {
				if let Some(addr) = srt.endpoint.listen {
					let name = require_broadcast(name, "export srt --listen")?;
					tasks.spawn(with_metrics(
						metrics_path.clone(),
						"export",
						finishing.lifecycle.clone(),
						srt::listen_export(origin.consume(), addr, name, srt),
					));
				} else if let Some(url) = srt.endpoint.connect.clone() {
					tasks.spawn(with_metrics(
						metrics_path.clone(),
						"export",
						finishing.lifecycle.clone(),
						srt::connect_export(origin.consume(), url, name, srt),
					));
				}
			}
			ExportSink::Webrtc(webrtc) | ExportSink::Rtc(webrtc) => {
				if let Some(addr) = webrtc.listen {
					let name = require_broadcast(name, "export webrtc --listen")?;
					tasks.spawn(with_metrics(
						metrics_path.clone(),
						"export",
						finishing.lifecycle.clone(),
						webrtc::listen_export(
							origin.consume(),
							name,
							webrtc::Listen {
								addr,
								udp_bind: webrtc.udp_bind,
								public_addr: webrtc.public_addr,
								max_sessions: webrtc.max_sessions,
								cors: webrtc.cors,
							},
						),
					));
				} else if let Some(url) = webrtc.connect {
					tasks.spawn(with_metrics(
						metrics_path.clone(),
						"export",
						finishing.lifecycle.clone(),
						webrtc::connect_export(origin.consume(), url, name, stop),
					));
				}
			}
			ExportSink::Archive(args) => {
				tasks.spawn(with_metrics(
					metrics_path.clone(),
					"export",
					finishing.lifecycle.clone(),
					archive::export(origin.consume(), name, args, stop),
				));
			}
			ExportSink::Report => {
				tasks.spawn(with_metrics(
					metrics_path.clone(),
					"export",
					finishing.lifecycle.clone(),
					report::print_report(origin.consume(), name, stop),
				));
			}
			ExportSink::Health => {
				tasks.spawn(with_metrics(
					metrics_path.clone(),
					"export",
					finishing.lifecycle.clone(),
					report::print_health(origin.consume(), name, stop),
				));
			}
			ExportSink::Echo => {
				tasks.spawn(with_metrics(
					metrics_path.clone(),
					"export",
					finishing.lifecycle.clone(),
					report::print_echo(origin.consume(), name, stop),
				));
			}
			_ => unreachable!("container formats are handled by subscribe() above"),
		}
	}

	Ok(())
}

/// Subscribe to `name` from the Origin and write it to stdout or record it, publishing feedback
/// beside it where the catalog solicits it when `echo` is set. A recording returns once
/// `finish` is cancelled, after finishing its file. Waits for the broadcast to be served until
/// either is cancelled.
async fn run_container(
	consumer: moq_net::origin::Consumer,
	name: String,
	args: SubscribeArgs,
	echo: Option<report::EchoTarget>,
	finish: CancellationToken,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	let catalog = args.catalog_format(&name);

	// Wait for the broadcast to be served; the export resolves any sibling broadcast a
	// rendition's `broadcast` field references (e.g. "./source") through the same origin.
	let path = moq_net::Path::new(&name)?;
	let finished = finish.clone();
	let stop = async move {
		tokio::select! {
			() = stop.cancelled() => {}
			() = finished.cancelled() => {}
		}
	};
	let Some((source, probe)) = follow::serving(&consumer, path, catalog, stop).await? else {
		return Ok(());
	};

	let subscribe = Subscribe::new(source, catalog).with_probe(probe).with_finish(finish);
	let Some(echo) = echo else {
		return subscribe.run(args, tokio::io::stdout()).await;
	};
	let mut echo = report::Echo::new(echo, subscribe.source().clone(), catalog);
	let subscribe = subscribe.with_sections(echo.sections());
	let result = tokio::select! {
		result = subscribe.run(args, tokio::io::stdout()) => result,
		never = echo.run() => match never {},
	};
	echo.finish();
	result
}

/// Run until an endpoint ends, keeping all tasks alive while a signalled listener drains.
///
/// Either way the imports finish their tracks and the recordings their files before this returns. The tasks are left for
/// the caller to shut down once the MoQ side is detached.
async fn drive(
	tasks: &mut JoinSet<anyhow::Result<()>>,
	finishing: &mut Finishing,
	mut signals: Signals,
	shutdown: Option<Shutdown>,
) -> anyhow::Result<()> {
	let result = loop {
		if tasks.is_empty() && finishing.tasks.is_empty() {
			break Ok(());
		}
		tokio::select! {
			biased;
			() = signals.recv() => {
				finishing.lifecycle.abort();
				moq::stop();
				// Before the drain, so a second signal cutting the drain short can't cost a
				// recording its index.
				let Some(finished) = finishing.finish(&mut signals).await else {
					return Ok(());
				};
				if let Some(shutdown) = shutdown {
					drain(shutdown, &mut signals).await;
				}
				return finished;
			}
			Some(result) = tasks.join_next() => match result {
				Ok(result) => {
					if result.is_err() {
						finishing.lifecycle.fail();
					}
					break result
				}
				Err(err) if err.is_cancelled() => continue,
				Err(err) => {
					finishing.lifecycle.fail();
					break Err(err.into())
				},
			},
			Some(result) = finishing.tasks.join_next() => {
				let result = result.map_err(anyhow::Error::from).and_then(|ended| ended);
				if result.is_err() {
					finishing.lifecycle.fail();
				}
				break result;
			}
		}
	};
	// The process is ending, so the other imports and recordings finish too.
	match finishing.finish(&mut signals).await {
		Some(finished) => result.and(finished),
		None => result,
	}
}

/// The listener / HTTP-serving endpoints bridge one named broadcast, so an
/// empty `--broadcast` is rejected rather than silently defaulting to the root.
fn require_broadcast(name: String, endpoint: &str) -> anyhow::Result<String> {
	anyhow::ensure!(
		!name.is_empty(),
		"`{endpoint}` requires a broadcast: pass --broadcast <name>"
	);
	Ok(name)
}

fn warn_if_missing_format(name: &str) {
	// The empty (root) broadcast has no name to suffix, so there's nothing to warn about.
	if !name.is_empty() && moq_mux::catalog::CatalogFormat::detect(name).is_none() {
		tracing::warn!(
			name,
			"You should append .hang to your broadcast name to make the catalog format explicit."
		);
	}
}

fn reject_listener_cors(cors: &crate::web::Cors, endpoint: &str) -> anyhow::Result<()> {
	anyhow::ensure!(
		cors.origin.is_empty(),
		"`--cors-origin` only applies to `{endpoint} --listen`"
	);
	Ok(())
}

#[cfg(test)]
mod tests;
