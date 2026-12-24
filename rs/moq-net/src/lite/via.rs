//! Telling a link's peer the relays each track comes through, and giving up a copy that comes
//! back through this relay.

use std::task::{Poll, ready};

use kixel_net::route::MAX_HOPS;

use super::{PeerSetup, RelayPath, SubscribeResponse, Version, link::Rights};
use crate::{
	Error, NodeId, StreamError,
	coding::{Decode, DecodeError, Reader, Recv},
	model::via::{Stream, Told, Via},
	route::NodeName,
	transport::boxed::RecvStream,
	util::Idle,
};

/// Tells the peer the relays one stream's track comes through.
pub(super) struct Tell {
	node: NodeId,
	via: Via,
	told: Option<RelayPath>,
	idle: Option<Box<Idle>>,
}

impl Tell {
	/// `None` when one end is no relay, so no loop passes this link. `peer` is what the peer's
	/// SETUP declared.
	pub fn new(link: &Rights, peer: Option<NodeName>, via: Via) -> Option<Self> {
		peer?;
		Some(Self {
			node: link.link.node()?,
			via,
			told: None,
			idle: None,
		})
	}

	/// The path, first at once and then each time it changes.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<RelayPath> {
		let Self { node, via, told, idle } = self;
		Idle::poll(idle, waiter, |waiter| {
			// What names this relay, or leaves no room for it, came from another origin of this
			// process: a session gives such a copy up as it hears of it.
			let relays = via
				.read(waiter)
				.filter(|relays| relays.len() < MAX_HOPS && !relays.contains(node));
			let relays = relays.iter().flat_map(|relays| relays.iter()).chain([&*node]);
			if told.as_ref().is_some_and(|told| relays.clone().eq(told.0.iter())) {
				return Poll::Pending;
			}
			let path = RelayPath(relays.copied().collect());
			*told = Some(path.clone());
			Poll::Ready(path)
		})
	}
}

/// The copy a stream asks for comes back through this relay, or through as many as a path can
/// name, so nothing can feed it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Looped;

impl From<Looped> for Error {
	fn from(_: Looped) -> Self {
		Error::Stream(StreamError::Unroutable)
	}
}

/// Hears the relays the copy that one stream asks for comes through.
pub(super) struct Hear {
	/// This relay, if it is one.
	node: Option<NodeId>,
	peer: PeerSetup,
	stream: Stream,
	/// Heard before the peer's SETUP said who sent it.
	pending: Option<RelayPath>,
}

impl Hear {
	pub fn new(link: &Rights, peer: PeerSetup, told: &Told) -> Self {
		Self {
			node: link.link.node(),
			peer,
			stream: told.stream(),
			pending: None,
		}
	}

	fn path(&mut self, path: RelayPath) {
		self.pending = Some(path);
	}

	/// Ready once the last path heard is judged: `Err` for one the peer may not send.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<Result<(), Looped>, DecodeError>> {
		let Some(path) = &self.pending else {
			return Poll::Ready(Ok(Ok(())));
		};
		let peer = ready!(self.peer.poll_node(waiter));
		let sender = path.0.last().map(|relay| NodeName::new(*relay));
		let Some(node) = self.node.filter(|_| peer.is_some() && sender == peer) else {
			return Poll::Ready(Err(DecodeError::InvalidValue));
		};
		if path.0.len() >= MAX_HOPS || path.0.contains(&node) {
			return Poll::Ready(Ok(Err(Looped)));
		}
		self.stream.say(self.pending.take().expect("checked above").0);
		Poll::Ready(Ok(Ok(())))
	}
}

/// Reads what a Subscribe Stream answers, less the paths among it.
#[derive(Default)]
pub(super) struct Answers {
	/// Over a link alone.
	hear: Option<Hear>,
	/// An answer read ahead of its turn, on the way to a path behind it.
	ahead: Option<Recv<SubscribeResponse>>,
}

impl Answers {
	pub fn new(hear: Option<Hear>) -> Self {
		Self { hear, ahead: None }
	}

	/// The next answer. A looped copy resets the stream.
	pub fn poll(
		&mut self,
		reader: &mut Reader<RecvStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Recv<SubscribeResponse>, Looped>> {
		match self.ahead.take() {
			Some(ahead) => Poll::Ready(Ok(ahead)),
			None => self.poll_next(reader, waiter),
		}
	}

	/// Hear the paths sent before the first answer, which waits for [`Self::poll`]. Off a link
	/// nothing is read.
	pub fn poll_looped(&mut self, reader: &mut Reader<RecvStream, Version>, waiter: &kio::Waiter) -> Poll<Looped> {
		if self.hear.is_none() || self.ahead.is_some() {
			return Poll::Pending;
		}
		match ready!(self.poll_next(reader, waiter)) {
			Ok(answer) => {
				self.ahead = Some(answer);
				Poll::Pending
			}
			Err(looped) => Poll::Ready(looped),
		}
	}

	fn poll_next(
		&mut self,
		reader: &mut Reader<RecvStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Recv<SubscribeResponse>, Looped>> {
		poll_past(&mut self.hear, reader, waiter, |answer| match answer {
			SubscribeResponse::Path(path) => Err(path),
			answer => Ok(answer),
		})
	}
}

/// The next message a stream answers that is no path, once those before it are heard. A looped
/// copy resets the stream.
pub(super) fn poll_past<T, A>(
	hear: &mut Option<Hear>,
	reader: &mut Reader<RecvStream, Version>,
	waiter: &kio::Waiter,
	split: impl Fn(T) -> Result<A, RelayPath>,
) -> Poll<Result<Recv<A>, Looped>>
where
	T: for<'a> Decode<'a, Version> + std::fmt::Debug,
{
	loop {
		if let Some(hear) = hear {
			match ready!(hear.poll(waiter)) {
				Ok(Ok(())) => {}
				Ok(Err(looped)) => {
					reader.abort(&Error::Stream(StreamError::Cancel));
					return Poll::Ready(Err(looped));
				}
				Err(err) => return Poll::Ready(Ok(Recv::Malformed(err))),
			}
		}
		let answer = match ready!(reader.poll_recv::<T>(waiter)) {
			Recv::Message(message) => match (split(message), &mut *hear) {
				(Ok(answer), _) => Recv::Message(answer),
				(Err(path), Some(hear)) => {
					hear.path(path);
					continue;
				}
				// Only a link's version decodes one.
				(Err(_), None) => Recv::Malformed(DecodeError::Version),
			},
			Recv::Ended => Recv::Ended,
			Recv::Reset(err, kind) => Recv::Reset(err, kind),
			Recv::Truncated(err) => Recv::Truncated(err),
			Recv::Malformed(err) => Recv::Malformed(err),
		};
		return Poll::Ready(Ok(answer));
	}
}

#[cfg(test)]
mod tests;
