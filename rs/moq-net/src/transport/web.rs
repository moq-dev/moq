//! Sorts the streams a WebTransport peer opens by their HTTP/3 headers.
//!
//! Only for moq-tokio and moq-uring, behind the `_web` feature: each implements [`Connection`]
//! and [`Recv`] for its own QUIC driver and shares the rest. Semver still applies, since their
//! published versions accept any later compatible moq-net: a new required method breaks them.

use std::{
	collections::VecDeque,
	fmt::Debug,
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicU32, Ordering},
	},
	task::{Context, Poll, ready},
	time::Duration,
};

use bytes::Buf;
use futures_util::stream::{FuturesUnordered, StreamExt};
use kio::Waiter;

use super::poll::Lease;

/// How many streams or datagrams one poll sorts before it yields, as the session accept loops do.
pub const SORT_BUDGET: u32 = 32;

/// The type of the unidirectional stream that carries a peer's SETTINGS.
const CONTROL: u64 = 0x00;
const QPACK_ENCODER: u64 = 0x02;
const QPACK_DECODER: u64 = 0x03;
/// What a WebTransport bidirectional stream leads with, ahead of its session.
const WEBTRANSPORT_BI: u64 = 0x41;
/// What a WebTransport unidirectional stream leads with, ahead of its session.
const WEBTRANSPORT_UNI: u64 = 0x54;

/// The longest header: a type and a session, each a varint of at most 8 bytes.
const HEADER: usize = 16;

/// How long a peer that ended a stream with WT_SESSION_GONE has to say why the session closed.
///
/// A closing peer may hold its capsule until our streams end, for its own grace of `3 RTT` or
/// 1 s, so this leaves as long again for the capsule to arrive. Capped at 10 s, since a peer
/// that delays its acknowledgements picks the RTT.
pub fn gone_grace(rtt: Duration) -> Duration {
	let close = rtt.saturating_mul(3).max(Duration::from_secs(1));
	close.saturating_mul(2).min(Duration::from_secs(10))
}

/// A QUIC connection whose incoming streams a [`Sorter`] sorts.
pub trait Connection {
	/// The send half of a bidirectional stream.
	type Send: Unpin;
	/// An incoming stream.
	type Recv: Recv;
	/// Why the connection ended.
	type Error: Clone;

	/// The next unidirectional stream the peer opened.
	fn poll_accept_uni(&self, waiter: &Waiter) -> Poll<Result<Self::Recv, Self::Error>>;
	/// The next bidirectional stream the peer opened.
	#[expect(clippy::type_complexity, reason = "a stream's halves, as a session accepts them")]
	fn poll_accept_bi(&self, waiter: &Waiter) -> Poll<Result<(Self::Send, Self::Recv), Self::Error>>;
}

/// An incoming QUIC stream, dropped to stop it.
pub trait Recv: Unpin {
	/// Names the stream on its connection.
	type Id;
	/// Why a read failed.
	type Error: Debug;
	/// Bytes that arrived, as [`RecvStream::Lease`](super::poll::RecvStream::Lease).
	type Lease<'a>: Lease
	where
		Self: 'a;

	/// The stream's ID.
	fn id(&self) -> Self::Id;
	/// Whether a read reached the stream's end, which returned its stream credit to the peer.
	fn is_ended(&self) -> bool;
	/// Lease the unread bytes once `want` have arrived, or the stream ended, as
	/// [`RecvStream::poll_lease`](super::poll::RecvStream::poll_lease).
	fn poll_lease(&mut self, waiter: &Waiter, want: usize) -> Poll<Result<Self::Lease<'_>, Self::Error>>;
}

/// The streams a WebTransport peer opened, sorted by their headers from the HTTP/3 handshake to
/// the session's end.
///
/// It keeps the peer's critical streams, those still mid-header, and those
/// [`Self::poll_control`] came across, all of which hold the peer's stream credit. Any other is
/// handed over, or dropped, as soon as its header is read.
///
/// The critical streams are the control stream, once [`Self::keep_control`] takes it back, and
/// the QPACK ones, since closing any of them ends the peer's HTTP/3 connection. Every poll for a
/// unidirectional stream discards what arrived on them, so they never hold connection credit
/// from the session's own streams for long.
///
/// Every poll sorts a bounded number of streams, then wakes its waiter and returns `Pending`.
pub struct Sorter<C: Connection> {
	uni: Headers<(), C::Recv, C::Error>,
	bi: Headers<C::Send, C::Recv, C::Error>,
	/// WebTransport streams that arrived ahead of the control stream, with the session each names.
	early: VecDeque<(u64, C::Recv)>,
	critical: FuturesUnordered<Critical<C::Recv>>,
	budget: Budget,
}

impl<C: Connection> Default for Sorter<C> {
	fn default() -> Self {
		Self {
			uni: Headers::new(WEBTRANSPORT_UNI),
			bi: Headers::new(WEBTRANSPORT_BI),
			early: VecDeque::new(),
			critical: FuturesUnordered::new(),
			budget: Budget::default(),
		}
	}
}

impl<C: Connection> Sorter<C> {
	/// The peer's control stream, positioned after its type. Hand it back with
	/// [`Self::keep_control`] once its SETTINGS are read.
	///
	/// QPACK and an eager peer's WebTransport streams may arrive ahead of it, and one that stalls
	/// mid-header does not hold it off. A WebTransport stream is kept for the session only while
	/// it holds the peer's stream credit, which bounds how many are: one that ended with its
	/// header returned it, and carries nothing.
	pub fn poll_control(&mut self, conn: &C, waiter: &Waiter) -> Poll<Result<C::Recv, C::Error>> {
		self.budget.refill();
		loop {
			match self.next_uni(conn, waiter) {
				Ok(Uni::Control(recv)) => return Poll::Ready(Ok(recv)),
				Ok(Uni::WebTransport(_, recv)) if recv.is_ended() => {
					tracing::debug!("dropping an empty stream ahead of SETTINGS");
				}
				Ok(Uni::WebTransport(session, recv)) => self.early.push_back((session, recv)),
				Err(stop) => return stop.poll(),
			}
		}
	}

	/// Hold the peer's control stream open until this drops, discarding whatever follows the
	/// SETTINGS already read off it.
	pub fn keep_control(&mut self, control: C::Recv) {
		self.keep(CONTROL, control);
	}

	/// The next unidirectional stream of `session`, positioned after its header.
	pub fn poll_accept_uni(&mut self, conn: &C, session: u64, waiter: &Waiter) -> Poll<Result<C::Recv, C::Error>> {
		self.budget.refill();
		self.session_uni(conn, session, waiter)
			.map_or_else(Stop::poll, |recv| Poll::Ready(Ok(recv)))
	}

	/// The next bidirectional stream of `session`, positioned after its header.
	#[expect(
		clippy::type_complexity,
		reason = "a stream's halves, as the connection accepts them"
	)]
	pub fn poll_accept_bi(
		&mut self,
		conn: &C,
		session: u64,
		waiter: &Waiter,
	) -> Poll<Result<(C::Send, C::Recv), C::Error>> {
		self.budget.refill();
		self.session_bi(conn, session, waiter)
			.map_or_else(Stop::poll, |stream| Poll::Ready(Ok(stream)))
	}

	/// Hand every stream of `session` that arrived to `end`, with the send half of a
	/// bidirectional one. Ready once each arrival is sorted or mid-header, so a yield is never
	/// mistaken for that.
	///
	/// It takes the waiters the accepts poll with, one of each kind, as it replaces their
	/// registrations.
	pub fn poll_drain(
		&mut self,
		conn: &C,
		session: u64,
		[uni, bi]: [&Waiter; 2],
		mut end: impl FnMut(Option<C::Send>, C::Recv),
	) -> Poll<()> {
		self.budget.refill();
		loop {
			match self.session_uni(conn, session, uni) {
				Ok(recv) => end(None, recv),
				Err(Stop::Yielded) => return Poll::Pending,
				Err(Stop::Drained | Stop::Ended(_)) => break,
			}
		}
		loop {
			match self.session_bi(conn, session, bi) {
				Ok((send, recv)) => end(Some(send), recv),
				Err(Stop::Yielded) => return Poll::Pending,
				Err(Stop::Drained | Stop::Ended(_)) => return Poll::Ready(()),
			}
		}
	}

	/// The streams a close must leave open: the critical ones, and those still mid-header, which
	/// may be.
	pub fn critical(&self) -> impl Iterator<Item = <C::Recv as Recv>::Id> + '_ {
		let critical = self.critical.iter().map(|critical| critical.recv.id());
		critical.chain(self.uni.ids()).chain(self.bi.ids())
	}

	/// Keep a critical stream of type `typ`, unless one is open already.
	fn keep(&mut self, typ: u64, recv: C::Recv) {
		if self.critical.iter().any(|critical| critical.typ == typ) {
			tracing::debug!(typ, "ignoring a second critical stream");
			return;
		}
		self.critical.push(Critical {
			typ,
			recv,
			park: Default::default(),
		});
	}

	/// The next control or WebTransport stream.
	fn next_uni(&mut self, conn: &C, waiter: &Waiter) -> Result<Uni<C::Recv>, Stop<C::Error>> {
		loop {
			// Ahead of every arrival, so a peer that keeps opening streams still gets this credit
			// back, and again once one is kept, so it waits for its own bytes. Polls only those
			// more bytes arrived for.
			while let Poll::Ready(Some(())) = self.critical.poll_next_unpin(&mut waiter.context()) {}
			let accept = |waiter: &Waiter| conn.poll_accept_uni(waiter).map_ok(|recv| ((), recv));
			let (header, (), recv) = self.uni.next(waiter, &self.budget, accept)?;
			match header {
				Header::WebTransport(session) => return Ok(Uni::WebTransport(session, recv)),
				Header::Other(CONTROL) => return Ok(Uni::Control(recv)),
				Header::Other(typ @ (QPACK_ENCODER | QPACK_DECODER)) => self.keep(typ, recv),
				Header::Other(typ) => tracing::debug!(typ, "ignoring an unknown unidirectional stream"),
			}
		}
	}

	fn session_uni(&mut self, conn: &C, session: u64, waiter: &Waiter) -> Result<C::Recv, Stop<C::Error>> {
		loop {
			let next = if self.early.is_empty() {
				self.next_uni(conn, waiter)?
			} else {
				self.budget.pass(waiter)?;
				let (session, recv) = self.early.pop_front().expect("not empty");
				Uni::WebTransport(session, recv)
			};
			match next {
				Uni::WebTransport(id, recv) if id == session => return Ok(recv),
				Uni::WebTransport(id, _) => tracing::debug!(id, "dropping a stream for an unknown session"),
				Uni::Control(_) => tracing::debug!("ignoring a second control stream"),
			}
		}
	}

	#[expect(
		clippy::type_complexity,
		reason = "a stream's halves, as the connection accepts them"
	)]
	fn session_bi(&mut self, conn: &C, session: u64, waiter: &Waiter) -> Result<(C::Send, C::Recv), Stop<C::Error>> {
		loop {
			let accept = |waiter: &Waiter| conn.poll_accept_bi(waiter);
			match self.bi.next(waiter, &self.budget, accept)? {
				(Header::WebTransport(id), send, recv) if id == session => return Ok((send, recv)),
				(Header::WebTransport(id), ..) => tracing::debug!(id, "dropping a stream for an unknown session"),
				(Header::Other(typ), ..) => tracing::debug!(typ, "ignoring an unknown bidirectional stream"),
			}
		}
	}
}

/// A unidirectional stream that is not the sorter's to keep or drop.
enum Uni<R> {
	Control(R),
	/// A WebTransport stream and the session it names.
	WebTransport(u64, R),
}

/// Why sorting stopped short of a stream for the caller.
enum Stop<E> {
	/// The connection ended, and every stream it delivered was sorted.
	Ended(E),
	/// Every arrival is sorted or mid-header. The next one, or more of a header, wakes the waiter.
	Drained,
	/// The budget ran out with streams perhaps left to sort, and the waiter was woken to go on.
	Yielded,
}

impl<E> Stop<E> {
	fn poll<T>(self) -> Poll<Result<T, E>> {
		match self {
			Self::Ended(err) => Poll::Ready(Err(err)),
			Self::Drained | Self::Yielded => Poll::Pending,
		}
	}
}

/// How many more accepts and header reads this poll may make.
///
/// Shared with every [`Pending`], not a [`kio::coop::Budget`]: [`FuturesUnordered`] reads every
/// header more bytes arrived for before it reports that none is complete, which a budget
/// outside it cannot see. Only whoever has the [`Sorter`] borrowed touches it, so the load and
/// store never race.
#[derive(Clone, Default)]
struct Budget(Arc<AtomicU32>);

impl Budget {
	/// Start a poll.
	fn refill(&self) {
		self.0.store(SORT_BUDGET, Ordering::Relaxed);
	}

	/// Take one, or false once none is left.
	fn spend(&self) -> bool {
		let left = self.0.load(Ordering::Relaxed);
		self.0.store(left.saturating_sub(1), Ordering::Relaxed);
		left > 0
	}

	/// Take one, or wake `waiter` to go on in another poll.
	fn pass<E>(&self, waiter: &Waiter) -> Result<(), Stop<E>> {
		if self.spend() {
			return Ok(());
		}
		waiter.waker().wake_by_ref();
		Err(Stop::Yielded)
	}
}

/// What a stream's header says it is.
enum Header {
	/// A WebTransport stream of this session.
	WebTransport(u64),
	/// Any other type.
	Other(u64),
}

impl Header {
	/// Decode a header and its length off the front of `buf`, or `None` while it is cut short.
	fn decode(buf: &[u8], webtransport: u64) -> Option<(Self, usize)> {
		let (typ, start) = varint(buf, 0)?;
		if typ != webtransport {
			return Some((Self::Other(typ), start));
		}
		let (session, end) = varint(buf, start)?;
		Some((Self::WebTransport(session), end))
	}
}

/// Decode the QUIC varint at `start` and where it ends, or `None` while `buf` cuts it short.
fn varint(buf: &[u8], start: usize) -> Option<(u64, usize)> {
	let first = *buf.get(start)?;
	let end = start + (1 << (first >> 6));
	let rest = buf.get(start + 1..end)?;
	let value = rest
		.iter()
		.fold(u64::from(first & 0x3f), |value, byte| (value << 8) | u64::from(*byte));
	Some((value, end))
}

/// One kind of stream, unidirectional or bidirectional, with every header read at once.
struct Headers<S, R, E> {
	/// The type a WebTransport stream leads with.
	webtransport: u64,
	park: kio::Park,
	/// Reported once no header is left to read.
	end: Option<E>,
	pending: FuturesUnordered<Pending<S, R>>,
}

impl<S: Unpin, R: Recv, E: Clone> Headers<S, R, E> {
	fn new(webtransport: u64) -> Self {
		Self {
			webtransport,
			park: Default::default(),
			end: None,
			pending: FuturesUnordered::new(),
		}
	}

	/// The next stream whose header is complete.
	fn next(
		&mut self,
		waiter: &Waiter,
		budget: &Budget,
		accept: impl Fn(&Waiter) -> Poll<Result<(S, R), E>>,
	) -> Result<(Header, S, R), Stop<E>> {
		let cx = &mut waiter.context();
		loop {
			budget.pass(waiter)?;
			if self.end.is_none()
				&& let Poll::Ready(accepted) = self.park.poll(cx, &accept)
			{
				let (send, mut recv) = match accepted {
					Ok(stream) => stream,
					Err(err) => {
						self.end = Some(err);
						continue;
					}
				};
				// Most headers arrive whole, so read one in place before giving it a task.
				let mut partial = Partial::default();
				match partial.poll(&mut recv, &Waiter::noop(), self.webtransport) {
					Poll::Ready(Some(header)) => return Ok((header, send, recv)),
					Poll::Ready(None) => {}
					Poll::Pending => self.pending.push(Pending {
						stream: Some((send, recv)),
						partial,
						webtransport: self.webtransport,
						park: Default::default(),
						budget: budget.clone(),
					}),
				}
				continue;
			}

			// Polls only the headers more bytes arrived for.
			match (self.pending.poll_next_unpin(cx), &self.end) {
				(Poll::Ready(Some(Some(sorted))), _) => return Ok(sorted),
				(Poll::Ready(Some(None)), _) => {}
				(Poll::Ready(None), Some(err)) => return Err(Stop::Ended(err.clone())),
				_ => {
					// A header the budget left unread looks no different from one still short.
					budget.pass(waiter)?;
					return Err(Stop::Drained);
				}
			}
		}
	}

	/// The streams still mid-header.
	fn ids(&self) -> impl Iterator<Item = R::Id> + '_ {
		self.pending
			.iter()
			.filter_map(|pending| pending.stream.as_ref())
			.map(|(_, recv)| recv.id())
	}
}

/// A stream whose header is being read, resolving to `None` if it ends first.
struct Pending<S, R> {
	/// Taken once the header is complete.
	stream: Option<(S, R)>,
	partial: Partial,
	webtransport: u64,
	park: kio::Park,
	budget: Budget,
}

impl<S: Unpin, R: Recv> Future for Pending<S, R> {
	type Output = Option<(Header, S, R)>;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.get_mut();
		if !this.budget.spend() {
			// Still queued, so the read happens in another poll.
			cx.waker().wake_by_ref();
			return Poll::Pending;
		}
		let (_, recv) = this.stream.as_mut().expect("polled after it was sorted");
		let header = ready!(
			this.park
				.poll(cx, |waiter| this.partial.poll(recv, waiter, this.webtransport))
		);
		let stream = this.stream.take();
		Poll::Ready(header.zip(stream).map(|(header, (send, recv))| (header, send, recv)))
	}
}

/// An open critical stream, resolving once it ended, however it did.
///
/// What arrives on it is discarded, which returns its credit. Leaving it unread instead would
/// hold that credit from every other stream on the connection.
struct Critical<R> {
	/// The type it led with.
	typ: u64,
	recv: R,
	park: kio::Park,
}

impl<R: Recv> Future for Critical<R> {
	type Output = ();

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
		let Self { typ, recv, park } = self.get_mut();
		let ended = ready!(park.poll(cx, |waiter| poll_discard(recv, waiter)));
		if ended {
			tracing::debug!(typ, "the peer ended a critical stream");
			return Poll::Ready(());
		}
		// The next poll waits for more, so a peer that never stops sending can't hold this one.
		cx.waker().wake_by_ref();
		Poll::Pending
	}
}

/// Discard what arrived on `recv`, returning its credit, and whether the stream ended there.
fn poll_discard<R: Recv>(recv: &mut R, waiter: &Waiter) -> Poll<bool> {
	let Ok(mut lease) = ready!(recv.poll_lease(waiter, 1)) else {
		return Poll::Ready(true);
	};
	let ended = lease.is_fin();
	lease.advance(lease.remaining());
	lease.release();
	Poll::Ready(ended)
}

/// The start of a header.
///
/// Its bytes are taken off the stream as they arrive: each left there would hold its credit and
/// keep the whole receive buffer it came in.
#[derive(Default)]
struct Partial {
	buf: [u8; HEADER],
	len: usize,
}

impl Partial {
	/// Read the rest of `recv`'s header, never past it, or `None` if the stream ends first.
	fn poll<R: Recv>(&mut self, recv: &mut R, waiter: &Waiter, webtransport: u64) -> Poll<Option<Header>> {
		loop {
			let mut lease = match ready!(recv.poll_lease(waiter, 1)) {
				Ok(lease) => lease,
				// moq resets streams early as a matter of course, which loses the header with them.
				Err(err) => {
					tracing::debug!(?err, "dropping a stream without a usable header");
					return Poll::Ready(None);
				}
			};
			let start = self.len;
			for chunk in lease.chunks() {
				let take = chunk.len().min(HEADER - self.len);
				self.buf[self.len..self.len + take].copy_from_slice(&chunk[..take]);
				self.len += take;
			}
			let header = Header::decode(&self.buf[..self.len], webtransport);
			let end = header.as_ref().map_or(self.len, |(_, end)| *end);
			let ended = lease.is_fin();
			lease.advance(end - start);
			lease.release();
			if let Some((header, _)) = header {
				return Poll::Ready(Some(header));
			}
			if ended {
				tracing::debug!("dropping a stream that ended before its header");
				return Poll::Ready(None);
			}
		}
	}
}

#[cfg(test)]
mod test;
