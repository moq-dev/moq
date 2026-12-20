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
		super::drain(trigger, shutdown, None),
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
	let draining = shutdown.test_draining(kio::clock::now().saturating_add(window));
	trigger.start();

	let ((), tally_a, tally_b, ()) = tokio::join!(
		super::drain(trigger, shutdown, None),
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
	let cluster_draining = cluster.test_draining(kio::clock::now().saturating_add(Duration::from_secs(2) + window));
	trigger.start();

	let ((), ext_tally, cluster_tally, ()) = tokio::join!(
		super::drain(trigger, shutdown, None),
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
