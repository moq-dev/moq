//! The startup gate ([`announced`]) on a paused clock, with the daemon's events faked.

use std::time::Duration;

use super::*;

/// Longer than the whole timeout, so a single deadline could not survive it.
const PAUSE: Duration = Duration::from_secs(8);

/// Assert the gate waited `expected`, allowing the timer's millisecond rounding per window.
fn assert_waited(start: kio::clock::Instant, expected: Duration) {
	let waited = kio::clock::now().saturating_duration_since(start);
	let slack = Duration::from_millis(1) * ANNOUNCE_WINDOWS;
	assert!(waited >= expected && waited <= expected + slack, "waited {waited:?}");
}

/// One working interface is enough, even when others failed first.
///
/// The daemon reports per-interface failures as it goes, and a host routinely
/// has interfaces that cannot carry mDNS (a down VPN adapter, a container
/// bridge with multicast off). Treating the first error as fatal would refuse
/// to start a process whose real NIC was fine.
#[tokio::test(start_paused = true)]
async fn announce_on_any_interface_is_enough() {
	let (tx, rx) = flume::unbounded();
	tx.send(mdns_sd::DaemonEvent::Error(mdns_sd::Error::Msg("eth1 is down".into())))
		.expect("send");
	tx.send(mdns_sd::DaemonEvent::Announce(
		SERVICE_TYPE.to_string(),
		"eth0".to_string(),
	))
	.expect("send");

	announced(&rx).await.expect("one usable interface is enough");
}

/// The whole point of the gate: when nothing announces, advertising fails
/// rather than reporting a mesh that is permanently isolated.
///
/// `ServiceDaemon::new` cannot catch this. It returns before the daemon thread
/// opens any socket, so a blocked or unpermitted multicast surfaces only here.
#[tokio::test(start_paused = true)]
async fn no_usable_interface_fails_the_gate() {
	// Every interface reported a failure, and none ever announced.
	let (tx, rx) = flume::unbounded();
	tx.send(mdns_sd::DaemonEvent::Error(mdns_sd::Error::Msg(
		"multicast not permitted".into(),
	)))
	.expect("send");
	let err = announced(&rx).await.expect_err("no interface announced");
	// The per-interface cause, not just "timed out".
	assert!(format!("{err:#}").contains("no network interface"), "{err}");
	assert!(
		std::error::Error::source(&err).is_some(),
		"the interface failure must be kept as the cause"
	);

	// And silence is a failure too, not an indefinite wait.
	let (tx, rx) = flume::unbounded::<mdns_sd::DaemonEvent>();
	let start = kio::clock::now();
	let err = announced(&rx).await.expect_err("silence must not hang");
	assert!(format!("{err}").contains("within"), "{err}");
	assert_waited(start, ANNOUNCE_TIMEOUT);
	drop(tx);
}

/// A process stopped for longer than the timeout still starts: its daemon was
/// stopped too, and announces once both resume.
#[tokio::test(start_paused = true)]
async fn pause_does_not_exhaust_the_gate() {
	let (tx, rx) = flume::unbounded();
	let resume = async {
		// One jump past every deadline, as SIGSTOP or a suspend looks on resume.
		tokio::time::advance(PAUSE).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		tx.send(mdns_sd::DaemonEvent::Announce(
			SERVICE_TYPE.to_string(),
			"eth0".to_string(),
		))
		.expect("send");
	};

	let (result, ()) = tokio::join!(announced(&rx), resume);
	result.expect("announced after the pause");
}

/// A pause costs one window, so silence afterwards still fails on schedule.
#[tokio::test(start_paused = true)]
async fn silence_after_a_pause_fails_the_gate() {
	let (_tx, rx) = flume::unbounded();
	let start = kio::clock::now();

	let (result, ()) = tokio::join!(announced(&rx), tokio::time::advance(PAUSE));
	result.expect_err("silence must not hang");
	assert_waited(start, PAUSE + ANNOUNCE_TIMEOUT - ANNOUNCE_TIMEOUT / ANNOUNCE_WINDOWS);
}

/// A daemon that dies in a later window fails the gate then, not at the timeout.
#[tokio::test(start_paused = true)]
async fn daemon_exit_fails_the_gate_at_once() {
	let (tx, rx) = flume::unbounded();
	let delay = ANNOUNCE_TIMEOUT / 2;
	let start = kio::clock::now();
	let exit = async move {
		kio::clock::sleep(delay).await;
		drop(tx);
	};

	let (result, ()) = tokio::join!(announced(&rx), exit);
	result.expect_err("a dead daemon cannot announce");
	assert_waited(start, delay);
}
