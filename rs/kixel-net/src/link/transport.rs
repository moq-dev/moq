//! A service as a session of its own.

use std::task::{Poll, ready};

use bytes::Bytes;

use super::{Attached, CloseCode, Error, service};
use crate::transport::{
	self, Address, CloseKind, Limits, LimitsError, Liveness, Metrics, ReceiveWindow, Wire,
	poll::{BiStreams, SendOptions, SendStream, Session},
};

/// A [`Service`](super::Service) as a [`Session`] of its own, for a protocol that expects a whole
/// connection.
///
/// From [`Attached::transport`]. Every stream begins with its type and every datagram with its
/// context, both ways, each one of [`Service::types`](super::Service::types): the link reads
/// them but leaves them in place, and adds none. It hands out what the peer opened as
/// [`Attached::poll_accept_bi`] does, so use one or the other.
///
/// The session is over once the link is, and [`close`](Session::close) closes the link, whose
/// [`CloseCode`]s it takes. Where the peer does not run the service, nothing arrives and opening a
/// stream fails, but the session lasts, since the link may carry others.
pub struct Transport<S: Session> {
	service: Attached<S>,
	/// Apart from the link's own, which follows what the peer asks for.
	probe: Option<transport::Probe>,
}

impl<S: Session> std::fmt::Debug for Transport<S> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Transport")
			.field("service", &self.service)
			.finish_non_exhaustive()
	}
}

/// Why a [`Transport`] is over.
#[derive(Clone, Debug, thiserror::Error)]
pub enum TransportError<E: transport::Error> {
	/// The connection beneath is.
	#[error(transparent)]
	Session(E),
	/// The link is, or the service on it.
	#[error(transparent)]
	Link(Error),
}

impl<E: transport::Error> transport::Error for TransportError<E> {
	fn close_kind(&self) -> CloseKind {
		match self {
			Self::Session(err) => err.close_kind(),
			Self::Link(Error::Cancelled) => CloseKind::Closed,
			Self::Link(_) => CloseKind::Transport,
		}
	}

	fn session_error(&self) -> Option<(u32, String)> {
		match self {
			Self::Session(err) => err.session_error(),
			Self::Link(Error::Closed { code, reason }) => Some((code.0, reason.clone())),
			Self::Link(Error::Cancelled) => None,
			Self::Link(err) => Some((err.code().0, err.to_string())),
		}
	}

	fn stream_error(&self) -> Option<u32> {
		match self {
			Self::Session(err) => err.stream_error(),
			Self::Link(_) => None,
		}
	}
}

impl<S: Session> Transport<S> {
	pub(super) fn new(service: Attached<S>) -> Self {
		Self {
			probe: service.alive.session.probe().map(transport::Probe::service),
			service,
		}
	}

	fn session(&self) -> &S {
		&self.service.alive.session
	}

	/// Why the service is over.
	fn ended(&self) -> TransportError<S::Error> {
		let closed = self.service.alive.closed();
		// The transport knows better than the link why it failed.
		if matches!(closed, None | Some(Error::Transport(_)))
			&& let Poll::Ready(err) = self.session().poll_closed(&kio::Waiter::noop())
		{
			return TransportError::Session(err);
		}
		TransportError::Link(closed.unwrap_or(Error::NotSupported))
	}

	/// What comes next once the service hands out nothing more: the link's close.
	fn poll_over<T>(&self, waiter: &kio::Waiter) -> Poll<Result<T, TransportError<S::Error>>> {
		self.poll_closed(waiter).map(Err)
	}
}

type Group<S> = <<S as Session>::SendStream as SendStream>::Group;

impl<S: Session> Session for Transport<S> {
	type SendStream = S::SendStream;
	type RecvStream = S::RecvStream;
	type Error = TransportError<S::Error>;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
		match ready!(self.service.lane.uni.poll_pop(waiter)) {
			Ok((_, recv)) => Poll::Ready(Ok(recv)),
			Err(_) => self.poll_over(waiter),
		}
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<BiStreams<Self>, Self::Error>> {
		match ready!(self.service.lane.bi.poll_pop(waiter)) {
			Ok((_, stream)) => Poll::Ready(Ok(stream)),
			Err(_) => self.poll_over(waiter),
		}
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: SendOptions<'_, Group<S>>,
	) -> Poll<Result<Self::SendStream, Self::Error>> {
		if self.service.off() {
			return Poll::Ready(Err(self.ended()));
		}
		(self.session().poll_open_uni(waiter, options)).map_err(TransportError::Session)
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: SendOptions<'_, Group<S>>,
	) -> Poll<Result<BiStreams<Self>, Self::Error>> {
		if self.service.off() {
			return Poll::Ready(Err(self.ended()));
		}
		(self.session().poll_open_bi(waiter, options)).map_err(TransportError::Session)
	}

	fn send_group(&self, priority: i64) -> Option<Group<S>> {
		self.session().send_group(priority)
	}

	fn send_datagram(&self, mut payload: Bytes, options: SendOptions<'_, Group<S>>) -> Result<(), Self::Error> {
		self.send_datagram_buf(&mut payload, options)
	}
	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		options: SendOptions<'_, Group<S>>,
	) -> Result<(), Self::Error> {
		if self.service.off() {
			return Err(self.ended());
		}
		(self.session().send_datagram_buf(payload, options)).map_err(TransportError::Session)
	}

	fn poll_datagram_ready(
		&self,
		waiter: &kio::Waiter,
		options: SendOptions<'_, Group<S>>,
	) -> Poll<Result<(), Self::Error>> {
		if self.service.off() {
			return Poll::Ready(Err(self.ended()));
		}
		(self.session().poll_datagram_ready(waiter, options)).map_err(TransportError::Session)
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Self::Error>> {
		let pop = || match ready!(self.service.lane.datagrams.poll_pop(waiter)) {
			Ok((_, payload)) => Poll::Ready(Ok(payload)),
			Err(_) => self.poll_over(waiter),
		};
		if let Poll::Ready(datagram) = pop() {
			return Poll::Ready(datagram);
		}
		let alive = &self.service.alive;
		// Not left to the link's driver alone: one polled later would hand out a datagram only
		// once whoever polls this read what the peer sent after it.
		if alive.open()
			&& let Err(err) = service::datagrams(&*alive.session, &alive.lanes, waiter)
		{
			return Poll::Ready(Err(TransportError::Session(err)));
		}
		pop()
	}

	fn max_datagram_size(&self) -> usize {
		self.session().max_datagram_size()
	}

	fn protocol(&self) -> Option<&str> {
		self.session().protocol()
	}

	fn address(&self) -> Address {
		self.session().address()
	}

	fn close(&self, code: u32, reason: &str) {
		self.service.alive.close(CloseCode(code), reason);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		// Its driver ends the service with the link, but may hear of the connection's close later than
		// this does. A service off before then is one the peer does not run.
		let alive = &self.service.alive;
		if (self.service.poll_off(waiter).is_ready() && alive.control.poll_closed(waiter).is_ready())
			|| alive.poll_gone(waiter).is_ready()
		{
			return Poll::Ready(self.ended());
		}
		Poll::Pending
	}

	fn metrics(&self) -> impl Metrics {
		self.session().metrics()
	}

	fn wire(&self) -> Option<Wire> {
		self.session().wire()
	}

	fn probe(&self) -> Option<transport::Probe> {
		self.probe.clone()
	}

	fn receive_window(&self) -> Option<ReceiveWindow> {
		self.session().receive_window()
	}

	fn peer_acks(&self) -> bool {
		self.session().peer_acks()
	}

	fn reliable_reset(&self) -> bool {
		self.session().reliable_reset()
	}

	fn set_limits(&self, limits: Limits) -> Result<(), LimitsError> {
		self.session().set_limits(limits)
	}

	fn probes(&self) -> bool {
		self.session().probes()
	}

	fn poll_liveness(&self, waiter: &kio::Waiter, last: Liveness) -> Poll<Liveness> {
		self.session().poll_liveness(waiter, last)
	}
}
