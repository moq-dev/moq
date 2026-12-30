//! Round-trip the clip `test/ts/run.sh --sim` generates on simulated time: an import, a relay, and
//! an export, each on its own host of a seeded network, recording when each run of bytes left the
//! export.
//!
//! The clock moves only once every task waits on it, so the arrivals are the exporter's own pacing
//! and the path's delays, whatever the host is doing. Both ends drive the calls `moq import ts`,
//! `moq export ts` and their `srt` forms make.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, ensure};
use bytes::Bytes;
use kio::clock::{Instant, sim};
use moq_mux::catalog::{CatalogFormat, Config, Producer};
use moq_mux::container::export::Delay;
use moq_mux::container::ts::{self, Export, Ext, Follower, Passthrough, Programs, Release, Republish};
use moq_net::origin;
use moq_relay::{auth, cluster, shutdown};
use moq_tokio::quic::driver::sim::{Bottleneck, Network, Path, udp};

/// The TS bytes in one paced write, as many packets as one SRT payload carries.
const CHUNK: usize = 7 * 188;
/// How long the subscriber has to connect before the source starts, as `run.sh` gives a real one.
const SETUP: Duration = Duration::from_secs(1);
/// How long past the source's end the export may take before the run counts as stalled.
const DRAIN: Duration = Duration::from_secs(60);
/// The latency both SRT legs request, and how long the SRT export follows the finished broadcast.
const SRT_LATENCY: Duration = Duration::from_secs(1);
const SRT_FOLLOW: Duration = Duration::from_secs(3);
const BROADCAST: &str = "roundtrip.hang";

/// Round-trip a constant-rate MPEG-TS clip through a relay on simulated time.
#[derive(usage_rs::Cli)]
#[usage(bin = "ts-roundtrip", unknown_flags = "error", args_override_self = false)]
struct Cli {
	/// The source clip, sent at `--bitrate` by byte position.
	#[usage(long)]
	input: PathBuf,
	/// The source clip's rate, in bits per second.
	#[usage(long)]
	bitrate: u64,
	/// Where to write the export's bytes.
	#[usage(long)]
	output: PathBuf,
	/// Where to write when they were released: per run, the bytes written through it and the
	/// seconds since the export started.
	#[usage(long)]
	arrivals: PathBuf,
	/// Where to write what each limited path's queue did, as JSON.
	#[usage(long)]
	report: Option<PathBuf>,

	/// `moq export ts --delay`.
	#[usage(long)]
	delay: Option<moq_tokio::cli::Duration>,
	/// `moq export ts --mux-rate`.
	#[usage(long)]
	mux_rate: Option<u64>,
	/// Carry the multiplex whole.
	#[usage(long)]
	passthrough: bool,
	/// Import each program as its own broadcast, and export this one.
	#[usage(long, conflicts = "--passthrough")]
	program: Option<u16>,
	/// Start the export this long after the source, rather than before it.
	#[usage(long)]
	join: Option<moq_tokio::cli::Duration>,
	/// Send the source and take the export over SRT, the ingest carrying 1.1 times the source's
	/// rate behind a 250 ms queue.
	#[usage(long)]
	srt: bool,

	/// Limit the relay's path to the export to this rate, in bits per second.
	#[usage(long)]
	downlink: Option<u64>,
	/// How long a datagram may wait for `--downlink` before the path drops it.
	#[usage(long, default = "2s")]
	queue: moq_tokio::cli::Duration,
	/// The round trip of every path.
	#[usage(long, default = "50ms")]
	rtt: moq_tokio::cli::Duration,
	/// Lose everything on the way to the export for this long, from halfway through the source.
	#[usage(long)]
	outage: Option<moq_tokio::cli::Duration>,
	/// The relay's congestion control: kbr, bbr, cubic, or unlimited.
	#[usage(long, env = "MOQ_QUIC_CONGESTION_CONTROL")]
	congestion_control: Option<moq_tokio::quic::CongestionControl>,
	/// Replays the network's draws.
	#[usage(long, default = "1")]
	seed: u64,
}

fn main() -> anyhow::Result<()> {
	let cli = Cli::parse();
	ensure!(cli.bitrate > 0, "the source's rate must be positive");
	moq_tokio::Log::default().init()?;
	moq_tokio::crypto::install_default();
	// The relay's futures outgrow the main thread's stack in a debug build.
	std::thread::Builder::new()
		.stack_size(32 * 1024 * 1024)
		.spawn(move || sim::run_seeded(cli.seed, round_trip(cli)))?
		.join()
		.map_err(|_| anyhow::anyhow!("the round trip panicked"))?
}

fn addr(host: u8, port: u16) -> SocketAddr {
	SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, host)), port)
}

/// The simulated network, and the addresses on it.
struct Rig {
	udp: udp::Network,
	quic: Network,
	tls: moq_tokio::tls::Serve,
	relay: SocketAddr,
	importer: SocketAddr,
	exporter: SocketAddr,
	/// The SRT listeners on the importer's and exporter's hosts, and their callers.
	srt_import: SocketAddr,
	srt_export: SocketAddr,
	encoder: SocketAddr,
	decoder: SocketAddr,
}

impl Rig {
	fn new(cli: &Cli) -> anyhow::Result<Self> {
		let udp = udp::Network::new(cli.seed);
		let mut listen = moq_tokio::tls::Listen::default();
		listen.generate = vec!["localhost".into()];
		let rig = Self {
			quic: Network::from_udp(udp.clone()),
			udp,
			tls: listen.load()?,
			relay: addr(1, 443),
			importer: addr(2, 4433),
			exporter: addr(3, 4433),
			srt_import: addr(2, 9000),
			srt_export: addr(3, 9000),
			encoder: addr(4, 5000),
			decoder: addr(5, 5000),
		};
		for (a, b) in [
			(rig.relay, rig.importer),
			(rig.relay, rig.exporter),
			(rig.srt_import, rig.encoder),
			(rig.srt_export, rig.decoder),
		] {
			for (from, to) in [(a, b), (b, a)] {
				rig.udp
					.path(from, to, |path| path.latency = Duration::from(cli.rtt) / 2);
			}
		}
		if let Some(rate) = cli.downlink {
			rig.downlink(|path| path.link.bottleneck = Some(Bottleneck::timed(rate / 8, cli.queue.into())));
		}
		if cli.srt {
			rig.udp.path(rig.encoder, rig.srt_import, |path| {
				let rate = cli.bitrate * 11 / 10 / 8;
				path.link.bottleneck = Some(Bottleneck::timed(rate, Duration::from_millis(250)));
			});
		}
		Ok(rig)
	}

	/// The path the export's media arrives on.
	fn downlink<R>(&self, f: impl FnOnce(&mut Path) -> R) -> R {
		self.udp.path(self.relay, self.exporter, f)
	}

	/// What each limited queue did.
	fn report(&self) -> serde_json::Value {
		let queue = |path: &mut Path| {
			path.link.bottleneck.as_ref().map(|bottleneck| {
				serde_json::json!({
					"dropped": bottleneck.stats.dropped,
					"max_delay_ms": bottleneck.stats.max_delay.as_secs_f64() * 1000.0,
				})
			})
		};
		serde_json::json!({
			"downlink": self.downlink(queue),
			"ingest": self.udp.path(self.encoder, self.srt_import, queue),
		})
	}

	/// Serve a relay open to anyone.
	async fn serve(&self, congestion: Option<moq_tokio::quic::CongestionControl>) -> anyhow::Result<()> {
		let mut public = auth::Config::default();
		public.public = vec![moq_auth::Prefix::all()];
		let auth = public.init("ts-roundtrip", &moq_tokio::tls::Connect::default(), false)?;

		let mut cache = moq_relay::cache::Config::default();
		// The host's free memory would decide what the relay keeps.
		cache.headroom = Some(moq_relay::Size::NONE);
		let options = cluster::Options::new(cluster::Config::default()).with_cache(cache.init()?);
		let (cluster, driver) = cluster::Cluster::new(options)?;
		drop(sim::spawn(async move {
			driver.run().await.expect("the cluster driver failed")
		}));

		let (_, observer) = shutdown::Observer::new(Duration::ZERO);
		let mut server = moq_tokio::server::Config::default();
		server.admission = observer.admission().clone();
		server.listen.bind = Some(moq_tokio::listen::Bind::Addr(self.relay));
		server.tls = Some(self.tls.clone());
		server.quic.congestion_control = congestion;
		server.sim = Some(self.quic.host(self.relay.ip()));
		server.link = moq_relay::links(&cluster, server.quic.resolve().receive_window);
		let mut listener = server.init()?.listen().await?;
		let started = cluster.clone().start().await?;
		drop(sim::spawn(
			async move { started.run().await.expect("the cluster failed") },
		));
		drop(sim::spawn(async move {
			while let Ok(peer) = listener.accept_peer().await {
				let connection =
					moq_relay::accepted(peer, cluster.clone(), auth.clone()).with_shutdown(observer.clone());
				drop(sim::spawn(connection.run()));
			}
		}));
		Ok(())
	}

	/// A client on the host at `bind`.
	fn client(&self, bind: SocketAddr) -> anyhow::Result<moq_tokio::Client> {
		let mut config = moq_tokio::client::Config::default();
		config.connect.bind = Some(bind);
		config.connect.tls.fingerprint = self.tls.certificates().fingerprints();
		config.sim = Some(moq_tokio::client::Sim::Host(self.quic.host(bind.ip())));
		Ok(config.init()?)
	}

	fn url(&self) -> anyhow::Result<url::Url> {
		Ok(format!("moqt://{}/", self.relay).parse()?)
	}

	fn srt(&self, bind: SocketAddr) -> moq_srt::Config {
		let mut config = moq_srt::Config::default();
		config.latency = SRT_LATENCY;
		config.sim = Some(moq_srt::sim::Host {
			network: self.udp.clone(),
			bind,
		});
		config
	}
}

fn spawn_origin() -> origin::Producer {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	drop(sim::spawn(moq_net::clock::run(driver)));
	origin
}

async fn round_trip(cli: Cli) -> anyhow::Result<()> {
	let source = std::fs::read(&cli.input).with_context(|| format!("failed to read {}", cli.input.display()))?;
	ensure!(
		!source.is_empty() && source.len().is_multiple_of(188),
		"{} is not whole TS packets",
		cli.input.display()
	);
	let source = Bytes::from(source);
	let length = Duration::from_secs_f64(source.len() as f64 * 8.0 / cli.bitrate as f64);

	let rig = Rig::new(&cli)?;
	rig.serve(cli.congestion_control.clone()).await?;
	let start = Instant::now().saturating_add(SETUP);

	let outage = async {
		let Some(outage) = cli.outage else {
			return;
		};
		kio::clock::sleep_until(start.saturating_add(length / 2)).await;
		rig.downlink(|path| path.link.loss = 1.0);
		kio::clock::sleep(outage.into()).await;
		rig.downlink(|path| path.link.loss = 0.0);
	};
	let mut capture = Capture::default();
	let run = async {
		tokio::select! {
			// Neither ends before the capture unless it failed: a finished import stays up.
			result = import(&rig, &cli, &source, start) => result.context("the import ended early"),
			result = export(&rig, &cli, start, &mut capture) => result.context("the export failed"),
			() = async { outage.await; std::future::pending().await } => unreachable!("the outage never ends the run"),
		}
	};
	let result = kio::clock::timeout(SETUP + length + DRAIN, run).await;

	// Written whatever the outcome: a failed run's capture says how far it got.
	std::fs::write(&cli.output, &capture.bytes)?;
	std::fs::write(&cli.arrivals, &capture.arrivals)?;
	if let Some(report) = &cli.report {
		std::fs::write(report, serde_json::to_vec_pretty(&rig.report())?)?;
	}
	result.map_err(|_| anyhow::anyhow!("the export did not end within {DRAIN:?} of the source"))?
}

/// Hand each chunk of `source` to `send` when its last byte is due at `bitrate`.
async fn pace(
	source: &Bytes,
	bitrate: u64,
	start: Instant,
	mut send: impl AsyncFnMut(Bytes) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
	let mut end = 0;
	while end < source.len() {
		let chunk = source.slice(end..source.len().min(end + CHUNK));
		end += chunk.len();
		let due = Duration::from_secs_f64(end as f64 * 8.0 / bitrate as f64);
		kio::clock::sleep_until(start.saturating_add(due)).await;
		send(chunk).await?;
	}
	Ok(())
}

/// Publish the source to the relay, then keep the finished broadcast up. Returns only to fail.
async fn import(rig: &Rig, cli: &Cli, source: &Bytes, start: Instant) -> anyhow::Result<()> {
	let origin = spawn_origin();
	let _connection = rig.client(rig.importer)?.with_publisher(&origin).connect(rig.url()?);
	if cli.srt {
		return import_srt(rig, cli, &origin, source, start).await;
	}
	let name = moq_net::Path::new(BROADCAST)?;
	if cli.passthrough {
		let route = origin.route(name.as_str(), origin::RouteOptions::hidden())?;
		let config = Config::default().with_catalog(hang::Catalog::<Ext>::default());
		let mut catalog = Producer::new(&mut route.broadcast().clone(), config)?;
		let mut import = Passthrough::new(route.broadcast().clone(), catalog.reserve())?;
		// Announced once the catalog has a track to serve, as `moq import` does.
		let mut pending = Some(route.broadcast().consume().track(hang::Catalog::DEFAULT_NAME)?);
		pace(source, cli.bitrate, start, async |chunk| {
			import.decode(&chunk)?;
			if let Some(track) = &mut pending
				&& matches!(
					track.poll_largest(&kio::Waiter::noop()),
					std::task::Poll::Ready(Some(_))
				) {
				route.announce()?;
				pending = None;
			}
			Ok(())
		})
		.await?;
		let _finished = import.finish()?;
		catalog.finish()?;
		std::future::pending().await
	} else if cli.program.is_some() {
		let mut import = Programs::new(origin, name, Config::default());
		pace(source, cli.bitrate, start, async |chunk| {
			Ok(import.decode_at(&chunk, None)?)
		})
		.await?;
		let _finished = import.finish()?;
		std::future::pending().await
	} else {
		let mut import = Republish::new(origin, name, moq_net::Identity::random(), Config::default())?;
		pace(source, cli.bitrate, start, async |chunk| {
			ensure!(
				import.decode_at(&chunk, None)?.is_none(),
				"the generated clip changed broadcast identity"
			);
			Ok(())
		})
		.await?;
		let _finished = import.finish()?;
		std::future::pending().await
	}
}

/// Publish the source from an SRT caller into `origin`, as `moq import srt --listen` does.
async fn import_srt(
	rig: &Rig,
	cli: &Cli,
	origin: &origin::Producer,
	source: &Bytes,
	start: Instant,
) -> anyhow::Result<()> {
	let name = moq_net::Path::new(BROADCAST)?;
	let mut server = moq_srt::Server::bind(rig.srt_import, rig.srt(rig.srt_import)).await?;
	let serve = async {
		let publish = server.accept_publish(&name).await.context("the SRT import closed")?;
		let mut import = moq_srt::Import::new(origin, name.clone());
		if cli.passthrough {
			import.mode = moq_srt::ImportMode::Passthrough;
		}
		// Past its linger, nothing reads the broadcast any more.
		publish.accept(import).await?;
		std::future::pending::<anyhow::Result<()>>().await
	};
	let send = async {
		let client = moq_srt::Client::new(rig.srt_import, "live", rig.srt(rig.encoder))?;
		let mut caller = moq_srt::sim::Caller::publish(&client).await?;
		pace(source, cli.bitrate, start, async |chunk| Ok(caller.send(chunk).await?)).await?;
		// Closes once the import has everything.
		drop(caller);
		std::future::pending::<anyhow::Result<()>>().await
	};
	tokio::select! {
		result = serve => result.context("the SRT import failed"),
		result = send => result.context("the SRT encoder failed"),
	}
}

/// What the export wrote, and when.
#[derive(Default)]
struct Capture {
	bytes: Vec<u8>,
	arrivals: String,
}

impl Capture {
	/// Take a run handed over now, by an export started at `started`.
	fn write(&mut self, payload: &[u8], started: Instant) {
		self.bytes.extend_from_slice(payload);
		let at = Instant::now().saturating_duration_since(started);
		writeln!(self.arrivals, "{} {:.9}", self.bytes.len(), at.as_secs_f64()).expect("a String takes any write");
	}
}

/// Subscribe to the broadcast and capture its export until it ends.
async fn export(rig: &Rig, cli: &Cli, start: Instant, capture: &mut Capture) -> anyhow::Result<()> {
	if let Some(join) = cli.join {
		kio::clock::sleep_until(start.saturating_add(join.into())).await;
	}
	let started = Instant::now();
	let origin = spawn_origin();
	let _connection = rig
		.client(rig.exporter)?
		.with_subscriber(origin.clone())
		.connect(rig.url()?);
	let origin = origin.consume();
	if cli.srt {
		return export_srt(rig, cli, &origin, started, capture).await;
	}

	let name = match cli.program {
		Some(program) => format!("{}/{program}.hang", BROADCAST.trim_end_matches(".hang")),
		None => BROADCAST.to_owned(),
	};
	let broadcast = origin
		.follow(&name, None)?
		.available()
		.await?
		.context("the broadcast went offline before serving")?;
	let source = moq_mux::Source::new(origin, broadcast);
	let (kind, release) = if cli.passthrough {
		let delay = cli.delay.map_or(Duration::from_secs(1), Into::into);
		let mut release = Follower::new(Release::new(source, CatalogFormat::Hang, delay).await?)?;
		while let Some(run) = release.next().await? {
			capture.write(&run.payload, started);
		}
		("passthrough", release.export().stats())
	} else {
		let catalog = source.catalog::<Ext>(CatalogFormat::Hang).await?;
		let mut export = Export::new(source, catalog)
			.with_delay(cli.delay.map_or(Delay::Auto, |delay| Delay::Fixed(delay.into())))?;
		if let Some(rate) = cli.mux_rate {
			export = export.with_mux_rate(rate)?;
		}
		let mut export = Follower::new(export)?;
		while let Some(run) = export.next().await? {
			capture.write(&run.payload, started);
		}
		("export", export.export().stats().release)
	};
	log_release(kind, &release);
	Ok(())
}

/// The line `moq export ts` ends with, which `run.sh` reads what the export shed from.
fn log_release(kind: &str, release: &ts::stats::Release) {
	eprintln!(
		"TS {kind} release clock dropped={} trimmed={} gaps={}",
		release.dropped, release.trimmed, release.gaps,
	);
}

/// Capture the broadcast with an SRT caller, from a listener serving it as
/// `moq export srt --listen` does.
async fn export_srt(
	rig: &Rig,
	cli: &Cli,
	origin: &origin::Consumer,
	started: Instant,
	capture: &mut Capture,
) -> anyhow::Result<()> {
	let name = moq_net::Path::new(BROADCAST)?;
	let mut server = moq_srt::Server::bind(rig.srt_export, rig.srt(rig.srt_export)).await?;
	let serve = async {
		let play = server.accept_play(&name).await.context("the SRT export closed")?;
		let mut export = moq_srt::Export::new(origin, name.clone());
		export.follow = SRT_FOLLOW;
		export.passthrough = cli.passthrough;
		play.accept(export).await?;
		anyhow::Ok(())
	};
	let receive = async {
		let client = moq_srt::Client::new(rig.srt_export, "live", rig.srt(rig.decoder))?;
		let mut caller = moq_srt::sim::Caller::request(&client).await?;
		while let Some(payload) = caller.recv().await {
			capture.write(&payload, started);
		}
		anyhow::Ok(())
	};
	// The caller reads on until the served export closes the connection.
	tokio::try_join!(serve, receive)?;
	Ok(())
}
