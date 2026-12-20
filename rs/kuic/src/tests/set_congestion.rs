//! Swapping a live connection's congestion controller (`Connection::set_congestion`): the new one
//! hears only of packets it saw sent, starts from what the path measured, and later paths build
//! from it, on both routes

use std::num::NonZeroU8;

use super::*;

/// What one controller heard, by the send times of the packets each callback named
#[derive(Default)]
struct Log {
	init: Option<congestion::Init>,
	sent: Vec<Instant>,
	acked: Vec<Instant>,
	lost: Vec<Instant>,
	ce: Vec<Instant>,
	spurious: u32,
	/// Whether any loss it heard was persistent congestion
	persistent: bool,
	/// The inflight it reports a probe may fill, which the test sets
	probe_inflight: Option<u64>,
}

#[derive(Clone)]
struct Recorder(Arc<Mutex<Log>>);

impl Controller for Recorder {
	fn on_sent(&mut self, sent: congestion::Sent, _packet: &mut congestion::Packet) {
		self.0.lock().unwrap().sent.push(sent.now);
	}

	fn on_ack(&mut self, ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {
		let mut log = self.0.lock().unwrap();
		log.acked.extend(ack.packets.iter().map(|acked| acked.sent));
	}

	fn on_loss(&mut self, loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {
		let mut log = self.0.lock().unwrap();
		log.lost.extend(loss.packets.iter().map(|lost| lost.sent));
		log.persistent |= loss.persistent;
	}

	fn on_ce(&mut self, ce: congestion::Ce) {
		self.0.lock().unwrap().ce.push(ce.sent);
	}

	fn on_spurious_loss(&mut self) {
		self.0.lock().unwrap().spurious += 1;
	}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		u64::MAX / 2
	}

	fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
		None
	}

	fn metrics(&self) -> congestion::Metrics {
		let mut metrics = congestion::Metrics::new(self.window());
		metrics.probe_inflight = self.0.lock().unwrap().probe_inflight;
		metrics
	}

	fn probes(&self) -> bool {
		self.0.lock().unwrap().probe_inflight.is_some()
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

/// Gives every controller it builds a log of its own, in build order
#[derive(Default)]
struct Recorders(Mutex<Vec<Arc<Mutex<Log>>>>);

impl Recorders {
	fn built(&self) -> usize {
		self.0.lock().unwrap().len()
	}

	fn log(&self, index: usize) -> Arc<Mutex<Log>> {
		self.0.lock().unwrap()[index].clone()
	}
}

impl Factory for Recorders {
	fn build(self: Arc<Self>, init: congestion::Init) -> Box<dyn Controller> {
		let log = Arc::new(Mutex::new(Log {
			init: Some(init),
			..Log::default()
		}));
		self.0.lock().unwrap().push(log.clone());
		Box::new(Recorder(log))
	}
}

/// A pair whose ends build controllers from `congestion`, connected over one path or, with
/// `many`, having negotiated multipath
fn connected(many: bool, congestion: Arc<dyn Factory + Send + Sync>) -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut server = server_config();
	let mut client = client_config();
	for transport in [&mut server.transport, &mut client.transport] {
		transport.congestion = congestion.clone();
		match many {
			true => transport.max_paths = NonZeroU8::new(2),
			false => one_path(transport),
		}
	}
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = Duration::from_millis(10);
	let (client_ch, server_ch) = pair.connect_with(client);
	assert_eq!(pair.client_conn_mut(client_ch).is_many(), many);
	(pair, client_ch, server_ch)
}

/// The client sends a flight whose second packet the server receives late, so the client
/// declares it lost, then a second flight the server receives CE-marked, as it does the late packet, swapping its controller
/// after that when `swap` is set, and then hears the late packet acknowledged, a spurious loss.
/// Returns the controller that ran the client's path afterwards, when each flight was sent, and
/// the RTT at the swap.
fn flights_then_feedback(many: bool, swap: bool) -> (Arc<Mutex<Log>>, [Instant; 2], Duration) {
	let _guard = subscribe();
	let old = Arc::new(Recorders::default());
	let (mut pair, client_ch, _) = connected(many, old.clone());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	pair.client_send(client_ch, s)
		.write(&mut &[0xab; 16 * 1024][..])
		.unwrap();
	let first = pair.time;
	pair.drive_client();
	assert!(pair.server.inbound.len() > 4, "a flight of several packets");
	let late = pair.server.inbound.remove(1).expect("queued above");
	let lost = |pair: &mut Pair| pair.client_conn_mut(client_ch).stats().path.lost_packets;
	while lost(&mut pair) == 0 {
		assert!(pair.step(), "the client declares the late packet lost");
	}

	pair.client_send(client_ch, s)
		.write(&mut &[0xcd; 16 * 1024][..])
		.unwrap();
	let second = pair.time;
	pair.drive_client();
	assert!(pair.server.inbound.len() > 4, "a flight of several packets");
	for (_, ecn, _) in pair.server.inbound.iter_mut() {
		*ecn = Some(EcnCodepoint::Ce);
	}

	pair.time = pair.time.saturating_add(Duration::from_millis(1));
	let rtt = pair.client_conn_mut(client_ch).rtt();
	let new = Arc::new(Recorders::default());
	if swap {
		let now = pair.time;
		pair.client_conn_mut(client_ch).set_congestion(now, new.clone());
	}
	// Arriving marked a round trip after the rest, its mark reaches the peer's count only with its
	// own late ACK, before the client forgets the loss.
	let (_, _, data) = late;
	let at = pair.time.saturating_add(rtt);
	pair.server.inbound.push_back((at, Some(EcnCodepoint::Ce), data));
	// Something for whichever controller runs the path now to send
	pair.client_send(client_ch, s).write(&mut &[0xef; 1024][..]).unwrap();
	pair.drive();

	let log = match swap {
		true => {
			assert_eq!(new.built(), 1, "the swap builds the client's one controller");
			new.log(0)
		}
		// The client builds its controller before the server does.
		false => old.log(0),
	};
	(log, [first, second], rtt)
}

/// Without a swap, the flights' acknowledgements, loss, CE marks, and spurious loss all reach the
/// controller that sent them, so the swapped case below hears none of them for want of their
/// reaching it, not of their happening.
#[test]
fn feedback_reaches_the_controller_that_sent() {
	for many in [false, true] {
		let (log, [first, second], _) = flights_then_feedback(many, false);
		let log = log.lock().unwrap();
		assert!(log.lost.contains(&first), "many={many}: hears the first flight's loss");
		assert!(
			log.acked.contains(&second),
			"many={many}: hears the second flight acknowledged"
		);
		assert!(
			log.ce.contains(&second),
			"many={many}: hears the second flight's CE marks"
		);
		assert!(log.spurious > 0, "many={many}: hears the loss was spurious");
	}
}

/// A controller swapped in while a flight is in flight, after an earlier loss, hears none of their
/// acknowledgements, losses, CE marks, or spurious losses, only those of what it sent, and starts
/// from the RTT the path measured rather than the configured initial one.
#[test]
fn swapped_controller_hears_only_its_own_packets() {
	for many in [false, true] {
		let (log, [_, flight], rtt) = flights_then_feedback(many, true);
		let log = log.lock().unwrap();
		let init = log.init.expect("recorded at build");
		assert_eq!(init.rtt, rtt, "many={many}: starts from the measured RTT");
		assert_ne!(rtt, transport::Config::default().initial_rtt);

		assert!(log.sent.iter().all(|&sent| sent > flight));
		assert!(!log.acked.is_empty(), "many={many}: drives the path from the swap");
		for heard in [&log.acked, &log.lost, &log.ce] {
			assert!(
				heard.iter().all(|&sent| sent > flight),
				"many={many}: heard of a packet sent before it was built: {heard:?}"
			);
		}
		// Only the flights before it were marked.
		assert!(log.ce.is_empty(), "many={many}: heard CE marks: {:?}", log.ce);
		assert_eq!(log.spurious, 0, "many={many}: undoes no loss it never heard");
	}
}

/// After a swap the connection reports the new controller's probing, and a migration to another
/// address builds that path's controller from the swapped-in factory.
#[test]
fn migration_after_swap_builds_from_the_new_factory() {
	let _guard = subscribe();
	for many in [false, true] {
		// BBR3 probes for bandwidth; the recorder never does.
		let (mut pair, client_ch, server_ch) = connected(many, Arc::new(congestion::bbr3::Config::default()));
		assert!(pair.server_conn_mut(server_ch).bandwidth_probes());

		let new = Arc::new(Recorders::default());
		let now = pair.time;
		pair.server_conn_mut(server_ch).set_congestion(now, new.clone());
		assert_eq!(new.built(), 1, "many={many}: one path, one controller");
		assert!(
			!pair.server_conn_mut(server_ch).bandwidth_probes(),
			"many={many}: reports the swapped-in controller's probing"
		);

		// Another address, not just a port, so the server starts the path afresh.
		pair.client.addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
		pair.client_conn_mut(client_ch).ping();
		pair.drive();
		assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
		assert_eq!(
			new.built(),
			2,
			"many={many}: the new address builds from the new factory"
		);
		let migrated = new.log(1);
		assert!(
			!migrated.lock().unwrap().sent.is_empty(),
			"many={many}: the migrated path's controller runs it"
		);
	}
}

/// A controller swapped in while a flight is in flight hears the CE marks on what it sent once
/// that flight is acknowledged unmarked: the old flight bounds the marks that may be the old
/// controller's only until it is acknowledged.
#[test]
fn swapped_controller_hears_its_own_ce_marks_after_the_old_flight() {
	for many in [false, true] {
		let _guard = subscribe();
		let (mut pair, client_ch, _) = connected(many, Arc::new(Recorders::default()));
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		pair.client_send(client_ch, s)
			.write(&mut &[0xab; 16 * 1024][..])
			.unwrap();
		pair.drive_client();
		assert!(
			pair.server.inbound.len() > 4,
			"many={many}: a flight of several packets"
		);

		let new = Arc::new(Recorders::default());
		let now = pair.time;
		pair.client_conn_mut(client_ch).set_congestion(now, new.clone());
		pair.drive();
		assert!(new.log(0).lock().unwrap().ce.is_empty());

		pair.congestion_experienced = true;
		let marked = pair.time;
		pair.client_send(client_ch, s).write(&mut &[0xcd; 1024][..]).unwrap();
		pair.drive();
		let log = new.log(0);
		let log = log.lock().unwrap();
		assert!(
			log.ce.iter().any(|&sent| sent >= marked),
			"many={many}: hears the marks on the packet it sent"
		);
	}
}

/// The client loses a flight, then sends again past the persistent-congestion period and loses
/// all but the last packet, whose ACK declares both flights lost, swapping its controller between
/// the flights when `swap` is set. Returns the controller running the client's path at the end.
fn blackout_spanning(many: bool, swap: bool) -> Arc<Mutex<Log>> {
	let _guard = subscribe();
	let old = Arc::new(Recorders::default());
	let (mut pair, client_ch, _) = connected(many, old.clone());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s)
		.write(&mut &[0xab; 4 * 1024][..])
		.unwrap();
	pair.drive_client();
	assert!(!pair.server.inbound.is_empty());
	pair.server.inbound.clear();

	let new = Arc::new(Recorders::default());
	if swap {
		let now = pair.time;
		pair.client_conn_mut(client_ch).set_congestion(now, new.clone());
	}
	// Far past the period: three PTOs of a 20 ms round trip
	pair.time = pair.time.saturating_add(Duration::from_secs(2));
	pair.client_send(client_ch, s)
		.write(&mut &[0xcd; 16 * 1024][..])
		.unwrap();
	pair.drive_client();
	let last = pair.server.inbound.pop_back().expect("the second flight");
	assert!(pair.server.inbound.len() > 4, "a flight of several packets");
	pair.server.inbound.clear();
	pair.server.inbound.push_back(last);
	pair.drive();

	match swap {
		true => new.log(0),
		false => old.log(0),
	}
}

/// Persistent congestion that began before a swap is no verdict on the controller swapped in,
/// which hears only of the losses of what it sent; without the swap, the same blackout is
/// persistent congestion to the controller that saw it all.
#[test]
fn swapped_controller_hears_no_persistent_congestion_from_before() {
	for many in [false, true] {
		let log = blackout_spanning(many, false);
		assert!(
			log.lock().unwrap().persistent,
			"many={many}: the blackout is persistent"
		);

		let log = blackout_spanning(many, true);
		let log = log.lock().unwrap();
		assert!(!log.lost.is_empty(), "many={many}: hears its own losses");
		assert!(!log.persistent, "many={many}: hears no persistence it never saw begin");
	}
}

/// A swap during a bandwidth-probe attempt starts the probe over: the attempt judged the old
/// controller, so the new one probing later is no miss to sit out.
#[test]
fn swap_restarts_the_bandwidth_probe() {
	for many in [false, true] {
		let _guard = subscribe();
		let old = Arc::new(Recorders::default());
		let (mut pair, client_ch, _) = connected(many, old.clone());
		old.log(0).lock().unwrap().probe_inflight = Some(u64::MAX / 4);
		pair.client_conn_mut(client_ch).set_probe_target(100_000_000);
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		let probes = |pair: &mut Pair| pair.client_conn_mut(client_ch).stats().path.sent_bandwidth_probes;
		pair.client_send(client_ch, s)
			.write(&mut &[0xab; 16 * 1024][..])
			.unwrap();
		pair.drive_client();
		assert!(probes(&mut pair) > 0, "many={many}: an attempt begins");

		// The new controller isn't probing yet when the next transmit judges the probe.
		let new = Arc::new(Recorders::default());
		let now = pair.time;
		pair.client_conn_mut(client_ch).set_congestion(now, new.clone());
		pair.client_send(client_ch, s).write(&mut &[0xcd; 1024][..]).unwrap();
		pair.drive_client();
		let before = probes(&mut pair);

		new.log(0).lock().unwrap().probe_inflight = Some(u64::MAX / 4);
		pair.time = pair.time.saturating_add(Duration::from_millis(1));
		pair.client_send(client_ch, s).write(&mut &[0xef; 1024][..]).unwrap();
		pair.drive_client();
		assert!(
			probes(&mut pair) > before,
			"many={many}: probes as soon as the new controller does"
		);
	}
}

/// A probe sitting out after a miss wakes the connection when it ends, though nothing else is
/// due then, and stops naming the instant once handled
#[test]
fn a_probe_sitting_out_wakes_the_connection() {
	for many in [false, true] {
		let (mut pair, client_ch, _) = connected(many, Arc::new(Recorders::default()));
		let now = pair.time;
		let conn = pair.client_conn_mut(client_ch);
		let resume = now.saturating_add(Duration::from_micros(1));
		assert!(conn.poll_timeout().is_some_and(|at| at > resume), "many={many}");
		conn.sit_out_bandwidth_probe(resume);
		assert_eq!(conn.poll_timeout(), Some(resume), "many={many}");
		conn.handle_timeout(resume);
		assert!(conn.poll_timeout().is_some_and(|at| at > resume), "many={many}");
	}
}
