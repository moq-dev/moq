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
/// declares it lost, then a second flight the server receives CE-marked, swapping its controller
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
	let (_, ecn, data) = late;
	pair.server.inbound.push_back((pair.time, ecn, data));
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
