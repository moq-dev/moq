//! What the connection sends and how it acknowledges under draft-ietf-quic-ack-frequency-14,
//! including against peers that read the frame differently (see the crate README)

use super::*;

/// The ACK_FREQUENCY frames the server receives while `drive` runs
fn sent_ack_frequency(pair: &mut Pair, drive: impl FnOnce(&mut Pair)) -> Vec<frame::AckFrequency> {
	pair.server.capture_inbound_packets = true;
	drive(pair);
	pair.server.capture_inbound_packets = false;
	let mut sent = Vec::new();
	for payload in mem::take(&mut pair.server.captured_packets) {
		for frame in frame::Iter::new(payload.into(), false).unwrap() {
			if let Frame::AckFrequency(frame) = frame.unwrap() {
				sent.push(frame);
			}
		}
	}
	sent
}

/// Whether the server acknowledges each of `pings` client PINGs as it arrives, each in its own
/// packet
fn server_acks(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle, pings: usize) -> Vec<bool> {
	(0..pings)
		.map(|_| {
			pair.client_conn_mut(client_ch).ping();
			pair.drive_client();
			let before = pair.server_conn_mut(server_ch).stats().frame_tx.acks;
			pair.drive_server();
			pair.drive_client();
			pair.server_conn_mut(server_ch).stats().frame_tx.acks > before
		})
		.collect()
}

/// A client asking the server for `config`
fn client_asking(config: transport::ack_frequency::Config) -> client::Config {
	client_with(|transport| {
		transport.ack_frequency = Some(config);
	})
}

/// Against a peer advertising a min_ack_delay of 25 ms, as quicly does, a configured delay below it
/// is requested as 25 ms, which a peer refusing anything lower accepts. The thresholds keep their
/// defaults: an ACK every other ack-eliciting packet (Ack-Eliciting Threshold 1, not draft-00's
/// "every packet"), and a Reordering Threshold equal to the initial packet threshold, as draft-14 section 9
/// recommends.
#[test]
fn request_respects_peer_min_ack_delay() {
	for configured in [1, 10] {
		let _guard = subscribe();
		let mut pair = pair_with(|_| {});
		let config = transport::ack_frequency::Config {
			max_ack_delay: Some(Duration::from_millis(configured)),
			..transport::ack_frequency::Config::default()
		};
		let (client_ch, server_ch) = pair.connect_with(client_asking(config));

		pair.client_conn_mut(client_ch)
			.set_peer_min_ack_delay(Duration::from_millis(25));
		pair.client_conn_mut(client_ch).ping();
		let sent = sent_ack_frequency(&mut pair, Pair::drive);

		let expected = frame::AckFrequency {
			sequence: VarInt(1),
			ack_eliciting_threshold: VarInt(1),
			request_max_ack_delay: VarInt(25_000),
			reordering_threshold: VarInt(3),
		};
		assert_eq!(sent, [expected], "configured {configured} ms");
		assert_eq!(lost(pair.server_conn_mut(server_ch)), None);
		assert_eq!(lost(pair.client_conn_mut(client_ch)), None);
	}
}

/// Whether the server acknowledges each of `pings` in-order ack-eliciting packets as it arrives,
/// after the client asks it for an Ack-Eliciting Threshold of `threshold`, or asks nothing
fn acks_with_threshold(threshold: Option<u64>, pings: usize) -> Vec<bool> {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();

	// The Requested Max Ack Delay is the default 25 ms, and a Reordering Threshold of 0 ignores
	// reordering. The IMMEDIATE_ACK gets this packet acknowledged, so the count starts at zero.
	let mut frames = Frames::default();
	if let Some(threshold) = threshold {
		frames = frames.var(FrameType::ACK_FREQUENCY, &[0, threshold, 25_000, 0]);
	}
	client_sends(
		&mut pair,
		client_ch,
		SpaceId::Data,
		frames.var(FrameType::IMMEDIATE_ACK, &[]),
	);
	pair.drive_server();
	pair.drive_client();

	// The clock stands still, so only the threshold can elicit an ACK
	server_acks(&mut pair, client_ch, server_ch, pings)
}

/// draft-14 section 4: a receiver SHOULD send an ACK "after receiving more than this many
/// ack-eliciting packets", so a threshold T acknowledges every (T + 1)th packet. draft-00 and
/// quicly's packet tolerance acknowledge every Tth packet instead.
#[test]
fn threshold_acks_after_more_than_threshold() {
	assert_eq!(acks_with_threshold(Some(0), 3), [true, true, true]);
	assert_eq!(acks_with_threshold(Some(1), 4), [false, true, false, true]);
	assert_eq!(
		acks_with_threshold(Some(2), 6),
		[false, false, true, false, false, true]
	);
	assert_eq!(acks_with_threshold(Some(3), 4), [false, false, false, true]);
}

/// Before any ACK_FREQUENCY, every other ack-eliciting packet is acknowledged (RFC 9000 section
/// 13.2.2), which draft-14 section 4 says "corresponds to a value of 1"
#[test]
fn threshold_default_is_one() {
	assert_eq!(acks_with_threshold(None, 4), acks_with_threshold(Some(1), 4));
}

/// With the default Reordering Threshold, the first ACK a gap elicits lets the sender declare the
/// missing packet lost by packet threshold (RFC 9002 section 6.1.1), instead of arriving one
/// packet too early to, as draft-14 section 9 warns
#[test]
fn reordering_ack_declares_loss() {
	let _guard = subscribe();
	let mut pair = pair_with(|_| {});
	let config = transport::ack_frequency::Config {
		// High enough that only the gap elicits an ACK
		ack_eliciting_threshold: VarInt(10),
		..transport::ack_frequency::Config::default()
	};
	let (client_ch, server_ch) = pair.connect_with(client_asking(config));

	// An ACK of a few pings gives the gap a Largest Acked to measure from
	for _ in 0..4 {
		pair.client_conn_mut(client_ch).ping();
		pair.drive_client();
	}
	pair.drive();

	pair.mtu = 0;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	pair.mtu = DEFAULT_MTU;

	let lost_before = pair.client_conn_mut(client_ch).stats().path.lost_packets;
	assert_eq!(server_acks(&mut pair, client_ch, server_ch, 3), [false, false, true]);
	assert_eq!(
		pair.client_conn_mut(client_ch).stats().path.lost_packets - lost_before,
		1
	);
}

/// What a [`Scripted`] controller reports, which the test changes as it goes
#[derive(Debug, Clone, Copy)]
struct Script {
	in_startup: bool,
	window: u64,
}

/// A controller whose Startup and window the test sets
#[derive(Clone)]
struct Scripted(Arc<Mutex<Script>>);

impl Controller for Scripted {
	fn on_sent(&mut self, _sent: congestion::Sent, _packet: &mut congestion::Packet) {}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn in_startup(&self) -> bool {
		self.0.lock().unwrap().in_startup
	}

	fn window(&self) -> u64 {
		self.0.lock().unwrap().window
	}

	fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
		None
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

/// Builds [`Scripted`] controllers, each starting in Startup, and keeps their scripts in order
#[derive(Default)]
struct Scripts(Mutex<Vec<Arc<Mutex<Script>>>>);

impl Scripts {
	/// Sets what the `n`th controller built reports
	fn set(&self, n: usize, in_startup: bool, window: u64) {
		*self.0.lock().unwrap()[n].lock().unwrap() = Script { in_startup, window };
	}

	fn built(&self) -> usize {
		self.0.lock().unwrap().len()
	}
}

impl Factory for Scripts {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		let script = Arc::new(Mutex::new(Script {
			in_startup: true,
			window: 1 << 20,
		}));
		self.0.lock().unwrap().push(script.clone());
		Box::new(Scripted(script))
	}
}

/// A window of `packets` quarter-windows of the connection's MTU, so the adaptive request asks
/// for an Ack-Eliciting Threshold of `packets` before clamping
fn quarters(conn: &mut Connection, packets: u64) -> u64 {
	4 * packets * u64::from(conn.current_mtu())
}

/// The ACK_FREQUENCY frames the client receives while `drive` runs
fn received_ack_frequency(pair: &mut Pair, drive: impl FnOnce(&mut Pair)) -> Vec<frame::AckFrequency> {
	pair.client.capture_inbound_packets = true;
	drive(pair);
	pair.client.capture_inbound_packets = false;
	let mut sent = Vec::new();
	for payload in mem::take(&mut pair.client.captured_packets) {
		for frame in frame::Iter::new(payload.into(), false).unwrap() {
			if let Frame::AckFrequency(frame) = frame.unwrap() {
				sent.push(frame);
			}
		}
	}
	sent
}

/// The adaptive request each sent frame carries: its Ack-Eliciting Threshold and Reordering
/// Threshold, with the 25 ms Requested Max Ack Delay every frame here asks for
fn thresholds(frames: &[frame::AckFrequency]) -> Vec<(u64, u64)> {
	frames
		.iter()
		.map(|frame| {
			assert_eq!(frame.request_max_ack_delay, VarInt(25_000));
			(frame.ack_eliciting_threshold.0, frame.reordering_threshold.0)
		})
		.collect()
}

/// A client running [`Scripts`]
fn scripted_client() -> (Pair, ConnectionHandle, ConnectionHandle, Arc<Scripts>) {
	let scripts = Arc::new(Scripts::default());
	let mut pair = pair_with(|_| {});
	let config = client_with(|transport| transport.congestion = scripts.clone());
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	(pair, client_ch, server_ch, scripts)
}

/// Pings the server once and collects the ACK_FREQUENCY frames it receives
fn ping(pair: &mut Pair, client_ch: ConnectionHandle) -> Vec<(u64, u64)> {
	pair.client_conn_mut(client_ch).ping();
	thresholds(&sent_ack_frequency(pair, Pair::drive))
}

/// No ACK_FREQUENCY leaves during the initial Startup, so bandwidth and RTT discovery keep
/// RFC 9000's ACK every other packet. Once it ends, the request asks for an ACK about four times
/// a congestion window, from 2 to 10 packets, and the Reordering Threshold of the packet
/// threshold. A later return to Startup, as BBR3's after ProbeRTT, keeps that request rather than
/// ask for 1, which quicly reads as every packet.
#[test]
fn adaptive_waits_for_startup() {
	let _guard = subscribe();
	let (mut pair, client_ch, _, scripts) = scripted_client();
	assert_eq!(ping(&mut pair, client_ch), []);
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.ack_frequency, 0);

	let window = quarters(pair.client_conn_mut(client_ch), 6);
	scripts.set(0, false, window);
	assert_eq!(ping(&mut pair, client_ch), [(6, 3)]);
	scripts.set(0, true, window);
	assert_eq!(ping(&mut pair, client_ch), []);
}

/// A window too small for a threshold of 2 leaves the peer on RFC 9000's defaults rather than ask
/// for 1, which quicly reads as every packet, until the window grows
#[test]
fn adaptive_small_window_asks_nothing() {
	let _guard = subscribe();
	let (mut pair, client_ch, _, scripts) = scripted_client();
	scripts.set(0, false, quarters(pair.client_conn_mut(client_ch), 1));
	assert_eq!(ping(&mut pair, client_ch), []);
	scripts.set(0, false, quarters(pair.client_conn_mut(client_ch), 2));
	assert_eq!(ping(&mut pair, client_ch), [(2, 3)]);
}

/// A threshold moving by one packet sends nothing; by two, a new request. A window shrunk below
/// 2 asks for 2, never 1, which quicly reads as every packet, and a large one caps at 10.
#[test]
fn adaptive_hysteresis_and_bounds() {
	let _guard = subscribe();
	let (mut pair, client_ch, _, scripts) = scripted_client();
	let set = |pair: &mut Pair, packets| {
		let window = quarters(pair.client_conn_mut(client_ch), packets);
		scripts.set(0, false, window);
		ping(pair, client_ch)
	};
	assert_eq!(set(&mut pair, 5), [(5, 3)]);
	assert_eq!(set(&mut pair, 6), []);
	assert_eq!(set(&mut pair, 4), []);
	assert_eq!(set(&mut pair, 7), [(7, 3)]);
	assert_eq!(set(&mut pair, 1), [(2, 3)]);
	assert_eq!(set(&mut pair, 100), [(10, 3)]);
	assert_eq!(set(&mut pair, 9), []);
	assert_eq!(set(&mut pair, 3), [(3, 3)]);
}

/// A move to another address builds a fresh controller in Startup, while the peer still holds
/// the old path's raised thresholds in the shared packet number space: the server asks for an ACK
/// every other packet again, at the new path's packet threshold. A rebinding keeps the
/// controller and the threshold, so its request stands.
#[test]
fn migration_restores_startup_feedback() {
	let _guard = subscribe();
	let scripts = Arc::new(Scripts::default());
	let mut pair = pair_with(|transport| transport.congestion = scripts.clone());
	let (client_ch, server_ch) = pair.connect_with(client_with(|_| {}));
	pair.drive();
	let window = quarters(pair.server_conn_mut(server_ch), 8);
	scripts.set(0, false, window);
	pair.server_conn_mut(server_ch).set_reordering(6);
	pair.server_conn_mut(server_ch).ping();
	assert_eq!(thresholds(&received_ack_frequency(&mut pair, Pair::drive)), [(8, 6)]);

	// The client's port changes: NAT rebinding keeps the path's state
	let port = pair.next_port();
	pair.client.addr = SocketAddr::new(pair.client.addr.ip(), port);
	pair.client_conn_mut(client_ch).ping();
	assert_eq!(thresholds(&received_ack_frequency(&mut pair, Pair::drive)), []);
	assert_eq!(scripts.built(), 1);

	// Its address changes: a new controller starts over
	pair.client.addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();
	assert_eq!(thresholds(&received_ack_frequency(&mut pair, Pair::drive)), [(1, 3)]);
	assert_eq!(scripts.built(), 2);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);

	// Once that one leaves Startup, the request adapts to it
	let window = quarters(pair.server_conn_mut(server_ch), 4);
	scripts.set(1, false, window);
	pair.server_conn_mut(server_ch).ping();
	assert_eq!(thresholds(&received_ack_frequency(&mut pair, Pair::drive)), [(4, 3)]);
}

/// A late ACK that shows the path reorders past the packet threshold raises it, and the
/// Reordering Threshold the peer is asked for with it, so the same reordering again elicits fewer
/// ACKs
#[test]
fn spurious_loss_raises_reordering_threshold() {
	let _guard = subscribe();
	let scripts = Arc::new(Scripts::default());
	let mut pair = pair_with(|_| {});
	// Every packet in flight at once arrives at once, so the reordering takes time to unfold
	pair.latency = Duration::from_millis(10);
	let (client_ch, server_ch) = pair.connect_with(client_with(|transport| transport.congestion = scripts.clone()));
	pair.drive();
	let window = quarters(pair.client_conn_mut(client_ch), 4);
	scripts.set(0, false, window);
	assert_eq!(ping(&mut pair, client_ch), [(4, 3)]);

	// Each round delivers a PING behind five later ones, which the late ACK shows only partly
	// before the loss is declared, so the threshold climbs over two rounds
	let round = |pair: &mut Pair| {
		let before = pair.server_conn_mut(server_ch).stats().frame_tx.acks;
		let lost = pair.client_conn_mut(client_ch).stats().path.lost_packets;
		let sent = thresholds(&sent_ack_frequency(pair, |pair| overtake(pair, client_ch, &[3, 2])));
		let acks = pair.server_conn_mut(server_ch).stats().frame_tx.acks - before;
		let lost = pair.client_conn_mut(client_ch).stats().path.lost_packets - lost;
		(sent, acks, lost)
	};
	assert_eq!(round(&mut pair), (vec![(4, 4)], 4, 1));
	// Asked to wait out deeper reordering, the peer acknowledges the same round less often
	assert_eq!(round(&mut pair), (vec![(4, 6)], 3, 1));
}
