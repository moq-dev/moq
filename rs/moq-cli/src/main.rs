//! moq-cli: a media router that wires endpoints onto a shared MoQ Origin.
//!
//! The binary is `moq`. See [`args`] for the `import`/`export`/`play` command
//! grammar; this module orchestrates the shared Origin and spawns the MoQ side
//! plus every stage's endpoint.

mod announced;
mod archive;
mod args;
mod auth;
mod complete;
#[cfg(feature = "capture")]
mod devices;
mod fetch;
mod follow;
mod hls;
mod inbound;
#[cfg(test)]
mod integration;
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
use subscribe::{Subscribe, SubscribeArgs};

use anyhow::Context;
use moq_relay::shutdown::Signals;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "jemalloc")]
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

/// Everything needed to build MoQ clients/servers.
#[derive(Clone)]
struct Net {
	/// The shared QUIC tuning, handed to whichever roles this process builds.
	quic: moq_tokio::quic::Config,
}

impl Net {
	/// A client dialing with `moq`'s template and presenting its `--connect-token`s.
	fn client(&self, moq: &MoqSide) -> anyhow::Result<moq_tokio::Client> {
		let client = moq.client.clone().init(self.quic.clone())?;
		Ok(client.with_credentials(moq.target.tokens.clone()))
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
			server.tls =
				Some(std::mem::take(&mut listen.tls).load().context(
					"check --listen-tls-cert, --listen-tls-key, --listen-tls-generate and --listen-tls-root",
				)?);
		}
		server.admission = admission;
		server.quic = self.quic.clone();
		Ok(server.init()?)
	}
}

/// Bind the MoQ listener and spawn everything that serves on it: ordinary
/// clients, the LAN mesh when `--cluster-lan` is on, and the certificate
/// endpoint for an explicit `--listen`. A no-op with no listener configured.
async fn spawn_server(
	tasks: &mut JoinSet<anyhow::Result<()>>,
	moq: &MoqSide,
	cluster: &moq_relay::cluster::Cluster,
	net: &Net,
	directions: Directions,
	inbound: Option<inbound::Inbound>,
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
	let certificates = server.certificates();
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
		false => moq.auth.init(node, &moq.client.tls, moq.client_ca())?,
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
	spawn_serve(
		tasks,
		listener,
		Serving {
			cluster,
			auth,
			directions,
			shutdown: shutdown.clone(),
			lan: moq.lan(),
			public_quic: moq.server.bind.is_some(),
			inbound,
		},
	);

	// The certificate endpoint is for clients dialing a URL, so it follows the
	// explicit listener rather than the mesh's ephemeral one.
	if let Some(web_bind) = moq.server.bind.clone() {
		tasks.spawn(async move { web::run_web(web_bind, certificates).await });
	}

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
	/// The estimate the local publishers follow, from the sessions they publish to.
	inbound: Option<inbound::Inbound>,
}

/// Admit one ordinary client through its lease and serve it until it closes.
///
/// The grant scopes the process's origin to what the session may see, then the
/// stage's directions prune the side it does not use, so a subscribe-only export
/// never announces what a viewer could not have had anyway.
impl Serving {
	async fn serve_client(&self, mut request: moq_tokio::server::Request) -> anyhow::Result<()> {
		let origin = &self.cluster.origin;
		let directions = &self.directions;
		let auth_request = moq_relay::auth::request_for(&self.auth, &request);
		// The listener's handshake deadline covers admission; `expired` closes a session
		// it gives up on with the timeout code.
		let admitted = tokio::select! {
			biased;
			admitted = self.auth.admit(auth_request) => admitted,
			() = request.expired() => return Err(anyhow::Error::new(moq_net::Error::Timeout).context("admission timed out")),
		};
		let lease = match admitted {
			Ok(lease) => lease,
			Err(err) => {
				request.reject(moq_net::SessionError::from(&err));
				return Err(anyhow::Error::new(err).context("session refused"));
			}
		};

		// What the grant allows, as origin handles rooted where the session dialed.
		let token = lease.granted();
		let publish = directions
			.publish
			.then(|| origin.scope(&token.root, &token.subscribe.path).ok())
			.flatten();
		// Restrict the local origin before re-rooting it at the peer's grant.
		let subscribe = origin
			.scope("", &directions.consume)
			.and_then(|origin| origin.scope(&token.root, &token.publish.path))
			.ok();
		if publish.is_none() && subscribe.is_none() {
			request.reject(moq_net::SessionError::Unauthorized);
			anyhow::bail!("grant allows nothing this endpoint serves at {}", token.root);
		}

		// The peer's role may leave a direction unused, which then allows nothing.
		let role = request.role();
		let publish = publish.filter(|_| role != Some(moq_net::setup::Role::Publisher));
		let subscribe = subscribe.filter(|_| role != Some(moq_net::setup::Role::Subscriber));
		// The peer is told what the attached origins allow, but publishing with none attached reads
		// as allowed anywhere. Only that needs a bound: a bounded session refuses an announce that
		// carries its own token, since nothing here verifies one.
		let lease = match subscribe {
			Some(_) => lease,
			None => lease.within(
				&request.auth(),
				moq_net::auth::Grant::default().with_subscribe(moq_net::Prefixes::all()),
			),
		};

		// Only a session this endpoint publishes to carries the encoders' media, so only its
		// estimate bounds them and only it probes for their reservations.
		let inbound = self.inbound.as_ref().filter(|_| publish.is_some());
		if let Some(publish) = publish {
			request = request.with_publisher(publish.consume());
		}
		if let Some(subscribe) = subscribe {
			request = request.with_subscriber(subscribe);
		}
		if let Some(inbound) = inbound {
			request = request.with_allocator(inbound.allocator());
		}
		let serving = self.shutdown.serve();
		let session = self
			.shutdown
			.until_deadline(request.ok())
			.await
			.ok_or_else(|| anyhow::anyhow!("the SETUP reply was still pending at the drain deadline"))??;

		let supervised = moq_relay::supervise(session.clone(), lease, serving, None);
		match inbound {
			Some(inbound) => tokio::select! {
				result = supervised => result,
				() = inbound.follow(session) => unreachable!("follows until dropped"),
			},
			None => supervised.await,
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
	if let Some(addr) = listener.local_addr() {
		tracing::info!(%addr, "listening");
	}
	tasks.spawn(async move {
		let mut sessions = JoinSet::new();
		loop {
			let request = listener.accept().await.context("the MoQ listener stopped accepting")?;
			while sessions.try_join_next().is_some() {}
			let serving = serving.clone();
			sessions.spawn(async move {
				let result = if serving.lan && moq_relay::cluster::Cluster::is_lan_path(request.path()) {
					// Logs its own close.
					moq_relay::Connection::new(request, serving.cluster.clone(), serving.auth.clone())
						.with_id(serving.cluster.next_connection_id())
						.with_shutdown(serving.shutdown.clone())
						.run()
						.await;
					return;
				} else if serving.lan && !is_public_transport(request.transport(), serving.public_quic) {
					tracing::debug!(path = %request.path(), "refusing a non-peer request on the LAN mesh listener");
					request.reject(moq_net::SessionError::App(404));
					return;
				} else {
					match moq_tokio::panic::isolate(serving.serve_client(request)).await {
						Some(result) => result,
						None => return,
					}
				};
				if let Err(err) = result {
					tracing::warn!(%err, "session ended with error");
				}
			});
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
					tracing::warn!("second shutdown signal; leaving imports and recordings unfinished");
					self.tasks.abort_all();
					return None;
				}
				joined = self.tasks.join_next() => match joined {
					Some(joined) => result = result.and(joined.map_err(anyhow::Error::from).and_then(|ended| ended)),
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

fn main() -> anyhow::Result<()> {
	let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
	let result = runtime.block_on(run());
	// Tokio's stdin read cannot be cancelled. Async cleanup has finished, so
	// runtime teardown must not wait for a pipe its producer still holds open.
	runtime.shutdown_background();
	result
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

async fn run() -> anyhow::Result<()> {
	// The transport, reqwest, axum-server, and object_store all read rustls's process default.
	moq_tokio::crypto::install_default();

	let mut cli = boxed(Invocation::parse).await;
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
				return boxed(|| auth.run(&cli.settings)).await;
			}
			Command::Completion(completion) => {
				cli.reject("completion")?;
				return completion.run();
			}
			Command::Repair(repair) => {
				cli.reject("repair")?;
				return boxed(|| repair.run()).await;
			}
			#[cfg(feature = "capture")]
			Command::Devices => {
				cli.reject("devices")?;
				return boxed(devices::run).await;
			}
			// Put it back: it needs the transport bound below.
			other => stages.push(other),
		}
	}

	// `fetch` and `announced` only dial, so an ambient listener or cluster setting they
	// never use is not validated either.
	if let [Command::Fetch(_)] = stages.as_slice() {
		cli.dial_only("fetch", &["--broadcast"])?;
	} else if let [Command::Announced(_)] = stages.as_slice() {
		cli.dial_only("announced", &[])?;
	} else {
		cli.unserved()?;
		cli.moq.validate()?;
	}

	let net = Net {
		quic: cli.moq.quic.clone(),
	};

	#[cfg(feature = "jemalloc")]
	let jemalloc = moq_tokio::jemalloc::run();
	#[cfg(not(feature = "jemalloc"))]
	let jemalloc = std::future::pending::<anyhow::Result<()>>();

	let run = boxed(move || async move {
		// The verbs that own the process were refused alongside another stage, so a
		// lone one of those runs by itself; everything else is a list of stages.
		if stages.len() == 1 && !stages[0].is_stageable() {
			match stages.remove(0) {
				Command::Fetch(args) => return boxed(|| fetch::run(cli.moq, args, net)).await,
				Command::Announced(args) => return boxed(|| announced::run(cli.moq, args, net)).await,
				Command::Play(args) => return boxed(|| run_play(cli.moq, args, net)).await,
				#[cfg(feature = "transcode")]
				Command::Transcode(args) => return boxed(|| transcode::run(cli.moq, args, net)).await,
				_ => unreachable!("the local verbs returned before the transport was bound"),
			}
		}

		boxed(|| run_stages(cli.moq, stages, net)).await
	});

	tokio::select! {
		result = run => result,
		Err(err) = jemalloc => Err(err).context("jemalloc profiler failed"),
	}
}

/// Which directions the stages need on the shared MoQ attachment.
#[derive(Clone, Default)]
struct Directions {
	publish: bool,
	consume: moq_net::Prefixes,
}

fn feedback_prefix(name: &str, path: &moq_net::path::Relative) -> anyhow::Result<moq_net::Path> {
	moq_net::Path::new(name)?
		.try_resolve(path)
		.context("echo path walks above the broadcast root")
}

impl Directions {
	fn of(moq: &MoqSide, stages: &[Command]) -> anyhow::Result<Self> {
		let mut directions = Self::default();
		for stage in stages {
			match stage {
				Command::Import(import) => {
					directions.publish = true;
					if import.source.is_capture()
						&& let Some(path) = &import.echo_path
					{
						let prefix = feedback_prefix(&stage.broadcast(moq), &moq_net::path::Relative::new(path)?)?;
						directions.consume.insert(moq_net::Prefix::try_from(prefix.as_str())?);
					}
				}
				Command::Export(export) => {
					directions.publish |= export.echo.is_some();
					directions.consume = moq_net::Prefixes::all();
				}
				_ => {}
			}
		}
		Ok(directions)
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
/// publisher follows the lowest send estimate among the inbound sessions it
/// publishes to (see [`inbound`]), and one that also dials follows the lower of
/// that and the uplink's. With neither, the allocator is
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
	let cluster = cluster.with_connect(moq.client.clone(), moq.quic.clone());
	let origin = cluster.origin.clone();

	// Built only to dial `--connect`: the cluster binds its own client from the
	// same `[connect]` config, so a second one would contend for a fixed bind port.
	// Built before the listener so a bad config fails before readiness, but dialed
	// only after it: a later startup failure would drop a live dial unclosed.
	let dialer = match moq.target.url.clone() {
		Some(url) => Some((url, net.client(moq)?)),
		None => None,
	};

	// Only a listener that publishes has encoders to follow its subscribers.
	let inbound = (moq.serves() && directions.publish).then(inbound::Inbound::new);
	let (started, shutdown) =
		boxed(|| spawn_server(tasks, moq, &cluster, net, directions.clone(), inbound.clone())).await?;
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
		if !directions.consume.is_empty() {
			dialer = dialer.with_subscriber(origin.scope("", &directions.consume)?);
		}

		// Both directions ride one connection.
		let reconnect = dialer.connect(url);
		// Read before the handle moves into the task. This allocator is persistent: it
		// survives reconnects, granting `None` while down, so it can be wired up before
		// anything connects, and every session probes for its reservations. Publishing both ways,
		// the encoders follow the lower of the uplink and the listener's subscribers.
		bandwidth = match &inbound {
			Some(inbound) => moq_net::bandwidth::Allocator::lowest([reconnect.allocator(), inbound.allocator()]),
			None => reconnect.allocator(),
		};
		let closed = reconnect.clone();
		tasks.spawn(boxed(|| async move { Ok(closed.await?.closed().await?) }));
		connection = Some(reconnect);
	}

	Ok(Attached {
		bandwidth,
		origin,
		client,
		connection,
		shutdown,
	})
}

/// What [`spawn_moq`] attached to the MoQ network.
struct Attached {
	bandwidth: moq_net::bandwidth::Allocator,
	origin: moq_net::origin::Producer,
	/// The client that dialed `--connect`, to close its endpoint on exit.
	client: Option<moq_tokio::Client>,
	/// The relay connection, when `--connect` dialed one.
	connection: Option<moq_tokio::Connecting>,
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
		consume: moq_net::Prefixes::all(),
		publish: args.echo.is_some(),
	};
	let Attached {
		origin,
		client,
		connection,
		..
	} = spawn_moq(&moq, &net, cluster.clone(), directions, &mut tasks).await?;
	moq::notify_ready();
	spawn_diagnose(&moq, &origin, &name, client.as_ref(), connection.as_ref(), &mut tasks)?;

	let echo = args.echo.clone().map(|name| report::EchoTarget {
		origin: origin.clone(),
		name,
		connection: connection.as_ref().map(moq_tokio::Connecting::monitor),
		grant: connection
			.as_ref()
			.map(|connection| report::echo_grant(connection, &moq.target.tokens)),
		recv_bandwidth: connection.as_ref().map(moq_tokio::Connecting::recv_bandwidth_weak),
	});
	let playing = play::Connection {
		monitor: connection.as_ref().map(moq_tokio::Connecting::monitor),
		network: tasks,
		viewers: connection.as_ref().map(moq_tokio::Connecting::viewers),
	};
	let result = play::run(origin.consume(), name, args, echo, playing).await;
	detach(connection, client, &cluster).await;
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
	let local = tokio::task::LocalSet::new();
	let directions = Directions::of(&moq, &stages)?;
	let result = boxed(|| async {
		let Attached {
			bandwidth,
			origin,
			client: dialer,
			connection: attached,
			shutdown,
		} = boxed(|| spawn_moq(&moq, &net, cluster.clone(), directions, &mut tasks)).await?;
		client = dialer;
		connection = attached;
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

		for stage in &stages {
			// `echo` and `archive` list a prefix rather than waiting for one broadcast.
			if let Command::Export(export) = stage
				&& !matches!(export.sink, ExportSink::Echo | ExportSink::Archive(_))
			{
				let name = stage.broadcast(&moq);
				spawn_diagnose(&moq, &origin, &name, client.as_ref(), connection.as_ref(), &mut tasks)?;
			}
		}
		let locals = spawn_stages(
			&moq,
			stages,
			&origin,
			&bandwidth,
			connection.as_ref(),
			&mut tasks,
			&mut finishing,
		)?;

		if locals.is_empty() {
			boxed(|| drive(&mut tasks, &mut finishing, signals, shutdown)).await
		} else {
			let pipelines = locals.into_iter().map(|publish| publish.run(finishing.stop.clone()));
			supervise(&local, pipelines, &mut finishing.tasks);
			boxed(|| local.run_until(drive(&mut tasks, &mut finishing, signals, shutdown))).await
		}
	})
	.await;

	// Even on a setup error.
	finishing.detach.cancel();
	boxed(|| stop(detach(connection, client, &cluster), &mut tasks, local)).await;
	result
}

/// Start each stage's endpoint on the attached Origin, returning the stdin/capture pipelines.
///
/// Keep setup synchronous so its temporaries stay out of the poll frames of the pipelines.
fn spawn_stages(
	moq: &MoqSide,
	stages: Vec<Command>,
	origin: &moq_net::origin::Producer,
	bandwidth: &moq_net::bandwidth::Allocator,
	connection: Option<&moq_tokio::Connecting>,
	tasks: &mut JoinSet<anyhow::Result<()>>,
	finishing: &mut Finishing,
) -> anyhow::Result<Vec<Publish>> {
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
				if import.source.stdin_format().is_some() {
					claim("stdin", &mut stdin, &name)?;
				}
				let report = import.report;
				let mut ingest = moq_mux::Ingest::default();
				ingest.bandwidth = bandwidth.clone();
				let echo = import
					.echo_path
					.as_deref()
					.map(moq_net::path::Relative::new)
					.transpose()?
					.map(hang::catalog::Echo::new);
				if import.source.is_capture()
					&& let Some(section) = &echo
				{
					let prefix = feedback_prefix(&name, &section.path)?;
					let mut echo = moq_mux::echo::EchoBandwidth::new(origin.consume(), prefix)?;
					ingest.bandwidth = bandwidth.capped(&echo.allocator());
					tasks.spawn(async move { Ok(echo.run().await?) });
				}
				if import.source.stdin_format().is_none() && !import.source.is_capture() {
					ingest.echo = echo.clone();
					if report {
						let reports = moq_mux::report::Reports::default();
						let monitor = connection.map(moq_tokio::Connecting::monitor);
						tasks.spawn(crate::report::gateway(reports.clone(), monitor));
						ingest.report = Some(reports);
					}
				}
				if let Some(mut publish) =
					spawn_import(origin, import, name, identity.clone(), ingest, tasks, finishing)?
				{
					// Before `run` declares a track, so the `stats` and `echo` sections ride the
					// first catalog.
					if report {
						publish = publish.with_report(connection.map(moq_tokio::Connecting::monitor))?;
					}
					if let Some(echo) = echo {
						publish = publish.with_echo(echo)?;
					}
					locals.push(publish);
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

/// Report the broadcast `name` missing once the `--connect` dial establishes; see
/// [`follow::diagnose`]. With only a listener, no peer has been asked yet, so nothing is missing.
fn spawn_diagnose(
	moq: &MoqSide,
	origin: &moq_net::origin::Producer,
	name: &str,
	client: Option<&moq_tokio::Client>,
	connection: Option<&moq_tokio::Connecting>,
	tasks: &mut JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<()> {
	if let (Some(url), Some(client), Some(connection)) = (&moq.target.url, client, connection) {
		let path = moq_net::Path::new(name)?;
		tasks.spawn(follow::diagnose(
			origin.consume(),
			path,
			connection.clone(),
			client.clone(),
			url.clone(),
		));
	}
	Ok(())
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
/// first delivers what it queued, such as the finished tracks at stdin EOF, since
/// the client's close discards it.
async fn detach(
	connection: Option<moq_tokio::Connecting>,
	client: Option<moq_tokio::Client>,
	cluster: &moq_relay::cluster::Cluster,
) {
	// Stops a first dial still running, for every clone, so the endpoint's close never cuts
	// off a session it establishes.
	if let Some(connecting) = connection
		&& let Err(err) = connecting.close().await
	{
		tracing::warn!(%err, "closed before delivering everything");
	}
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
				gateways.spawn(hls::import(target(name), hls, identity));
			}
			ImportSource::Rtmp(rtmp) => {
				if let Some(addr) = rtmp.listen {
					let name = require_broadcast(name, "import rtmp --listen")?;
					gateways.spawn(rtmp::listen_import(target(name), addr));
				} else if let Some(url) = rtmp.connect {
					gateways.spawn(rtmp::connect_import(target(name), url));
				}
			}
			ImportSource::Srt(srt) => {
				if let Some(addr) = srt.endpoint.listen {
					let name = require_broadcast(name, "import srt --listen")?;
					gateways.spawn(srt::listen_import(target(name), addr, srt));
				} else if let Some(url) = srt.endpoint.connect.clone() {
					gateways.spawn(srt::connect_import(target(name), url, srt));
				}
			}
			ImportSource::Rtsp(rtsp) => {
				gateways.spawn(rtsp::connect_import(target(name), rtsp.connect));
			}
			ImportSource::Webrtc(webrtc) | ImportSource::Rtc(webrtc) => {
				if let Some(addr) = webrtc.listen {
					let name = require_broadcast(name, "import webrtc --listen")?;
					gateways.spawn(webrtc::listen_import(
						target(name),
						webrtc::Listen {
							addr,
							udp_bind: webrtc.udp_bind,
							public_addr: webrtc.public_addr,
							cors: webrtc.cors,
						},
					));
				} else if let Some(url) = webrtc.connect {
					gateways.spawn(webrtc::connect_import(target(name), url, identity));
				}
			}
			ImportSource::Archive(args) => {
				// A replay advertises no max age: the archive's retention bounds what it serves. A
				// stopped replay is a lost route, not the recording's end, so it ends with the session.
				anyhow::ensure!(
					import.max_age.is_none(),
					"`--max-age` does not apply to `import archive`"
				);
				tasks.spawn(archive::import(origin.clone(), name, args, identity));
			}
			ImportSource::Capture(capture) => {
				warn_if_missing_format(&name);
				let route = origin
					.route(
						&name,
						moq_net::origin::RouteOptions::hidden().with_identity(identity, 0),
					)
					.context("failed to create broadcast")?;
				let mut publish = Publish::capture(route, &capture, ingest.bandwidth.clone(), ingest.max_age)?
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

	if let Some(container) = export.sink.container() {
		let stop = finishing.detach.clone();
		let (tasks, finish) = match container.output {
			Some(_) => (&mut finishing.tasks, finishing.finish.clone()),
			None => (tasks, CancellationToken::new()),
		};
		let args = SubscribeArgs {
			format: container.format,
			max_delay: container.max_delay,
			follow: container.follow,
			stitch: container.stitch,
			fragment_duration: container.fragment_duration,
			mux_rate: container.mux_rate,
			tracks: container.tracks,
			passthrough: container.passthrough,
			rtp: container.rtp.map(|rtp| crate::subscribe::RtpArgs {
				ssrc: Some(rtp.ssrc.unwrap_or_else(|| default_ssrc(target.url.as_ref(), &name))),
				..rtp
			}),
			output: container.output,
			catalog: export.catalog_format,
			select: export.select,
		};
		let consumer = origin.consume();
		let echo = export.echo.map(|name| report::EchoTarget {
			origin: origin.clone(),
			name,
			connection: connection.map(moq_tokio::Connecting::monitor),
			grant: connection.map(|connection| report::echo_grant(connection, &target.tokens)),
			// Unlike play, a container export has no Viewers probe target.
			// Its application-limited rate could hold the encoder down indefinitely.
			recv_bandwidth: None,
		});
		tasks.spawn(async move { run_container(consumer, name, args, echo, finish, stop).await });
	} else {
		let stop = finishing.detach.clone();
		match export.sink {
			ExportSink::Hls(args) => {
				let name = require_broadcast(name, "export hls")?;
				let catalog = export.catalog_format.map(Into::into);
				tasks.spawn(hls::export(origin.consume(), args, name, catalog, stop));
			}
			ExportSink::Rtmp(rtmp) => {
				let delay = rtmp.delay.into();
				if let Some(addr) = rtmp.endpoint.listen {
					let name = require_broadcast(name, "export rtmp --listen")?;
					tasks.spawn(rtmp::listen_export(origin.consume(), addr, name, delay));
				} else if let Some(url) = rtmp.endpoint.connect {
					tasks.spawn(rtmp::connect_export(origin.consume(), url, name, delay, stop));
				}
			}
			ExportSink::Srt(srt) => {
				if let Some(addr) = srt.endpoint.listen {
					let name = require_broadcast(name, "export srt --listen")?;
					tasks.spawn(srt::listen_export(origin.consume(), addr, name, srt));
				} else if let Some(url) = srt.endpoint.connect.clone() {
					tasks.spawn(srt::connect_export(origin.consume(), url, name, srt));
				}
			}
			ExportSink::Webrtc(webrtc) | ExportSink::Rtc(webrtc) => {
				if let Some(addr) = webrtc.listen {
					let name = require_broadcast(name, "export webrtc --listen")?;
					tasks.spawn(webrtc::listen_export(
						origin.consume(),
						name,
						webrtc::Listen {
							addr,
							udp_bind: webrtc.udp_bind,
							public_addr: webrtc.public_addr,
							cors: webrtc.cors,
						},
					));
				} else if let Some(url) = webrtc.connect {
					tasks.spawn(webrtc::connect_export(origin.consume(), url, name, stop));
				}
			}
			ExportSink::Archive(args) => {
				tasks.spawn(archive::export(origin.consume(), name, args, stop));
			}
			ExportSink::Report => {
				tasks.spawn(report::print_report(origin.consume(), name, stop));
			}
			ExportSink::Health => {
				tasks.spawn(report::print_health(origin.consume(), name, stop));
			}
			ExportSink::Echo => {
				tasks.spawn(report::print_echo(origin.consume(), name, stop));
			}
			_ => unreachable!("container formats are handled by container() above"),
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
	let Some(source) = follow::serving(&consumer, path, catalog, stop).await? else {
		return Ok(());
	};

	let subscribe = Subscribe::new(source, catalog, args).with_finish(finish);
	let Some(echo) = echo else {
		return subscribe.run().await;
	};
	let mut echo = report::Echo::new(echo, subscribe.source().clone(), catalog);
	let subscribe = subscribe.with_sections(echo.sections());
	let result = tokio::select! {
		result = subscribe.run() => result,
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
				Ok(result) => break result,
				Err(err) if err.is_cancelled() => continue,
				Err(err) => break Err(err.into()),
			},
			Some(result) = finishing.tasks.join_next() => {
				break result.map_err(anyhow::Error::from).and_then(|ended| ended);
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
mod tests {
	use super::*;
	use std::future::Future;
	use std::pin::Pin;

	type Pipeline = Pin<Box<dyn Future<Output = anyhow::Result<()>>>>;

	/// Held by every test that builds [`Signals`]: a raised signal reaches each
	/// listener in the process, and `cargo test` runs tests as threads of one.
	static SIGNALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

	#[tokio::test(start_paused = true)]
	async fn drain_ends_when_the_last_admission_leaves() {
		let _signals = SIGNALS.lock().await;
		let (trigger, mut observer) = moq_relay::shutdown::Observer::new(std::time::Duration::from_secs(10));
		let active = observer.admission().enter().unwrap();
		let mut signals = Signals::new().unwrap();
		let shutdown = Shutdown {
			trigger,
			observer: observer.clone(),
		};
		let draining = tokio::spawn(async move { drain(shutdown, &mut signals).await });
		observer.started().await;
		assert!(!draining.is_finished());
		drop(active);
		draining.await.unwrap();
	}

	/// A signal sent before the driver first polls, such as right after a client
	/// counted its session established, still drains that session. The default
	/// action would otherwise kill the process with no GOAWAY.
	#[cfg(unix)]
	#[tokio::test(start_paused = true)]
	async fn a_signal_before_the_driver_polls_drains() {
		let _signals = SIGNALS.lock().await;
		let (trigger, mut observer) = moq_relay::shutdown::Observer::new(std::time::Duration::from_secs(10));
		let session = observer.admission().enter().unwrap();
		let signals = Signals::new().unwrap();
		// SAFETY: raise has no memory-safety preconditions.
		assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
		let mut tasks = JoinSet::new();
		tasks.spawn(std::future::pending());
		let shutdown = Shutdown {
			trigger,
			observer: observer.clone(),
		};
		let driving =
			tokio::spawn(async move { drive(&mut tasks, &mut Finishing::default(), signals, Some(shutdown)).await });
		observer.started().await;
		assert!(!driving.is_finished(), "drain ended under an established session");
		drop(session);
		driving.await.unwrap().unwrap();
	}

	/// A recording that sets `finished` once told to finish.
	fn recording(finishing: &mut Finishing) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
		let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let finish = finishing.finish.clone();
		let done = finished.clone();
		finishing.tasks.spawn(async move {
			finish.cancelled().await;
			done.store(true, std::sync::atomic::Ordering::SeqCst);
			Ok(())
		});
		finished
	}

	/// The first signal finishes every recording's file before the process exits.
	#[cfg(unix)]
	#[tokio::test(start_paused = true)]
	async fn a_signal_finishes_recordings() {
		let _signals = SIGNALS.lock().await;
		let signals = Signals::new().unwrap();
		let mut finishing = Finishing::default();
		let first = recording(&mut finishing);
		let second = recording(&mut finishing);
		let mut tasks = JoinSet::new();
		tasks.spawn(std::future::pending());
		// SAFETY: raise has no memory-safety preconditions.
		assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
		drive(&mut tasks, &mut finishing, signals, None).await.unwrap();
		assert!(first.load(std::sync::atomic::Ordering::SeqCst));
		assert!(second.load(std::sync::atomic::Ordering::SeqCst));
	}

	/// Another stage ending the process still lets the recordings finish.
	#[tokio::test(start_paused = true)]
	async fn an_ending_stage_finishes_recordings() {
		let _signals = SIGNALS.lock().await;
		let mut finishing = Finishing::default();
		let finished = recording(&mut finishing);
		let mut tasks = JoinSet::new();
		tasks.spawn(async { Ok(()) });
		drive(&mut tasks, &mut finishing, Signals::new().unwrap(), None)
			.await
			.unwrap();
		assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
	}

	/// A WHEP endpoint can hold the HTTP offer indefinitely during shutdown.
	#[tokio::test]
	async fn stop_interrupts_a_pending_whep_offer() {
		kio::clock::host_time();
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!("http://{}/whep", listener.local_addr().unwrap());
		let cli = Invocation::try_parse_from(["moq", "import", "--linger", "1h", "webrtc", "--connect", &url]).unwrap();
		cli.validate().unwrap();
		let Ok([Command::Import(import)]) = <[Command; 1]>::try_from(cli.stages) else {
			panic!("expected one import");
		};
		let mut finishing = Finishing::default();
		let mut tasks = JoinSet::new();
		let origin = moq_tokio::origin::spawn();
		spawn_import(
			&origin,
			import,
			"pulled".into(),
			moq_net::Identity::random(),
			Default::default(),
			&mut tasks,
			&mut finishing,
		)
		.unwrap();
		let (_offer, _) = listener.accept().await.unwrap();
		finishing.stop.stop();
		finishing.tasks.join_next().await.unwrap().unwrap().unwrap();
	}

	/// The first signal waits for a gateway import, here a live HLS pull, to finish its tracks
	/// before the driver returns, and skips the linger.
	#[cfg(unix)]
	#[tokio::test(start_paused = true)]
	async fn a_signal_finishes_gateway_imports() {
		let _signals = SIGNALS.lock().await;
		let dir = tempfile::tempdir().unwrap();
		crate::hls::test::write_playlist(dir.path(), 2, false);
		let playlist = dir.path().join("media.m3u8");
		let cli =
			Invocation::try_parse_from(["moq", "import", "--linger", "1h", "hls", playlist.to_str().unwrap()]).unwrap();
		let Ok([Command::Import(import)]) = <[Command; 1]>::try_from(cli.stages) else {
			panic!("expected one import");
		};
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let mut announced = consumer.announced();
		let mut tasks = JoinSet::new();
		tasks.spawn(std::future::pending());
		let mut finishing = Finishing::default();
		let ingest = moq_mux::Ingest::default();
		let identity = moq_net::Identity::random();
		let local = spawn_import(
			&origin,
			import,
			"hls".into(),
			identity,
			ingest,
			&mut tasks,
			&mut finishing,
		)
		.unwrap();
		assert!(local.is_none());

		announced.next().await.expect("announced");
		let broadcast = consumer.request("hls", None).await.unwrap();
		let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
		let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
		let name = catalog.video.renditions.keys().next().expect("a video rendition");
		let mut media = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
		let mut listing = broadcast.track("catalog.json").unwrap().subscribe(None).await.unwrap();

		let signals = Signals::new().unwrap();
		// SAFETY: raise has no memory-safety preconditions.
		assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
		kio::clock::timeout(
			std::time::Duration::from_secs(60),
			drive(&mut tasks, &mut finishing, signals, None),
		)
		.await
		.expect("the import waited through the linger")
		.unwrap();
		// What `stop` does next: anything still running ends unfinished.
		tasks.shutdown().await;
		for track in [&mut media, &mut listing] {
			while track.recv_group().await.expect("finished cleanly").is_some() {}
		}
	}

	/// A second signal abandons an import still finishing its tracks.
	#[cfg(unix)]
	#[tokio::test(start_paused = true)]
	async fn a_second_signal_abandons_finishing_imports() {
		let _signals = SIGNALS.lock().await;
		let signals = Signals::new().unwrap();
		let mut finishing = Finishing::default();
		let stop = finishing.stop.clone();
		let (begun, started) = tokio::sync::oneshot::channel();
		finishing.tasks.spawn(async move {
			stop.stopped().await;
			let _ = begun.send(());
			std::future::pending().await
		});
		let mut tasks = JoinSet::new();
		tasks.spawn(std::future::pending());
		let driving = tokio::spawn(async move { drive(&mut tasks, &mut finishing, signals, None).await });
		// SAFETY: raise has no memory-safety preconditions.
		assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
		started.await.unwrap();
		assert!(!driving.is_finished());
		// SAFETY: raise has no memory-safety preconditions.
		assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
		driving.await.unwrap().unwrap();
	}

	/// A second signal exits at once, leaving a recording that is still finishing as it is.
	#[cfg(unix)]
	#[tokio::test(start_paused = true)]
	async fn a_second_signal_leaves_recordings_unfinished() {
		let _signals = SIGNALS.lock().await;
		let mut signals = Signals::new().unwrap();
		let mut finishing = Finishing::default();
		finishing.tasks.spawn(std::future::pending());
		// SAFETY: raise has no memory-safety preconditions.
		assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
		assert!(finishing.finish(&mut signals).await.is_none());
	}

	#[tokio::test(start_paused = true)]
	async fn drain_bounds_a_pending_admission() {
		let _signals = SIGNALS.lock().await;
		let window = std::time::Duration::from_secs(10);
		let (trigger, mut observer) = moq_relay::shutdown::Observer::new(window);
		let _active = observer.admission().enter().unwrap();
		let mut signals = Signals::new().unwrap();
		let shutdown = Shutdown {
			trigger,
			observer: observer.clone(),
		};
		let draining = tokio::spawn(async move { drain(shutdown, &mut signals).await });
		observer.started().await;
		tokio::time::advance(window / 2).await;
		assert!(!draining.is_finished());
		tokio::time::advance(window / 2).await;
		draining.await.unwrap();
	}

	/// A session that stops reading never takes its GOAWAY, yet the deadline still
	/// closes it, and the drain returns only once its lease recorded the shutdown.
	#[tokio::test(start_paused = true)]
	async fn drain_closes_a_stalled_session_at_the_deadline() {
		use futures::FutureExt;
		use std::sync::atomic::{AtomicBool, Ordering};

		let _signals = SIGNALS.lock().await;
		let window = std::time::Duration::from_secs(10);
		let (trigger, observer) = moq_relay::shutdown::Observer::new(window);

		let (auth, mut admissions) = moq_relay::auth::Auth::embedded("test");
		let all = moq_auth::Prefixes::all;
		let (producer, consumer) = moq_auth::lease::Producer::new(moq_auth::Grant::new(all(), all()));
		let (lease, ()) = tokio::join!(auth.admit(auth.request(moq_auth::Transport::Tcp, "/room")), async {
			admissions.next().await.unwrap().grant(consumer);
		});

		let mut config = moq_net::transport::memory::Config::default();
		config.protocol = Some("moq-lite-06".into());
		let (client, server) = moq_net::transport::memory::pair(config);
		let accepting = tokio::spawn(async move {
			let (session, driver) = moq_net::Server::new()
				.accept(moq_net::clock::Instant::now(), server)
				.await
				.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		});
		let (_client, client_driver) = moq_net::Client::new()
			.connect(moq_net::clock::Instant::now(), client)
			.await
			.unwrap();
		// Never dropped, which would close the transport: polled only until the session is served.
		let reading = std::sync::Arc::new(AtomicBool::new(true));
		tokio::spawn({
			let reading = reading.clone();
			async move {
				let mut driver = std::pin::pin!(moq_net::clock::run(client_driver));
				std::future::poll_fn(|cx| match reading.load(Ordering::Relaxed) {
					true => driver.as_mut().poll(cx),
					false => std::task::Poll::Pending,
				})
				.await
			}
		});
		let server = accepting.await.unwrap();
		tokio::spawn(moq_relay::supervise(server, lease.unwrap(), observer.serve(), None));
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;
		reading.store(false, Ordering::Relaxed);

		let mut signals = Signals::new().unwrap();
		let shutdown = Shutdown { trigger, observer };
		kio::clock::timeout(window * 2, drain(shutdown, &mut signals))
			.await
			.expect("a stalled session held the drain past its deadline");
		let (reason, _) = producer
			.closed()
			.now_or_never()
			.expect("the drain returned before the lease recorded its end");
		assert_eq!(reason, moq_auth::lease::Reason::Shutdown);
	}

	mod listen_admission {
		use super::*;
		use futures::FutureExt;
		use moq_net::frame::Frame;
		use moq_net::setup::Role;
		use std::time::Duration;

		const TIMEOUT: Duration = Duration::from_secs(10);

		struct Listening {
			tasks: JoinSet<anyhow::Result<()>>,
			admissions: moq_relay::auth::Admissions,
			connection: moq_tokio::Connecting,
			consumer: moq_net::origin::Consumer,
			/// What the client publishes, when its role does.
			publisher: moq_net::origin::Producer,
			_shutdown: Shutdown,
			_broadcast: moq_net::origin::Route,
			_track: moq_net::track::Producer,
		}

		impl Listening {
			async fn new(timeout: &str) -> Self {
				let directions = Directions {
					publish: true,
					..Default::default()
				};
				Self::start(timeout, directions, Some(Role::Subscriber), None).await
			}

			/// A listener serving `directions` to a client attaching the origins `role` names, or both,
			/// over `version` alone if set.
			async fn start(timeout: &str, directions: Directions, role: Option<Role>, version: Option<&str>) -> Self {
				moq_tokio::crypto::install_default();
				let cli = Invocation::try_parse_from([
					"moq",
					"--listen-tcp-bind",
					"127.0.0.1:0",
					"--listen-timeout",
					timeout,
					"import",
					"ts",
				])
				.unwrap();
				let mut listen = cli.moq.server_config();
				// As with a third-party endpoint, which announces unasked.
				listen.decline_solicit = version.is_some();
				let listener = listen.init_streams().unwrap().listen().await.unwrap();
				let addr = listener.tcp_local_addr().unwrap();
				let (cluster, driver) = moq_relay::cluster::Cluster::new(Default::default()).unwrap();
				tokio::spawn(driver.run());
				let broadcast = cluster
					.origin
					.route("probe", moq_net::origin::RouteOptions::default())
					.unwrap();
				let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
				let track = broadcast.broadcast().create_track("status", info).unwrap();
				let group = track
					.append_group(Frame::new(moq_net::Timestamp::ZERO, b"admitted".as_ref()))
					.unwrap();
				group.finish().unwrap();
				let (auth, admissions) = moq_relay::auth::Auth::embedded("test-cli");
				let (trigger, observer) = moq_relay::shutdown::Observer::new(TIMEOUT);
				let serving = Serving {
					cluster,
					auth,
					directions,
					shutdown: observer.clone(),
					lan: false,
					public_quic: false,
					inbound: None,
				};
				let mut tasks = JoinSet::new();
				spawn_serve(&mut tasks, listener, serving);
				let origin = moq_tokio::origin::spawn();
				let consumer = origin.consume();
				let publisher = moq_tokio::origin::spawn();
				let mut client = moq_tokio::connect::Config::default();
				// Only the listener's deadline may end the undecided admission.
				client.timeout = Some(moq_tokio::cli::Bound::NONE);
				client.decline_solicit = version.is_some();
				client.version = version.into_iter().map(|version| version.parse().unwrap()).collect();
				let mut client = client.init(Default::default()).unwrap().with_reconnect(false);
				if role != Some(Role::Publisher) {
					client = client.with_subscriber(origin.clone());
				}
				if role != Some(Role::Subscriber) {
					client = client.with_publisher(publisher.consume());
				}
				let connection = client.connect(format!("tcp://{addr}/").parse::<url::Url>().unwrap());
				Self {
					tasks,
					admissions,
					connection,
					consumer,
					publisher,
					_shutdown: Shutdown { trigger, observer },
					_broadcast: broadcast,
					_track: track,
				}
			}
		}

		fn grant((publish, subscribe): (&[&str], &[&str])) -> moq_auth::Grant {
			let prefixes = |paths: &[&str]| -> moq_net::Prefixes {
				paths
					.iter()
					.map(|path| path.parse::<moq_net::Prefix>().unwrap())
					.collect()
			};
			moq_auth::Grant::new(prefixes(publish), prefixes(subscribe))
		}

		/// The client is told what it can use: its token, less any direction the listener does not
		/// serve or the client did not ask for, and the same after the token is re-checked.
		#[tokio::test]
		async fn a_client_hears_its_real_grant() {
			let import = || Directions {
				publish: true,
				..Default::default()
			};
			let export = || Directions {
				consume: moq_net::Prefixes::all(),
				..Default::default()
			};
			let both = || Directions {
				publish: true,
				..export()
			};
			// What may be published, then subscribed to.
			type Scope = (&'static [&'static str], &'static [&'static str]);
			type Case = (Directions, Option<Role>, [Scope; 2], [Scope; 2]);
			const ALL: Scope = (&[""], &[""]);
			const OTHER: Scope = (&["other"], &["other"]);
			const NARROW: Scope = (&["other/a"], &["other/a"]);
			let subscriber = Some(Role::Subscriber);
			let publisher = Some(Role::Publisher);
			// What the listener serves, the client's role, the token at admission and its re-check,
			// and what the client hears of each.
			let cases: [Case; 6] = [
				(import(), None, [OTHER, NARROW], [(&[], OTHER.1), (&[], NARROW.1)]),
				(import(), None, [ALL, OTHER], [(&[], ALL.1), (&[], OTHER.1)]),
				(both(), subscriber, [ALL, OTHER], [(&[], ALL.1), (&[], OTHER.1)]),
				(both(), publisher, [ALL, OTHER], [(ALL.0, &[]), (OTHER.0, &[])]),
				(both(), None, [OTHER, NARROW], [OTHER, NARROW]),
				(export(), None, [OTHER, NARROW], [(OTHER.0, &[]), (NARROW.0, &[])]),
			];
			for (index, (directions, role, [token, recheck], [heard, reheard])) in cases.into_iter().enumerate() {
				let mut listening = Listening::start("10s", directions, role, None).await;
				let admission = listening.admissions.next().await.unwrap();
				let (lease, consumer) = moq_auth::lease::Producer::new(grant(token));
				admission.grant(consumer);
				let connection = kio::clock::timeout(TIMEOUT, listening.connection.clone())
					.await
					.unwrap()
					.unwrap();
				let mut watch = connection.auth().grant();
				let first = match watch.read() {
					Some(first) => Some(first),
					None => kio::clock::timeout(TIMEOUT, watch.changed()).await.unwrap().unwrap(),
				};
				lease.update(grant(recheck));
				let second = kio::clock::timeout(TIMEOUT, watch.changed()).await.unwrap().unwrap();
				for (heard, expected) in [(first, heard), (second, reheard)] {
					let heard = heard.expect("the session is live");
					let expected = grant(expected);
					assert_eq!(heard.publish, expected.publish.path, "case {index}");
					assert_eq!(heard.subscribe, expected.subscribe.path, "case {index}");
				}
				listening.tasks.shutdown().await;
			}
		}

		/// Each log line, sent as it is written.
		struct Lines(tokio::sync::mpsc::UnboundedSender<String>);

		impl std::io::Write for Lines {
			fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
				let _ = self.0.send(String::from_utf8_lossy(line).into_owned());
				Ok(line.len())
			}

			fn flush(&mut self) -> std::io::Result<()> {
				Ok(())
			}
		}

		/// A moq-transport publisher may repeat its token on the announce itself. The listener verifies
		/// none beyond the connection's, so the announce stands on the session's grant.
		#[tokio::test]
		async fn a_token_on_an_announce_is_not_refused() {
			// The client also lists the broadcast when asked to, so only its log tells whether the
			// announce itself was taken.
			let (sender, mut lines) = tokio::sync::mpsc::unbounded_channel();
			let subscriber = tracing_subscriber::fmt()
				.with_max_level(tracing::Level::DEBUG)
				.with_writer(move || Lines(sender.clone()))
				.finish();
			let _logging = tracing::subscriber::set_default(subscriber);
			let export = || Directions {
				consume: moq_net::Prefixes::all(),
				..Default::default()
			};
			let both = || Directions {
				publish: true,
				..export()
			};
			for version in ["moq-transport-18", "moq-transport-22"] {
				for (directions, role) in [
					(export(), Some(Role::Publisher)),
					(both(), Some(Role::Publisher)),
					(both(), None),
				] {
					let mut listening = Listening::start("10s", directions, role, Some(version)).await;
					let admission = listening.admissions.next().await.unwrap();
					admission.grant(moq_auth::lease::Consumer::fixed(grant((&["live"], &["live"]))));
					let connection = kio::clock::timeout(TIMEOUT, listening.connection.clone())
						.await
						.unwrap()
						.unwrap();
					let token = connection.auth().add("secret").unwrap();
					let options = moq_net::origin::RouteOptions::default().with_auth(token);
					let _route = listening.publisher.route("live", options).unwrap();
					let answered = async {
						loop {
							let line = lines.recv().await.unwrap();
							if line.contains("publish_namespace ok") || line.contains("publish_namespace error") {
								return line;
							}
						}
					};
					let answer = kio::clock::timeout(TIMEOUT, answered).await.expect("no answer");
					assert!(
						answer.contains("publish_namespace ok"),
						"{version}, role {role:?}: {answer}"
					);
					listening.tasks.shutdown().await;
				}
			}
		}

		#[tokio::test]
		async fn an_unanswered_admission_closes_at_the_listen_deadline() {
			let mut listening = Listening::new("1s").await;
			let admission = listening.admissions.next().await.unwrap();
			// Loopback establishes the request first; only admission runs on controlled time.
			tokio::time::pause();
			tokio::time::advance(Duration::from_millis(500)).await;
			assert!(
				listening.connection.clone().into_future().now_or_never().is_none(),
				"admission ended before its deadline"
			);
			tokio::time::advance(Duration::from_secs(1)).await;
			tokio::time::resume();
			let error = kio::clock::timeout(TIMEOUT, listening.connection.clone())
				.await
				.unwrap()
				.unwrap_err();
			assert!(
				matches!(&error, moq_tokio::Error::MoqNet(error) if moq_net::SessionError::from(error) == moq_net::SessionError::Timeout),
				"expected the listener's timeout close, got {error:?}"
			);
			drop(admission);
			listening.tasks.shutdown().await;
		}

		#[tokio::test]
		async fn a_late_admission_within_the_deadline_or_without_one_serves() {
			for timeout in ["12s", "none"] {
				let mut listening = Listening::new(timeout).await;
				let admission = listening.admissions.next().await.unwrap();
				tokio::time::pause();
				// Past the former ten-second admission cap, but inside the listener's bound.
				tokio::time::advance(Duration::from_secs(11)).await;
				// Poll already-woken deadlines before making the decision ready.
				tokio::task::yield_now().await;
				assert!(
					listening.connection.clone().into_future().now_or_never().is_none(),
					"{timeout}: decided before the grant"
				);
				admission.grant(moq_auth::lease::Consumer::fixed(moq_auth::Grant::new(
					moq_auth::Prefixes::all(),
					moq_auth::Prefixes::all(),
				)));
				tokio::time::resume();
				let connection = kio::clock::timeout(TIMEOUT, listening.connection.clone())
					.await
					.unwrap()
					.unwrap();
				// Media proves the CLI admitted the session, even on a transport that establishes early.
				let payload = kio::clock::timeout(TIMEOUT, async {
					let broadcast = listening
						.consumer
						.follow("probe", None)
						.unwrap()
						.available()
						.await
						.unwrap()
						.unwrap();
					let mut track = broadcast
						.track("status")
						.unwrap()
						.subscribe(None)
						.await
						.unwrap()
						.ordered();
					let mut group = track.next_group().await.unwrap().unwrap();
					group.read_frame().await.unwrap().unwrap().payload
				})
				.await
				.unwrap();
				assert_eq!(&payload[..], b"admitted", "{timeout}: grant did not serve the media");
				connection.close().await.unwrap();
				listening.tasks.shutdown().await;
			}
		}
	}

	/// A local pipeline that dies takes the process with it, even while another one is
	/// still running. Reporting completion from inside the task instead would miss
	/// this: a panic skips the report, leaving the survivor to keep the process alive
	/// with one broadcast silently gone.
	#[tokio::test]
	async fn a_panicking_pipeline_ends_the_process() {
		let _signals = SIGNALS.lock().await;
		let local = tokio::task::LocalSet::new();
		let mut tasks = JoinSet::new();

		let pipelines: Vec<Pipeline> = vec![
			Box::pin(async { panic!("pipeline died") }),
			Box::pin(std::future::pending()),
		];
		supervise(&local, pipelines, &mut tasks);

		let err = local
			.run_until(drive(
				&mut tasks,
				&mut Finishing::default(),
				Signals::new().unwrap(),
				None,
			))
			.await
			.unwrap_err();
		assert!(err.to_string().contains("pipeline panicked"), "{err}");
	}

	/// The first to finish ends the process, which is how stdin EOF stops a run.
	#[tokio::test]
	async fn a_finished_pipeline_ends_the_process() {
		let _signals = SIGNALS.lock().await;
		let local = tokio::task::LocalSet::new();
		let mut tasks = JoinSet::new();

		let pipelines: Vec<Pipeline> = vec![Box::pin(async { Ok(()) }), Box::pin(std::future::pending())];
		supervise(&local, pipelines, &mut tasks);

		local
			.run_until(drive(
				&mut tasks,
				&mut Finishing::default(),
				Signals::new().unwrap(),
				None,
			))
			.await
			.unwrap();
	}

	/// An interrupted stage's open track reaches a remote reader as its session closing, which
	/// a TS follower follows, not as a track dropped unfinished (`Stream(Internal)`).
	#[tokio::test(start_paused = true)]
	async fn an_interrupted_stage_ends_its_tracks_as_the_session_closing() {
		let mut config = moq_net::transport::memory::Config::default();
		config.protocol = Some("moq-lite-06".into());
		let (client, server) = moq_net::transport::memory::pair(config);
		let relay = moq_tokio::origin::spawn();
		let subscriber = relay.clone();
		let accepting = tokio::spawn(async move {
			let (session, driver) = moq_net::Server::new()
				.with_subscriber(subscriber)
				.accept(moq_net::clock::Instant::now(), server)
				.await
				.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		});
		let publisher = moq_tokio::origin::spawn();
		let (session, driver) = moq_net::Client::new()
			.with_publisher(publisher.consume())
			.connect(moq_net::clock::Instant::now(), client)
			.await
			.unwrap();
		tokio::spawn(moq_net::clock::run(driver));
		let _relayed = accepting.await.unwrap();

		let broadcast = publisher
			.route("demo", moq_net::origin::RouteOptions::default())
			.unwrap();
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let track = broadcast.broadcast().create_track("live", info).unwrap();
		let group = track
			.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, b"live".as_ref()))
			.unwrap();
		group.finish().unwrap();

		let reader = relay.consume();
		let mut live = reader
			.follow("demo", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap()
			.track("live")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		assert!(live.recv_group().await.unwrap().is_some());

		let local = tokio::task::LocalSet::new();
		let mut tasks = JoinSet::new();
		let stage: Pipeline = Box::pin(async move {
			let _open = (broadcast, track);
			std::future::pending().await
		});
		supervise(&local, [stage], &mut tasks);
		stop(
			async move {
				let _ = session.close().await;
			},
			&mut tasks,
			local,
		)
		.await;

		let end = loop {
			match live.recv_group().await {
				Ok(Some(_)) => continue,
				end => break end.map(|_| ()),
			}
		};
		assert!(matches!(end, Err(moq_net::Error::Session(_))), "{end:?}");
	}

	/// A stream bind failure fails startup before the caller can report READY, and
	/// `--connect` dials only once the listener is up, so it leaves no live dial to
	/// drop without its close.
	#[tokio::test]
	async fn a_stream_bind_failure_starts_no_dial() {
		moq_tokio::crypto::install_default();
		let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy a port");
		let addr = occupied.local_addr().expect("occupied address").to_string();
		let invocation = Invocation::try_parse_from([
			"moq",
			"--connect",
			"http://127.0.0.1:9/",
			"--listen-tcp-bind",
			&addr,
			"--auth-public",
			"",
			"import",
			"ts",
		])
		.expect("parse");
		let (cluster, driver) = invocation.moq.cluster(&[]).expect("create cluster");
		tokio::spawn(driver.run());
		let net = Net {
			quic: invocation.moq.quic.clone(),
		};
		let mut tasks = JoinSet::new();
		let directions = Directions {
			publish: true,
			consume: Default::default(),
		};
		let Err(err) = spawn_moq(&invocation.moq, &net, cluster, directions, &mut tasks).await else {
			panic!("the occupied port must fail startup");
		};
		assert!(err.to_string().contains("failed to bind listeners"), "{err:#}");
		assert!(format!("{err:#}").contains(&addr), "{err:#}");
		assert!(tasks.is_empty(), "no dial starts before the listener is up");
	}

	/// An explicit listener with no auth source stops startup instead of refusing
	/// every session, even for a caller that skipped `MoqSide::validate`.
	#[tokio::test]
	async fn a_listener_without_auth_stops_startup() {
		let invocation = Invocation::try_parse_from(["moq", "--listen-tcp-bind", "127.0.0.1:0", "import", "ts"])
			.expect("parse TCP-only invocation");
		let (cluster, driver) = invocation.moq.cluster(&[]).expect("create cluster");
		tokio::spawn(driver.run());
		let net = Net {
			quic: invocation.moq.quic.clone(),
		};
		let mut tasks = JoinSet::new();

		let err = match spawn_server(
			&mut tasks,
			&invocation.moq,
			&cluster,
			&net,
			Directions {
				publish: true,
				consume: Default::default(),
			},
			None,
		)
		.await
		{
			Ok(_) => panic!("a listener without auth must not start"),
			Err(err) => err,
		};
		assert!(err.to_string().contains("nobody can authenticate"), "{err:#}");
		assert!(tasks.is_empty(), "nothing should be spawned without auth");
	}

	/// A raw TCP bind is a complete server side even when no QUIC bind is set.
	#[tokio::test(start_paused = true)]
	async fn tcp_only_moq_side_starts_a_server() {
		let invocation = Invocation::try_parse_from([
			"moq",
			"--listen-tcp-bind",
			"127.0.0.1:0",
			"--auth-public",
			"",
			"import",
			"ts",
		])
		.expect("parse TCP-only invocation");
		let (cluster, driver) = invocation.moq.cluster(&[]).expect("create cluster");
		tokio::spawn(driver.run());
		let net = Net {
			quic: invocation.moq.quic.clone(),
		};
		let mut tasks = JoinSet::new();

		if let Err(err) = spawn_server(
			&mut tasks,
			&invocation.moq,
			&cluster,
			&net,
			Directions {
				publish: true,
				consume: Default::default(),
			},
			None,
		)
		.await
		{
			panic!("start TCP-only server: {err:#}");
		}

		// The paused clock moves only once every task parks, so the server has settled into
		// accepting rather than exiting.
		assert!(
			kio::clock::timeout(std::time::Duration::from_millis(50), tasks.join_next())
				.await
				.is_err(),
			"the server task should still be accepting connections"
		);
		tasks.abort_all();
	}

	/// An HTTP `--cluster-api-url` is a MoQ side, so start-up must attach
	/// client TLS the way the relay does rather than refuse after validate.
	#[tokio::test]
	async fn cluster_api_url_http_attaches_client_tls() {
		moq_tokio::crypto::install_default();
		let invocation =
			Invocation::try_parse_from(["moq", "--cluster-api-url", "https://api.example/peers", "import", "ts"])
				.expect("parse");
		assert!(invocation.moq.validate().is_ok());
		let (cluster, driver) = invocation.moq.cluster(&[]).expect("cluster");
		tokio::spawn(driver.run());
		let err = cluster
			.clone()
			.start()
			.await
			.expect_err("HTTP API needs a dial template")
			.to_string();
		assert!(err.contains("Cluster::with_connect"), "{err}");
		cluster
			.with_connect(invocation.moq.client.clone(), invocation.moq.quic.clone())
			.start()
			.await
			.expect("HTTP API uses the dial template's TLS");
	}

	/// Without `--connect`, only the cluster binds `--connect-bind`, so a fixed
	/// port with a WAN cluster peer starts instead of colliding with itself.
	#[tokio::test]
	async fn a_fixed_connect_bind_with_a_cluster_peer_starts() {
		moq_tokio::crypto::install_default();
		// Borrow a free port from the OS, then hand it to `--connect-bind`.
		let bind = std::net::UdpSocket::bind("127.0.0.1:0")
			.expect("probe socket")
			.local_addr()
			.expect("probe addr")
			.to_string();
		let invocation = Invocation::try_parse_from([
			"moq",
			"--connect-bind",
			&bind,
			"--cluster-connect",
			"moql://127.0.0.1:9/",
			"import",
			"ts",
		])
		.expect("parse");
		invocation.moq.validate().expect("validate");
		let (cluster, driver) = invocation.moq.cluster(&[]).expect("cluster");
		tokio::spawn(driver.run());
		let net = Net {
			quic: invocation.moq.quic.clone(),
		};
		let mut tasks = JoinSet::new();
		let attached = spawn_moq(
			&invocation.moq,
			&net,
			cluster,
			Directions {
				publish: true,
				consume: Default::default(),
			},
			&mut tasks,
		)
		.await
		.expect("a fixed bind with a cluster peer starts");
		assert!(attached.client.is_none(), "no --connect, so no client of its own");
		tasks.abort_all();
	}

	#[test]
	fn explicit_stream_listeners_are_public_without_exposing_mesh_quic() {
		assert!(is_public_transport(moq_tokio::Transport::Tcp, false));
		assert!(is_public_transport(moq_tokio::Transport::Tls, false));
		assert!(is_public_transport(moq_tokio::Transport::Unix, false));
		assert!(!is_public_transport(moq_tokio::Transport::Quic, false));
		assert!(is_public_transport(moq_tokio::Transport::Quic, true));
	}

	/// A `--connect` URL can name the broadcast itself, leaving the stage's broadcast empty: the
	/// connection root, which `export report` reads like the other point exports.
	#[tokio::test]
	async fn export_report_reads_the_connection_root() {
		let invocation =
			Invocation::try_parse_from(["moq", "--connect", "http://relay/event", "export", "report"]).unwrap();
		let Some(Command::Export(export)) = invocation.stages.into_iter().next() else {
			panic!("parsed as something other than an export");
		};
		let origin = moq_tokio::origin::spawn();
		let mut tasks = JoinSet::new();
		spawn_export(
			&origin,
			export,
			String::new(),
			&invocation.moq.target,
			None,
			&mut tasks,
			&mut Finishing::default(),
		)
		.expect("the root is a broadcast");
		tasks.abort_all();
	}

	/// Legs naming one broadcast's path differently, in `--connect` or in `--broadcast`, derive
	/// one SSRC, so a 2022-7 receiver pairs them; another broadcast derives another.
	#[test]
	fn rtp_legs_reaching_one_broadcast_share_an_ssrc() {
		let url = |url: &str| url.parse::<url::Url>().unwrap();
		let event = default_ssrc(Some(&url("https://relay/event")), "");
		assert_eq!(default_ssrc(Some(&url("https://relay/")), "event"), event);
		assert_eq!(default_ssrc(None, "event"), event);
		assert_eq!(
			default_ssrc(Some(&url("https://relay/anon")), "event/feed"),
			default_ssrc(Some(&url("https://relay/anon/event/")), "feed")
		);
		assert_ne!(default_ssrc(Some(&url("https://relay/")), "other"), event);
		assert_eq!(default_ssrc(Some(&url("unix:///run/moq.sock?path=/event")), ""), event);
		assert_eq!(
			default_ssrc(Some(&url("unix:///run/moq.sock?path=/event%3Fjwt%3Dabc")), ""),
			event
		);
		assert_eq!(default_ssrc(Some(&url("unix:///run/moq.sock")), "event"), event);
	}
}
