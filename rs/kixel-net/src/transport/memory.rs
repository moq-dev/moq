//! An in-memory [`poll::Session`] pair: two peers in one process, no sockets or crypto.
//!
//! Each stream is a channel of [`Bytes`] messages: a write queues each contiguous chunk and a read
//! hands it back, the same allocation, so a payload crosses without a copy. A read with a
//! smaller limit splits the message, still without a copy.
//!
//! Each stream's channel is bounded by [`Config::stream_buffer`] queued bytes, and a write
//! pends while it is full, so a slow reader throttles only its own stream. A chunk accepted
//! while the channel has room may overshoot the bound.
//!
//! [`Config::max_concurrent_uni_streams`] and [`Config::max_concurrent_bi_streams`] bound
//! the streams each side has open toward its peer, as QUIC's stream credit does: an open
//! pends until the peer is done with one.
//!
//! [`finish`](poll::SendStream::finish) closes the channel cleanly once its messages are
//! read. A [`reset`](poll::SendStream::reset) or [`stop`](poll::RecvStream::stop) closes it
//! with a code and drops what it queued, except that a
//! [`reset_at`](poll::SendStream::reset_at) keeps the bytes before its offset for the reader
//! ahead of the code. Closing the session keeps queued messages
//! readable, and leaves streams as they were, so the peer reads them, then the close.
//!
//! Reads return the channel's room as they go, so streams lease through
//! [`Buffered`](poll::Buffered) and are not bounded by a receive window.
//!
//! Datagrams ignore their send options, and are dropped when oversized or when the
//! peer's queue is full, as a network would.
//!
//! [`Config::latency`] delays each stream message, finish, and reset on the ambient clock, so
//! a mesh of pairs orders its traffic as a network of that latency would. Opens,
//! stops, datagrams, and the session close skip it.

use std::{
	collections::VecDeque,
	pin::Pin,
	sync::Arc,
	task::{Poll, ready},
	time::Duration,
};

use bytes::{Buf, Bytes};

use super::poll;

/// The largest datagram either side sends: QUIC's minimum MTU, so a payload that fits
/// here fits any QUIC path.
const MAX_DATAGRAM_SIZE: usize = 1200;

/// Unread datagrams one side holds before new ones are dropped.
const DATAGRAM_QUEUE: usize = 1024;

/// Keep a small header (up to three nine-byte varints) separate from the shared
/// payload until the reader needs one contiguous buffer.
struct Datagram {
	header: [u8; 32],
	used: usize,
	payload: Bytes,
}

impl Datagram {
	fn take(data: &mut dyn Buf) -> Self {
		let mut header = [0; 32];
		let mut used = 0;
		while data.has_remaining() {
			let len = data.chunk().len();
			if len == data.remaining() || len > header.len() - used {
				break;
			}
			data.copy_to_slice(&mut header[used..used + len]);
			used += len;
		}
		Self {
			header,
			used,
			payload: data.copy_to_bytes(data.remaining()),
		}
	}

	fn into_bytes(self) -> Bytes {
		if self.used == 0 {
			return self.payload;
		}
		let mut body = Vec::with_capacity(self.used + self.payload.len());
		body.extend_from_slice(&self.header[..self.used]);
		body.extend_from_slice(&self.payload);
		body.into()
	}
}

/// The options both sides of a [`pair`] share.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Queued bytes one stream holds before its writer pends. An empty stream always takes
	/// one write, so 0 holds one message at a time.
	pub stream_buffer: usize,
	/// The application protocol both sides report, standing in for a negotiated ALPN.
	pub protocol: Option<String>,
	/// Uni streams one side may have open toward its peer at once, as QUIC's stream credit.
	/// A stream is open until its reader reaches the end, stops, or drops it, accepted or
	/// not. `None` grants credit without limit.
	pub max_concurrent_uni_streams: Option<usize>,
	/// Bidi streams one side may have open toward its peer at once, as QUIC's stream credit.
	/// A stream is open until the peer is done with both halves: its reader reaches the end,
	/// stops, or drops it, and its writer finishes, resets, or drops it. `None` grants credit
	/// without limit.
	pub max_concurrent_bi_streams: Option<usize>,
	/// How long each stream message, finish, and reset takes to reach its reader, on the ambient
	/// clock, and its acknowledgement to return. A reset replaces a finish until that
	/// acknowledgement is back, or the reader takes the finish. Zero does both at once, so a reset
	/// never replaces a finish: a test for one that does needs latency.
	pub latency: Duration,
}

impl Default for Config {
	/// A 1 MiB stream buffer: about a QUIC stream's receive window (quinn's is 1.25 MB), so
	/// a writer pends about where it would against a zero-latency QUIC peer.
	fn default() -> Self {
		Self {
			stream_buffer: 1024 * 1024,
			protocol: None,
			max_concurrent_uni_streams: None,
			max_concurrent_bi_streams: None,
			latency: Duration::ZERO,
		}
	}
}

/// Create two connected sessions: streams one opens, the other accepts.
pub fn pair(config: Config) -> (Session, Session) {
	let conn = Arc::new(Conn {
		close: Default::default(),
		incoming: [Incoming::default(), Incoming::default()],
		#[cfg(test)]
		wire: super::Wire::without_bytes(),
		config,
	});

	let side = |local| Session {
		side: Arc::new(Side {
			conn: conn.clone(),
			local,
		}),
	};

	(side(0), side(1))
}

/// A transport failure: a session close, or a stream's reset or stop.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Either side closed the session, or every handle to one side dropped.
	#[error("session closed: code={code} reason={reason}")]
	Session {
		/// The application close code.
		code: u32,
		/// The application close reason.
		reason: String,
	},

	/// The peer reset the stream with this code.
	#[error("stream reset: code={0}")]
	Reset(u32),

	/// The peer stopped reading the stream with this code.
	#[error("stream stopped: code={0}")]
	Stopped(u32),

	/// This side already finished, reset, or stopped the stream.
	#[error("stream closed")]
	Closed,
}

impl super::Error for Error {
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	fn session_error(&self) -> Option<(u32, String)> {
		match self {
			Self::Session { code, reason } => Some((*code, reason.clone())),
			_ => None,
		}
	}

	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	fn stream_error(&self) -> Option<u32> {
		match self {
			Self::Reset(code) | Self::Stopped(code) => Some(*code),
			_ => None,
		}
	}
}

/// The close both sides see: set once, by whichever side closes first.
type Close = kio::Shared<Option<(u32, String)>>;

/// Poll for the session close, registering `waiter` until it happens.
fn poll_close(close: &Close, waiter: &kio::Waiter) -> Poll<Error> {
	let close = ready!(close.poll(waiter, |close| match close.is_some() {
		true => Poll::Ready(()),
		false => Poll::Pending,
	}));
	let (code, reason) = close.as_ref().expect("closed").clone();
	Poll::Ready(Error::Session { code, reason })
}

/// The session close, if it happened.
fn closed(close: &Close) -> Option<Error> {
	let (code, reason) = close.read().as_ref()?.clone();
	Some(Error::Session { code, reason })
}

/// State shared by both sides of a pair.
struct Conn {
	#[cfg(test)]
	wire: super::Wire,
	config: Config,
	close: Close,
	/// What each side has yet to accept.
	incoming: [Incoming; 2],
}

impl Conn {
	fn close(&self, code: u32, reason: &str) {
		let mut close = self.close.lock();
		if close.is_none() {
			*close = Some((code, reason.to_string()));
		}
	}

	/// A one-way stream, whose halves hold `send` and `recv` until each is done.
	fn stream(&self, send: Option<Credit>, recv: Option<Credit>) -> (SendStream, RecvStream) {
		let channel = kio::Shared::<Channel>::default();
		let writer = SendStream {
			channel: channel.clone(),
			close: self.close.clone(),
			buffer: self.config.stream_buffer,
			latency: self.config.latency,
			state: SendState::Open,
			credit: send,
		};
		let reader = poll::Buffered::new(Chunks {
			channel,
			close: self.close.clone(),
			stopped: false,
			credit: recv,
			landing: None,
			reset_landing: None,
		});
		(writer, reader)
	}
}

/// One open stream's place in its opener's credit, returned once every half holding it is
/// done.
type Credit = Arc<Opened>;

/// Counted in the streams one side has open toward its peer in one direction until dropped.
struct Opened(kio::Shared<usize>);

impl Drop for Opened {
	fn drop(&mut self) {
		*self.0.lock() -= 1;
	}
}

/// Take one stream credit of `max` from `open`, pending until the peer is done with one.
fn poll_credit(
	open: &kio::Shared<usize>,
	max: Option<usize>,
	close: &Close,
	waiter: &kio::Waiter,
) -> Poll<Result<Option<Credit>, Error>> {
	let Some(max) = max else {
		return Poll::Ready(Ok(None));
	};
	// Check the close first, so a credit granted before it is still taken below.
	let closed = poll_close(close, waiter);
	let Poll::Ready(mut taken) = open.poll(waiter, |open| {
		if **open < max {
			return Poll::Ready(());
		}
		Poll::Pending
	}) else {
		return closed.map(Err);
	};
	*taken += 1;
	Poll::Ready(Ok(Some(Arc::new(Opened(open.clone())))))
}

/// Streams and datagrams one side has yet to accept.
struct Incoming {
	uni: kio::Queue<RecvStream>,
	/// The uni streams toward this side still open, against [`Config::max_concurrent_uni_streams`].
	uni_open: kio::Shared<usize>,
	bi: kio::Queue<(SendStream, RecvStream)>,
	/// The bidi streams toward this side still open, against [`Config::max_concurrent_bi_streams`].
	bi_open: kio::Shared<usize>,
	datagrams: kio::Queue<Datagram>,
}

impl Default for Incoming {
	fn default() -> Self {
		Self {
			uni: kio::Queue::new(),
			uni_open: Default::default(),
			bi: kio::Queue::new(),
			bi_open: Default::default(),
			datagrams: kio::Queue::bounded(DATAGRAM_QUEUE),
		}
	}
}

impl Incoming {
	/// Drop everything queued and refuse more, once nothing can accept it.
	fn close(&self) {
		self.uni.close();
		self.bi.close();
		self.datagrams.close();
		while let Ok(Some(_)) = self.uni.try_pop() {}
		while let Ok(Some(_)) = self.bi.try_pop() {}
		while let Ok(Some(_)) = self.datagrams.try_pop() {}
	}
}

/// One end of a pair. Dropping every clone closes the session with code 0, as QUIC
/// closes an abandoned connection.
struct Side {
	conn: Arc<Conn>,
	/// This side's index; the peer is `1 - local`.
	local: usize,
}

impl Side {
	fn incoming(&self) -> &Incoming {
		&self.conn.incoming[self.local]
	}

	fn outgoing(&self) -> &Incoming {
		&self.conn.incoming[1 - self.local]
	}
}

impl Drop for Side {
	fn drop(&mut self) {
		self.conn.close(0, "");
		// Queued streams would otherwise wait for an accept that can never come.
		self.incoming().close();
	}
}

/// One side of an in-memory session, created by [`pair`].
#[derive(Clone)]
pub struct Session {
	side: Arc<Side>,
}

impl Session {
	/// A handle that closes this session without keeping it open, as a cut link would.
	pub fn closer(&self) -> Closer {
		Closer {
			conn: self.side.conn.clone(),
		}
	}

	fn conn(&self) -> &Conn {
		&self.side.conn
	}

	/// Pop from an incoming queue, failing with the close once it is empty.
	fn poll_accept<T>(queue: &kio::Queue<T>, close: &Close, waiter: &kio::Waiter) -> Poll<Result<T, Error>> {
		// Check the close first, so anything queued before it is still handed out below.
		let closed = poll_close(close, waiter);
		if let Poll::Ready(Ok(item)) = queue.poll_pop(waiter) {
			return Poll::Ready(Ok(item));
		}
		closed.map(Err)
	}

	/// Hand `item` to the peer's `queue`, unless the session closed.
	fn open<T>(&self, queue: &kio::Queue<T>, item: T) -> Result<(), Error> {
		if let Some(err) = closed(&self.conn().close) {
			return Err(err);
		}
		// The queue only closes once the peer is gone, which closed the session first.
		queue
			.try_push(item)
			.map_err(|_| closed(&self.conn().close).expect("peer dropped"))
	}
}

/// Closes a [`Session`] from outside it, holding neither side open: the session still
/// closes once both of its handles drop.
#[derive(Clone)]
pub struct Closer {
	conn: Arc<Conn>,
}

impl Closer {
	/// Close the session for both sides, unless it already closed.
	pub fn close(&self, code: u32, reason: &str) {
		self.conn.close(code, reason);
	}

	/// Whether the session has closed, by either side or by this handle.
	pub fn is_closed(&self) -> bool {
		self.conn.close.read().is_some()
	}
}

/// What one side of a pair still holds, read without keeping it alive, for the session fuzz
/// target's leak check.
#[cfg(any(test, feature = "_fuzz", feature = "_test"))]
pub struct Held {
	side: std::sync::Weak<Side>,
	conn: Arc<Conn>,
	local: usize,
}

#[cfg(any(test, feature = "_fuzz", feature = "_test"))]
impl Held {
	/// Whether any handle to this side's session is alive.
	pub fn session(&self) -> bool {
		self.side.strong_count() > 0
	}

	/// Streams the peer opened toward this side that this side is not done with, counted only
	/// under [`Config::max_concurrent_uni_streams`] and [`Config::max_concurrent_bi_streams`].
	pub fn streams(&self) -> usize {
		let incoming = &self.conn.incoming[self.local];
		// One at a time: two guards in one expression would hold both counts' locks at once.
		let uni = *incoming.uni_open.read();
		uni + *incoming.bi_open.read()
	}
}

#[cfg(any(test, feature = "_fuzz", feature = "_test"))]
impl Session {
	/// Watch what this side holds; see [`Held`].
	pub fn held(&self) -> Held {
		Held {
			side: Arc::downgrade(&self.side),
			conn: self.side.conn.clone(),
			local: self.side.local,
		}
	}
}

impl poll::Session for Session {
	type SendStream = SendStream;
	type RecvStream = RecvStream;
	type Error = Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<RecvStream, Error>> {
		Self::poll_accept(&self.side.incoming().uni, &self.side.conn.close, waiter)
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(SendStream, RecvStream), Error>> {
		Self::poll_accept(&self.side.incoming().bi, &self.side.conn.close, waiter)
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		_: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<SendStream, Error>> {
		let outgoing = self.side.outgoing();
		let max = self.conn().config.max_concurrent_uni_streams;
		let credit = ready!(poll_credit(&outgoing.uni_open, max, &self.side.conn.close, waiter))?;
		let (send, recv) = self.conn().stream(None, credit);
		Poll::Ready(self.open(&outgoing.uni, recv).map(|()| send))
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		_: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<(SendStream, RecvStream), Error>> {
		let outgoing = self.side.outgoing();
		let max = self.conn().config.max_concurrent_bi_streams;
		// The peer's halves both hold the credit, so it returns once the peer is done with both.
		let credit = ready!(poll_credit(&outgoing.bi_open, max, &self.side.conn.close, waiter))?;
		let (send, peer_recv) = self.conn().stream(None, credit.clone());
		let (peer_send, recv) = self.conn().stream(credit, None);
		let opened = self.open(&outgoing.bi, (peer_send, peer_recv));
		Poll::Ready(opened.map(|()| (send, recv)))
	}

	fn send_group(&self, _: i64) -> Option<poll::Ungrouped> {
		None
	}

	fn send_datagram_buf(&self, payload: &mut dyn Buf, _: poll::SendOptions<'_, poll::Ungrouped>) -> Result<(), Error> {
		if let Some(err) = closed(&self.conn().close) {
			return Err(err);
		}
		// An oversized datagram, or one the peer has no room for, is lost as on a network.
		if payload.remaining() <= MAX_DATAGRAM_SIZE {
			let _ = self.side.outgoing().datagrams.try_push(Datagram::take(payload));
		} else {
			payload.advance(payload.remaining());
		}
		Ok(())
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Error>> {
		Self::poll_accept(&self.side.incoming().datagrams, &self.side.conn.close, waiter).map_ok(Datagram::into_bytes)
	}

	fn max_datagram_size(&self) -> usize {
		MAX_DATAGRAM_SIZE
	}

	#[cfg(test)]
	fn wire(&self) -> Option<super::Wire> {
		Some(self.conn().wire.clone())
	}

	fn protocol(&self) -> Option<&str> {
		self.conn().config.protocol.as_deref()
	}

	fn address(&self) -> super::Address {
		// Like raw QUIC, the pair has no request URI, so the target travels in SETUP.
		super::Address::Setup
	}

	fn close(&self, code: u32, reason: &str) {
		self.conn().close(code, reason);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Error> {
		poll_close(&self.side.conn.close, waiter)
	}

	/// Streams share no connection window, and one holds at most its buffer.
	fn receive_window(&self) -> Option<super::ReceiveWindow> {
		Some(super::ReceiveWindow::new(None, self.conn().config.stream_buffer as u64))
	}

	fn peer_acks(&self) -> bool {
		true
	}
	/// A reset queues behind the prefix it keeps, which the reader still drains.
	fn reliable_reset(&self) -> bool {
		true
	}
}

/// One direction of a stream: the messages its writer queued for its reader.
#[derive(Default)]
struct Channel {
	messages: VecDeque<Message>,
	/// The bytes in `messages`.
	queued: usize,
	/// The bytes the writer queued, which its offsets count.
	written: u64,
	/// The bytes the reader took, which stand in for acknowledged ones.
	taken: u64,
	/// A reliable reset leaves its prefix readable after the writer drops.
	observer: Option<Observer>,
	/// How the channel closed, once it has.
	end: Option<End>,
	/// When a finish reaches the reader under [`Config::latency`], until the reader
	/// takes it, when [`poll_closed`](poll::SendStream::poll_closed) counts it acknowledged.
	/// A reset replaces it until then, or until a real transport's acknowledgement would be back:
	/// another latency after it lands.
	finished: Option<kio::clock::Instant>,
}

struct Observer {
	offset: u64,
	report: Box<dyn FnMut(u64, u64) + Send + Sync>,
}

/// One write, and when it reaches the reader under [`Config::latency`].
struct Message {
	bytes: Bytes,
	lands: Option<kio::clock::Instant>,
}

/// When something a writer sent `latency` ago reaches the reader: `None` at once.
fn landing(latency: Duration) -> Option<kio::clock::Instant> {
	(!latency.is_zero()).then(|| kio::clock::now().saturating_add(latency))
}

#[derive(Clone, Copy)]
enum End {
	/// The writer finished: the reader gets what is queued, then the end of the stream.
	Fin,
	/// The writer reset the stream with this code.
	Reset(u32, Option<kio::clock::Instant>),
	/// The reader stopped the stream with this code.
	Stop(u32),
}

impl Channel {
	/// Whether a read would return now: a queued message or the end.
	fn readable(&self) -> Poll<()> {
		match !self.messages.is_empty() || self.end.is_some() {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
	}

	/// When the next thing the reader takes lands, if it is still in flight.
	fn in_flight(&self) -> Option<kio::clock::Instant> {
		let lands = match self.messages.front() {
			Some(message) => message.lands,
			None => match self.end {
				Some(End::Reset(_, lands)) => lands,
				_ => self.finished,
			},
		}?;
		(lands > kio::clock::now()).then_some(lands)
	}

	/// Close with a reset or stop code and drop what is queued, but the bytes before `offset`
	/// unless a stop already said the reader reads no more. An earlier end stands, unless it
	/// was a finish the reader has not fully read.
	fn abort(&mut self, offset: u64, end: End) {
		if self.end.is_none() || !self.messages.is_empty() || (matches!(end, End::Reset(..)) && self.finished.is_some())
		{
			self.end = Some(end);
		}
		let mut keep = match self.end {
			Some(End::Stop(_)) => 0,
			_ => offset.saturating_sub(self.taken),
		};
		self.messages.retain_mut(|message| {
			let len = message.bytes.len() as u64;
			let kept = len.min(keep);
			message.bytes.truncate(kept as usize);
			keep -= kept;
			kept > 0
		});
		self.queued = self.messages.iter().map(|message| message.bytes.len()).sum();
		if self.queued == 0 {
			self.observer = None;
		}
		// Nothing is left in flight for the writer to wait on.
		self.finished = None;
	}

	/// Whether the reader took every byte before `offset`, which stands in for an
	/// acknowledgement, failing once a reset or stop means it never will.
	fn acked(&self, offset: u64) -> Poll<Result<(), Error>> {
		if offset <= self.taken {
			return Poll::Ready(Ok(()));
		}
		match self.end {
			// The bytes a reset still delivers wait for the reader.
			Some(End::Reset(..)) if offset <= self.taken + self.queued as u64 => Poll::Pending,
			Some(End::Reset(..)) => Poll::Ready(Err(Error::Closed)),
			Some(End::Stop(code)) => Poll::Ready(Err(Error::Stopped(code))),
			_ => Poll::Pending,
		}
	}

	/// How the writer sees the channel close: reset, stopped, or finished and drained.
	fn sent(&self) -> Poll<Result<(), Error>> {
		match self.end {
			Some(End::Fin) if self.messages.is_empty() && self.finished.is_none() => Poll::Ready(Ok(())),
			Some(End::Reset(..)) => Poll::Ready(Ok(())),
			Some(End::Stop(code)) => Poll::Ready(Err(Error::Stopped(code))),
			_ => Poll::Pending,
		}
	}
}

/// The writing half of an in-memory stream.
pub struct SendStream {
	channel: kio::Shared<Channel>,
	close: Close,
	buffer: usize,
	/// See [`Config::latency`].
	latency: Duration,
	state: SendState,
	/// The credit of a bidi stream the peer opened, held until this side is done.
	credit: Option<Credit>,
}

/// How this side ended a [`SendStream`].
enum SendState {
	Open,
	/// Finished, which a reset still replaces until the finish is acknowledged.
	Finished,
	/// Reset, or finished past replacing.
	Closed,
}

impl poll::SendStream for SendStream {
	type Error = Error;
	type Group = crate::transport::poll::Ungrouped;
	type Offset = u64;

	fn offset(&self) -> u64 {
		self.channel.lock().written
	}

	/// Delivered once the reader took every byte before `offset`, which stands in for an
	/// acknowledgement as it does for [`poll_closed`](poll::SendStream::poll_closed).
	fn poll_acked(&self, waiter: &kio::Waiter, offset: &u64) -> Poll<Result<(), Error>> {
		// Check the close first, so bytes taken before it still count below.
		let closed = poll_close(&self.close, waiter);
		if let Poll::Ready(channel) = self.channel.poll(waiter, |channel| channel.acked(*offset).map(drop)) {
			return channel.acked(*offset);
		}
		closed.map(Err)
	}

	fn observe_acks(&self, &offset: &u64, mut report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		let mut channel = self.channel.lock();
		report(0, offset.saturating_sub(channel.taken));
		if offset > channel.taken && channel.queued > 0 {
			channel.observer = Some(Observer { offset, report });
		}
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Error>> {
		let mut buf = buf;
		self.poll_write_buf(waiter, &mut buf)
	}

	/// Queue whole chunks while the channel has room, waiting when it starts full.
	fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Error>> {
		if !matches!(self.state, SendState::Open) {
			return Poll::Ready(Err(Error::Closed));
		}
		if !buf.has_remaining() {
			return Poll::Ready(Ok(0));
		}

		// Peek at the close rather than register on it: only a write that parks waits for it.
		if let Some(err) = closed(&self.close) {
			return Poll::Ready(Err(err));
		}

		let buffer = self.buffer;
		let Poll::Ready(mut channel) = self.channel.poll(waiter, |channel| {
			match channel.end.is_some() || channel.messages.is_empty() || channel.queued < buffer {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}) else {
			return poll_close(&self.close, waiter).map(Err);
		};
		if let Some(End::Stop(code)) = channel.end {
			return Poll::Ready(Err(Error::Stopped(code)));
		}

		// Taking a whole chained buffer would copy its payload to join it to the header.
		let lands = landing(self.latency);
		let mut written = 0;
		loop {
			let size = buf.chunk().len();
			channel.messages.push_back(Message {
				bytes: buf.copy_to_bytes(size),
				lands,
			});
			channel.queued += size;
			channel.written += size as u64;
			written += size;
			if channel.queued >= buffer || !buf.has_remaining() {
				return Poll::Ready(Ok(written));
			}
		}
	}

	/// Ignored: with no link to share, there is nothing to schedule.
	fn set_priority(&mut self, _order: i64) {}

	fn set_group(&mut self, group: &Self::Group) {
		match *group {}
	}

	fn finish(&mut self) -> Result<(), Error> {
		if !matches!(self.state, SendState::Open) {
			return Err(Error::Closed);
		}
		if let Some(err) = closed(&self.close) {
			return Err(err);
		}
		let mut channel = self.channel.lock();
		if let Some(End::Stop(code)) = channel.end {
			return Err(Error::Stopped(code));
		}
		channel.end = Some(End::Fin);
		channel.finished = landing(self.latency);
		drop(channel);
		self.state = SendState::Finished;
		self.credit = None;
		Ok(())
	}

	fn reset(&mut self, code: u32) {
		self.reset_at(&0, code);
	}

	fn reset_at(&mut self, offset: &u64, code: u32) {
		if matches!(self.state, SendState::Closed) {
			return;
		}
		// A closed session leaves its streams as they were, so the peer drains them. The
		// close is checked under the channel lock so a concurrent close can't land between.
		let mut channel = self.channel.lock();
		// A real transport acknowledges what arrives, read or not, and the writer learns of it a
		// latency later. Until then a reset replaces the finish, dropping even what landed, unless
		// the reader already took the finish.
		let acked = match std::mem::replace(&mut self.state, SendState::Closed) {
			SendState::Finished => channel
				.finished
				.is_none_or(|lands| lands.saturating_add(self.latency) <= kio::clock::now()),
			_ => false,
		};
		if !acked && closed(&self.close).is_none() {
			channel.abort(*offset, End::Reset(code, landing(self.latency)));
		}
		drop(channel);
		self.credit = None;
	}

	/// Ready once this side reset the stream, the reader stopped it, or the reader took
	/// every message of a finished stream and, under latency, the finish. That stands in for a FIN acknowledgement, so a
	/// writer that waits for it before closing the session knows the peer has the data.
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Check the close first, so a drain that happened before it is still seen below.
		let closed = poll_close(&self.close, waiter);
		if let Poll::Ready(channel) = self.channel.poll(waiter, |channel| channel.sent().map(drop)) {
			return channel.sent();
		}
		closed.map(Err)
	}
}

impl Drop for SendStream {
	/// Reset rather than finish, so a writer that went away is never read as complete.
	fn drop(&mut self) {
		if matches!(self.state, SendState::Open) {
			poll::SendStream::reset(self, 0);
		}
	}
}

/// The reading half of an in-memory stream, leased through [`poll::Buffered`].
pub type RecvStream = poll::Buffered<Chunks>;

/// The plain reads of an in-memory stream.
pub struct Chunks {
	channel: kio::Shared<Channel>,
	close: Close,
	/// This side stopped the stream.
	stopped: bool,
	/// The open-stream count this stream holds a credit in, until it is done.
	credit: Option<Credit>,
	/// Armed while the next message, finish, or reset is still in flight.
	landing: Option<Pin<Box<kio::clock::Sleep>>>,
	/// A reset can be polled while a reliable prefix is due earlier. Sharing a
	/// timer would make the two polls keep rescheduling and waking each other.
	reset_landing: Option<Pin<Box<kio::clock::Sleep>>>,
}

impl poll::Chunks for Chunks {
	type Error = Error;

	/// Pop the next message, or split off its first `max` bytes.
	fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Error>> {
		if self.stopped {
			return Poll::Ready(Err(Error::Closed));
		}
		if max == 0 {
			return Poll::Ready(Ok(Some(Bytes::new())));
		}

		// Only a read that parks registers on the close, so a ready read costs one lock.
		let mut channel = match self.channel.poll(waiter, |channel| channel.readable()) {
			Poll::Ready(channel) => channel,
			Poll::Pending => {
				let err = ready!(poll_close(&self.close, waiter));
				// Queued messages drain first, so look again: one may have landed before the close.
				match self.channel.poll(waiter, |channel| channel.readable()) {
					Poll::Ready(channel) => channel,
					Poll::Pending => return Poll::Ready(Err(err)),
				}
			}
		};

		if let Some(lands) = channel.in_flight() {
			drop(channel);
			// Wait on the channel too: a reset may replace the next message
			// with a later deadline.
			let changed = |channel: &kio::Ref<'_, Channel>| match channel.in_flight() {
				Some(_) => Poll::Pending,
				None => Poll::Ready(()),
			};
			if self.channel.poll(waiter, changed).is_ready() {
				return self.poll_read_chunk(waiter, max);
			}
			let landing = match &mut self.landing {
				Some(landing) => {
					// A reset wakes the task parked on the sleep, so resetting to the
					// same instant on every poll would spin without time advancing.
					if landing.deadline() != lands {
						landing.as_mut().reset(lands);
					}
					landing
				}
				None => self.landing.insert(Box::pin(kio::clock::sleep_until(lands))),
			};
			ready!(waiter.poll_future(landing.as_mut()));
			return self.poll_read_chunk(waiter, max);
		}

		let Some(front) = channel.messages.front_mut() else {
			let end = channel.end.expect("checked above");
			if matches!(end, End::Fin) && channel.finished.is_some() {
				// The finish landed: tell the writer, which waits on it as an acknowledgement.
				channel.finished = None;
			}
			drop(channel);
			self.credit = None;
			return Poll::Ready(match end {
				End::Fin => Ok(None),
				End::Reset(code, _) => Err(Error::Reset(code)),
				End::Stop(_) => Err(Error::Closed),
			});
		};
		let chunk = match front.bytes.len() > max {
			true => front.bytes.split_to(max),
			false => channel.messages.pop_front().expect("front exists").bytes,
		};
		channel.queued -= chunk.len();
		channel.taken += chunk.len() as u64;
		if let Some(mut observer) = channel.observer.take() {
			let pending = observer.offset.saturating_sub(channel.taken);
			(observer.report)(0, pending);
			if pending > 0 && channel.queued > 0 {
				channel.observer = Some(observer);
			}
		}

		Poll::Ready(Ok(Some(chunk)))
	}

	fn stop(&mut self, code: u32) {
		if std::mem::replace(&mut self.stopped, true) {
			return;
		}
		// A closed session leaves its streams as they were; checked under the channel lock,
		// as in `reset`.
		let mut channel = self.channel.lock();
		if closed(&self.close).is_none() {
			channel.abort(0, End::Stop(code));
		}
		drop(channel);
		self.credit = None;
	}

	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		if self.stopped {
			return Poll::Ready(Error::Closed);
		}
		if let Poll::Ready(err) = poll_close(&self.close, waiter) {
			return Poll::Ready(err);
		}
		let channel = ready!(self.channel.poll(waiter, |channel| match channel.end {
			Some(End::Reset(..)) => Poll::Ready(()),
			_ => Poll::Pending,
		}));
		let Some(End::Reset(code, lands)) = channel.end else {
			unreachable!("checked above")
		};
		drop(channel);
		if let Some(lands) = lands.filter(|lands| *lands > kio::clock::now()) {
			let reset = self
				.reset_landing
				.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(lands)));
			ready!(waiter.poll_future(reset.as_mut()));
		}
		Poll::Ready(Error::Reset(code))
	}
}

impl Drop for Chunks {
	/// Stop, so the writer learns nobody reads and the queued messages are freed.
	fn drop(&mut self) {
		poll::Chunks::stop(self, 0);
	}
}

#[cfg(test)]
mod tests;
