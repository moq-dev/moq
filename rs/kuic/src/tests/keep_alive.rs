//! A per-connection keep-alive: probes a quiet peer, reports it stale, and closes on a dead one

use std::num::NonZeroU64;

use super::*;
use crate::connection::KeepAlive;
use crate::entropy;
use crate::sim::{Bottleneck, Link};
use crate::{Limits, Rate};

const SOFT: Duration = Duration::from_secs(2);
const HARD: Duration = Duration::from_secs(10);

/// A path whose rate collapses to nothing: its queue holds one packet and drops the rest, as a
/// bufferbloated link does once its queue fills
fn collapsed() -> Link {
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

/// A client running the keep-alive against a server with the default 30 s idle timeout
fn connect() -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let now = pair.time;
	pair.client_conn_mut(client_ch)
		.set_keep_alive(now, KeepAlive::new(SOFT, HARD))
		.unwrap();
	(pair, client_ch, server_ch)
}

fn pings(pair: &mut Pair, ch: ConnectionHandle) -> u64 {
	pair.client_conn_mut(ch).stats().frame_tx.ping
}

/// An idle session pings about once per half of `soft` and stays live; a blackholed one turns
/// stale within `soft`, and live again once the path heals before `hard`
#[test]
fn stale_within_soft_and_live_once_healed() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connect();

	let before = pings(&mut pair, client_ch);
	let end = pair.time.saturating_add(Duration::from_secs(20));
	run(&mut pair, end, |pair, _| {
		assert!(!pair.client_conn_mut(client_ch).is_stale())
	});
	let idle = pings(&mut pair, client_ch) - before;
	assert!((15..=21).contains(&idle), "{idle} pings in 20 s");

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
	assert!(after > SOFT / 2 && after <= SOFT, "stale {after:?} after the blackhole");
	assert_eq!(woken.wakes(), 1);
	assert!(!pair.client_conn_mut(client_ch).is_closed());

	pair.to_server = Link::default();
	pair.to_client = Link::default();
	let healed = pair.time;
	let mut live = None;
	run(&mut pair, healed.saturating_add(SOFT), |pair, at| {
		if live.is_none() && !pair.client_conn_mut(client_ch).is_stale() {
			live = Some(at);
		}
	});
	let after = live.expect("live again") - healed;
	assert!(
		after <= SOFT / 2 + Duration::from_millis(100),
		"live {after:?} after healing"
	);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// A path that stays dead closes the connection as timed out once `hard` passes unheard, well
/// before the 30 s idle timeout
#[test]
fn dead_path_closes_at_hard() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connect();
	pair.drive();

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let blackholed = pair.time;
	let mut closed = None;
	run(
		&mut pair,
		blackholed.saturating_add(Duration::from_secs(20)),
		|pair, at| {
			if closed.is_none() && pair.client_conn_mut(client_ch).is_closed() {
				closed = Some(at);
			}
		},
	);
	let after = closed.expect("closed") - blackholed;
	assert!(
		after > HARD - SOFT && after <= HARD,
		"closed {after:?} after the blackhole"
	);
	let conn = pair.client_conn_mut(client_ch);
	assert_matches!(
		conn.poll_closed(&kio::Waiter::noop()),
		Poll::Ready(ConnectionError::TimedOut)
	);
}

/// The PINGs a client sends while busy sending for `3 * SOFT` over a 1 Mbps bottleneck, every
/// one of them some other mechanism's (such as MTU discovery's) unless a keep-alive adds its own
fn busy_pings(keep_alive: bool) -> u64 {
	entropy::reseed(7);
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	if keep_alive {
		let now = pair.time;
		pair.client_conn_mut(client_ch)
			.set_keep_alive(now, KeepAlive::new(SOFT, HARD))
			.unwrap();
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
	let end = pair.time.saturating_add(3 * SOFT);
	let chunk = [0u8; 1000];
	let mut accepted = None;
	while pair.time < end {
		let _ = pair.client_send(client_ch, s).write(&mut &chunk[..]);
		if accepted.is_none() {
			accepted = pair.server_streams(server_ch).accept(Dir::Uni);
		}
		if let Some(id) = accepted {
			let mut recv = pair.server_recv(server_ch, id);
			let mut chunks = recv.read().unwrap();
			while let Poll::Ready(Ok(Some(_))) = chunks.try_next(usize::MAX) {}
			chunks.finalize();
		}
		assert!(!pair.client_conn_mut(client_ch).is_stale());
		if !pair.step() {
			pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(end, |at| at.min(end));
		}
	}
	assert!(accepted.is_some());
	pings(&mut pair, client_ch) - before
}

/// A session busy sending hears the peer's ACKs, so the keep-alive adds no PING
#[test]
fn busy_session_pays_nothing() {
	let _guard = subscribe();
	assert_eq!(busy_pings(true), busy_pings(false));
}

/// How long after healing an `outage` a client blackholed mid-send hears its peer again (`SOFT` if
/// it never does): the dead path fills its congestion window with packets nothing acknowledges,
/// and its PTO probes back off further apart than `soft`. A `straggler` lets one of the peer's
/// packets through that long into the outage.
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
			let mut chunks = recv.read().unwrap();
			while let Poll::Ready(Ok(Some(_))) = chunks.try_next(usize::MAX) {}
			chunks.finalize();
		}
	};
	let busy = pair.time.saturating_add(SOFT);
	run(&mut pair, busy, |pair, _| send(pair));

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let blackholed = pair.time;
	if let Some(straggler) = straggler {
		// One packet of the peer's gets through, acknowledging nothing new, and the path goes dead
		// again.
		run(&mut pair, blackholed.saturating_add(straggler), |pair, _| send(pair));
		pair.to_client = throttled();
		pair.server_conn_mut(server_ch).ping();
		let through = pair.time.saturating_add(Duration::from_millis(100));
		run(&mut pair, through, |pair, _| send(pair));
		pair.to_client = collapsed();
	}
	run(&mut pair, blackholed.saturating_add(outage), |pair, _| send(pair));
	assert!(pair.client_conn_mut(client_ch).is_stale());

	pair.to_server = throttled();
	pair.to_client = throttled();
	let healed = pair.time;
	let mut live = None;
	run(&mut pair, healed.saturating_add(SOFT), |pair, at| {
		send(pair);
		if live.is_none() && !pair.client_conn_mut(client_ch).is_stale() {
			live = Some(at);
		}
	});
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	live.map_or(SOFT, |live| live - healed)
}

/// The keep-alive's probe leaves with a full window, so a busy session turns live within half a
/// `soft` of healing instead of waiting for the next backed-off PTO, perhaps past `hard`
#[test]
fn full_window_still_probes_after_healing() {
	let _guard = subscribe();
	// Outages from just past `soft` to just short of `hard`, landing between backed-off PTOs.
	for ms in (3_000..9_000).step_by(500) {
		let after = full_window_heal(Duration::from_millis(ms), None);
		assert!(
			after <= SOFT / 2 + Duration::from_millis(100),
			"live {after:?} after healing a {ms} ms outage"
		);
	}
}

/// A packet that slips through an outage without acknowledging anything new does not end the
/// probes past the window, so a later silence still probes once the path heals
#[test]
fn straggler_does_not_end_full_window_probes() {
	let _guard = subscribe();
	// Outages long enough to turn stale again after the straggler, short of `hard` after it.
	for ms in (6_000..9_500).step_by(500) {
		let after = full_window_heal(Duration::from_millis(ms), Some(SOFT + SOFT / 4));
		assert!(
			after <= SOFT / 2 + Duration::from_millis(100),
			"live {after:?} after healing a {ms} ms outage"
		);
	}
}

/// A straggler late in an outage moves `hard` out by most of another `hard`, and the probes keep
/// going until that new deadline, not just as many as the first `hard` would have drawn
#[test]
fn late_straggler_probes_through_the_extended_deadline() {
	let _guard = subscribe();
	// Healing past the first `hard`, short of the one the straggler extended it to.
	for ms in (12_000..17_000).step_by(1_000) {
		let after = full_window_heal(Duration::from_millis(ms), Some(HARD - SOFT));
		assert!(
			after <= SOFT / 2 + Duration::from_millis(100),
			"live {after:?} after healing a {ms} ms outage"
		);
	}
}

/// The client's CUBIC window once it detects the first loss after healing a 6 s outage that
/// began just as it sent some data. The round trip puts its PTO past a quarter of `soft`, so the
/// PTO sends one probe of its own before the keep-alive's, which push the PTO back, send the
/// rest of the outage's.
fn window_after_outage(keep_alive: bool) -> u64 {
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(300);
	let mut config = client_config();
	config.transport = cubic_transport();
	let (client_ch, _) = pair.connect_with(config);
	if keep_alive {
		let now = pair.time;
		pair.client_conn_mut(client_ch)
			.set_keep_alive(now, KeepAlive::new(SOFT, HARD))
			.unwrap();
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
	let healed = pair.time.saturating_add(SOFT);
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
	assert!(with <= without, "window {with} with a keep-alive, {without} without");
}

/// Bytes a backlogged client holds in flight past its congestion window after `secs` of a peer
/// that pings it every `3/4 soft` but, hearing nothing, acknowledges nothing
fn unacknowledged_excess(keep_alive: bool, secs: u64) -> u64 {
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	if keep_alive {
		let now = pair.time;
		pair.client_conn_mut(client_ch)
			.set_keep_alive(now, KeepAlive::new(SOFT, HARD))
			.unwrap();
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
				next = at.saturating_add(SOFT * 3 / 4);
			}
		},
	);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	let (in_flight, window) = pair.client_conn_mut(client_ch).in_flight_and_window();
	in_flight.saturating_sub(window)
}

/// A peer that keeps talking but never acknowledges draws a probe per half `soft` for as long as
/// it goes on, yet only the latest 32 stay tracked, so they hold at most that many PING-only
/// packets past the congestion window and the sent history cannot grow without bound
#[test]
fn unacknowledging_peer_keeps_probes_within_the_window() {
	let _guard = subscribe();
	// Over 28 s the keep-alive draws about 18 probes from a peer pinging every 1.5 s.
	let bound = unacknowledged_excess(false, 28) + 32 * PING_ONLY;
	let excess = unacknowledged_excess(true, 28);
	assert!(excess <= bound, "{excess} bytes past the window, past {bound}");
}

/// The most a PING-only probe takes on the wire: a short header, a PING, padding for header
/// protection, and the AEAD tag
const PING_ONLY: u64 = 64;

/// A probe past a full window carries a PING alone, never the stream data waiting behind the
/// window, so a dead path costs a few dozen bytes per half `soft` rather than a datagram each
#[test]
fn full_window_probe_carries_only_a_ping() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connect();
	pair.drive();
	pair.latency = Duration::from_millis(10);
	let mut throttled = Link::default();
	throttled.bottleneck = Some(Bottleneck::timed(125_000, Duration::from_millis(50)));
	pair.to_server = throttled.clone();
	pair.to_client = throttled;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let chunk = [0u8; 1000];
	let busy = pair.time.saturating_add(SOFT);
	run(&mut pair, busy, |pair, _| {
		let _ = pair.client_send(client_ch, s).try_write(&mut &chunk[..]);
		let _ = pair.server_streams(server_ch).accept(Dir::Uni);
	});

	// Dead long enough for the PTO to back off past half a `soft`, with data still queued.
	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let blackholed = pair.time;
	run(&mut pair, blackholed.saturating_add(4 * SOFT), |pair, _| {
		let _ = pair.client_send(client_ch, s).try_write(&mut &chunk[..]);
	});

	let until = pair.time.saturating_add(SOFT / 2 + Duration::from_millis(10));
	let conn = pair.client_conn_mut(client_ch);
	let (in_flight, window) = conn.in_flight_and_window();
	assert!(in_flight >= window, "{in_flight} in flight within a window of {window}");
	let before = conn.stats().frame_tx;
	let mut buf = Vec::new();
	let mut sizes = Vec::new();
	while let Some(at) = conn.poll_timeout().filter(|&at| at <= until) {
		conn.handle_timeout(at);
		while let Some(transmit) = conn.transmit(at, 1, &mut buf) {
			sizes.push(transmit.size);
			buf.clear();
		}
	}
	let after = conn.stats().frame_tx;
	assert!(after.ping > before.ping, "sent {sizes:?}");
	assert_eq!(after.stream, before.stream, "sent {sizes:?}");
	assert!(sizes.iter().all(|&size| size as u64 <= PING_ONLY), "sent {sizes:?}");
}

/// A send rate cap holds the probes too: a peer that answers every probe draws one per half
/// `soft`, more than a cap this low allows, so the cap spaces them out
#[test]
fn probes_keep_to_the_send_rate_cap() {
	let _guard = subscribe();
	const RATE: u64 = 100;
	const SECS: u64 = 20;
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	pair.drive();
	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	conn.set_limits(Limits {
		send_rate: Some(Rate::BytesPerSecond(NonZeroU64::new(RATE).unwrap())),
		..Limits::default()
	})
	.unwrap();
	conn.set_keep_alive(now, KeepAlive::new(Duration::from_millis(200), HARD))
		.unwrap();
	let before = conn.stats().udp_tx.bytes;

	let end = pair.time.saturating_add(Duration::from_secs(SECS));
	run(&mut pair, end, |_, _| {});
	let conn = pair.client_conn_mut(client_ch);
	assert!(!conn.is_closed());
	let sent = conn.stats().udp_tx.bytes - before;
	// A full burst, the rate after it, and the ACKs of the server's own PINGs, which the cap
	// never holds back.
	let allowed = RATE + RATE * SECS + 2 * PING_ONLY;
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
	let Ok(mut chunks) = recv.read() else {
		return 0;
	};
	let mut read = 0;
	while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
		read += chunk.bytes.len() as u64;
	}
	chunks.finalize();
	read
}

/// Whether a write lost just before the client goes quiet arrives, on a path with one-way
/// `latency`, under a keep-alive with this `soft`. On a round trip longer than half a `soft`, the
/// next probe always leaves before the last one's ACK returns, and each pushes the PTO back, so
/// only an ACK of a probe can reveal the loss.
fn lost_write_arrives(latency: Duration, soft: Duration) -> bool {
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let now = pair.time;
	pair.client_conn_mut(client_ch)
		.set_keep_alive(now, KeepAlive::new(soft, HARD))
		.unwrap();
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
	assert!(lost_write_arrives(Duration::from_millis(1000), SOFT));
}

/// A 600 ms round trip against a probe every 10 ms: probes roll out of the sent history before
/// their ACKs return, and an ACK of only forgotten ones still reveals the loss
#[test]
fn forgotten_probe_ack_detects_a_loss() {
	let _guard = subscribe();
	assert!(lost_write_arrives(
		Duration::from_millis(300),
		Duration::from_millis(20)
	));
}

/// Starting a keep-alive on a peer already unheard for `soft` reports it stale at once, as JS does,
/// rather than at the next timeout
#[test]
fn starts_stale_on_a_peer_already_quiet() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	pair.drive();
	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let quiet = pair.time.saturating_add(SOFT + Duration::from_millis(100));
	run(&mut pair, quiet, |_, _| {});

	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	conn.set_keep_alive(now, KeepAlive::new(SOFT, HARD)).unwrap();
	assert!(conn.is_stale());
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
	// Empty client CIDs, so a hardcoded Version Negotiation packet reaches the connection.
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
	let (client_ch, _) = pair.connect();
	let now = pair.time;
	pair.client_conn_mut(client_ch)
		.set_keep_alive(now, KeepAlive::new(SOFT, HARD))
		.unwrap();
	pair.drive();

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let stale = pair.time.saturating_add(SOFT + Duration::from_millis(100));
	run(&mut pair, stale, |_, _| {});
	assert!(pair.client_conn_mut(client_ch).is_stale());

	let forged = hex!("80 00000000 00 04 00000000 0a1a2a3a");
	pair.client.inbound.push_back((pair.time, None, forged[..].into()));
	let after = pair.time.saturating_add(Duration::from_millis(10));
	run(&mut pair, after, |_, _| {});
	assert!(pair.client_conn_mut(client_ch).is_stale());
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// A `hard` past the negotiated idle timeout runs: the peer still turns stale after `soft`, and a
/// dead path closes as timed out by the 30 s idle timeout, not the 60 s asked for
#[test]
fn runs_hard_past_the_idle_timeout() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	let now = pair.time;
	pair.client_conn_mut(client_ch)
		.set_keep_alive(now, KeepAlive::new(SOFT, Duration::from_secs(60)))
		.unwrap();
	pair.drive();

	pair.to_server = collapsed();
	pair.to_client = collapsed();
	let blackholed = pair.time;
	let (mut stale, mut closed) = (None, None);
	run(
		&mut pair,
		blackholed.saturating_add(Duration::from_secs(40)),
		|pair, at| {
			let conn = pair.client_conn_mut(client_ch);
			if stale.is_none() && conn.is_stale() {
				stale = Some(at);
			}
			if closed.is_none() && conn.is_closed() {
				closed = Some(at);
			}
		},
	);
	assert!(stale.expect("turned stale") - blackholed <= SOFT);
	// The idle timer, which the first probe after the last hearing rearms, closes it, long
	// before the 60 s asked for.
	let after = closed.expect("closed") - blackholed;
	assert!(
		after <= Duration::from_secs(30) + SOFT,
		"closed {after:?} after the blackhole"
	);
	assert_matches!(
		pair.client_conn_mut(client_ch).poll_closed(&kio::Waiter::noop()),
		Poll::Ready(ConnectionError::TimedOut)
	);
}
