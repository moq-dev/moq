use super::*;
use std::future::Future;
use std::pin::Pin;

type Pipeline = Pin<Box<dyn Future<Output = anyhow::Result<()>>>>;

/// Held by every test that builds [`Signals`]: a raised signal reaches each
/// listener in the process, and `cargo test` runs tests as threads of one.
pub(crate) static SIGNALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Send this process `signal`.
#[cfg(unix)]
pub(crate) fn raise(signal: libc::c_int) {
	// SAFETY: raise has no memory-safety preconditions.
	assert_eq!(unsafe { libc::raise(signal) }, 0);
}

/// A stage that never ends by itself.
fn endless() -> JoinSet<anyhow::Result<()>> {
	let mut tasks = JoinSet::new();
	tasks.spawn(std::future::pending());
	tasks
}

/// What ends a drain: the last admission leaving, else the deadline.
#[tokio::test(start_paused = true)]
async fn a_drain_waits_for_admissions_until_its_deadline() {
	const WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
	let _signals = SIGNALS.lock().await;
	for leaves in [true, false] {
		let (trigger, mut observer) = moq_relay::shutdown::Observer::new(WINDOW);
		let mut active = Some(observer.admission().enter().unwrap());
		let mut signals = Signals::new().unwrap();
		let shutdown = Shutdown {
			trigger,
			observer: observer.clone(),
		};
		let started = kio::clock::now();
		let draining = tokio::spawn(async move { drain(shutdown, &mut signals).await });
		observer.started().await;
		tokio::time::advance(WINDOW / 2).await;
		assert!(!draining.is_finished());
		if leaves {
			active.take();
		}
		draining.await.unwrap();
		let expected = if leaves { WINDOW / 2 } else { WINDOW };
		assert_eq!(started.elapsed().as_secs(), expected.as_secs(), "leaves: {leaves}");
	}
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
	raise(libc::SIGTERM);
	let shutdown = Shutdown {
		trigger,
		observer: observer.clone(),
	};
	let driving =
		tokio::spawn(async move { drive(&mut endless(), &mut Finishing::default(), signals, Some(shutdown)).await });
	observer.started().await;
	assert!(!driving.is_finished(), "drain ended under an established session");
	drop(session);
	driving.await.unwrap().unwrap();
}

/// Whatever ends the process, the first signal or another stage, every recording finishes its
/// file first.
#[tokio::test(start_paused = true)]
async fn recordings_finish_before_the_process_ends() {
	use std::sync::atomic::{AtomicUsize, Ordering};

	let _signals = SIGNALS.lock().await;
	let endings: &[bool] = if cfg!(unix) { &[true, false] } else { &[false] };
	for &signalled in endings {
		let signals = Signals::new().unwrap();
		let mut finishing = Finishing::default();
		let finished = std::sync::Arc::new(AtomicUsize::new(0));
		for _ in 0..2 {
			let (finish, finished) = (finishing.finish.clone(), finished.clone());
			finishing.tasks.spawn(async move {
				finish.cancelled().await;
				finished.fetch_add(1, Ordering::SeqCst);
				Ok(())
			});
		}
		let mut tasks = endless();
		if signalled {
			#[cfg(unix)]
			raise(libc::SIGINT);
		} else {
			tasks.spawn(async { Ok(()) });
		}
		drive(&mut tasks, &mut finishing, signals, None).await.unwrap();
		assert_eq!(finished.load(Ordering::SeqCst), 2, "signalled: {signalled}");
	}
}

/// The status in the summary ending the metrics at `path`.
fn summarized(path: &std::path::Path) -> String {
	let written = std::fs::read_to_string(path).unwrap();
	let summary: serde_json::Value = serde_json::from_str(written.lines().last().expect("a summary")).unwrap();
	assert_eq!(summary["type"], "summary", "{summary}");
	summary["schema"]["session"]["status"].as_str().unwrap().into()
}

/// A stage ending after a sibling failed says so, though the wait for both is still running.
#[tokio::test(start_paused = true)]
async fn a_failure_while_finishing_reaches_later_summaries() {
	let _signals = SIGNALS.lock().await;
	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("out.ndjson");
	let mut finishing = Finishing::default();
	finishing.lifecycle.started();
	let finish = finishing.finish.clone();
	finishing.tasks.spawn(async move {
		finish.cancelled().await;
		anyhow::bail!("sibling failed")
	});
	let finish = finishing.finish.clone();
	finishing.tasks.spawn(with_metrics(
		Some(path.clone()),
		"export",
		finishing.lifecycle.clone(),
		async move {
			finish.cancelled().await;
			kio::clock::sleep(std::time::Duration::from_secs(1)).await;
			Ok(())
		},
	));
	let mut tasks = JoinSet::new();
	tasks.spawn(async {
		kio::clock::sleep(std::time::Duration::from_secs(1)).await;
		Ok(())
	});
	let err = drive(&mut tasks, &mut finishing, Signals::new().unwrap(), None)
		.await
		.unwrap_err();
	assert_eq!(err.to_string(), "sibling failed");
	assert_eq!(summarized(&path), "error");
}

/// A stage that cannot start fails the ones already waiting to run.
#[tokio::test(start_paused = true)]
async fn a_setup_failure_reaches_queued_summaries() {
	let directory = tempfile::tempdir().unwrap();
	let path = |name: &str| directory.path().join(name);
	let mut wav = crate::wav::Writer::new(std::fs::File::create(path("a.wav")).unwrap(), 1).unwrap();
	wav.write(&[0.0; 960]).unwrap();
	wav.finish().unwrap();
	let args: Vec<std::ffi::OsString> = vec![
		"moq".into(),
		"import".into(),
		"--broadcast=a.hang".into(),
		"--metrics".into(),
		path("a.ndjson").into(),
		"raw".into(),
		"--audio-file".into(),
		path("a.wav").into(),
		"--".into(),
		"import".into(),
		"--broadcast=b.hang".into(),
		"raw".into(),
		"--audio-file".into(),
		path("missing.wav").into(),
	];
	let cli = Invocation::try_parse_from(args).unwrap();
	let origin = moq_tokio::origin::spawn();
	let attachment = Attachment {
		connection: None,
		inbound: None,
	};
	let result = spawn_stages(
		&cli.moq,
		cli.stages,
		&origin,
		&Default::default(),
		attachment,
		&mut JoinSet::new(),
		&mut Finishing::default(),
	);
	let Err(err) = result else {
		panic!("a missing input started");
	};
	assert!(format!("{err:#}").contains("missing.wav"), "{err:#}");
	assert_eq!(summarized(&path("a.ndjson")), "error");
}

/// A second signal exits at once, abandoning whatever is still finishing.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_second_signal_abandons_what_is_finishing() {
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
	let driving = tokio::spawn(async move { drive(&mut endless(), &mut finishing, signals, None).await });
	raise(libc::SIGTERM);
	started.await.unwrap();
	assert!(!driving.is_finished());
	raise(libc::SIGTERM);
	driving.await.unwrap().unwrap();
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
	let mut tasks = endless();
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
	raise(libc::SIGINT);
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

/// A session that stops reading never takes its GOAWAY, yet the deadline still
/// closes it, and the drain returns only once its lease recorded the shutdown.
#[tokio::test(start_paused = true)]
async fn drain_closes_a_stalled_session_at_the_deadline() {
	use futures_util::FutureExt;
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

/// A local pipeline that ends takes the process with it, even while another one is still
/// running: finishing is how stdin EOF stops a run, and a panic is an error. Reporting
/// completion from inside the task instead would miss the panic, leaving the survivor to keep
/// the process alive with one broadcast silently gone.
#[tokio::test]
async fn an_ended_pipeline_ends_the_process() {
	let _signals = SIGNALS.lock().await;
	for panics in [false, true] {
		let local = tokio::task::LocalSet::new();
		let mut tasks = JoinSet::new();
		let ending: Pipeline = Box::pin(async move {
			assert!(!panics, "pipeline died");
			Ok(())
		});
		supervise(&local, [ending, Box::pin(std::future::pending())], &mut tasks);
		let ended = local
			.run_until(drive(
				&mut tasks,
				&mut Finishing::default(),
				Signals::new().unwrap(),
				None,
			))
			.await;
		match panics {
			false => ended.unwrap(),
			true => assert!(ended.unwrap_err().to_string().contains("pipeline panicked")),
		}
	}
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

/// The MoQ side of `moq <flags> import ts`, and its cluster, started.
fn moq_side(flags: &[&str]) -> (args::MoqSide, moq_relay::cluster::Cluster, Net) {
	moq_tokio::crypto::install_default();
	let argv = ["moq"].iter().chain(flags).chain(&["import", "ts"]).copied();
	let moq = Invocation::try_parse_from(argv).expect("parse").moq;
	let (cluster, driver) = moq.cluster(&[]).expect("create cluster");
	tokio::spawn(driver.run());
	let net = Net {
		quic: moq.quic.clone(),
		sim: None,
	};
	(moq, cluster, net)
}

const PUBLISHES: Directions = Directions {
	publish: true,
	consume: false,
};

/// A stream bind failure fails startup before the caller can report READY, and
/// `--connect` dials only once the listener is up, so it leaves no live dial to
/// drop without its close.
#[tokio::test]
async fn a_stream_bind_failure_starts_no_dial() {
	let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy a port");
	let addr = occupied.local_addr().expect("occupied address").to_string();
	let (moq, cluster, net) = moq_side(&[
		"--connect",
		"http://127.0.0.1:9/",
		"--listen-tcp-bind",
		&addr,
		"--auth-public",
		"",
	]);
	let mut tasks = JoinSet::new();
	let Err(err) = spawn_moq(&moq, &net, cluster, PUBLISHES, &mut tasks).await else {
		panic!("the occupied port must fail startup");
	};
	assert!(err.to_string().contains("failed to bind listeners"), "{err:#}");
	assert!(format!("{err:#}").contains(&addr), "{err:#}");
	assert!(tasks.is_empty(), "no dial starts before the listener is up");
}

/// A raw TCP bind is a complete server side with no QUIC bind set. Without an auth source it
/// stops startup instead of refusing every session, even for a caller that skipped
/// `MoqSide::validate`.
#[tokio::test(start_paused = true)]
async fn a_tcp_listener_starts_once_it_has_auth() {
	let mut tasks = JoinSet::new();
	let (moq, cluster, net) = moq_side(&["--listen-tcp-bind", "127.0.0.1:0"]);
	let Err(err) = spawn_server(&mut tasks, &moq, &cluster, &net, PUBLISHES, None, Accepted::default()).await else {
		panic!("a listener without auth must not start");
	};
	assert!(err.to_string().contains("nobody can authenticate"), "{err:#}");
	assert!(tasks.is_empty(), "nothing should be spawned without auth");

	let (moq, cluster, net) = moq_side(&["--listen-tcp-bind", "127.0.0.1:0", "--auth-public", ""]);
	if let Err(err) = spawn_server(&mut tasks, &moq, &cluster, &net, PUBLISHES, None, Accepted::default()).await {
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
	let (moq, cluster, _) = moq_side(&["--cluster-api-url", "https://api.example/peers"]);
	let err = cluster
		.clone()
		.start()
		.await
		.expect_err("HTTP API needs a dial template")
		.to_string();
	assert!(err.contains("Cluster::with_connect"), "{err}");
	cluster
		.with_connect(moq.client.clone().into())
		.start()
		.await
		.expect("HTTP API uses the dial template's TLS");
}

/// A WAN cluster peer dials from a real `--connect-bind` socket with no `--connect`. The OS picks
/// the port as the cluster binds it, so no other process can take it first.
#[tokio::test]
async fn a_connect_bind_with_a_cluster_peer_starts() {
	let (moq, cluster, net) = moq_side(&[
		"--connect-bind",
		"127.0.0.1:0",
		"--cluster-connect",
		"moql://127.0.0.1:9/",
	]);
	let mut tasks = JoinSet::new();
	let attached = spawn_moq(&moq, &net, cluster, PUBLISHES, &mut tasks)
		.await
		.expect("a bind with a cluster peer starts");
	assert!(attached.client.is_none(), "no --connect, so no client of its own");
	tasks.abort_all();
}

/// Without `--connect`, only the cluster binds `--connect-bind`, so a fixed
/// port with a WAN cluster peer starts instead of colliding with itself. The simulated host
/// refuses a second bind of the port, as an OS does, with no other process to take it.
#[test]
fn a_fixed_connect_bind_with_a_cluster_peer_starts() {
	use moq_tokio::client::Sim;
	use moq_tokio::quic::driver::sim::Network;

	moq_tokio::crypto::install_default();
	let argv = ["moq", "--connect-bind", "10.0.0.1:4433"];
	let peer = ["--cluster-connect", "moql://10.0.0.2:443/", "import", "ts"];
	let moq = Invocation::try_parse_from(argv.into_iter().chain(peer))
		.expect("parse")
		.moq;

	kio::clock::sim::run(async {
		let host = Sim::Host(Network::new(1).host("10.0.0.1".parse().unwrap()));
		let mut options =
			moq_relay::cluster::Options::new(moq.cluster.clone()).with_cache(moq_relay::cache::Cache::unbounded());
		options.sim = Some(host.clone());
		let (cluster, driver) = moq_relay::cluster::Cluster::new(options).expect("create cluster");
		drop(kio::clock::sim::spawn(driver.run()));
		let net = Net {
			quic: moq.quic.clone(),
			sim: Some(host),
		};

		// Holds what `spawn_moq` spawns without running it: every bind precedes its return.
		let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
		let entered = runtime.enter();
		let mut tasks = JoinSet::new();
		let attached = spawn_moq(&moq, &net, cluster, PUBLISHES, &mut tasks)
			.await
			.expect("a fixed bind with a cluster peer starts");
		assert!(attached.client.is_none(), "no --connect, so no client of its own");

		// The cluster holds the port, so a client beside it would have failed startup.
		let Err(err) = net.client(&moq) else {
			panic!("the cluster must hold the fixed port");
		};
		assert!(
			err.chain()
				.filter_map(|cause| cause.downcast_ref::<std::io::Error>())
				.any(|cause| cause.kind() == std::io::ErrorKind::AddrInUse),
			"{err:#}"
		);

		// Dropping the runtime drops the aborted tasks while the simulator still runs.
		tasks.abort_all();
		drop(entered);
		drop(runtime);
	});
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

#[test]
fn runtime_selection_matches_verb_concurrency() {
	for (verb, mode) in [
		(&["fetch", "video"][..], Runtime::CurrentThread),
		(&["announced"], Runtime::CurrentThread),
		(&["import", "ts"], Runtime::MultiThread),
		(&["export", "ts"], Runtime::MultiThread),
	] {
		let argv = ["moq", "--connect", "https://relay/live"].iter().chain(verb).copied();
		let stages = Invocation::try_parse_from(argv).unwrap().stages;
		assert_eq!(runtime_for_network_stages(&stages), mode, "{verb:?}");
	}
}
