//! One UDP port shared by QUIC, the WebRTC media path, and SRT.
//!
//! A [`Port`] joins a worker's socket to a [`Demux`], which hands the port's [`WebRtc`] and
//! [`Srt`] traffic to stacks running anywhere, such as on tokio. The split runs inline in the
//! endpoint's receive, so a QUIC datagram never leaves its worker; anything else is copied to
//! its feed's bounded queue, or dropped and counted. An answer crosses back the other way,
//! through a bounded queue into the ring of the worker that receives the flow it answers.

use std::{
	collections::VecDeque,
	io,
	net::{IpAddr, SocketAddr},
	rc::Rc,
	sync::{Arc, Mutex},
	task::{Poll, ready},
};

use kuic_sock::{
	demux::{Listener, Queue},
	shard::Shard,
};

pub use kuic_sock::{
	demux::{Counters, Datagram, Demux, Discard, Pin, Srt, WebRtc},
	udp::Transmit,
};

use crate::{udp, worker::Owner};

/// The bytes of answers one worker may have waiting for its ring, as much as a socket buffer
/// would hold. One destination may hold an eighth of it.
const CAPACITY: usize = 1 << 20;

/// The most one answer may carry, which the kernel holds a GSO train to as well.
const MAX_ANSWER: usize = u16::MAX as usize;

// A destination owed nothing always has room for the largest answer, or it would wait forever.
const _: () = assert!(MAX_ANSWER + size_of::<Answer>() <= CAPACITY / 8);

/// A worker socket's place on a [`Demux`]ed port, which its endpoint serves once named as
/// [`endpoint::Config::demux`](super::endpoint::Config::demux).
///
/// The feeds know the port from here on, so they can be taken before the worker starts, and
/// answers wait for it. It serves one endpoint, and is released once that ends, whoever holds a
/// clone, or once every clone drops without serving.
#[derive(Clone, Debug)]
pub struct Port(Arc<Attached>);

#[derive(Debug)]
struct Attached {
	/// Keeps the feeds open, until the endpoint served takes it.
	listener: Mutex<Option<Listener>>,
	outbox: Arc<Outbox>,
	local: SocketAddr,
	shard: Option<Shard>,
}

impl Drop for Attached {
	fn drop(&mut self) {
		self.outbox.release();
	}
}

impl Port {
	/// Join `socket` to `demux`, before a worker adopts it with [`Handle::udp`](crate::Handle::udp).
	pub fn new(demux: &Demux, socket: &udp::Bound) -> io::Result<Self> {
		let (local, shard) = (socket.local_addr()?, socket.shard());
		let listener = Listener::new(demux);
		let outbox = Arc::<Outbox>::default();
		listener.attach(outbox.clone(), local, shard.clone());
		Ok(Self(Arc::new(Attached {
			listener: Mutex::new(Some(listener)),
			outbox,
			local,
			shard,
		})))
	}

	/// Refuse a `socket` this was not made from, or whose send pool the answers would drain or
	/// not fit.
	pub(crate) fn check(&self, socket: &udp::Socket) -> io::Result<()> {
		let refuse = |reason| Err(io::Error::new(io::ErrorKind::InvalidInput, reason));
		let local = socket.local_addr()?;
		if self.0.local != local || self.0.shard != socket.shard() {
			return refuse(format!("the demux port was not made from the socket on {local}"));
		}
		if !socket.has_room_for_answers(MAX_ANSWER) {
			return refuse(format!(
				"a shared port needs more than {} send buffers of at least {MAX_ANSWER} bytes",
				udp::ANSWERS_MAX
			));
		}
		Ok(())
	}

	/// Send the feeds' answers through `socket`, on its worker, until the result drops. `None`
	/// once a clone has served.
	pub(crate) fn serve(self, owner: &Owner, socket: Rc<udp::Socket>) -> Option<Serving> {
		let listener = self.0.listener.lock().unwrap().take()?;
		let mut answering = Answering {
			outbox: self.0.outbox.clone(),
			socket,
			batch: VecDeque::new(),
		};
		owner.spawn(async move { kio::wait(|waiter| answering.poll_run(waiter)).await });
		Some(Serving { listener, port: self })
	}
}

/// A [`Port`] its endpoint serves, released as this drops, whoever holds a clone.
pub(crate) struct Serving {
	listener: Listener,
	port: Port,
}

impl Serving {
	/// Take `datagram` unless it is QUIC's, returning whether it was taken.
	pub(crate) fn divert(&self, remote: SocketAddr, local: Option<IpAddr>, datagram: &[u8]) -> bool {
		self.listener.divert(remote, local, datagram)
	}
}

impl Drop for Serving {
	fn drop(&mut self) {
		self.port.0.outbox.release();
	}
}

/// The answers waiting for the worker that sends them, written from any thread.
#[derive(Debug, Default)]
struct Outbox(Mutex<State>);

#[derive(Debug)]
enum State {
	/// The listener holds the socket, or will once its worker starts.
	Open(Box<Waiting>),
	/// The listener let go of the socket, so an answer is lost.
	Released,
}

impl Default for State {
	fn default() -> Self {
		Self::Open(Box::new(Waiting {
			queue: Queue::new(CAPACITY),
			full: false,
			worker: Default::default(),
			senders: Default::default(),
		}))
	}
}

/// What waits in an [`Outbox`]. The worker and the senders wait apart, so that queueing an
/// answer never wakes the senders it leaves less room for, however many there are.
#[derive(Debug)]
struct Waiting {
	queue: Queue<Answer>,
	/// Whether it filled and has yet to drain to half, until when every sender waits. As with a
	/// kernel socket, waking them all for each batch would cost more than the sends.
	full: bool,
	/// Waiting for an answer.
	worker: kio::WaiterList,
	/// Waiting for room.
	senders: kio::WaiterList,
}

/// One [`Transmit`], owned until its worker sends it.
#[derive(Debug)]
struct Answer {
	to: SocketAddr,
	segment: usize,
	ecn: Option<udp::Ecn>,
	src_ip: Option<IpAddr>,
	data: Box<[u8]>,
}

impl Outbox {
	fn release(&self) {
		let released = std::mem::replace(&mut *self.0.lock().unwrap(), State::Released);
		if let State::Open(mut waiting) = released {
			waiting.worker.wake();
			waiting.senders.wake();
		}
	}

	/// The next answers to send, no more than [`udp::ANSWERS_MAX`], or `None` once released.
	fn poll_take(&self, waiter: &kio::Waiter) -> Poll<Option<VecDeque<Answer>>> {
		let mut state = self.0.lock().unwrap();
		let State::Open(waiting) = &mut *state else {
			return Poll::Ready(None);
		};
		let batch: VecDeque<_> = std::iter::from_fn(|| waiting.queue.pop())
			.take(udp::ANSWERS_MAX)
			.collect();
		if batch.is_empty() {
			waiter.register(&mut waiting.worker);
			return Poll::Pending;
		}
		waiting.full &= waiting.queue.cost() > CAPACITY / 2;
		let mut senders = match waiting.full {
			true => Default::default(),
			false => waiting.senders.take(),
		};
		drop(state);
		senders.wake();
		Poll::Ready(Some(batch))
	}
}

impl kuic_sock::demux::Socket for Outbox {
	fn poll_send(&self, waiter: &kio::Waiter, transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
		if transmit.interface_index.is_some() {
			return Poll::Ready(Err(io::ErrorKind::Unsupported.into()));
		}
		let len = transmit.contents.len();
		let segment = transmit.segment_size.unwrap_or(len);
		// Refused here, where the caller hears of it, since the worker can only log it.
		if segment == 0 || len == 0 || len > MAX_ANSWER || len.div_ceil(segment) > udp::MAX_GSO_SEGMENTS {
			return Poll::Ready(Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				format!("invalid send: {len} bytes in {segment} byte segments"),
			)));
		}
		let to = transmit.destination;
		let cost = len + size_of::<Answer>();
		let mut state = self.0.lock().unwrap();
		let State::Open(waiting) = &mut *state else {
			return Poll::Ready(Ok(()));
		};
		waiting.full |= waiting.queue.cost() + cost > CAPACITY;
		if waiting.full || !waiting.queue.fits(to, cost) {
			waiter.register(&mut waiting.senders);
			return Poll::Pending;
		}
		let answer = Answer {
			to,
			segment,
			ecn: transmit.ecn.map(|ecn| match ecn {
				kuic_sock::udp::EcnCodepoint::Ect0 => udp::Ecn::Ect0,
				kuic_sock::udp::EcnCodepoint::Ect1 => udp::Ecn::Ect1,
				kuic_sock::udp::EcnCodepoint::Ce => udp::Ecn::Ce,
			}),
			src_ip: transmit.src_ip,
			data: transmit.contents.into(),
		};
		let pushed = waiting.queue.push(to, cost, answer);
		debug_assert!(pushed.is_ok(), "the queue was asked first");
		let mut worker = waiting.worker.take();
		drop(state);
		worker.wake();
		Poll::Ready(Ok(()))
	}

	fn is_released(&self) -> bool {
		matches!(&*self.0.lock().unwrap(), State::Released)
	}
}

/// The worker's half of an [`Outbox`]: a task that stages its answers on the ring.
struct Answering {
	outbox: Arc<Outbox>,
	socket: Rc<udp::Socket>,
	/// Taken off the outbox and not yet staged, so its lock is taken once for many.
	batch: VecDeque<Answer>,
}

impl Answering {
	/// Runs until the listener lets go of the socket, or it fails. A poll stages no more than
	/// [`udp::ANSWERS_MAX`], since only the next turn frees their buffers.
	fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			while !self.batch.is_empty() {
				let Ok(buf) = ready!(self.socket.poll_acquire_answer(waiter)) else {
					// Nothing sends from this socket again.
					self.outbox.release();
					return Poll::Ready(());
				};
				if let Some(answer) = self.batch.pop_front() {
					send(buf, &answer);
				}
			}
			let Some(batch) = ready!(self.outbox.poll_take(waiter)) else {
				return Poll::Ready(());
			};
			self.batch = batch;
		}
	}
}

fn send(mut buf: udp::TxBuf, answer: &Answer) {
	buf.extend_from_slice(&answer.data);
	let transmit = udp::Transmit {
		to: answer.to,
		segment: answer.segment,
		ecn: answer.ecn,
		src_ip: answer.src_ip,
		payload: udp::Payload::Answer,
	};
	if let Err(err) = buf.send(transmit) {
		tracing::debug!(%err, to = %answer.to, "answer lost");
	}
}

#[cfg(test)]
mod test;
