//! One session type over the two that carry links here.

use crate::quic::web;
use bytes::{Buf, Bytes};
use kixel_net::transport::{self, Metrics, poll};
use std::task::Poll;

/// Run `$body` on whichever transport `$on` holds, as `$inner`.
macro_rules! each {
	($kind:ident, $on:expr, $inner:ident => $body:expr) => {
		match $on {
			$kind::Quic($inner) => $body,
			$kind::Qmux($inner) => $body,
		}
	};
}

/// The transport under a link: a QUIC connection, or QMux over a stream.
pub struct Session(pub(crate) Kind);

pub(crate) enum Kind {
	Quic(web::Session),
	Qmux(qmux::Session),
}

impl From<web::Session> for Session {
	fn from(session: web::Session) -> Self {
		Self(Kind::Quic(session))
	}
}

impl From<qmux::Session> for Session {
	fn from(session: qmux::Session) -> Self {
		Self(Kind::Qmux(session))
	}
}

impl std::fmt::Debug for Session {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Session").finish_non_exhaustive()
	}
}

/// Why a [`Session`] or one of its streams failed.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct SessionError(ErrorKind);

#[derive(Debug, thiserror::Error)]
enum ErrorKind {
	#[error(transparent)]
	Quic(#[from] web::Error),
	#[error(transparent)]
	QuicSend(#[from] web::send::Error),
	#[error(transparent)]
	QuicRecv(#[from] web::recv::Error),
	#[error(transparent)]
	Qmux(#[from] qmux::Error),
}

impl ErrorKind {
	fn transport(&self) -> &dyn transport::Error {
		match self {
			Self::Quic(err) => err,
			Self::QuicSend(err) => err,
			Self::QuicRecv(err) => err,
			Self::Qmux(err) => err,
		}
	}
}

impl<E: Into<ErrorKind>> From<E> for SessionError {
	fn from(err: E) -> Self {
		Self(err.into())
	}
}

impl transport::Error for SessionError {
	fn close_kind(&self) -> transport::CloseKind {
		self.0.transport().close_kind()
	}

	fn session_error(&self) -> Option<(u32, String)> {
		self.0.transport().session_error()
	}

	fn stream_error(&self) -> Option<u32> {
		self.0.transport().stream_error()
	}
}

/// A [`Session`]'s send group.
#[derive(Clone)]
pub struct SendGroup(GroupKind);

#[derive(Clone)]
enum GroupKind {
	Quic(<web::send::Stream as poll::SendStream>::Group),
	Qmux(qmux::SendGroup),
}

impl SendGroup {
	fn quic(&self) -> Option<&<web::send::Stream as poll::SendStream>::Group> {
		match &self.0 {
			GroupKind::Quic(group) => Some(group),
			GroupKind::Qmux(_) => None,
		}
	}

	fn qmux(&self) -> Option<&qmux::SendGroup> {
		match &self.0 {
			GroupKind::Quic(_) => None,
			GroupKind::Qmux(group) => Some(group),
		}
	}
}

impl poll::SendGroup for SendGroup {
	fn set_priority(&mut self, priority: i64) {
		each!(GroupKind, &mut self.0, group => group.set_priority(priority))
	}
}

/// `options` for one of the transports, whose groups `group` picks.
fn options<'a, G>(
	options: poll::SendOptions<'a, SendGroup>,
	group: impl FnOnce(&'a SendGroup) -> Option<&'a G>,
) -> poll::SendOptions<'a, G> {
	poll::SendOptions {
		group: options.group.and_then(group),
		priority: options.priority,
	}
}

impl poll::Session for Session {
	type SendStream = SendStream;
	type RecvStream = RecvStream;
	type Error = SessionError;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<RecvStream, SessionError>> {
		each!(Kind, &self.0, session => poll::Session::poll_accept_uni(session, waiter).map_ok(Into::into).map_err(SessionError::from))
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<poll::BiStreams<Self>, SessionError>> {
		each!(Kind, &self.0, session => {
			poll::Session::poll_accept_bi(session, waiter).map_ok(|(send, recv)| (send.into(), recv.into())).map_err(SessionError::from)
		})
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		send: poll::SendOptions<'_, SendGroup>,
	) -> Poll<Result<SendStream, SessionError>> {
		match &self.0 {
			Kind::Quic(session) => poll::Session::poll_open_uni(session, waiter, options(send, SendGroup::quic))
				.map_ok(Into::into)
				.map_err(SessionError::from),
			Kind::Qmux(session) => poll::Session::poll_open_uni(session, waiter, options(send, SendGroup::qmux))
				.map_ok(Into::into)
				.map_err(SessionError::from),
		}
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		send: poll::SendOptions<'_, SendGroup>,
	) -> Poll<Result<poll::BiStreams<Self>, SessionError>> {
		match &self.0 {
			Kind::Quic(session) => poll::Session::poll_open_bi(session, waiter, options(send, SendGroup::quic))
				.map_ok(|(send, recv)| (send.into(), recv.into()))
				.map_err(SessionError::from),
			Kind::Qmux(session) => poll::Session::poll_open_bi(session, waiter, options(send, SendGroup::qmux))
				.map_ok(|(send, recv)| (send.into(), recv.into()))
				.map_err(SessionError::from),
		}
	}

	fn send_group(&self, priority: i64) -> Option<SendGroup> {
		Some(SendGroup(match &self.0 {
			Kind::Quic(session) => GroupKind::Quic(poll::Session::send_group(session, priority)?),
			Kind::Qmux(session) => GroupKind::Qmux(poll::Session::send_group(session, priority)?),
		}))
	}

	fn send_datagram(&self, payload: Bytes, send: poll::SendOptions<'_, SendGroup>) -> Result<(), SessionError> {
		match &self.0 {
			Kind::Quic(session) => poll::Session::send_datagram(session, payload, options(send, SendGroup::quic))?,
			Kind::Qmux(session) => poll::Session::send_datagram(session, payload, options(send, SendGroup::qmux))?,
		}
		Ok(())
	}

	fn send_datagram_by(
		&self,
		payload: Bytes,
		send: poll::SendOptions<'_, SendGroup>,
		deadline: kio::clock::Instant,
	) -> Result<(), SessionError> {
		match &self.0 {
			Kind::Quic(session) => {
				poll::Session::send_datagram_by(session, payload, options(send, SendGroup::quic), deadline)?
			}
			Kind::Qmux(session) => {
				poll::Session::send_datagram_by(session, payload, options(send, SendGroup::qmux), deadline)?
			}
		}
		Ok(())
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, SessionError>> {
		each!(Kind, &self.0, session => poll::Session::poll_recv_datagram(session, waiter).map_err(SessionError::from))
	}

	fn max_datagram_size(&self) -> usize {
		each!(Kind, &self.0, session => poll::Session::max_datagram_size(session))
	}

	fn protocol(&self) -> Option<&str> {
		each!(Kind, &self.0, session => poll::Session::protocol(session))
	}

	fn address(&self) -> transport::Address {
		each!(Kind, &self.0, session => poll::Session::address(session))
	}

	fn close(&self, code: u32, reason: &str) {
		each!(Kind, &self.0, session => poll::Session::close(session, code, reason))
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<SessionError> {
		each!(Kind, &self.0, session => poll::Session::poll_closed(session, waiter).map(Into::into))
	}

	fn metrics(&self) -> impl Metrics {
		match &self.0 {
			Kind::Quic(session) => Measured::Quic(poll::Session::metrics(session)),
			Kind::Qmux(session) => Measured::Qmux(poll::Session::metrics(session)),
		}
	}

	fn wire(&self) -> Option<transport::Wire> {
		each!(Kind, &self.0, session => poll::Session::wire(session))
	}

	fn probe(&self) -> Option<transport::Probe> {
		each!(Kind, &self.0, session => poll::Session::probe(session))
	}

	fn receive_window(&self) -> Option<transport::ReceiveWindow> {
		each!(Kind, &self.0, session => poll::Session::receive_window(session))
	}

	fn peer_acks(&self) -> bool {
		each!(Kind, &self.0, session => poll::Session::peer_acks(session))
	}

	fn reliable_reset(&self) -> bool {
		each!(Kind, &self.0, session => poll::Session::reliable_reset(session))
	}

	fn set_limits(&self, limits: transport::Limits) -> Result<(), transport::LimitsError> {
		each!(Kind, &self.0, session => poll::Session::set_limits(session, limits))
	}

	fn probes(&self) -> bool {
		each!(Kind, &self.0, session => poll::Session::probes(session))
	}

	fn poll_liveness(&self, waiter: &kio::Waiter, last: transport::Liveness) -> Poll<transport::Liveness> {
		each!(Kind, &self.0, session => poll::Session::poll_liveness(session, waiter, last))
	}
}

/// What [`Session`]'s transport measured.
enum Measured<A, B> {
	Quic(A),
	Qmux(B),
}

impl<A: Metrics, B: Metrics> Metrics for Measured<A, B> {
	fn bytes_lost(&self) -> Option<u64> {
		each!(Self, self, metrics => metrics.bytes_lost())
	}

	fn packets_sent(&self) -> Option<u64> {
		each!(Self, self, metrics => metrics.packets_sent())
	}

	fn packets_received(&self) -> Option<u64> {
		each!(Self, self, metrics => metrics.packets_received())
	}

	fn packets_lost(&self) -> Option<u64> {
		each!(Self, self, metrics => metrics.packets_lost())
	}

	fn rtt(&self) -> Option<std::time::Duration> {
		each!(Self, self, metrics => metrics.rtt())
	}

	fn min_rtt(&self) -> Option<std::time::Duration> {
		each!(Self, self, metrics => metrics.min_rtt())
	}

	fn estimated_send_rate(&self) -> Option<kixel_net::Rate> {
		each!(Self, self, metrics => metrics.estimated_send_rate())
	}

	fn streams_evicted(&self) -> Option<u64> {
		each!(Self, self, metrics => metrics.streams_evicted())
	}
}

/// The outgoing half of a [`Session`]'s stream.
pub struct SendStream(SendKind);

#[expect(clippy::large_enum_variant, reason = "a stream buffers far more than the difference")]
enum SendKind {
	Quic(web::send::Stream),
	Qmux(qmux::SendStream),
}

impl From<web::send::Stream> for SendStream {
	fn from(stream: web::send::Stream) -> Self {
		Self(SendKind::Quic(stream))
	}
}

impl From<qmux::SendStream> for SendStream {
	fn from(stream: qmux::SendStream) -> Self {
		Self(SendKind::Qmux(stream))
	}
}

/// A position in a [`SendStream`].
pub struct Offset(OffsetKind);

enum OffsetKind {
	Quic(<web::send::Stream as poll::SendStream>::Offset),
	Qmux(<qmux::SendStream as poll::SendStream>::Offset),
}

impl OffsetKind {
	fn quic(&self) -> Option<&<web::send::Stream as poll::SendStream>::Offset> {
		match self {
			Self::Quic(offset) => Some(offset),
			Self::Qmux(_) => None,
		}
	}

	fn qmux(&self) -> Option<&<qmux::SendStream as poll::SendStream>::Offset> {
		match self {
			Self::Quic(_) => None,
			Self::Qmux(offset) => Some(offset),
		}
	}
}

/// `deadline` for one of the transports, whose offsets `offset` picks.
fn own<'a, O>(
	deadline: Option<poll::Deadline<'a, Offset>>,
	offset: impl FnOnce(&'a OffsetKind) -> Option<&'a O>,
) -> Option<poll::Deadline<'a, O>> {
	deadline.map(|erased| {
		let mut deadline = poll::Deadline::new(erased.at, erased.code);
		deadline.offset = erased.offset.and_then(|at| offset(&at.0));
		deadline
	})
}

/// Run `$body` with a stream and an offset it minted, or `$other` for another transport's.
macro_rules! at {
	($stream:expr, $offset:expr, ($inner:ident, $at:ident) => $body:expr, $other:expr) => {
		match ($stream, $offset) {
			(SendKind::Quic($inner), OffsetKind::Quic($at)) => $body,
			(SendKind::Qmux($inner), OffsetKind::Qmux($at)) => $body,
			_ => $other,
		}
	};
}

impl poll::SendStream for SendStream {
	type Error = SessionError;
	type Group = SendGroup;
	type Offset = Offset;

	fn offset(&self) -> Offset {
		Offset(match &self.0 {
			SendKind::Quic(stream) => OffsetKind::Quic(poll::SendStream::offset(stream)),
			SendKind::Qmux(stream) => OffsetKind::Qmux(poll::SendStream::offset(stream)),
		})
	}

	fn poll_acked(&self, waiter: &kio::Waiter, offset: &Offset) -> Poll<Result<(), SessionError>> {
		at!(&self.0, &offset.0, (stream, offset) => {
			poll::SendStream::poll_acked(stream, waiter, offset).map_err(SessionError::from)
		}, Poll::Pending)
	}

	fn observe_acks(&self, offset: &Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		at!(&self.0, &offset.0, (stream, offset) => poll::SendStream::observe_acks(stream, offset, report), ())
	}

	fn unsent(&self, offset: &Offset) -> u64 {
		at!(&self.0, &offset.0, (stream, offset) => poll::SendStream::unsent(stream, offset), 0)
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, SessionError>> {
		each!(SendKind, &mut self.0, stream => poll::SendStream::poll_write(stream, waiter, buf).map_err(SessionError::from))
	}

	fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, SessionError>> {
		each!(SendKind, &mut self.0, stream => {
			poll::SendStream::poll_write_buf(stream, waiter, buf).map_err(SessionError::from)
		})
	}

	fn poll_write_buf_fin<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, SessionError>> {
		each!(SendKind, &mut self.0, stream => {
			poll::SendStream::poll_write_buf_fin(stream, waiter, buf).map_err(SessionError::from)
		})
	}

	fn set_priority(&mut self, priority: i64) {
		each!(SendKind, &mut self.0, stream => poll::SendStream::set_priority(stream, priority))
	}

	fn set_group(&mut self, group: &SendGroup) {
		match (&mut self.0, &group.0) {
			(SendKind::Quic(stream), GroupKind::Quic(group)) => poll::SendStream::set_group(stream, group),
			(SendKind::Qmux(stream), GroupKind::Qmux(group)) => poll::SendStream::set_group(stream, group),
			_ => {}
		}
	}

	fn finish(&mut self) -> Result<(), SessionError> {
		each!(SendKind, &mut self.0, stream => Ok(poll::SendStream::finish(stream)?))
	}

	fn reset(&mut self, code: u32) {
		each!(SendKind, &mut self.0, stream => poll::SendStream::reset(stream, code))
	}

	fn reset_at(&mut self, offset: &Offset, code: u32) {
		at!(&mut self.0, &offset.0, (stream, offset) => poll::SendStream::reset_at(stream, offset, code), ())
	}

	fn set_deadline(&mut self, deadline: Option<poll::Deadline<'_, Offset>>) -> bool {
		match &mut self.0 {
			SendKind::Quic(stream) => poll::SendStream::set_deadline(stream, own(deadline, OffsetKind::quic)),
			SendKind::Qmux(stream) => poll::SendStream::set_deadline(stream, own(deadline, OffsetKind::qmux)),
		}
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), SessionError>> {
		each!(SendKind, &self.0, stream => poll::SendStream::poll_closed(stream, waiter).map_err(SessionError::from))
	}
}

/// The incoming half of a [`Session`]'s stream.
pub struct RecvStream(RecvKind);

enum RecvKind {
	Quic(web::recv::Stream),
	Qmux(qmux::RecvStream),
}

impl From<web::recv::Stream> for RecvStream {
	fn from(stream: web::recv::Stream) -> Self {
		Self(RecvKind::Quic(stream))
	}
}

impl From<qmux::RecvStream> for RecvStream {
	fn from(stream: qmux::RecvStream) -> Self {
		Self(RecvKind::Qmux(stream))
	}
}

impl poll::RecvStream for RecvStream {
	type Error = SessionError;
	type Lease<'a> = Lease<'a>;

	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Lease<'_>, SessionError>> {
		match &mut self.0 {
			RecvKind::Quic(stream) => poll::RecvStream::poll_lease(stream, waiter, want)
				.map_ok(|lease| Lease(LeaseKind::Quic(lease)))
				.map_err(SessionError::from),
			RecvKind::Qmux(stream) => poll::RecvStream::poll_lease(stream, waiter, want)
				.map_ok(|lease| Lease(LeaseKind::Qmux(lease)))
				.map_err(SessionError::from),
		}
	}

	fn set_priority(&mut self, priority: i64) {
		each!(RecvKind, &mut self.0, stream => poll::RecvStream::set_priority(stream, priority))
	}

	fn stop(&mut self, code: u32) {
		each!(RecvKind, &mut self.0, stream => poll::RecvStream::stop(stream, code))
	}

	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<SessionError> {
		each!(RecvKind, &mut self.0, stream => poll::RecvStream::poll_reset(stream, waiter).map(Into::into))
	}

	fn set_window(&mut self, window: u64) -> Option<u64> {
		each!(RecvKind, &mut self.0, stream => poll::RecvStream::set_window(stream, window))
	}

	fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, SessionError>> {
		each!(RecvKind, &mut self.0, stream => {
			poll::RecvStream::poll_read_chunk(stream, waiter, max).map_err(SessionError::from)
		})
	}
}

/// Bytes leased from a [`RecvStream`].
pub struct Lease<'a>(LeaseKind<'a>);

enum LeaseKind<'a> {
	Quic(<web::recv::Stream as poll::RecvStream>::Lease<'a>),
	Qmux(<qmux::RecvStream as poll::RecvStream>::Lease<'a>),
}

impl Buf for Lease<'_> {
	fn remaining(&self) -> usize {
		each!(LeaseKind, &self.0, lease => lease.remaining())
	}

	fn chunk(&self) -> &[u8] {
		each!(LeaseKind, &self.0, lease => lease.chunk())
	}

	fn advance(&mut self, count: usize) {
		each!(LeaseKind, &mut self.0, lease => lease.advance(count))
	}

	fn copy_to_bytes(&mut self, len: usize) -> Bytes {
		each!(LeaseKind, &mut self.0, lease => lease.copy_to_bytes(len))
	}
}

impl poll::Lease for Lease<'_> {
	fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		let (quic, qmux) = match &self.0 {
			LeaseKind::Quic(lease) => (Some(poll::Lease::chunks(lease)), None),
			LeaseKind::Qmux(lease) => (None, Some(poll::Lease::chunks(lease))),
		};
		quic.into_iter().flatten().chain(qmux.into_iter().flatten())
	}

	fn is_fin(&self) -> bool {
		each!(LeaseKind, &self.0, lease => poll::Lease::is_fin(lease))
	}

	fn release(self) {
		each!(LeaseKind, self.0, lease => poll::Lease::release(lease))
	}

	fn set_window(&mut self, window: u64) {
		each!(LeaseKind, &mut self.0, lease => poll::Lease::set_window(lease, window))
	}
}
