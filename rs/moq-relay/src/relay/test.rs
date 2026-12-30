use std::time::Duration;

use tracing_subscriber::layer::SubscriberExt;

use crate::connection::logs::Logs;
use crate::shutdown::{Drained, Observer};

fn capture_drain_logs(logs: &Logs) -> tracing::dispatcher::DefaultGuard {
	// Ensure a process fallback exists so another test's first callsite registration cannot
	// disable this thread-local subscriber.
	let _init = logs.capture();
	drop(_init);
	let subscriber = tracing_subscriber::fmt()
		.with_ansi(false)
		.with_writer(logs.clone())
		.finish()
		.with(
			tracing_subscriber::filter::Targets::new()
				.with_target("moq_relay::relay", tracing::Level::INFO)
				.with_target("moq_relay::shutdown", tracing::Level::INFO),
		);
	tracing::subscriber::set_default(subscriber)
}

/// Two observers awaiting a clean drain receive the same tally while `relay::drain` logs the
/// completion summary exactly once.
#[tokio::test(start_paused = true)]
async fn clean_drain_logs_once_across_multiple_observers() {
	let logs = Logs::default();
	let _capture = capture_drain_logs(&logs);

	let (trigger, shutdown) = Observer::new(Duration::from_secs(10));
	let first = shutdown.clone();
	let second = shutdown.clone();
	let serving = shutdown.serve();
	trigger.start();

	let ((), tally_a, tally_b, ()) = tokio::join!(
		super::drain(trigger, shutdown, None, kio::Producer::new(())),
		first.drained(),
		second.drained(),
		async move {
			kio::clock::sleep(Duration::from_secs(1)).await;
			drop(serving);
		},
	);

	let expected = Drained {
		forced: 0,
		forced_links: 0,
		ending: 0,
		elapsed: Duration::from_secs(1),
	};
	assert_eq!(tally_a, expected);
	assert_eq!(tally_b, expected);

	let text = logs.text();
	assert_eq!(
		text.matches("drain ended with every session gone; exiting").count(),
		1,
		"{text}"
	);
	assert_eq!(text.matches("force-closed").count(), 0, "{text}");
}

/// Two observers awaiting a forced drain receive identical tallies while `relay::drain` emits
/// only one warning for the forced close.
#[tokio::test(start_paused = true)]
async fn forced_drain_logs_once_across_multiple_observers() {
	let logs = Logs::default();
	let _capture = capture_drain_logs(&logs);

	let window = Duration::from_secs(10);
	let (trigger, shutdown) = Observer::new(window);
	let first = shutdown.clone();
	let second = shutdown.clone();
	let serving = shutdown.serve();
	let draining = shutdown.test_draining(kio::clock::now().saturating_add(window), Default::default());
	trigger.start();

	let ((), tally_a, tally_b, ()) = tokio::join!(
		super::drain(trigger, shutdown, None, kio::Producer::new(())),
		first.drained(),
		second.drained(),
		async move {
			kio::clock::sleep(window).await;
			drop(draining);
			drop(serving);
		},
	);

	let expected = Drained {
		forced: 1,
		forced_links: 0,
		ending: 0,
		elapsed: window,
	};
	assert_eq!(tally_a, expected);
	assert_eq!(tally_b, expected);

	let text = logs.text();
	assert_eq!(
		text.matches("drain deadline force-closed sessions; exiting").count(),
		1,
		"{text}"
	);
	assert!(text.contains("forced_links=0"), "{text}");
	assert_eq!(text.matches("every session gone").count(), 0, "{text}");
}

/// A two-phase relay (separate external and cluster drains) logs each phase once and omits
/// `; exiting` from the non-final external drain, even when additional observers await both.
#[tokio::test(start_paused = true)]
async fn two_phase_drain_logs_each_phase_once() {
	let logs = Logs::default();
	let _capture = capture_drain_logs(&logs);

	let window = Duration::from_secs(10);
	let (mut trigger, shutdown) = Observer::new(window);
	let (cluster_trigger, cluster) = Observer::new(window);
	trigger.cluster = Some(cluster.clone());

	let ext_obs = shutdown.clone();
	let cluster_obs = cluster.clone();
	let ext_serving = shutdown.serve();
	let cluster_serving = cluster.serve();
	let cluster_draining = cluster.test_draining(
		kio::clock::now().saturating_add(Duration::from_secs(2) + window),
		Default::default(),
	);
	trigger.start();

	let ((), ext_tally, cluster_tally, ()) = tokio::join!(
		super::drain(trigger, shutdown, None, kio::Producer::new(())),
		ext_obs.drained(),
		cluster_obs.drained(),
		async move {
			kio::clock::sleep(Duration::from_secs(2)).await;
			drop(ext_serving);
			cluster_trigger.start();
			kio::clock::sleep(window).await;
			drop(cluster_draining);
			drop(cluster_serving);
		},
	);

	assert_eq!(ext_tally.forced, 0);
	assert_eq!(cluster_tally.forced, 1);

	let text = logs.text();
	assert_eq!(text.matches("drain ended with every session gone").count(), 1, "{text}");
	assert_eq!(
		text.matches("drain ended with every session gone; exiting").count(),
		0,
		"{text}"
	);
	assert_eq!(
		text.matches("drain deadline force-closed sessions; exiting").count(),
		1,
		"{text}"
	);
}

/// Hold the stream listener unscheduled through the entire socket exchange.
/// A GOAWAY now would send clients back to an accept loop about to be cancelled.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn taking_the_sockets_does_not_drain_before_streams_stop() {
	use crate::handoff::{Config, Events, Role, Sockets};

	kio::clock::host_time();
	let dir = tempfile::tempdir().unwrap();
	let config = Config {
		socket: Some(dir.path().join("handoff.sock")),
		..Default::default()
	};
	let mut old = Sockets::open(&config, Default::default()).await.unwrap();
	let addr = "127.0.0.1:0".parse().unwrap();
	let mut server = moq_tokio::server::Config::default();
	server.listen.tcp.bind = Some(addr);
	server.streams.tcp = old.tcp(Role::Tcp, addr).unwrap();
	let mut listener = server.init_streams().unwrap().listen().await.unwrap();
	let old = old.finish().unwrap().unwrap();
	let (handed, stop) = tokio::sync::watch::channel(false);
	let (drain, shutdown) = Observer::new(Duration::from_secs(10));
	let (cluster, _driver) = crate::cluster::Cluster::new(Default::default()).unwrap();
	let events = Events {
		cluster,
		handed,
		drain: drain.clone(),
		left: None,
		window: shutdown.drain_timeout,
	};
	tokio::select! {
		result = old.run(events) => panic!("handoff stopped: {result:?}"),
		() = async {
			let mut new = Sockets::open(&config, Default::default()).await.unwrap();
			let inherited = new.tcp(Role::Tcp, addr).unwrap().unwrap();
			assert_eq!(listener.tcp_local_addr().unwrap(), inherited.local_addr().unwrap());
			let mut new = new.finish().unwrap().unwrap();
			new.took(Observer::disabled()).await;
			super::handed_set(stop).await;
			// On this current-thread runtime the accept task cannot finish aborting
			// until we yield. Hold the join pending and check for premature GOAWAY.
			let retiring = super::retire_streams(&mut listener, &drain);
			tokio::pin!(retiring);
			assert!(futures_util::poll!(&mut retiring).is_pending());
			assert!(shutdown.deadline().is_none(), "drained with the old accept loop still live");
			retiring.await;
			assert!(shutdown.deadline().is_some());
		} => {}
	}
}

/// With no dialed link, only the guard can keep the origin alive during the
/// final write. It must protect even an unpolled reservation, up to the deadline.
#[tokio::test(start_paused = true)]
async fn final_writes_hold_the_origin_until_release_or_deadline() {
	use futures_util::FutureExt as _;
	use moq_net::{Path, stats};
	for release in [true, false] {
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let window = Duration::from_secs(10);
		config.drain_timeout = Some(window.into());
		let registry = stats::Registry::new(stats::Config::new().with_exclude(".stats".parse().unwrap()));
		let mut relay = crate::Relay::builder(config)
			.with_stats(registry.clone())
			.load()
			.await
			.unwrap()
			.with_signals(false);
		let _admissions = relay.admissions().unwrap();
		let origin = relay.cluster().origin.clone();
		let config = moq_stats::produce::Config::new(origin.clone(), registry.clone());
		let (producer, publisher) = moq_stats::Producer::new(config).unwrap();
		let ready = relay.ready();
		let left = relay.accepted_left();
		let trigger = relay.shutdown_trigger().clone();
		let shutdown = relay.shutdown().clone();
		let mut run = tokio::spawn(relay.run());
		ready.wait().await.unwrap();
		let publishing = tokio::spawn(publisher.run());
		let broadcast = origin
			.consume()
			.follow(".stats/node", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut totals = moq_stats::Consumer::new(broadcast).totals().unwrap();
		totals.next().await.unwrap().unwrap();
		let session = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(Path::empty()));
		drop(session);
		let started = kio::clock::now();
		trigger.start();
		shutdown.drained().await;
		assert!((&mut run).now_or_never().is_none());
		let guard = left.await;
		assert!((&mut run).now_or_never().is_none());
		if release {
			producer.finish();
			publishing.await.unwrap();
			let last = totals.next().await.unwrap().unwrap();
			assert_eq!(last[""].sessions.sessions_ended, 1);
			assert!(totals.next().await.unwrap().is_none());
			drop(guard);
			run.await.unwrap().unwrap();
			assert!(started.elapsed() < window);
		} else {
			run.await.unwrap().unwrap();
			assert_eq!(started.elapsed(), window);
			producer.finish();
			publishing.await.unwrap();
			drop(guard);
		}
	}
}
