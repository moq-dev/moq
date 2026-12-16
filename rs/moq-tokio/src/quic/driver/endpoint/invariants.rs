use super::*;
use kuic_sock::udp::Transmit;

// A finite, always-ready input, even on a clock that doesn't advance during a poll.
#[derive(Debug)]
struct Burst(Arc<AtomicUsize>);

impl AsyncUdpSocket for Burst {
	fn poll_recv(&self, _: &mut Context<'_>, _: &mut [IoSliceMut<'_>], _: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
		if self.0.load(Ordering::Relaxed) == 0 {
			return Poll::Pending;
		}
		self.0.fetch_sub(1, Ordering::Relaxed);
		Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
	}

	fn try_send(&self, _: &Transmit<'_>) -> io::Result<()> {
		unreachable!()
	}

	fn poll_writable(&self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
		unreachable!()
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		Ok("127.0.0.1:1".parse().unwrap())
	}
}

#[tokio::test(start_paused = true)]
async fn previous_socket_budget_must_reschedule() {
	let slot = Slot::new(Box::new(Burst(Arc::default())));
	let endpoint = EndpointRef::new(
		slot,
		kuic::endpoint::Endpoint::new(Config::default(), true).unwrap(),
		"127.0.0.1:1".parse().unwrap(),
		1200,
		1,
		crate::runtime::Spawner::current(),
		None,
	);
	let mut state = endpoint.state.lock();
	let remaining = Arc::new(AtomicUsize::new(2));
	state.prev_socket = Some(Box::new(Burst(remaining.clone())));
	let limiter = &mut state.recv_state.recv_limiter;
	limiter.start_cycle(|| Instant::ZERO);
	limiter.record_work(1);
	limiter.finish_cycle(|| Instant::ZERO.saturating_add(RECV_TIME_BOUND));
	let again = state
		.drive_recv(&mut Context::from_waker(Waker::noop()), &endpoint.slot)
		.unwrap();
	assert_eq!(remaining.load(Ordering::Relaxed), 1);
	assert!(again, "the previous socket never returned Pending to register a waker");
}

#[test]
fn frozen_measurement_still_yields_to_timers() {
	let mut limiter = WorkLimiter::new(RECV_TIME_BOUND);
	limiter.start_cycle(|| Instant::ZERO);
	limiter.record_work(RECV_TIME_BOUND.as_nanos() as usize);
	assert!(!limiter.allow_work(|| Instant::ZERO));
}

use test_env::schedule::{Scenario, Signal};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
	Drive,
	Expire,
}

impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		let clock = kio::clock::Deadlines::new(Instant::ZERO);
		let _entered = clock.enter();
		let current = Arc::new(AtomicUsize::new(2));
		let previous = Arc::new(AtomicUsize::new(3));
		let endpoint = EndpointRef::new(
			Slot::new(Box::new(Burst(current.clone()))),
			kuic::endpoint::Endpoint::new(Config::default(), true).unwrap(),
			"127.0.0.1:1".parse().unwrap(),
			1200,
			1,
			crate::runtime::Spawner::current(),
			None,
		);
		{
			let mut state = endpoint.state.lock();
			state.prev_socket = Some(Box::new(Burst(previous.clone())));
			// One item exhausts the shared budget. Both sockets must still run.
			let limiter = &mut state.recv_state.recv_limiter;
			limiter.start_cycle(|| Instant::ZERO);
			limiter.record_work(1);
			limiter.finish_cycle(|| Instant::ZERO.saturating_add(RECV_TIME_BOUND));
		}
		let (signal, waker) = Signal::new();
		let timer = Box::pin(kio::clock::sleep(RECV_TIME_BOUND));
		let mut driver = Box::pin(EndpointDriver(endpoint.clone(), Some(timer)));
		let mut expired = false;
		let mut turns = 0usize;
		for event in trace {
			match event {
				Drive => {
					signal.take();
					assert!(driver.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
					turns += 1;
					// Three batches, the poll that registers, and at most one timer wake.
					assert!(turns <= 5);
					assert_eq!(previous.load(Ordering::Relaxed), 3usize.saturating_sub(turns));
					assert_eq!(current.load(Ordering::Relaxed), 2usize.saturating_sub(turns));
					assert_eq!(driver.1.is_none(), expired);
				}
				Expire => {
					clock.advance(Instant::ZERO.saturating_add(RECV_TIME_BOUND));
					expired = true;
				}
			}
		}
		if !expired {
			enabled.push(Expire);
		}
		if turns == 0 || signal.take() {
			enabled.push(Drive);
		}
		turns >= 4 && driver.1.is_none()
	}
}

#[tokio::test(start_paused = true)]
async fn both_sockets_and_a_due_timer_progress_on_budgeted_polls() {
	use Step::*;
	Step::check(
		&[Drive, Expire, Drive, Drive, Drive],
		&[&[Drive, Drive, Drive, Drive, Expire, Drive]],
	);
}

/// Even a forward that fails validation must consume one unit of work.
/// A busy primary socket still gives it a poll in the same turn.
#[tokio::test]
async fn a_forward_wakes_an_idle_endpoint_and_runs_after_the_socket_budget() {
	use crate::quic::driver::forward;
	use std::net::UdpSocket;

	struct Ready(tokio::sync::Notify);
	impl std::task::Wake for Ready {
		fn wake(self: Arc<Self>) {
			self.0.notify_one();
		}
	}

	kio::clock::host_time();
	let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
	let addr = socket.local_addr().unwrap();
	let inspect = socket.try_clone().unwrap();
	let forward = Forward::new(socket, &[1], Default::default(), forward::test_key(&[0; 32]), 1200).unwrap();
	let remaining = Arc::new(AtomicUsize::new(0));
	let endpoint = EndpointRef::new(
		Slot::new(Box::new(Burst(remaining.clone()))),
		kuic::endpoint::Endpoint::new(Config::default(), true).unwrap(),
		"127.0.0.1:1".parse().unwrap(),
		1200,
		1,
		crate::runtime::Spawner::current(),
		Some(forward),
	);
	let ready = Arc::new(Ready(Default::default()));
	let waker = Waker::from(ready.clone());
	let mut driver = Box::pin(EndpointDriver(endpoint.clone(), None));
	assert!(driver.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
	let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
	sender.send_to(&[0], addr).unwrap();
	ready.0.notified().await;
	assert_eq!(inspect.peek_from(&mut [0]).unwrap().0, 1);
	{
		let mut state = endpoint.state.lock();
		let limiter = &mut state.recv_state.recv_limiter;
		limiter.start_cycle(|| Instant::ZERO);
		limiter.record_work(1);
		limiter.finish_cycle(|| Instant::ZERO.saturating_add(RECV_TIME_BOUND));
	}
	remaining.store(2, Ordering::Relaxed);
	assert!(driver.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
	assert_eq!(remaining.load(Ordering::Relaxed), 1);
	assert_eq!(
		inspect.peek_from(&mut [0]).unwrap_err().kind(),
		io::ErrorKind::WouldBlock
	);
}
