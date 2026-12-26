//! Sorts the streams the peer opens by the type each begins with.

use std::{
	collections::VecDeque,
	task::{Poll, ready},
};

use super::{
	Error,
	service::Service,
	stream::{Reader, Recv},
};
use crate::{
	transport::poll::{self, Session},
	wire,
};

/// Streams each way the peer may have open before its SETUP arrives and the grant it earns is
/// decided. Those past them wait in the transport, and cost only the credit they hold there.
pub(super) const EARLY: usize = 32;

/// A stream the peer opened, past its type if it is one of the link's own. A service's still
/// begins with it.
pub(super) enum Incoming<S: Session> {
	Uni(S::RecvStream),
	Bi(poll::BiStreams<S>),
}

impl<S: Session> Incoming<S> {
	fn is_uni(&self) -> bool {
		matches!(self, Self::Uni(_))
	}
}

/// A stream whose type has yet to arrive.
enum Typing<S: Session> {
	Uni(Option<Reader<S::RecvStream>>),
	Bi(Option<(S::SendStream, Reader<S::RecvStream>)>),
}

impl<S: Session> kio::Task for Typing<S> {
	/// `None` for a stream that ended first, or whose type is no varint.
	type Output = Option<(u64, Incoming<S>)>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let reader = match self {
			Self::Uni(reader) => reader.as_mut(),
			Self::Bi(stream) => stream.as_mut().map(|(_, reader)| reader),
		};
		let Some(reader) = reader else {
			return Poll::Ready(None);
		};
		let typ = match ready!(reader.poll_peek(waiter)) {
			Recv::Message(typ) => typ,
			Recv::Finished | Recv::Ended(_) | Recv::Malformed(_) => return Poll::Ready(None),
		};
		if Service::of(typ).is_none() {
			reader.skip();
		}
		let stream = match self {
			Self::Uni(reader) => reader.take().map(|reader| Incoming::Uni(reader.into_inner())),
			Self::Bi(stream) => stream
				.take()
				.map(|(send, reader)| Incoming::Bi((send, reader.into_inner()))),
		};
		Poll::Ready(stream.map(|stream| (typ, stream)))
	}
}

/// What the link has heard that lets a stream through.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
	/// Nothing: only the peer's SETUP goes through.
	Setup,
	/// The peer's SETUP, so the link's own streams go through too.
	Control,
	/// The grant the peer earns is decided, so everything does.
	Open,
}

impl Gate {
	/// Whether a stream of type `typ` goes through.
	fn admits(self, typ: u64) -> bool {
		match self {
			Self::Setup => typ == wire::stream::SETUP,
			Self::Control => typ < 0x10,
			Self::Open => true,
		}
	}
}

pub(super) struct Dispatch<S: Session> {
	typing: kio::Tasks<Typing<S>>,
	/// Typed, and waiting for the gate.
	held: VecDeque<(u64, Incoming<S>)>,
	budget: kio::coop::Budget,
}

impl<S: Session> Dispatch<S> {
	pub fn new() -> Self {
		Self {
			typing: kio::Tasks::new(),
			held: VecDeque::new(),
			budget: kio::coop::Budget::new(64),
		}
	}

	/// The streams held one way.
	fn early(&self, uni: bool) -> usize {
		let typing = self
			.typing
			.iter()
			.filter(|stream| matches!(stream, Typing::Uni(_)) == uni);
		typing.count() + self.held.iter().filter(|(_, stream)| stream.is_uni() == uni).count()
	}

	/// The next stream `gate` lets through, with its type.
	pub fn poll(
		&mut self,
		session: &S,
		gate: Gate,
		known: impl Fn(u64) -> bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<(u64, Incoming<S>), Error>> {
		loop {
			ready!(self.budget.poll_yield(waiter));
			if let Some(at) = self.held.iter().position(|(typ, _)| gate.admits(*typ))
				&& let Some(stream) = self.held.remove(at)
			{
				return Poll::Ready(Ok(stream));
			}
			let mut progress = false;
			// Past the gate, the transport's stream credit is the only bound.
			if (gate == Gate::Open || self.early(true) < EARLY)
				&& let Poll::Ready(stream) = session.poll_accept_uni(waiter)
			{
				let stream = stream.map_err(|err| Error::transport(&err))?;
				self.typing.push(Typing::Uni(Some(Reader::new(stream))));
				progress = true;
			}
			if (gate == Gate::Open || self.early(false) < EARLY)
				&& let Poll::Ready(stream) = session.poll_accept_bi(waiter)
			{
				let (send, recv) = stream.map_err(|err| Error::transport(&err))?;
				self.typing.push(Typing::Bi(Some((send, Reader::new(recv)))));
				progress = true;
			}
			let held = &mut self.held;
			let _ = self.typing.poll_each(waiter, |_, typed| {
				// Even one refused makes room for the next.
				progress = true;
				let Some((typ, stream)) = typed else { return };
				// One nothing here will ever take is refused before it holds a place.
				match known(typ) {
					true => held.push_back((typ, stream)),
					false => super::service::refuse(stream),
				}
			});
			if !progress {
				return Poll::Pending;
			}
		}
	}
}
