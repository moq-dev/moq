use std::task::Waker;

use super::*;

#[test]
fn non_would_block_send_errors_are_logged_and_ignored() {
	let slot = Slot::new(Box::new(TestSocket(|| io::ErrorKind::PermissionDenied.into())));
	let mut cx = Context::from_waker(Waker::noop());

	let result = slot.poll_send(&transmit(), Payload::Data, &mut cx);

	assert!(matches!(result, Poll::Ready(Ok(()))));
	assert!(slot.last_send_error.lock().unwrap().is_some());
	assert_eq!(slot.metrics.tx_oversized(), 0);
}

#[test]
fn unreachable_send_errors_are_returned() {
	let slot = Slot::new(Box::new(TestSocket(|| io::ErrorKind::NetworkUnreachable.into())));
	let mut cx = Context::from_waker(Waker::noop());

	let result = slot.poll_send(&transmit(), Payload::Data, &mut cx);

	assert!(
		matches!(result, Poll::Ready(Err(ref e)) if e.kind() == io::ErrorKind::NetworkUnreachable),
		"{result:?}"
	);
}

#[test]
fn a_buffered_probe_cannot_leave_on_a_fragmenting_socket() {
	let slot = Slot::new(Box::new(TestSocket(|| unreachable!("sent a stale probe"))));
	let mut cx = Context::from_waker(Waker::noop());
	assert!(matches!(
		slot.poll_send(&transmit(), Payload::MtuProbe, &mut cx),
		Poll::Ready(Ok(()))
	));
}

/// A send the route refuses as too large is news unless it was an MTU probe, which PLPMTUD
/// expects to lose on a path that cannot carry it.
#[cfg(unix)]
#[test]
fn only_an_mtu_probe_may_be_too_large_quietly() {
	let oversized = || io::Error::from_raw_os_error(libc::EMSGSIZE);
	let mut cx = Context::from_waker(Waker::noop());

	let slot = Slot::new(Box::new(TestSocket(oversized)));
	let result = slot.poll_send(&transmit(), Payload::Data, &mut cx);
	assert!(matches!(result, Poll::Ready(Ok(()))), "{result:?}");
	assert!(
		slot.last_send_error.lock().unwrap().is_some(),
		"an oversized packet must be logged"
	);
	assert_eq!(slot.metrics.tx_oversized(), 1);

	// The warning is throttled, but even the short final segment counts.
	let train = Transmit {
		contents: &[0; 2500],
		segment_size: Some(1200),
		..transmit()
	};
	assert!(matches!(
		slot.poll_send(&train, Payload::Data, &mut cx),
		Poll::Ready(Ok(()))
	));
	assert_eq!(slot.metrics.tx_oversized(), 4);

	let slot = Slot::new(Box::new(TestSocket(oversized)));
	slot.send_failed(oversized(), &transmit(), Payload::MtuProbe).unwrap();
	assert!(
		slot.last_send_error.lock().unwrap().is_none(),
		"a lost MTU probe is expected"
	);
	assert_eq!(slot.metrics.tx_oversized(), 0);
}

#[cfg(unix)]
#[test]
fn oversized_send_with_zero_segment_size_counts_one_datagram() {
	let slot = Slot::new(Box::new(TestSocket(|| io::Error::from_raw_os_error(libc::EMSGSIZE))));
	let mut cx = Context::from_waker(Waker::noop());
	let packet = Transmit {
		segment_size: Some(0),
		..transmit()
	};
	assert!(matches!(
		slot.poll_send(&packet, Payload::Data, &mut cx),
		Poll::Ready(Ok(()))
	));
	assert_eq!(slot.metrics.tx_oversized(), 1);
}

#[test]
fn a_released_slot_loses_sends() {
	let slot = Slot::new(Box::new(TestSocket(|| io::ErrorKind::NetworkUnreachable.into())));
	slot.release();
	let mut cx = Context::from_waker(Waker::noop());

	assert!(matches!(
		slot.poll_send(&transmit(), Payload::Data, &mut cx),
		Poll::Ready(Ok(()))
	));
}

fn transmit() -> Transmit<'static> {
	Transmit {
		destination: SocketAddr::from(([127, 0, 0, 1], 4433)),
		ecn: None,
		contents: &[],
		segment_size: None,
		src_ip: None,
	}
}

#[derive(Debug)]
struct TestSocket(fn() -> io::Error);

impl AsyncUdpSocket for TestSocket {
	fn poll_recv(
		&self,
		_cx: &mut Context<'_>,
		_bufs: &mut [IoSliceMut<'_>],
		_meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		Poll::Pending
	}

	fn try_send(&self, _transmit: &Transmit<'_>) -> io::Result<()> {
		Err(self.0())
	}

	fn poll_writable(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		Ok(SocketAddr::from(([127, 0, 0, 1], 0)))
	}
}

/// Only a lone datagram past the confirmed MTU is a probe: a GSO train outgrows it in total
/// while each of its datagrams still fits.
#[test]
fn a_probe_is_a_lone_datagram_past_the_mtu() {
	let transmit = |size, segment_size| kuic::Transmit {
		remote: SocketAddr::from(([127, 0, 0, 1], 4433)),
		ecn: None,
		size,
		segment_size,
		local_ip: None,
	};

	assert_eq!(Payload::of(&transmit(1200, None), 1200), Payload::Data);
	assert_eq!(Payload::of(&transmit(1201, None), 1200), Payload::MtuProbe);
	assert_eq!(Payload::of(&transmit(12_000, Some(1200)), 1200), Payload::Data);
}

/// Simulate a full send buffer until a real loopback packet makes the socket readable.
/// The dedicated reactor must wake a connection on the caller's worker pool.
#[derive(Debug)]
struct Backpressure {
	socket: Box<dyn AsyncUdpSocket>,
	writable: std::sync::atomic::AtomicBool,
}

impl AsyncUdpSocket for Backpressure {
	fn poll_recv(&self, _: &mut Context<'_>, _: &mut [IoSliceMut<'_>], _: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
		unreachable!()
	}
	fn try_send(&self, _: &Transmit<'_>) -> io::Result<()> {
		if self.writable.load(std::sync::atomic::Ordering::Acquire) {
			Ok(())
		} else {
			Err(io::ErrorKind::WouldBlock.into())
		}
	}
	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		ready!(
			self.socket
				.poll_recv(cx, &mut [IoSliceMut::new(&mut [0; 8])], &mut [RecvMeta::default()])
		)?;
		self.writable.store(true, std::sync::atomic::Ordering::Release);
		Poll::Ready(Ok(()))
	}
	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.socket.local_addr()
	}
}

#[test]
fn blocked_senders_wake_across_runtimes() {
	use std::net::UdpSocket;
	let caller = ::tokio::runtime::Builder::new_multi_thread()
		.worker_threads(1)
		.enable_all()
		.build()
		.unwrap();
	let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
	socket.set_nonblocking(true).unwrap();
	let addr = socket.local_addr().unwrap();
	let socket = caller.block_on(async {
		use crate::runtime::Spawner;
		assert!(matches!(Spawner::current().quic_io().unwrap(), Spawner::Tokio(io) if io.id() != caller.handle().id()));
		wrap_udp_socket(socket).unwrap()
	});
	let slot = Slot::new(Box::new(Backpressure {
		socket,
		writable: false.into(),
	}));
	caller.block_on(async {
		let mut trigger = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
		std::future::poll_fn(|cx| {
			let result = slot.poll_send(&transmit(), Payload::Data, cx);
			if let Some(sender) = trigger.take() {
				assert!(result.is_pending(), "{result:?}");
				sender.send_to(b"ready", addr).unwrap();
			}
			result
		})
		.await
		.unwrap()
	});
}
