use std::net::UdpSocket;

use kuic_sock::udp::Transmit;

use super::*;

/// One expensive receive must not send the next ready batch to the back of the run queue.
#[tokio::test]
async fn drain_ready_batches_before_yielding() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	check_turns(Reply::Batch(clock), IO_LOOP_BOUND / BATCH_SIZE);
}

#[tokio::test]
async fn ignored_receive_errors_respect_work_budget() {
	let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
	let size_error = socket
		.send_to(&vec![0; 65_536], socket.local_addr().unwrap())
		.unwrap_err();
	assert!(is_msg_size_err(&size_error));
	for error in [io::ErrorKind::ConnectionReset.into(), size_error] {
		check_turns(Reply::Error(error), IO_LOOP_BOUND);
	}
}

/// The first turn must yield with one read left. The next drains it and parks.
fn check_turns(reply: Reply, reads: usize) {
	let remaining = Arc::new(AtomicUsize::new(reads + 1));
	let socket = TestSocket::Busy {
		reply,
		remaining: remaining.clone(),
	};
	let endpoint = endpoint(socket);
	let mut driver = std::pin::pin!(EndpointDriver::run(endpoint.inner.clone()));
	for (left, busy) in [(1, true), (0, false)] {
		let woken = Arc::new(Woken::default());
		let waker = Waker::from(woken.clone());
		assert!(driver.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
		assert_eq!(remaining.load(Ordering::Relaxed), left);
		assert_eq!(woken.0.load(Ordering::Relaxed), busy);
	}
}

fn endpoint(socket: TestSocket) -> Endpoint {
	Endpoint {
		inner: EndpointRef::new(
			Slot::new(Box::new(socket)),
			kuic::endpoint::Endpoint::new(Config::default(), true).unwrap(),
			Local {
				addr: "127.0.0.1:0".parse().unwrap(),
				dual_stack: false,
			},
			Config::default().max_udp_payload_size,
			1,
			crate::runtime::Spawner::current(),
			None,
		),
	}
}

#[derive(Debug)]
enum Reply {
	Batch(kio::clock::Installed),
	Error(io::Error),
}

#[derive(Debug)]
enum TestSocket {
	Panic,
	Idle,
	Busy { reply: Reply, remaining: Arc<AtomicUsize> },
}

impl AsyncUdpSocket for TestSocket {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		_: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		let (reply, remaining) = match self {
			Self::Idle => return Poll::Pending,
			Self::Panic => panic!("receive panic"),
			Self::Busy { reply, remaining } => (reply, remaining),
		};
		if remaining.load(Ordering::Relaxed) == 0 {
			return Poll::Pending;
		}
		// Like Tokio UDP, charge even a read that the driver ignores. Reaching the
		// shared cooperative limit would starve the control channel on every turn.
		std::task::ready!(tokio::task::coop::poll_proceed(cx)).made_progress();
		remaining.fetch_sub(1, Ordering::Relaxed);
		Poll::Ready(match reply {
			Reply::Batch(clock) => {
				clock.advance(Duration::from_micros(100)).unwrap();
				Ok(meta.len())
			}
			Reply::Error(error) => Err(match error.raw_os_error() {
				Some(code) => io::Error::from_raw_os_error(code),
				None => error.kind().into(),
			}),
		})
	}

	fn try_send(&self, _: &Transmit<'_>) -> io::Result<()> {
		unreachable!()
	}

	fn poll_writable(&self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
		unreachable!()
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		Ok("127.0.0.1:0".parse().unwrap())
	}
}

#[derive(Default)]
struct Woken(std::sync::atomic::AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

/// Closes the endpoint on drop without awaiting it, as `Listener::drop` does
struct CloseOnDrop(Endpoint);

impl Drop for CloseOnDrop {
	fn drop(&mut self) {
		drop(self.0.close(VarInt::from_u32(0), "server shutdown"));
	}
}

/// A driver that panics still wakes its waiters as it unwinds. A waiter's accept then panics
/// on the poisoned state, and the listener that unwinding drops closes the endpoint without a
/// second panic, which would abort the process past any `catch_unwind`.
#[test]
fn endpoint_driver_panic_does_not_abort() {
	let endpoint = endpoint(TestSocket::Panic);
	let woken = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(Waker::from(woken.clone()));
	assert!(endpoint.poll_accept(&waiter).is_pending());

	let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		// Owned inside the catch, so it drops while unwinding.
		let mut driver = std::pin::pin!(EndpointDriver::run(endpoint.inner.clone()));
		let _ = driver.as_mut().poll(&mut Context::from_waker(Waker::noop()));
	}))
	.unwrap_err();
	assert_eq!(panic.downcast_ref::<&str>(), Some(&"receive panic"));

	assert!(woken.0.load(Ordering::Relaxed));
	let listener = CloseOnDrop(endpoint.clone());
	std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
		let _ = listener.0.poll_accept(&waiter);
	}))
	.expect_err("accepting on a poisoned endpoint panics");
	drop(endpoint);
}

/// The last handle dropping wakes a driver parked on an endpoint another holder's panic
/// poisoned, so it ends and releases the socket instead of keeping it bound.
#[test]
fn last_handle_wakes_driver_on_poisoned_endpoint() {
	let endpoint = endpoint(TestSocket::Idle);
	let woken = Arc::new(Woken::default());
	let mut driver = std::pin::pin!(EndpointDriver::run(endpoint.inner.clone()));
	assert!(
		driver
			.as_mut()
			.poll(&mut Context::from_waker(&Waker::from(woken.clone())))
			.is_pending()
	);

	std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let _state = endpoint.inner.state.lock();
		panic!("holder panic");
	}))
	.unwrap_err();
	assert!(!woken.0.load(Ordering::Relaxed));

	drop(endpoint);
	assert!(woken.0.load(Ordering::Relaxed));
}
