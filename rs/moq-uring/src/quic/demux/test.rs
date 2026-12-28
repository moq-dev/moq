use std::sync::atomic::{AtomicUsize, Ordering};

use kuic_sock::demux::Socket as _;

use super::*;

fn remote(port: u16) -> SocketAddr {
	SocketAddr::from(([192, 0, 2, 1], port))
}

fn bound() -> udp::Bound {
	std::net::UdpSocket::bind("127.0.0.1:0").expect("bind").into()
}

/// Counts its wakes.
#[derive(Default)]
struct Wakes(AtomicUsize);

impl std::task::Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::Relaxed);
	}
}

fn waiter() -> (kio::Waiter, Arc<Wakes>) {
	let wakes = Arc::<Wakes>::default();
	(kio::Waiter::new(wakes.clone().into()), wakes)
}

/// Answers queue for a worker that has not started, up to one destination's share, whose
/// next waits without holding up another destination's.
#[test]
fn answers_wait_for_their_worker() {
	let port = Port::new(&Demux::default(), &bound()).unwrap();
	let outbox = &port.0.outbox;
	let (waiter, wakes) = waiter();
	let big = [0x80; MAX_ANSWER];
	let mut queued = 0;
	while outbox.poll_send(&waiter, &Transmit::new(remote(1), &big)).is_ready() {
		queued += big.len();
		assert!(queued <= CAPACITY / 8, "one destination passed its share");
	}
	assert!(queued > 0);
	assert!(outbox.poll_send(&waiter, &Transmit::new(remote(2), &big)).is_ready());

	// Queueing more wakes nobody short of room; the worker taking some does.
	assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
	let Poll::Ready(Some(batch)) = outbox.poll_take(&kio::Waiter::noop()) else {
		panic!("answers wait");
	};
	assert_eq!(batch.front().map(|answer| answer.to), Some(remote(1)));
	assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
}

/// Once full, an outbox takes nothing until it has drained to half, then tells every sender
/// at once: waking them all for each batch would cost more than the sends.
#[test]
fn a_full_outbox_drains_to_half_before_taking_more() {
	let port = Port::new(&Demux::default(), &bound()).unwrap();
	let outbox = &port.0.outbox;
	let queued = || match &*outbox.0.lock().unwrap() {
		State::Open(waiting) => waiting.queue.cost(),
		State::Released => panic!("released"),
	};
	let (waiter, wakes) = waiter();
	let datagram = [0x80; 1200];
	let mut destinations = (1..).map(remote);
	while outbox
		.poll_send(&waiter, &Transmit::new(destinations.next().unwrap(), &datagram))
		.is_ready()
	{}
	while queued() > CAPACITY / 2 {
		assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
		let to = destinations.next().unwrap();
		assert!(
			outbox
				.poll_send(&kio::Waiter::noop(), &Transmit::new(to, &datagram))
				.is_pending()
		);
		assert!(matches!(
			outbox.poll_take(&kio::Waiter::noop()),
			Poll::Ready(Some(batch)) if batch.len() == udp::ANSWERS_MAX
		));
	}
	assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
	let to = destinations.next().unwrap();
	assert!(outbox.poll_send(&waiter, &Transmit::new(to, &datagram)).is_ready());
}

/// However many destinations are owed answers, a worker holds a bounded number of bytes.
#[test]
fn the_outbox_is_bounded() {
	let port = Port::new(&Demux::default(), &bound()).unwrap();
	let mut queued = 0;
	for destination in 1..u16::MAX {
		if port
			.0
			.outbox
			.poll_send(&kio::Waiter::noop(), &Transmit::new(remote(destination), &[0x80; 1200]))
			.is_pending()
		{
			break;
		}
		queued += 1200;
	}
	assert!(queued <= CAPACITY);
	assert!(queued >= CAPACITY / 2, "{queued}");
}

/// A port released, by its last clone dropping unserved, wakes and loses what waits on it.
#[test]
fn a_released_port_loses_its_answers() {
	let demux = Demux::default();
	let webrtc = demux.webrtc();
	let port = Port::new(&demux, &bound()).unwrap();
	let local = port.0.local;
	assert_eq!(webrtc.local_addr(), Some(local));
	assert_eq!(demux.srt().map(|srt| srt.local_addr()), Some(local));

	let big = [0x80; MAX_ANSWER];
	let (waiter, wakes) = waiter();
	while webrtc.poll_send(&waiter, &Transmit::new(remote(1), &big)).is_ready() {}
	let clone = port.clone();
	drop(port);
	assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
	drop(clone);
	assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
	assert!(matches!(
		webrtc.poll_send(&waiter, &Transmit::new(remote(1), &big)),
		Poll::Ready(Ok(()))
	));
	assert_eq!(webrtc.local_addr(), None);
	assert!(demux.srt().is_none());
}

/// A transmit no datagram could carry is refused, rather than waiting for room it never has.
#[test]
fn an_impossible_answer_is_refused() {
	let port = Port::new(&Demux::default(), &bound()).unwrap();
	let mut pinned = Transmit::new(remote(1), &[1]);
	pinned.interface_index = Some(1);
	assert!(matches!(
		port.0.outbox.poll_send(&kio::Waiter::noop(), &pinned),
		Poll::Ready(Err(err)) if err.kind() == io::ErrorKind::Unsupported
	));
	let send = |contents: &[u8], segment_size| {
		let mut transmit = Transmit::new(remote(1), contents);
		transmit.segment_size = segment_size;
		let Poll::Ready(sent) = port.0.outbox.poll_send(&kio::Waiter::noop(), &transmit) else {
			panic!("an empty outbox has room");
		};
		sent.map_err(|err| err.kind())
	};
	let refused = Err(io::ErrorKind::InvalidInput);
	assert_eq!(send(&[], None), refused);
	assert_eq!(send(&[0; MAX_ANSWER + 1], None), refused);
	assert_eq!(send(&[0; 10], Some(0)), refused);
	assert_eq!(send(&[0; 65], Some(1)), refused);
	assert_eq!(send(&[0; 64], Some(1)), Ok(()));
	assert_eq!(send(&[0; 10], Some(1200)), Ok(()));
}
