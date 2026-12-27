//! What two hops of a flow, or a hop and the application, hold between them.

use std::{
	collections::VecDeque,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Poll, ready},
};

use bytes::Bytes;

use crate::{
	link::ResetCode,
	stream::{Error, Load},
	wire::MAX_DATAGRAM,
};

/// How a flow ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
	/// Either end was done with it.
	Finished,
	Reset(ResetCode),
}

/// What the flows in line for one link hold between them, as each [`Buffer::size`] counts it.
#[derive(Clone, Debug, Default)]
pub(super) struct Waiting(Arc<AtomicUsize>);

impl Waiting {
	pub fn bytes(&self) -> usize {
		self.0.load(Ordering::Relaxed)
	}
}

struct Buffer {
	held: VecDeque<Bytes>,
	/// What `held` takes, each datagram's place in it included, so that empty ones count too.
	size: usize,
	limit: usize,
	/// The largest payload known to reach the reader.
	fits: usize,
	/// Set while the reader is in line for a link, whose turns [take](Half::take) what is held, and
	/// counts `size`.
	line: Option<Waiting>,
	end: Option<End>,
}

impl Buffer {
	fn push(&mut self, payload: Bytes) {
		self.size += cost(&payload);
		if let Some(line) = &self.line {
			line.0.fetch_add(cost(&payload), Ordering::Relaxed);
		}
		self.held.push_back(payload);
	}

	fn pop(&mut self) -> Option<Bytes> {
		let payload = self.held.pop_front()?;
		self.size -= cost(&payload);
		if let Some(line) = &self.line {
			line.0.fetch_sub(cost(&payload), Ordering::Relaxed);
		}
		Some(payload)
	}

	/// Get in line for the link that `waiting` counts.
	fn enter(&mut self, waiting: &Waiting) {
		waiting.0.fetch_add(self.size, Ordering::Relaxed);
		self.line = Some(waiting.clone());
	}

	fn leave(&mut self) {
		if let Some(line) = self.line.take() {
			line.0.fetch_sub(self.size, Ordering::Relaxed);
		}
	}
}

fn cost(payload: &Bytes) -> usize {
	payload.len() + size_of::<Bytes>()
}

/// One direction of a flow, held by both its ends.
#[derive(Clone)]
pub(super) struct Half(kio::Shared<Buffer>);

impl Half {
	fn new(limit: usize, fits: usize) -> Self {
		Self(kio::Shared::new(Buffer {
			held: VecDeque::new(),
			size: 0,
			limit,
			fits,
			line: None,
			end: None,
		}))
	}

	/// Leave `payload` for the reader, at the cost of the oldest ones once there is no room. The
	/// newest always stays.
	pub fn push(&self, payload: Bytes) -> Result<(), Error> {
		let mut buffer = self.0.lock();
		match buffer.end {
			None => {}
			Some(End::Finished) => return Err(Error::Closed),
			Some(End::Reset(code)) => return Err(Error::Reset(code)),
		}
		buffer.push(payload);
		while buffer.size > buffer.limit && buffer.held.len() > 1 {
			buffer.pop();
		}
		Ok(())
	}

	/// The oldest datagram, for a flow whose turn it is, and whether it stays in line for more.
	///
	/// While the `flows` in line hold more than `limit` between them, those past an equal share of
	/// it lose their oldest first, but never the newest.
	pub fn take(&self, limit: usize, flows: usize) -> (Option<Bytes>, bool) {
		let mut buffer = self.0.lock();
		let share = limit / flows.max(1);
		while buffer.size > share
			&& buffer.held.len() > 1
			&& buffer.line.as_ref().is_some_and(|line| line.bytes() > limit)
		{
			buffer.pop();
		}
		let payload = buffer.pop();
		if buffer.held.is_empty() {
			buffer.leave();
		}
		(payload, buffer.line.is_some())
	}

	/// Give up its place in line, and what it holds with it.
	pub fn leave(&self) {
		self.0.lock().leave();
	}

	/// What was sent before a clean end is still there to read.
	fn end(&self, end: End) {
		let mut buffer = self.0.lock();
		if buffer.end.is_none() {
			buffer.end = Some(end);
			if let End::Reset(_) = end {
				buffer.leave();
				buffer.held = VecDeque::new();
				buffer.size = 0;
			}
		}
	}
}

/// One end of an open flow. Dropping it ends the flow, both ways.
///
/// Everything takes `&self`, so an [`Arc`](std::sync::Arc) shares one between whoever sends and
/// whoever receives.
pub struct Flow {
	send: Half,
	recv: Half,
	/// Counts it toward the end it goes to, on the side of whoever dialed.
	load: Option<Load>,
}

impl std::fmt::Debug for Flow {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Flow").finish_non_exhaustive()
	}
}

/// Two ends of a flow, holding about `limit` bytes each way between them, where payloads of up to
/// `fits` bytes reach the first.
pub(super) fn pair(limit: usize, fits: usize) -> (Flow, Flow) {
	let (there, back) = (Half::new(limit, MAX_DATAGRAM), Half::new(limit, fits));
	let near = Flow {
		send: there.clone(),
		recv: back.clone(),
		load: None,
	};
	let far = Flow {
		send: back,
		recv: there,
		load: None,
	};
	(near, far)
}

impl Flow {
	/// Send `payload`, which may never arrive: the network, a relay without room, or a link too
	/// narrow for it can each lose it, and nobody says so.
	///
	/// Fails once the flow is over.
	pub fn send(&self, payload: impl Into<Bytes>) -> Result<(), Error> {
		self.send.push(payload.into())
	}

	/// The next datagram, or `None` once the far end is done with the flow.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Result<Option<Bytes>, Error>> {
		let mut buffer = ready!(self.recv.0.poll(waiter, |buffer| {
			match buffer.held.is_empty() && buffer.end.is_none() {
				true => Poll::Pending,
				false => Poll::Ready(()),
			}
		}));
		if let Some(payload) = buffer.pop() {
			return Poll::Ready(Ok(Some(payload)));
		}
		Poll::Ready(match buffer.end {
			Some(End::Reset(code)) => Err(Error::Reset(code)),
			Some(End::Finished) | None => Ok(None),
		})
	}

	/// Ready with what to put in line for the link `waiting` counts once there is something to read,
	/// or with `None` once the far end is done with the flow and nothing is left. A flow in line hears
	/// only that it was reset, until a turn leaves it empty.
	pub(super) fn poll_line(&self, waiting: &Waiting, waiter: &kio::Waiter) -> Poll<Result<Option<Half>, Error>> {
		let mut buffer = ready!(self.recv.0.poll(waiter, |buffer| {
			let waiting = match buffer.end {
				Some(End::Reset(_)) => false,
				Some(End::Finished) => buffer.line.is_some(),
				None => buffer.line.is_some() || buffer.held.is_empty(),
			};
			match waiting {
				true => Poll::Pending,
				false => Poll::Ready(()),
			}
		}));
		if let Some(End::Reset(code)) = buffer.end {
			return Poll::Ready(Err(Error::Reset(code)));
		}
		if buffer.held.is_empty() {
			return Poll::Ready(Ok(None));
		}
		buffer.enter(waiting);
		Poll::Ready(Ok(Some(self.recv.clone())))
	}

	/// The largest payload every link on the way had room for as the flow opened.
	///
	/// A link may since have found room for more, or for less, so a larger one may arrive and a
	/// smaller one may not.
	pub fn max_datagram_size(&self) -> usize {
		self.send.0.read().fits
	}

	/// Count it under `load` until this end drops.
	pub(super) fn set_load(&mut self, load: Load) {
		self.load = Some(load);
	}

	/// Say that payloads of up to `fits` bytes reach this end.
	pub(super) fn set_fits(&self, fits: usize) {
		self.recv.0.lock().fits = fits;
	}

	/// Where the far end's datagrams are left for the other side of this one.
	pub(super) fn inlet(&self) -> Half {
		self.send.clone()
	}

	pub(super) fn end(&self, end: End) {
		self.send.end(end);
		self.recv.end(end);
	}

	/// Ready once the other side ended it, whatever it left to read.
	pub(super) fn poll_ended(&self, waiter: &kio::Waiter) -> Poll<End> {
		let mut end = None;
		let _ = self.recv.0.poll(waiter, |buffer| {
			end = buffer.end;
			match end.is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		});
		end.map_or(Poll::Pending, Poll::Ready)
	}
}

impl Drop for Flow {
	fn drop(&mut self) {
		self.end(End::Finished);
	}
}
