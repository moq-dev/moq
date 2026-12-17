//! The default initial RTT sets how soon a client probes a lost first Initial, and how often a
//! path slower than it repeats one before the first RTT sample

use rand::{SeedableRng, rngs::StdRng};

use super::*;
use crate::sim::Bottleneck;

/// One-way latency of a 40 ms round trip
const NEAR: Duration = Duration::from_millis(20);

/// Step until the client completes its handshake, returning how long it took
fn handshake(pair: &mut Pair, client_ch: ConnectionHandle) -> Duration {
	let start = pair.time;
	while pair.client_conn_mut(client_ch).is_handshaking() {
		assert!(pair.step(), "the handshake stalled");
	}
	pair.time - start
}

/// A bloated uplink, full of another flow's burst when the client dials, tail-drops the first
/// Initial; the default initial RTT probes it at 300 ms rather than RFC 9002's 999 ms.
#[test]
fn a_lost_first_initial_is_probed_within_300ms() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = NEAR;
	// 1 Mbit/s with 200 ms of buffer, already holding more than that
	pair.to_server.bottleneck = Some(Bottleneck::timed(125_000, Duration::from_millis(200)));
	let mut rng = StdRng::seed_from_u64(0);
	while pair.to_server.transmit(&mut rng, pair.time, NEAR, 1_200).1.len() == 1 {}
	let dropped = pair.to_server.bottleneck.as_ref().unwrap().stats.dropped;

	let client_ch = pair.begin_connect(client_config());
	let took = handshake(&mut pair, client_ch);
	let uplink = pair.to_server.bottleneck.as_ref().unwrap();
	assert_eq!(
		uplink.stats.dropped,
		dropped + 1,
		"the queue dropped only the first Initial"
	);
	// The 300 ms probe, a round trip, and the queue's tail
	assert!(took >= Duration::from_millis(300), "{took:?}");
	assert!(took < Duration::from_millis(500), "{took:?}");
	pair.drive();
	pair.server.assert_accept();
}

/// A 400 ms round trip outlasts the first probe, so the client repeats its Initial once before
/// the server's answer arrives; the duplicate costs nothing but the bytes.
#[test]
fn a_path_slower_than_the_initial_rtt_still_connects() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(200);
	let client_ch = pair.begin_connect(client_config());
	let took = handshake(&mut pair, client_ch);
	assert!(took >= Duration::from_millis(400), "{took:?}");
	assert!(took < Duration::from_millis(800), "{took:?}");
	pair.drive();
	let server_ch = pair.server.assert_accept();
	pair.finish_connect(client_ch, server_ch);
	let stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats.path.lost_packets, 0, "a duplicate Initial counted as loss");
}
