use super::*;
use crate::worker::Route;
use test_env::schedule::{Scenario, Signal};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
	Send(usize),
	Cancel,
	More(bool),
	End,
}

// No submission queue. Every CQE here belongs to this private slab.
impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		let config = Config {
			tx_buffers_max: 1,
			tx_buffer_len: 2,
			..Default::default()
		};
		let mut tx = Tx {
			bufs: vec![],
			free: vec![],
			waiters: Default::default(),
			stalled: false,
			answers: 0,
			error: None,
		};
		let metrics = std::sync::Arc::<Counters>::default();
		assert!(grow_tx(&mut tx, &config, &metrics));
		let id = tx.free.pop().unwrap();
		tx.bufs[0].data.extend([1, 2]);
		let ptr = tx.bufs[0].data.as_ptr();
		let (signal, waker) = Signal::new();
		let waiter = kio::Waiter::new(waker);
		waiter.register(&mut tx.waiters);
		metrics.tx_pool_in_use_bytes.add(2);
		let sock = Rc::new(SockShared {
			io: RefCell::new(Some(bind())),
			owner: Owner::detached(),
			shard: None,
			metrics,
			config,
			gso: Cell::new(false),
			lost_logged: Cell::new(None),
			recv_warnings: RecvWarnings::default(),
			closed: Cell::new(true),
			rx: RefCell::new(empty_rx()),
			tx: RefCell::new(tx),
		});
		let weak = Rc::downgrade(&sock);
		let mut ops = slab::Slab::new();
		let recv = ops.insert(Op::Recv {
			sock: sock.clone(),
			one: None,
		});
		let cancel = ops.insert(Op::Cancel);
		let sends = [(); 2].map(|_| {
			sock.stage_tx(id);
			ops.insert(Op::Send(SendOp {
				sock: sock.clone(),
				id,
				expect: 1,
				to: sock.local_addr().unwrap(),
				train: None,
				resent: false,
				payload: Payload::Data,
			}))
		});
		drop(sock);
		let mut outstanding = 2;
		let mut armed = true;
		for step in trace {
			let key = match *step {
				Send(i) => sends[i],
				Cancel => cancel,
				More(_) | End => recv,
			};
			// Linux UAPI IORING_CQE_F_MORE.
			let flags = if matches!(step, More(_)) { 1 << 1 } else { 0 };
			let cqe = Cqe {
				user_data: key as u64,
				result: match step {
					End => -libc::ECANCELED,
					More(true) => -libc::ECONNRESET,
					_ => 1,
				},
				flags,
			};
			match (step, Route::take(&mut ops, cqe).unwrap()) {
				(Send(_), Route::Done(Op::Send(op))) => {
					drop(op);
					outstanding -= 1;
				}
				(Cancel, Route::Done(Op::Cancel)) | (More(_), Route::Live(_)) => {}
				(End, Route::Done(Op::Recv { .. })) => armed = false,
				_ => panic!("misrouted {step:?}"),
			}
			assert_eq!(ops.contains(recv), armed);
			// Even immediately reusing a retired key must not alias a live op.
			let probe = ops.insert(Op::Cancel);
			assert!(!armed || probe != recv);
			ops.remove(probe);
			assert_eq!(weak.strong_count(), outstanding + usize::from(armed));
			if let Some(sock) = weak.upgrade() {
				let tx = sock.tx.borrow();
				assert_eq!(tx.bufs[0].data.as_ptr(), ptr);
				assert_eq!(tx.free.len(), usize::from(outstanding == 0));
			}
		}
		for event in [Send(0), Send(1), Cancel, End, More(true), More(false)] {
			if !trace.contains(&event)
				&& (!matches!(event, More(_)) || armed && !trace.iter().any(|e| matches!(e, More(_))))
			{
				enabled.push(event);
			}
		}
		assert_eq!(signal.take(), outstanding == 0);
		ops.is_empty() && weak.upgrade().is_none()
	}
}

#[test]
fn cancel_and_partial_sends_preserve_outstanding_owners() {
	use Step::*;
	Step::check(
		&[Cancel, More(true), Send(0), End, Send(1)],
		&[&[End, Cancel, Send(1), Send(0)]],
	);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Lease {
	Grow,
	Release,
	Complete,
}

impl Scenario for Lease {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Lease::*;
		let config = Config {
			rx_buffers_max: 2,
			rx_buffer_len: 32,
			..Default::default()
		};
		let mut rx = empty_rx();
		let metrics = Counters::default();
		rx.ring.as_mut().unwrap().tail = u16::MAX - 1;
		assert!(grow_rx(&mut rx, &config, &metrics));
		let data = rx.bufs[0].data.as_ptr();
		rx.bufs[0].outstanding = 1;
		let mut complete = false;
		let mut released = false;
		let mut returned = false;
		for step in trace {
			match step {
				Grow => assert!(grow_rx(&mut rx, &config, &metrics)),
				Release => {
					rx.bufs[0].outstanding -= 1;
					released = true;
				}
				Complete => {
					rx.bufs[0].kernel_done = true;
					complete = true;
				}
			}
			assert_eq!(rx.bufs[0].data.as_ptr(), data);
			let recycled = recycle_if_idle(&mut rx, 0);
			assert_eq!(recycled, complete && released && !returned);
			returned |= recycled;
			assert_eq!(
				rx.ring.as_ref().unwrap().tail,
				(u16::MAX - 1).wrapping_add(rx.bufs.len() as u16 + u16::from(returned))
			);
		}
		for event in [Grow, Release, Complete] {
			if !trace.contains(&event) {
				enabled.push(event);
			}
		}
		returned
	}
}

#[test]
fn pool_growth_and_ring_wrap_preserve_the_packet_until_both_release() {
	use Lease::*;
	Lease::check(&[Complete, Grow, Release], &[&[Release, Complete, Grow]]);
}

#[test]
fn a_failed_unregister_keeps_the_allocation_until_ring_drop() {
	let Some(worker) = worker() else { return };
	let sock = worker.handle().udp(bind(), Config::default()).unwrap();
	let shared = sock.owner().upgrade().unwrap();
	drop(worker);
	// No op is left. Make the real unregister in SockShared::drop fail
	// deterministically without leaving a dangling pointer in the kernel.
	assert!(shared.ops.borrow().is_empty());
	shared.ring.borrow().submitter().unregister_buf_ring(0).unwrap();
	drop(sock);
	assert!(shared.bgids.borrow().free.is_empty());
	assert_eq!(shared.bgids.borrow().retired.len(), 1);
}

#[test]
fn every_supported_ring_visits_each_slot_once_per_lap() {
	for shift in 0..=MAX_RX_BUFFERS.ilog2() {
		let entries = 1 << shift;
		let mut ring = BufRing::new(entries, 0);
		let mut last = vec![None; usize::from(entries)];
		for tail in 0..=u16::MAX {
			ring.tail = tail;
			let previous = last[ring.index()].replace(tail);
			assert_eq!(previous, tail.checked_sub(entries));
		}
		assert!(last.into_iter().all(|tail| tail.is_some()));
	}
}

#[test]
fn returning_a_lease_can_wake_an_inline_acquirer() {
	thread_local! {
		static SOCKET: RefCell<Option<Socket>> = const { RefCell::new(None) };
	}
	struct Inline;
	impl std::task::Wake for Inline {
		fn wake(self: std::sync::Arc<Self>) {
			let socket = SOCKET.take().unwrap();
			assert!(matches!(socket.poll_acquire(&kio::Waiter::noop()), Poll::Ready(Ok(_))));
		}
	}

	let Some(worker) = worker() else { return };
	let config = Config {
		tx_buffers_max: 1,
		..oneshot()
	};
	let socket = worker.handle().udp(bind(), config).unwrap();
	let Poll::Ready(Ok(lease)) = socket.poll_acquire(&kio::Waiter::noop()) else {
		panic!("empty pool")
	};
	let waiter = kio::Waiter::new(std::task::Waker::from(std::sync::Arc::new(Inline)));
	assert!(socket.poll_acquire(&waiter).is_pending());
	SOCKET.set(Some(socket));
	drop(lease);
	assert!(SOCKET.take().is_none());
}
