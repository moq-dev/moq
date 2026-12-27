use std::task::{Poll, ready};

use crate::Error;
use crate::coding::{Reader, StreamCodes, Writer};

/// The send order every control stream is opened at.
///
/// Control streams carry announces, subscribe responses and track info: tens of
/// bytes each, and nothing downstream can proceed until they arrive. Left at the
/// transport's default of 0 they lose to every media stream, because a group
/// stream's send order is `u8::MAX - rank` and quinn schedules strictly by
/// priority, round-robining only within one level. On a link saturated by the
/// media itself the top-ranked group always has bytes pending, so the scheduler
/// never reaches 0 and a subscriber cannot learn anything new from its publisher
/// for as long as the saturation lasts.
///
/// `u8::MAX` ties with the most urgent group rather than preempting it, so
/// relative media ordering is untouched and a control message takes a
/// round-robin share: a packet or two, which is all it needs.
const CONTROL_SEND_ORDER: u8 = u8::MAX;

/// The send order a TRACK_INFO answer goes at: ahead of every group stream, unlike other
/// control. A subscriber that sent its SUBSCRIBE alongside the TRACK holds the groups that
/// beat the info unread, so the info is all that stands between it and them.
pub(crate) const TRACK_INFO_SEND_ORDER: i64 = CONTROL_SEND_ORDER as i64 + 1;

/// A [Writer] and [Reader] pair for a single stream.
pub struct Stream<S: crate::transport::poll::Session, V> {
	pub writer: Writer<S::SendStream, V>,
	pub reader: Reader<S::RecvStream, V>,
}

impl<V: StreamCodes + Clone> Stream<crate::driver::Transport, V> {
	/// Poll opening a control stream with the given version, once `open` is first in line for
	/// the peer's stream credit.
	pub fn poll_open(
		session: &crate::driver::Transport,
		open: &mut crate::transport::open::Open,
		version: V,
		waiter: &kio::Waiter,
	) -> Poll<Result<Self, Error>> {
		Self::poll_open_with_log(session, open, version, waiter, Default::default())
	}

	/// Open a stream whose transport faults are reported at the point of conversion.
	pub(crate) fn poll_open_with_log(
		session: &crate::driver::Transport,
		open: &mut crate::transport::open::Open,
		version: V,
		waiter: &kio::Waiter,
		log: crate::transport::boxed::ControlLog,
	) -> Poll<Result<Self, Error>> {
		// Ranked for credit as it is sent, at the control send order.
		let options = crate::transport::poll::SendOptions {
			group: None,
			priority: CONTROL_SEND_ORDER.into(),
		};
		let (send, recv) = ready!(session.poll_open_bi(open, waiter, options))
			.map_err(|err| version.transport_error_with(err, |err| log.report(err)))?;
		Poll::Ready(Ok(Self::build(send, recv, version).with_log(log)))
	}

	/// [`Self::poll_open`] as a future, for tests.
	#[cfg(test)]
	pub(crate) async fn open(session: &crate::driver::Transport, version: V) -> Result<Self, Error> {
		let mut open = crate::transport::open::Open::default();
		kio::wait(|waiter| Self::poll_open(session, &mut open, version.clone(), waiter)).await
	}
}

impl<S: crate::transport::poll::Session, V: StreamCodes> Stream<S, V> {
	/// Poll accepting a new stream with the given version.
	pub fn poll_accept(session: &S, version: V, waiter: &kio::Waiter) -> Poll<Result<Self, Error>>
	where
		V: Clone,
	{
		let (send, recv) = ready!(session.poll_accept_bi(waiter)).map_err(|err| version.transport_error(err))?;
		Poll::Ready(Ok(Self::accepted(send, recv, version)))
	}

	/// [`Self::poll_accept`] as a future, for tests.
	#[cfg(test)]
	pub(crate) async fn accept(session: &mut S, version: V) -> Result<Self, Error>
	where
		V: Clone,
	{
		kio::wait(|waiter| Self::poll_accept(session, version.clone(), waiter)).await
	}

	/// The peer's stream, answered at the control send order an opened one starts at.
	fn accepted(send: S::SendStream, recv: S::RecvStream, version: V) -> Self
	where
		V: Clone,
	{
		let mut stream = Self::build(send, recv, version);
		stream.writer.set_priority(CONTROL_SEND_ORDER.into());
		stream
	}

	fn build(send: S::SendStream, recv: S::RecvStream, version: V) -> Self
	where
		V: Clone,
	{
		let writer = Writer::new(send, version.clone());
		let mut reader = Reader::new(recv, version);
		reader.set_priority(crate::priority::RECV_CONTROL);
		Self { writer, reader }
	}

	pub(crate) fn with_log(mut self, log: crate::transport::boxed::ControlLog) -> Self {
		self.reader.log = log.clone();
		self.writer.log = log;
		self
	}

	pub(crate) fn with_stats(self, stats: &crate::stats::Session) -> Self {
		Self {
			writer: self.writer.with_stats(stats),
			reader: self.reader.with_stats(stats),
		}
	}

	/// Abort both halves with `err`: RESET_STREAM on ours and STOP_SENDING on the peer's.
	///
	/// Aborting only the writer leaves the reader to its drop, which tells the peer
	/// [`StreamError::Cancel`](crate::StreamError::Cancel) whatever the reason was.
	pub(crate) fn abort(&mut self, err: &Error) {
		self.writer.stop(err);
		self.reader.abort(err);
	}

	/// Cast the stream to a different version, used during version negotiation.
	pub fn with_version<V2: Clone>(self, version: V2) -> Stream<S, V2> {
		Stream {
			writer: self.writer.with_version(version.clone()),
			reader: self.reader.with_version(version),
		}
	}
}

#[cfg(test)]
mod tests;
