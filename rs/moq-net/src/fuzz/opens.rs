use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use bytes::Bytes;

use crate::transport::{
	Address, boxed, memory,
	open::Open,
	poll::{self, SendGroup as _, SendOptions, SendStream as _, Session as _},
};

/// Streams the peer still lets [`Granted`] open.
type Credit = Arc<AtomicUsize>;

/// A transport of send groups that opens a one-way stream per credit and discards what is
/// written, so a bench times the session's own work.
struct Granted(Credit);

struct Discard;

#[derive(Clone)]
struct Group;

impl poll::SendGroup for Group {
	fn set_priority(&mut self, _: i64) {}
}

impl poll::Session for Granted {
	type SendStream = Discard;
	type RecvStream = memory::RecvStream;
	type Error = memory::Error;

	fn poll_accept_uni(&self, _: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
		Poll::Pending
	}

	fn poll_accept_bi(&self, _: &kio::Waiter) -> Poll<Result<poll::BiStreams<Self>, Self::Error>> {
		Poll::Pending
	}

	fn poll_open_uni(&self, _: &kio::Waiter, _: SendOptions<'_, Group>) -> Poll<Result<Discard, Self::Error>> {
		let credit = self.0.load(Ordering::Relaxed);
		if credit == 0 {
			return Poll::Pending;
		}
		self.0.store(credit - 1, Ordering::Relaxed);
		Poll::Ready(Ok(Discard))
	}

	fn poll_open_bi(
		&self,
		_: &kio::Waiter,
		_: SendOptions<'_, Group>,
	) -> Poll<Result<poll::BiStreams<Self>, Self::Error>> {
		Poll::Pending
	}

	fn send_group(&self, _: i64) -> Option<Group> {
		Some(Group)
	}

	fn send_datagram(&self, _: Bytes, _: SendOptions<'_, Group>) -> Result<(), Self::Error> {
		Ok(())
	}

	fn poll_recv_datagram(&self, _: &kio::Waiter) -> Poll<Result<Bytes, Self::Error>> {
		Poll::Pending
	}

	fn max_datagram_size(&self) -> usize {
		0
	}

	fn protocol(&self) -> Option<&str> {
		None
	}

	fn address(&self) -> Address {
		Address::Setup
	}

	fn close(&self, _: u32, _: &str) {}

	fn poll_closed(&self, _: &kio::Waiter) -> Poll<Self::Error> {
		Poll::Pending
	}
}

impl poll::SendStream for Discard {
	type Error = memory::Error;
	type Group = Group;
	type Offset = ();

	fn offset(&self) {}

	fn poll_write(&mut self, _: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		Poll::Ready(Ok(buf.len()))
	}

	fn set_priority(&mut self, _: i64) {}

	fn set_group(&mut self, _: &Group) {}

	fn finish(&mut self) -> Result<(), Self::Error> {
		Ok(())
	}

	fn reset(&mut self, _: u32) {}

	fn reset_at(&mut self, _: &(), _: u32) {}

	fn poll_closed(&self, _: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		Poll::Pending
	}
}

/// A session out of stream credit, for the `opens` bench: `open` group streams, and `waiting`
/// opens of as many tied subscriptions, none of which outranks a stream it may reset.
pub struct OpenBench {
	session: boxed::Session,
	credit: Credit,
	/// The next in line first.
	waiting: VecDeque<(boxed::Group, Open)>,
	streams: Vec<boxed::SendStream>,
	/// The subscription [`Self::steer`] moves, holding every `waiting`th open stream.
	steered: (boxed::Group, i64),
}

impl OpenBench {
	/// The open streams are spread over the waiting subscriptions, each newer than what its
	/// subscription waits to open.
	pub fn new(open: usize, waiting: usize) -> Self {
		let credit = Credit::default();
		let session = boxed::Session::new(Granted(credit.clone()));
		let mut groups: Vec<_> = (0..waiting.max(1))
			.map(|_| session.send_group(0).expect("the transport has groups"))
			.collect();
		let mut this = Self {
			steered: (groups[0].clone(), 0),
			waiting: VecDeque::new(),
			streams: Vec::new(),
			session,
			credit,
		};
		for i in 0..open {
			this.credit.store(1, Ordering::Relaxed);
			let mut place = Open::default();
			let stream = this.poll_open(&groups[i % groups.len()], &mut place, 1 + i as i64);
			this.streams.push(stream.expect("credit is free"));
		}
		// In line order: the group that took credit longest ago first.
		let turns = open % groups.len();
		groups.rotate_left(turns);
		for group in groups.into_iter().take(waiting) {
			this.wait(group);
		}
		this
	}

	fn poll_open(&self, group: &boxed::Group, place: &mut Open, priority: i64) -> Option<boxed::SendStream> {
		let options = SendOptions {
			group: Some(group),
			priority,
		};
		match self.session.poll_open_group(place, &kio::Waiter::noop(), options, 0) {
			Poll::Ready(stream) => Some(stream.expect("the transport never fails")),
			Poll::Pending => None,
		}
	}

	fn wait(&mut self, group: boxed::Group) {
		let mut place = Open::default();
		assert!(self.poll_open(&group, &mut place, 0).is_none(), "out of credit");
		self.waiting.push_back((group, place));
	}

	/// Poll the last open in line again, which stays pending.
	pub fn poll(&mut self) {
		let (group, mut place) = self.waiting.pop_back().expect("an open waits");
		assert!(self.poll_open(&group, &mut place, 0).is_none(), "out of credit");
		self.waiting.push_back((group, place));
	}

	/// The peer returns one stream: the next in line opens it, finishes, and waits again last.
	pub fn cycle(&mut self) {
		let (group, mut place) = self.waiting.pop_front().expect("an open waits");
		self.credit.store(1, Ordering::Relaxed);
		let mut stream = self.poll_open(&group, &mut place, 0).expect("next in line");
		stream.finish().expect("the transport never fails");
		self.wait(group);
	}

	/// With credit to spare, open and finish a stream of the first subscription.
	pub fn free(&mut self) {
		self.credit.store(1, Ordering::Relaxed);
		let mut place = Open::default();
		let mut stream = self.poll_open(&self.steered.0, &mut place, 0).expect("credit is free");
		stream.finish().expect("the transport never fails");
	}

	/// Move the first subscription's priority, below the rest and back.
	pub fn steer(&mut self) {
		let (group, priority) = &mut self.steered;
		*priority = -1 - *priority;
		group.set_priority(*priority);
	}

	/// The streams still open, which no step here changes.
	pub fn open(&self) -> usize {
		self.streams.iter().filter(|stream| !stream.preempted()).count()
	}
}
