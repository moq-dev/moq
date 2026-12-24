//! Probing a quiet peer: a PING once it has been unheard for the probe interval, and stale once
//! unheard for twice that, while only the idle timeout closes it

use std::num::NonZeroU64;

use super::*;
use crate::entropy;
use crate::sim::{Bottleneck, Link};
use crate::{Limits, Rate};

/// The probe interval the tests configure, well under the derived 9 s of the default 30 s idle
/// timeout
const PROBE: Duration = Duration::from_secs(1);
/// How long the peer goes unheard before it turns stale, probing every [`PROBE`]
const STALE: Duration = Duration::from_secs(2);
/// The default idle timeout, the only thing that closes a quiet peer
const IDLE: Duration = Duration::from_secs(30);

/// Probe every `interval` on the live connection `ch`
fn probe_every(pair: &mut Pair, ch: ConnectionHandle, interval: Duration) {
	pair.client_conn_mut(ch)
		.set_limits(Limits {
			ping_interval: Some(interval),
			..Limits::default()
		})
		.unwrap();
}

/// A path whose rate collapses to nothing: its queue holds one packet and drops the rest, as a
/// bufferbloated link does once its queue fills
pub(super) fn collapsed() -> Link {
	let mut link = Link::default();
	link.bottleneck = Some(Bottleneck::timed(1, Duration::from_millis(200)));
	link
}

/// Step `pair` until `until`, calling `each` after every step with the time the step handled,
/// since a step ends by advancing to the next wakeup
fn run(pair: &mut Pair, until: Instant, mut each: impl FnMut(&mut Pair, Instant)) {
	while pair.time < until {
		let at = pair.time;
		if !pair.step() {
			pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(until, |at| at.min(until));
		}
		each(pair, at);
	}
}

/// A client probing every [`PROBE`] against a server with the default 30 s idle timeout
fn connect() -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	probe_every(&mut pair, client_ch, PROBE);
	(pair, client_ch, server_ch)
}

fn pings(pair: &mut Pair, ch: ConnectionHandle) -> u64 {
	pair.client_conn_mut(ch).stats().frame_tx.ping
}

/// An idle session pings about once per probe interval and stays live; a blackholed one turns
/// stale within two intervals, and live again once the path heals
#[test]
fn stale_within_two_intervals_and_live_once_healed() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connect();

	// The peer answers immediately on this zero-latency path. Each probe follows
	// the last answer by the configured interval minus up to an eighth of jitter.
	let mut last = pair.time;
	let mut count = pings(&mut pair, client_ch);
	let end = pair.time.saturating_add(Duration::from_secs(20));
	run(&mut pair, end, |pair, at| {
		assert!(!pair.client_conn_mut(client_ch).is_stale());
		let sent = pings(pair, client_ch);
		if sent != count {
			assert_eq!(sent, count + 1);
			let gap = at - last;
			assert!((PROBE * 7 / 8..=PROBE).contains(&gap), "probe gap {gap:?}");
			last = at;
			count = sent;
		}
	});
	assert!(end - last <= PROBE);

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let blackholed = pair.time;
	let woken = Counter::new();
	assert!(pair.client_conn_mut(client_ch).poll_stale(&woken, false).is_pending());
	let mut stale = None;
	run(
		&mut pair,
		blackholed.saturating_add(Duration::from_secs(5)),
		|pair, at| {
			if stale.is_none() && pair.client_conn_mut(client_ch).is_stale() {
				stale = Some(at);
			}
		},
	);
	let after = stale.expect("turned stale") - blackholed;
	assert!(after > PROBE && after <= STALE, "stale {after:?} after the blackhole");
	assert_eq!(woken.wakes(), 1);
	assert!(!pair.client_conn_mut(client_ch).is_closed());

	pair.to_server = Link::default();
	pair.to_client = Link::default();
	let healed = pair.time;
	let mut live = None;
	run(&mut pair, healed.saturating_add(STALE), |pair, at| {
		if live.is_none() && !pair.client_conn_mut(client_ch).is_stale() {
			live = Some(at);
		}
	});
	let after = live.expect("live again") - healed;
	assert!(
		after <= PROBE + Duration::from_millis(100),
		"live {after:?} after healing"
	);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// One probe lost on an idle session doesn't turn the peer stale: the probe's loss recovery and
/// the next probe both draw an answer within the second interval
#[test]
fn one_lost_probe_leaves_the_peer_live() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connect();
	pair.drive();

	pair.to_server.loss = 1.0;
	let before = pings(&mut pair, client_ch);
	while pings(&mut pair, client_ch) == before {
		if !pair.step() {
			pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).expect("a probe is due");
		}
	}
	pair.to_server.loss = 0.0;

	let end = pair.time.saturating_add(4 * STALE);
	run(&mut pair, end, |pair, _| {
		assert!(!pair.client_conn_mut(client_ch).is_stale())
	});
	assert!(pings(&mut pair, client_ch) > before + 1);
}

/// A path that stays dead turns the peer stale but closes the connection only at the idle timeout
#[test]
fn dead_path_closes_at_the_idle_timeout() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connect();
	pair.drive();

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let blackholed = pair.time;
	let mut closed = None;
	run(&mut pair, blackholed.saturating_add(IDLE + STALE), |pair, at| {
		if closed.is_none() && pair.client_conn_mut(client_ch).is_closed() {
			closed = Some(at);
		}
	});
	let after = closed.expect("closed") - blackholed;
	assert!(
		after > IDLE - STALE && after <= IDLE + PROBE,
		"closed {after:?} after the blackhole"
	);
	let conn = pair.client_conn_mut(client_ch);
	assert_matches!(
		conn.poll_closed(&kio::Waiter::noop()),
		Poll::Ready(ConnectionError::TimedOut)
	);
}

/// The PINGs a client sends while busy sending for `3 * STALE` over a 1 Mbps bottleneck, every
/// one of them some other mechanism's (such as MTU discovery's) unless probing every [`PROBE`]
/// adds its own
fn busy_pings(probe: bool) -> u64 {
	entropy::reseed(7);
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	if probe {
		probe_every(&mut pair, client_ch, PROBE);
	}
	pair.drive();
	pair.latency = Duration::from_millis(10);
	for link in [&mut pair.to_server, &mut pair.to_client] {
		link.bottleneck = Some(Bottleneck::timed(125_000, Duration::from_millis(50)));
	}
	let before = pings(&mut pair, client_ch);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let end = pair.time.saturating_add(3 * STALE);
	let chunk = [0u8; 1000];
	let mut accepted = None;
	while pair.time < end {
		let _ = pair.client_send(client_ch, s).write(&mut &chunk[..]);
		if accepted.is_none() {
			accepted = pair.server_streams(server_ch).accept(Dir::Uni);
		}
		if let Some(id) = accepted {
			let mut recv = pair.server_recv(server_ch, id);
			let mut chunks = recv.test_reader();
			while let Poll::Ready(Ok(Some(_))) = chunks.try_next(usize::MAX) {}
		}
		assert!(!pair.client_conn_mut(client_ch).is_stale());
		if !pair.step() {
			pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(end, |at| at.min(end));
		}
	}
	assert!(accepted.is_some());
	pings(&mut pair, client_ch) - before
}

/// A session busy sending hears the peer's ACKs, so probing adds no PING
#[test]
fn busy_session_pays_nothing() {
	let _guard = subscribe();
	assert_eq!(busy_pings(true), busy_pings(false));
}

/// How long after healing an `outage` a client blackholed mid-send hears its peer again (`STALE`
/// if it never does): the dead path fills its congestion window with packets nothing
/// acknowledges. Both capped PTOs and keep-alive probes can reach the peer past that window.
/// A `straggler` lets one of the peer's packets through that long into the outage.
fn full_window_heal(outage: Duration, straggler: Option<Duration>) -> Duration {
	let (mut pair, client_ch, server_ch) = connect();
	pair.drive();
	pair.latency = Duration::from_millis(10);
	let throttled = || {
		let mut link = Link::default();
		link.bottleneck = Some(Bottleneck::timed(125_000, Duration::from_millis(50)));
		link
	};
	pair.to_server = throttled();
	pair.to_client = throttled();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let chunk = [0u8; 1000];
	let mut accepted = None;
	// Keep the stream backlogged throughout, so the window stays full while the path is dead.
	let mut send = |pair: &mut Pair| {
		let _ = pair.client_send(client_ch, s).try_write(&mut &chunk[..]);
		if accepted.is_none() {
			accepted = pair.server_streams(server_ch).accept(Dir::Uni);
		}
		if let Some(id) = accepted {
			let mut recv = pair.server_recv(server_ch, id);
			let mut chunks = recv.test_reader();
			while let Poll::Ready(Ok(Some(_))) = chunks.try_next(usize::MAX) {}
		}
	};
	let busy = pair.time.saturating_add(STALE);
	run(&mut pair, busy, |pair, _| send(pair));

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let blackholed = pair.time;
	if let Some(straggler) = straggler {
		// One packet of the peer's gets through, acknowledging nothing new, and the path goes dead
		// again.
		run(&mut pair, blackholed.saturating_add(straggler), |pair, _| send(pair));
		// A queued application PING can also carry a new ACK for a pre-cut packet.
		super::path_lifecycle::server_sends(&mut pair, server_ch, &[0x01]);
		let through = pair.time.saturating_add(Duration::from_millis(100));
		run(&mut pair, through, |pair, _| {
			send(pair);
			assert!(pair.client_conn_mut(client_ch).is_stale());
		});
	}
	run(&mut pair, blackholed.saturating_add(outage), |pair, _| send(pair));
	assert!(pair.client_conn_mut(client_ch).is_stale());

	pair.to_server = throttled();
	pair.to_client = throttled();
	let healed = pair.time;
	let mut live = None;
	run(&mut pair, healed.saturating_add(STALE), |pair, at| {
		send(pair);
		if live.is_none() && !pair.client_conn_mut(client_ch).is_stale() {
			live = Some(at);
		}
	});
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	live.map_or(STALE, |live| live - healed)
}

/// A busy session turns live within a probe interval of healing even with a full window.
#[test]
fn full_window_still_probes_after_healing() {
	let _guard = subscribe();
	// Outages from just past the stale threshold, landing between backed-off PTOs.
	for ms in (3_000..9_000).step_by(500) {
		let after = full_window_heal(Duration::from_millis(ms), None);
		assert!(
			after <= PROBE + Duration::from_millis(100),
			"live {after:?} after healing a {ms} ms outage"
		);
	}
}

/// A packet that slips through an outage without acknowledging anything new does not end the
/// probes past the window, so a later silence still probes once the path heals
#[test]
fn straggler_does_not_end_full_window_probes() {
	let _guard = subscribe();
	// Outages long enough to turn stale again after the straggler.
	for ms in (6_000..9_500).step_by(500) {
		let after = full_window_heal(Duration::from_millis(ms), Some(STALE + STALE / 4));
		assert!(
			after <= PROBE + Duration::from_millis(100),
			"live {after:?} after healing a {ms} ms outage"
		);
	}
}

/// A straggler late in an outage doesn't end the probes: they keep going through a long outage
/// after it, short of the idle timeout
#[test]
fn late_straggler_keeps_probing() {
	let _guard = subscribe();
	for ms in (12_000..17_000).step_by(1_000) {
		let after = full_window_heal(Duration::from_millis(ms), Some(Duration::from_secs(8)));
		assert!(
			after <= PROBE + Duration::from_millis(100),
			"live {after:?} after healing a {ms} ms outage"
		);
	}
}

/// The client's CUBIC window once it detects the first loss after healing a 6 s outage that
/// began just as it sent some data. The round trip puts its PTO past half the probe interval, so
/// the PTO sends one probe of its own before the keep-alive's, which push the PTO back, send the
/// rest of the outage's.
fn window_after_outage(probe: bool) -> u64 {
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(300);
	let mut config = client_config();
	config.transport = cubic_transport();
	let (client_ch, _) = pair.connect_with(config);
	if probe {
		probe_every(&mut pair, client_ch, PROBE);
	}
	pair.drive();

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[0u8; 4000][..]).unwrap();
	let outage = pair.time.saturating_add(Duration::from_secs(6));
	run(&mut pair, outage, |_, _| {});

	pair.to_server = Link::default();
	pair.to_client = Link::default();
	let losses = pair.client_conn_mut(client_ch).stats().path.congestion_events;
	let mut window = None;
	let healed = pair.time.saturating_add(STALE);
	run(&mut pair, healed, |pair, _| {
		let conn = pair.client_conn_mut(client_ch);
		if window.is_none() && conn.stats().path.congestion_events > losses {
			window = Some(conn.in_flight_and_window().1);
		}
	});
	window.expect("a loss detected after healing")
}

/// An outage's keep-alive probes are declared lost with the rest of what it swallowed, so it
/// still reads as persistent congestion and collapses the window, as it does without them
#[test]
fn outage_with_probes_is_persistent_congestion() {
	let _guard = subscribe();
	let without = window_after_outage(false);
	let with = window_after_outage(true);
	assert!(with <= without, "window {with} with probes, {without} without");
}

/// Bytes a backlogged client holds in flight past its congestion window after `secs` of a peer
/// that pings it every 1.5 s but, hearing nothing, acknowledges nothing
fn unacknowledged_excess(probe: bool, secs: u64) -> u64 {
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	if probe {
		probe_every(&mut pair, client_ch, PROBE);
	}
	pair.drive();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let chunk = [0u8; 1000];
	pair.to_server = collapsed();
	let start = pair.time;
	let mut next = start;
	run(
		&mut pair,
		start.saturating_add(Duration::from_secs(secs)),
		|pair, at| {
			let _ = pair.client_send(client_ch, s).try_write(&mut &chunk[..]);
			if at >= next {
				pair.server_conn_mut(server_ch).ping();
				next = at.saturating_add(Duration::from_millis(1_500));
			}
		},
	);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	let (in_flight, window) = pair.client_conn_mut(client_ch).in_flight_and_window();
	in_flight.saturating_sub(window)
}

/// A peer that keeps talking but never acknowledges draws a probe per interval for as long as
/// it goes on, yet only the latest 32 stay tracked, so they hold at most that many probe
/// packets past the congestion window and the sent history cannot grow without bound
#[test]
fn unacknowledging_peer_keeps_probes_within_the_window() {
	let _guard = subscribe();
	// Over 28 s probing draws about 18 probes from a peer pinging every 1.5 s.
	let bound = unacknowledged_excess(false, 28) + 32 * PROBE_SIZE;
	let excess = unacknowledged_excess(true, 28);
	assert!(excess <= bound, "{excess} bytes past the window, past {bound}");
}

/// Past its backoff cap a probe timeout sends a bare PING, of which only the latest 32 stay
/// tracked, so a peer that keeps talking without acknowledging stops growing what is in flight
#[test]
fn capped_probe_timeouts_stop_growing_the_sent_history() {
	let _guard = subscribe();
	let early = unacknowledged_excess(false, 14);
	let late = unacknowledged_excess(false, 28);
	assert!(
		late <= early,
		"{late} bytes past the window after 28 s, {early} after 14 s"
	);
}

/// A short header, PING, IMMEDIATE_ACK, padding for header protection and the AEAD tag
const PROBE_SIZE: u64 = 64;

/// A probe past a full window requests an immediate ACK without carrying queued stream data
#[test]
fn full_window_probe_requests_feedback_without_stream_data() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	pair.drive();
	// Long enough that the PTO, which backs off to four times its base, waits past the probe
	// interval.
	pair.latency = Duration::from_millis(100);
	let mut throttled = Link::default();
	throttled.bottleneck = Some(Bottleneck::timed(125_000, Duration::from_millis(50)));
	pair.to_server = throttled.clone();
	pair.to_client = throttled;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let chunk = [0u8; 1000];
	let busy = pair.time.saturating_add(STALE);
	run(&mut pair, busy, |pair, _| {
		let _ = pair.client_send(client_ch, s).try_write(&mut &chunk[..]);
		let _ = pair.server_streams(server_ch).accept(Dir::Uni);
	});

	// Dead long enough for the PTO to back off past the probe interval, with data still queued.
	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let blackholed = pair.time;
	run(&mut pair, blackholed.saturating_add(4 * STALE), |pair, _| {
		let _ = pair.client_send(client_ch, s).try_write(&mut &chunk[..]);
	});

	let until = pair.time.saturating_add(PROBE + Duration::from_millis(10));
	let conn = pair.client_conn_mut(client_ch);
	let (in_flight, window) = conn.in_flight_and_window();
	assert!(in_flight >= window, "{in_flight} in flight within a window of {window}");
	let before = conn.stats().frame_tx;
	let mut buf = Vec::new();
	let mut sizes = Vec::new();
	while let Some(at) = conn.poll_timeout().filter(|&at| at <= until) {
		conn.handle_timeout(at);
		while let Some((transmit, _)) = conn.transmit(at, 1, &mut buf) {
			sizes.push(transmit.size);
			buf.clear();
		}
	}
	let after = conn.stats().frame_tx;
	assert!(after.ping > before.ping, "sent {sizes:?}");
	assert_eq!(after.immediate_ack - before.immediate_ack, after.ping - before.ping);
	assert_eq!(after.stream, before.stream, "sent {sizes:?}");
	assert!(sizes.iter().all(|&size| size as u64 <= PROBE_SIZE), "sent {sizes:?}");
}

/// A send rate cap holds the probes too: a peer that answers every probe draws one per interval,
/// more than a cap this low allows, so the cap spaces them out
#[test]
fn probes_keep_to_the_send_rate_cap() {
	let _guard = subscribe();
	const RATE: u64 = 100;
	const SECS: u64 = 20;
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	pair.drive();
	let conn = pair.client_conn_mut(client_ch);
	conn.set_limits(Limits {
		send_rate: Some(Rate::BytesPerSecond(NonZeroU64::new(RATE).unwrap())),
		ping_interval: Some(Duration::from_millis(100)),
		..Limits::default()
	})
	.unwrap();
	let before = conn.stats().udp_tx.bytes;

	let end = pair.time.saturating_add(Duration::from_secs(SECS));
	run(&mut pair, end, |_, _| {});
	let conn = pair.client_conn_mut(client_ch);
	assert!(!conn.is_closed());
	let sent = conn.stats().udp_tx.bytes - before;
	// A full burst, the rate after it, and the ACKs of the server's own PINGs, which the cap
	// never holds back.
	let allowed = RATE + RATE * SECS + 2 * PROBE_SIZE;
	assert!(sent <= allowed, "{sent} bytes in {SECS} s, past {allowed}");
}

/// Everything that has arrived on the client's uni stream `s`, once the server accepts it
fn read_uni(pair: &mut Pair, server_ch: ConnectionHandle, accepted: &mut Option<StreamId>) -> u64 {
	if accepted.is_none() {
		*accepted = pair.server_streams(server_ch).accept(Dir::Uni);
	}
	let Some(id) = *accepted else {
		return 0;
	};
	let mut recv = pair.server_recv(server_ch, id);
	let mut chunks = recv.test_reader();
	let mut read = 0;
	while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
		read += chunk.len() as u64;
	}

	read
}

/// Whether a write lost just before the client goes quiet arrives, on a path with one-way
/// `latency`, probing every `probe`. On a round trip longer than the probe interval, the next
/// probe always leaves before the last one's ACK returns, and each pushes the PTO back, so only
/// an ACK of a probe can reveal the loss.
fn lost_write_arrives(latency: Duration, probe: Duration) -> bool {
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	probe_every(&mut pair, client_ch, probe);
	pair.drive();
	pair.latency = latency;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let chunk = [0u8; 100];
	let mut written = 0;
	let mut read = 0;
	let mut accepted = None;

	// Teach the RTT estimate the long round trip, then let everything be acknowledged.
	let start = pair.time;
	let mut next = start;
	run(&mut pair, start.saturating_add(Duration::from_secs(10)), |pair, at| {
		if at >= next {
			written += pair.client_send(client_ch, s).write(&mut &chunk[..]).unwrap() as u64;
			next = at.saturating_add(Duration::from_millis(200));
		}
		read += read_uni(pair, server_ch, &mut accepted);
	});
	let settled = pair.time.saturating_add(Duration::from_secs(5));
	run(&mut pair, settled, |pair, _| {
		read += read_uni(pair, server_ch, &mut accepted)
	});
	assert_eq!(read, written);

	// The last write is lost, and nothing follows it but the keep-alive's probes.
	pair.to_server.loss = 1.0;
	let before = pair.client_conn_mut(client_ch).stats().frame_tx.stream;
	written += pair.client_send(client_ch, s).write(&mut &chunk[..]).unwrap() as u64;
	while pair.client_conn_mut(client_ch).stats().frame_tx.stream == before {
		pair.step();
	}
	pair.to_server.loss = 0.0;

	let end = pair.time.saturating_add(Duration::from_secs(20));
	run(&mut pair, end, |pair, _| {
		read += read_uni(pair, server_ch, &mut accepted)
	});
	read == written
}

/// A 2 s round trip, twice the time between probes: the ACKs cover probes still tracked
#[test]
fn probe_ack_detects_a_loss_the_pto_never_reaches() {
	let _guard = subscribe();
	assert!(lost_write_arrives(Duration::from_millis(1000), PROBE));
}

/// A 600 ms round trip against a probe every 10 ms: probes roll out of the sent history before
/// their ACKs return, and an ACK of only forgotten ones still reveals the loss
#[test]
fn forgotten_probe_ack_detects_a_loss() {
	let _guard = subscribe();
	assert!(lost_write_arrives(
		Duration::from_millis(300),
		Duration::from_millis(10)
	));
}

/// Shortening the probe interval on a peer already unheard for twice the new interval reports it
/// stale at the next timeout, rather than after another two intervals
#[test]
fn shorter_interval_on_a_quiet_peer_turns_it_stale() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	pair.drive();
	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let quiet = pair.time.saturating_add(STALE + Duration::from_millis(100));
	run(&mut pair, quiet, |_, _| {});
	assert!(!pair.client_conn_mut(client_ch).is_stale());

	probe_every(&mut pair, client_ch, PROBE);
	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	let due = conn.poll_timeout().expect("the stale deadline");
	assert!(due <= now);
	conn.handle_timeout(now);
	assert_eq!(conn.poll_stale(&kio::Waiter::noop(), false), Poll::Ready(true));
}

/// Anyone on the path can send a Version Negotiation packet, so one says nothing of the peer and
/// leaves a stale session stale
#[test]
fn unprotected_packet_leaves_the_peer_stale() {
	let _guard = subscribe();
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..Default::default()
		},
		true,
	)
	.unwrap();
	// Empty client CIDs, so a hardcoded Version Negotiation packet reaches the connection, which
	// multipath refuses.
	let cid_generator: fn() -> Box<dyn ConnectionIdGenerator> = || Box::new(RandomConnectionIdGenerator::new(0));
	let client = Endpoint::new(
		endpoint::Config {
			cid_generator: Some(Arc::new(cid_generator)),
			..Default::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	let (client_ch, _) = pair.connect_with(one_path_client_config());
	probe_every(&mut pair, client_ch, PROBE);
	pair.drive();

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let stale = pair.time.saturating_add(STALE + Duration::from_millis(100));
	run(&mut pair, stale, |_, _| {});
	assert!(pair.client_conn_mut(client_ch).is_stale());

	let forged = hex!("80 00000000 00 04 00000000 0a1a2a3a");
	pair.client.inbound.push_back((pair.time, None, forged[..].into()));
	let after = pair.time.saturating_add(Duration::from_millis(10));
	run(&mut pair, after, |_, _| {});
	assert!(pair.client_conn_mut(client_ch).is_stale());
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// Two idle peers that both probe never turn each other stale, on a round trip that is a fair
/// share of the probe interval: whichever probes first draws an answer within the second interval
#[test]
fn idle_peers_probing_each_other_stay_live() {
	let _guard = subscribe();
	for latency in [Duration::ZERO, Duration::from_millis(50), Duration::from_millis(150)] {
		let mut server = server_config();
		server.transport.idle_timeout = Some(Duration::from_secs(2));
		let mut pair = Pair::new(Default::default(), server);
		pair.latency = latency;
		let (client_ch, server_ch) = pair.connect();
		pair.drive();
		let end = pair.time.saturating_add(Duration::from_secs(60));
		run(&mut pair, end, |pair, at| {
			assert!(
				!pair.client_conn_mut(client_ch).is_stale(),
				"client stale at {at:?}, {latency:?}"
			);
			assert!(
				!pair.server_conn_mut(server_ch).is_stale(),
				"server stale at {at:?}, {latency:?}"
			);
		});
	}
}

/// Idle connections a shared stall leaves hearing their peers at one instant probe on spread-out
/// schedules afterwards, rather than in lockstep, each probing a little early, never late
#[test]
fn probes_spread_after_a_shared_stall() {
	let _guard = subscribe();
	entropy::reseed(11);
	const CONNS: usize = 16;
	let mut pair = Pair::default();
	let clients: Vec<_> = (0..CONNS).map(|_| pair.connect().0).collect();
	for &ch in &clients {
		probe_every(&mut pair, ch, PROBE);
	}
	pair.drive();

	// Nothing runs while the process stalls, so every probe timer comes due at once.
	pair.time = pair.time.saturating_add(5 * PROBE);
	let mut sent: Vec<Vec<Instant>> = vec![Vec::new(); CONNS];
	let mut counts: Vec<u64> = clients.iter().map(|&ch| pings(&mut pair, ch)).collect();
	let end = pair.time.saturating_add(10 * PROBE);
	run(&mut pair, end, |pair, at| {
		for (i, &ch) in clients.iter().enumerate() {
			let now = pings(pair, ch);
			if now != counts[i] {
				sent[i].push(at);
				counts[i] = now;
			}
		}
	});

	// A probe goes out an interval after its predecessor's answer, which may wait out the peer's
	// max_ack_delay and a round trip.
	let rtt = pair.client_conn_mut(clients[0]).stats().path.rtt;
	let max_ack_delay = Duration::from_millis(TransportParameters::default().max_ack_delay.0);
	for times in &sent {
		assert!(times.len() >= 9, "{times:?}");
		for gap in times.windows(2).map(|w| w[1] - w[0]) {
			assert!(
				gap <= PROBE + max_ack_delay + rtt && gap >= PROBE * 7 / 8,
				"{gap:?}: {times:?}"
			);
		}
	}
	// The first probe after the stall is the shared burst no schedule can avoid; the rest spread.
	for k in 1..9 {
		let at = sent.iter().map(|times| times[k]);
		let spread = at.clone().max().unwrap() - at.min().unwrap();
		assert!(spread >= PROBE / 16, "probe {k} bunched: {sent:?}");
	}
}

/// Peers probing on different intervals, each jittered, keep both sides hearing each other within
/// the shorter interval, so the idle timeout's margin holds whichever side ends up probing
#[test]
fn asymmetric_jittered_intervals_keep_the_idle_bound() {
	let _guard = subscribe();
	const IDLE: Duration = Duration::from_secs(3);
	for (client, server) in [(500, 520), (500, 900), (900, 500)] {
		let (client, server) = (Duration::from_millis(client), Duration::from_millis(server));
		for seed in 0..8 {
			entropy::reseed(seed);
			let mut server_config = server_config();
			server_config.transport.idle_timeout = Some(IDLE);
			server_config.transport.limits.ping_interval = Some(server);
			let mut client_config = client_config();
			client_config.transport.idle_timeout = Some(IDLE);
			client_config.transport.limits.ping_interval = Some(client);
			let mut pair = Pair::new(Default::default(), server_config);
			let (client_ch, server_ch) = pair.connect_with(client_config);
			let gaps = idle_keep_alive_gaps(&mut pair, client_ch, server_ch, IDLE);
			assert!(gaps.len() >= 20, "{gaps:?}");
			// The answer to a probe may wait out the answering side's max_ack_delay, and the next
			// probe follows the answer, so that delay and a round trip ride on the shorter interval.
			let rtt = pair.client_conn_mut(client_ch).stats().path.rtt;
			let max_ack_delay = Duration::from_millis(TransportParameters::default().max_ack_delay.0);
			let longest = gaps.iter().copied().max().unwrap();
			assert!(
				longest <= client.min(server) + max_ack_delay + rtt,
				"{client:?}/{server:?} seed {seed}: {gaps:?}"
			);
		}
	}
}

fn one_way_cut(active: bool) {
	let _guard = subscribe();
	let (mut pair, client, server) = connect();
	pair.drive();
	pair.server_conn_mut(server)
		.set_limits(Limits {
			ping_interval: Some(PROBE / 4),
			..Limits::default()
		})
		.unwrap();
	let before = pings(&mut pair, client);
	pair.to_server = collapsed();
	let cut = pair.time;
	if active {
		pair.client_conn_mut(client).ping();
	}
	let woken = Counter::new();
	assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
	let mut stale = None;
	run(&mut pair, cut.saturating_add(5 * PROBE), |pair, at| {
		if pair.client_conn_mut(client).is_stale() {
			stale.get_or_insert(at);
		} else {
			assert!(stale.is_none(), "peer traffic cleared stale");
		}
	});
	let delay = stale.expect("one-way cut went undetected") - cut;
	assert!(delay <= if active { STALE } else { STALE + PROBE }, "{delay:?}");
	assert!(pings(&mut pair, client) > before);
	assert_eq!(woken.wakes(), 1);
	assert!(pair.client_conn_mut(client).poll_stale(&woken, true).is_pending());
	pair.to_server = Link::default();
	let end = pair.time.saturating_add(PROBE);
	run(&mut pair, end, |_, _| {});
	assert!(!pair.client_conn_mut(client).is_stale());
	assert_eq!(woken.wakes(), 2);
}

#[test]
fn one_way_cut_active() {
	one_way_cut(true);
}

#[test]
fn one_way_cut_idle() {
	one_way_cut(false);
}

#[test]
fn shorter_interval_preserves_unanswered_sends() {
	let _guard = subscribe();
	let (mut pair, client, server) = connect();
	pair.drive();
	probe_every(&mut pair, client, 4 * PROBE);
	pair.to_server = collapsed();
	pair.client_conn_mut(client).ping();
	let end = pair.time.saturating_add(STALE + PROBE);
	run(&mut pair, end, |_, _| {});
	pair.server_conn_mut(server).ping();
	pair.drive_server();
	pair.drive_client();
	assert!(!pair.client_conn_mut(client).is_stale());
	probe_every(&mut pair, client, PROBE);
	let now = pair.time;
	let conn = pair.client_conn_mut(client);
	assert!(conn.poll_timeout().unwrap() <= now);
	conn.handle_timeout(now);
	assert!(conn.is_stale());
}

#[test]
fn receive_only_datagrams_detect_one_way_cut() {
	let _guard = subscribe();
	let (mut pair, client, server) = connect();
	pair.drive();
	let every = Duration::from_millis(20);
	let media = |pair: &mut Pair, until| {
		while pair.time < until {
			pair.server_datagrams(server)
				.send(Bytes::from_static(&[0; 160]), Default::default())
				.unwrap();
			pair.drive_server();
			pair.drive_client();
			pair.time = pair.time.saturating_add(every);
		}
	};
	let woken = Counter::new();
	assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
	let warm = pair.time.saturating_add(5 * PROBE);
	media(&mut pair, warm);
	assert_eq!(woken.wakes(), 0);
	pair.to_server = collapsed();
	let deadline = pair.time.saturating_add(3 * PROBE);
	media(&mut pair, deadline);
	pair.drive_client();
	assert!(pair.client_conn_mut(client).is_stale());
	assert_eq!(woken.wakes(), 1);
}

/// Once sends go unanswered, neither a repeated ACK nor the first ACK of an old ACK-only packet
/// revives the peer, but one of a probe does, even one the sent history forgot
#[test]
fn only_new_ack_progress_revives_an_unanswered_peer() {
	use crate::coding::BufMutExt;

	let _guard = subscribe();
	let (mut pair, client, server) = connect();
	pair.drive();
	let (_, old) = pair.client_conn_mut(client).packet_numbers(SpaceId::Data);
	// The server never acknowledges the ACK this draws, as nothing it sends after needs to.
	pair.server_conn_mut(server).ping();
	pair.drive();
	let (ack_only, acked) = pair.client_conn_mut(client).packet_numbers(SpaceId::Data);
	assert_eq!(acked, old, "the ACK was acknowledged");
	pair.time = pair.time.saturating_add(Duration::from_millis(1));

	pair.to_server = collapsed();
	// One more than stay tracked, so the first is forgotten.
	for _ in 0..33 {
		pair.client_conn_mut(client)
			.queue_keep_alive_probe(crate::path::Id::ZERO);
		pair.drive_client();
	}
	let end = pair.time.saturating_add(3 * PROBE);
	run(&mut pair, end, |_, _| {});
	assert!(pair.client_conn_mut(client).is_stale());

	for (largest, stale) in [(old.unwrap(), true), (ack_only - 1, true), (ack_only, false)] {
		let mut ack = vec![0x02];
		ack.write_var(largest);
		ack.extend([0, 0, 0]);
		super::path_lifecycle::server_sends(&mut pair, server, &ack);
		assert!(!pair.client_conn_mut(client).is_closed());
		assert_eq!(
			pair.client_conn_mut(client).is_stale(),
			stale,
			"acknowledging {largest}"
		);
	}
}

/// How often a receive-only client is pushed a datagram, as by an audio track
const AUDIO: Duration = Duration::from_millis(20);

/// A client that only receives, pushed a small datagram `every` so often until `until`
fn receive_only(pair: &mut Pair, [client, server]: [ConnectionHandle; 2], until: Instant, every: Duration) {
	let mut next = pair.time;
	while pair.time < until {
		let at = pair.time;
		if at >= next {
			pair.server_datagrams(server)
				.send(Bytes::from_static(&[0; 160]), Default::default())
				.unwrap();
			while pair.client_datagrams(client).recv().is_some() {}
			next = at.saturating_add(every);
		}
		if !pair.step() {
			pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(next, |at| at.min(next));
		}
		pair.time = pair.time.min(next);
	}
}

/// A lost PING nothing resends leaves nothing in flight to probe for once a later ACK reveals the
/// loss, yet a receive-only connection on a healthy path still learns that it is heard
#[test]
fn unrepeated_loss_leaves_a_receiver_live() {
	let _guard = subscribe();
	let (mut pair, client, server) = connect();
	pair.drive();
	let woken = Counter::new();
	assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
	pair.latency = Duration::from_millis(20);
	pair.client_conn_mut(client).ping();
	pair.drive_client();
	pair.server.inbound.clear();
	pair.time = pair.time.saturating_add(Duration::from_millis(1));
	pair.client_conn_mut(client).ping();
	let end = pair.time.saturating_add(6 * PROBE);
	receive_only(&mut pair, [client, server], end, AUDIO);
	assert_eq!(woken.wakes(), 0);
}

/// A connection receiving too rarely for the peer's own packets to acknowledge its ACKs in time asks
/// for that on ACKs it sends anyway, not in datagrams of its own
#[test]
fn receiver_proof_rides_its_acks() {
	let _guard = subscribe();
	let run = |interval| {
		let (mut pair, client, server) = connect();
		probe_every(&mut pair, client, interval);
		pair.drive();
		pair.latency = Duration::from_millis(20);
		let sent = |pair: &mut Pair| {
			let stats = pair.client_conn_mut(client).stats();
			[stats.udp_tx.datagrams, stats.frame_tx.ping]
		};
		let before = sent(&mut pair);
		let end = pair.time.saturating_add(20 * PROBE);
		receive_only(&mut pair, [client, server], end, Duration::from_millis(700));
		let after = sent(&mut pair);
		[after[0] - before[0], after[1] - before[1]]
	};
	let [datagrams, pings] = run(PROBE);
	let [baseline, rare] = run(IDLE - PROBE);
	assert_eq!(rare, 0);
	assert!(pings >= 15, "{pings}");
	assert!(
		datagrams - baseline < pings / 2,
		"{datagrams} over {baseline} for {pings} PINGs"
	);
}

/// Traffic that stops short of the half interval where an ACK would carry a PING still draws one
/// within an interval of the last proof the peer hears us
#[test]
fn quiet_after_early_traffic_probes_on_time() {
	let _guard = subscribe();
	let (mut pair, client, server) = connect();
	pair.drive();
	pair.client_conn_mut(client).ping();
	pair.drive();
	let proven = pair.time;
	let early = proven.saturating_add(PROBE * 3 / 10);
	run(&mut pair, early, |_, _| {});
	pair.server_conn_mut(server).ping();
	let before = pings(&mut pair, client);
	let mut probed = None;
	run(&mut pair, proven.saturating_add(2 * PROBE), |pair, at| {
		if pings(pair, client) > before {
			probed.get_or_insert(at);
		}
	});
	let after = probed.expect("probed") - proven;
	assert!(after > PROBE / 2 && after <= PROBE, "probed after {after:?}");
}

/// Proving both directions of an idle link takes three datagrams an interval, a PING, an ACK with a
/// PING and an ACK, not a round trip from each end
#[test]
fn idle_link_proves_both_directions_with_three_datagrams() {
	let _guard = subscribe();
	let mut totals = Vec::new();
	for ms in [5, 20, 50] {
		for seed in 0..8 {
			entropy::reseed(seed);
			let mut server_config = server_config();
			server_config.transport.limits.ping_interval = Some(PROBE);
			let mut pair = Pair::new(Default::default(), server_config);
			let (client, server) = pair.connect();
			probe_every(&mut pair, client, PROBE);
			pair.drive();
			pair.latency = Duration::from_millis(ms);
			let settle = pair.time.saturating_add(5 * PROBE);
			run(&mut pair, settle, |_, _| {});
			let sent = |pair: &mut Pair| {
				[
					pair.client_conn_mut(client).stats().udp_tx.datagrams,
					pair.server_conn_mut(server).stats().udp_tx.datagrams,
				]
			};
			let before = sent(&mut pair);
			let end = pair.time.saturating_add(60 * PROBE);
			run(&mut pair, end, |pair, _| {
				assert!(!pair.client_conn_mut(client).is_stale() && !pair.server_conn_mut(server).is_stale());
			});
			let total: u64 = sent(&mut pair).iter().sum::<u64>() - before.iter().sum::<u64>();
			totals.push(total);
		}
	}
	// At most 60 / (7/8) exchanges of three. Ends whose own shares of the jitter happen to nearly
	// match still cross, for a fourth, so not every seed keeps to it.
	let kept = totals.iter().filter(|&&total| total <= 3 * 69).count();
	assert!(kept * 10 >= totals.len() * 9, "{totals:?}");
}

/// Two idle ends probing at the same interval both learn of a cut either way within three
/// intervals of the last proof that crossed before it, whatever the phase it falls on
#[test]
fn idle_ends_detect_a_cut_at_any_phase() {
	let _guard = subscribe();
	let latency = Duration::from_millis(10);
	for seed in 0..4 {
		for phase in (0..1_000).step_by(50) {
			for deaf_server in [true, false] {
				entropy::reseed(seed);
				let mut server_config = server_config();
				server_config.transport.limits.ping_interval = Some(PROBE);
				let mut pair = Pair::new(Default::default(), server_config);
				let (client, server) = pair.connect();
				probe_every(&mut pair, client, PROBE);
				pair.drive();
				pair.latency = latency;
				let cut = pair.time.saturating_add(3 * PROBE + Duration::from_millis(phase));
				run(&mut pair, cut, |_, _| {});
				match deaf_server {
					true => pair.to_server = collapsed(),
					false => pair.to_client = collapsed(),
				}
				let mut stale = [None; 2];
				run(&mut pair, cut.saturating_add(5 * PROBE), |pair, at| {
					for (stale, now) in stale.iter_mut().zip([
						pair.client_conn_mut(client).is_stale(),
						pair.server_conn_mut(server).is_stale(),
					]) {
						match stale {
							Some(_) => assert!(now, "revived by a peer that cannot hear it"),
							None if now => *stale = Some(at - cut),
							None => {}
						}
					}
				});
				for (end, after) in ["client", "server"].iter().zip(stale) {
					let after = after.expect("the cut went undetected");
					assert!(
						after <= 3 * PROBE + latency,
						"{end} took {after:?}, seed {seed}, phase {phase} ms, deaf server {deaf_server}"
					);
				}
			}
		}
	}
}

/// A brief outbound cut, or a standing queue longer than an interval, leaves a receive-only
/// connection live throughout
#[test]
fn receiver_rides_out_bufferbloat_and_brief_cuts() {
	let _guard = subscribe();
	for ms in [1_100, 1_500, 1_800] {
		let (mut pair, client, server) = connect();
		pair.drive();
		let woken = Counter::new();
		assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
		// Cross traffic keeps the uplink's queue standing: each packet waits it out.
		pair.latency = Duration::from_millis(ms / 2);
		let end = pair.time.saturating_add(20 * PROBE);
		receive_only(&mut pair, [client, server], end, AUDIO);
		assert_eq!(woken.wakes(), 0, "stale behind {ms} ms of queue");
	}
	// Cuts begun at every phase of the probe cycle, healing before two intervals pass.
	for phase in (0..1_000).step_by(100) {
		let (mut pair, client, server) = connect();
		pair.drive();
		pair.latency = Duration::from_millis(10);
		// Enough samples to settle the RTT, or its first guess leaves the probe timeout as long as
		// the probe interval and nothing goes out between the path healing and the deadline.
		for _ in 0..20 {
			pair.client_conn_mut(client).ping();
			pair.drive();
		}
		let woken = Counter::new();
		assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
		let cut = pair.time.saturating_add(3 * PROBE + Duration::from_millis(phase));
		receive_only(&mut pair, [client, server], cut, AUDIO);
		pair.to_server = collapsed();
		let healed = cut.saturating_add(STALE * 3 / 4);
		receive_only(&mut pair, [client, server], healed, AUDIO);
		pair.to_server = Link::default();
		let end = healed.saturating_add(5 * PROBE);
		receive_only(&mut pair, [client, server], end, AUDIO);
		assert_eq!(woken.wakes(), 0, "a brief cut at {phase} ms turned the peer stale");
	}
}

/// A sender filling a deep queue, whose acknowledgements lag by over two probe intervals and whose
/// bursts overflow it, stays live as long as they keep coming
#[test]
fn sender_rides_out_bufferbloat_and_bursts() {
	let _guard = subscribe();
	// CUBIC keeps filling the queue until it overflows, where BBR would back off first.
	let mut pair = Pair::default();
	let mut config = client_config();
	config.transport = cubic_transport();
	let (client, server) = pair.connect_with(config);
	probe_every(&mut pair, client, PROBE);
	pair.drive();
	pair.latency = Duration::from_millis(10);
	let woken = Counter::new();
	assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
	let mut link = Link::default();
	link.bottleneck = Some(Bottleneck::timed(30_000, Duration::from_millis(2_500)));
	pair.to_server = link;
	let s = pair.client_streams(client).open(Dir::Uni, Default::default()).unwrap();
	let mut accepted = None;
	let chunk = [0u8; 4_000];
	let end = pair.time.saturating_add(Duration::from_secs(60));
	run(&mut pair, end, |pair, _| {
		let _ = pair.client_send(client, s).try_write(&mut &chunk[..]);
		read_uni(pair, server, &mut accepted);
	});
	let queue = &pair.to_server.bottleneck.as_ref().unwrap().stats;
	assert!(queue.max_delay > STALE && queue.dropped > 0, "{queue:?}");
	assert_eq!(woken.wakes(), 0);
}

/// A peer advertising a shorter idle timeout is probed sooner but doesn't turn stale sooner, whether
/// it goes silent or only stops acknowledging: that follows our own idle timeout or PING interval
#[test]
fn a_short_peer_idle_timeout_doesnt_decide_staleness() {
	let _guard = subscribe();
	const SHORT: Duration = Duration::from_secs(5);
	for one_way in [false, true] {
		for (idle, ping_interval, expect_stale) in [
			(Some(IDLE), None, false),
			(None, None, false),
			(Some(IDLE), Some(2 * SHORT), false),
			(Some(IDLE), Some(PROBE), true),
		] {
			let case = format!("one-way {one_way}, idle {idle:?}, ping {ping_interval:?}");
			let mut server_config = server_config();
			server_config.transport.idle_timeout = Some(SHORT);
			server_config.transport.limits.ping_interval = Some(PROBE);
			let mut client_config = client_config();
			client_config.transport.idle_timeout = idle;
			client_config.transport.limits.ping_interval = ping_interval;
			let mut pair = Pair::new(Default::default(), server_config);
			let (client, _) = pair.connect_with(client_config);
			pair.drive();

			let before = pings(&mut pair, client);
			pair.to_server = collapsed();
			if !one_way {
				pair.to_client = collapsed();
			}
			let cut = pair.time;
			let mut stale = None;
			run(&mut pair, cut.saturating_add(3 * SHORT), |pair, at| {
				let conn = pair.client_conn_mut(client);
				if !conn.is_closed() && conn.is_stale() {
					stale.get_or_insert(at - cut);
				}
			});
			assert!(pair.client_conn_mut(client).is_closed(), "{case}");
			assert!(pings(&mut pair, client) > before, "never probed: {case}");
			assert_eq!(stale.is_some(), expect_stale, "stale after {stale:?}: {case}");
			assert!(stale.is_none_or(|after| after <= STALE + PROBE), "{stale:?}: {case}");
		}
	}
}

/// Without an idle timeout of our own, a peer advertising a long one can't put our probes off past
/// the stale deadline, so an idle peer that answers stays live
#[test]
fn a_long_peer_idle_timeout_doesnt_put_off_probes() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.transport.idle_timeout = Some(20 * IDLE);
	let mut client_config = client_config();
	client_config.transport.idle_timeout = None;
	let mut pair = Pair::new(Default::default(), server_config);
	let (client, _) = pair.connect_with(client_config);
	let end = pair.time.saturating_add(10 * IDLE);
	run(&mut pair, end, |pair, _| {
		assert!(!pair.client_conn_mut(client).is_stale());
	});
}
