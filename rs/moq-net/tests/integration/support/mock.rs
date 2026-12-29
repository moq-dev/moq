//! Fault knobs over the in-memory transport, for deterministic tests.
//!
//! [`MockSession`] wraps one end of a [`memory`] pair, so stream payloads cross
//! zero-copy and flow-controlled exactly as between two in-process peers. The knobs
//! bend delivery the ways a real network may: link latency, streams held back or
//! reordered, a first write split from the rest, no datagram support, and FINs that are
//! never sent or never acknowledged.
//!
//! The transport hands streams to the acceptor in the order they were opened, so each
//! open queues a [`Line`] that the matching accept picks up: the knobs on a stream's
//! two ends meet there.

use std::{
	collections::{BTreeMap, VecDeque},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
	},
	task::{Poll, ready},
	time::Duration,
};

use bytes::{Buf, Bytes};
use moq_net::{
	clock::Instant,
	transport::{memory, poll},
};

use super::harness::now;

// Latency runs on the same clock as the drivers, including paused Tokio in benches.
fn deliver(task: impl Future<Output = ()> + Send + 'static) {
	if kio::clock::sim::is_running() {
		drop(kio::clock::sim::spawn(task));
	} else {
		drop(tokio::spawn(task));
	}
}

/// One direction of a stream, shared by the knobs on its writer and its reader.
#[derive(Default)]
struct Line {
	/// Unidirectional, so [`Conn::uni_delay`] applies.
	uni: bool,
	/// When each write, then the FIN, reaches the reader: its send time plus the latency.
	arrivals: Mutex<VecDeque<Instant>>,
	/// When the reset reaches the reader.
	reset: Mutex<Option<Instant>>,
	/// Whether this side finished or reset the stream, retained after the peer reads it.
	ended: AtomicBool,
	/// The send order last set, for [`MockSession::release_unis_by_priority`].
	priority: AtomicI64,
	/// Opened while its opener held streams back.
	held: bool,
	/// Once released, delivers what follows the first write; see [`MockSession::split_unis`].
	split: Option<Arc<kio::Shared<bool>>>,
	/// Where its writer logs what it writes; see [`MockSession::bidi_replies`].
	log: Option<WriteLog>,
}

/// State shared by both sides of a pair.
#[derive(Default)]
struct Conn {
	/// Dense benchmarks check received snapshots directly and need no stream history.
	skip_history: AtomicBool,
	finishes: AtomicUsize,
	blocked_writes: kio::Shared<usize>,
	hold_fins: AtomicBool,
	hold_writes: AtomicBool,
	/// Acknowledge every FIN as soon as it is sent, before the peer reads it.
	ack_fins: AtomicBool,
	/// One-way delay for stream data and STOP_SENDING in each direction. Zero by default.
	latency: Mutex<Duration>,
	/// Extra one-way delay for writes on unidirectional streams. Zero by default.
	uni_delay: Mutex<Duration>,
	/// Monotonic order for writes accepted by the simulated link.
	events: AtomicUsize,
}

impl Conn {
	fn latency(&self) -> Duration {
		*self.latency.lock().unwrap()
	}

	fn arrival(&self) -> Instant {
		self.lands(now())
	}

	/// When what leaves at `departure` reaches the peer.
	fn lands(&self, departure: Instant) -> Instant {
		departure.saturating_add(self.latency())
	}
}

/// The most one write puts on a [`Pipe`], a few packets, so streams share it.
const BURST: usize = 2048;

/// A side's bottleneck: bytes leave at a rate behind a bounded queue, as a bufferbloated link
/// holds what its sender's congestion window put there. A writer finding the queue full waits, and
/// the streams waiting go in send order.
#[derive(Default)]
struct Pipe {
	/// Bits per second, and how much delay the queue holds.
	limit: Mutex<Option<(u64, Duration)>>,
	/// When the last byte accepted leaves.
	busy: Mutex<Option<Instant>>,
	/// Each stream waiting for room, by line.
	waiting: Mutex<BTreeMap<usize, Waiting>>,
}

/// A stream waiting for room in a [`Pipe`].
struct Waiting {
	/// Its send order.
	order: i64,
	/// When it next looks for room, if the line does not change first, and who that wakes.
	retry: Option<(Instant, std::task::Waker)>,
}

impl Pipe {
	fn id(line: &Arc<Line>) -> usize {
		Arc::as_ptr(line) as usize
	}

	/// How many bytes `line` may write now.
	fn poll_admit(&self, waiter: &kio::Waiter, line: &Arc<Line>) -> Poll<usize> {
		let Some((rate, queue)) = *self.limit.lock().unwrap() else {
			return Poll::Ready(usize::MAX);
		};
		let mut waiting = self.waiting.lock().unwrap();
		let order = line.priority.load(Ordering::Relaxed);
		waiting
			.entry(Self::id(line))
			.or_insert(Waiting { order, retry: None })
			.order = order;
		let now = now();
		let full = (*self.busy.lock().unwrap()).filter(|busy| *busy > now.saturating_add(queue));
		let retry = match full {
			Some(busy) => busy.saturating_sub(queue),
			// Room goes to the stream first in line, which gets a burst's time to take it.
			None if waiting.values().any(|other| other.order > order) => now.saturating_add(Self::time(BURST, rate)),
			None => {
				drop(waiting);
				self.forget(line);
				return Poll::Ready(BURST);
			}
		};
		let scheduled = &mut waiting.get_mut(&Self::id(line)).expect("inserted above").retry;
		// A look already due by then does: polling a waiting stream again schedules nothing more.
		let due =
			|(at, waker): &(Instant, std::task::Waker)| now < *at && *at <= retry && waker.will_wake(waiter.waker());
		if !scheduled.as_ref().is_some_and(due) {
			let waker = waiter.waker().clone();
			*scheduled = Some((retry, waker.clone()));
			deliver(async move {
				kio::clock::sleep_until(retry).await;
				waker.wake();
			});
		}
		Poll::Pending
	}

	/// Have every waiting stream look again, now that the line has changed.
	fn changed(&self) {
		for waiting in self.waiting.lock().unwrap().values() {
			if let Some((_, waker)) = &waiting.retry {
				waker.wake_by_ref();
			}
		}
	}

	fn time(size: usize, rate: u64) -> Duration {
		Duration::from_nanos(size as u64 * 8 * 1_000_000_000 / rate)
	}

	/// When `size` bytes accepted now have left.
	fn departs(&self, size: usize) -> Instant {
		let Some((rate, _)) = *self.limit.lock().unwrap() else {
			return now();
		};
		let mut busy = self.busy.lock().unwrap();
		let from = busy.map_or(now(), |busy| busy.max(now()));
		*busy.insert(from.saturating_add(Self::time(size, rate)))
	}

	/// Stop `line` waiting, which may leave another stream first.
	fn forget(&self, line: &Arc<Line>) {
		let waited = self.waiting.lock().unwrap().remove(&Self::id(line));
		if waited.is_some() {
			self.changed();
		}
	}

	/// Move `line` to `order` if it waits, which may leave another stream first.
	fn rank(&self, line: &Arc<Line>, order: i64) {
		let moved = match self.waiting.lock().unwrap().get_mut(&Self::id(line)) {
			Some(waiting) => std::mem::replace(&mut waiting.order, order) != order,
			None => false,
		};
		if moved {
			self.changed();
		}
	}
}

type Uni = (memory::RecvStream, Arc<Line>);
type Bi = ((memory::SendStream, Arc<Line>), (memory::RecvStream, Arc<Line>));

/// Streams flowing one way: the opener's knobs and the acceptor's queue.
struct Link {
	/// The lines of opened streams the acceptor has yet to take, in open order.
	uni: Mutex<VecDeque<Arc<Line>>>,
	/// The same for bidi streams: toward the acceptor, then back.
	bi: Mutex<VecDeque<[Arc<Line>; 2]>>,
	/// Accepted streams held back from the acceptor's application, while holding.
	held_uni: Mutex<Option<Vec<Uni>>>,
	held_bi: Mutex<Option<Vec<Bi>>>,
	/// Accepted streams the acceptor's application may take.
	ready_uni: kio::Queue<Uni>,
	ready_bi: kio::Queue<Bi>,
	/// While set, the uni streams opened hold back everything after their first write.
	split: Mutex<Option<Arc<kio::Shared<bool>>>>,
	/// A responder can gate the return direction of newly opened bidi streams too.
	split_responses: Mutex<Option<Arc<kio::Shared<bool>>>>,
	/// The acceptor's transport, so a release can sort streams it has not accepted yet.
	acceptor: Mutex<memory::Session>,
}

impl Link {
	fn new(acceptor: memory::Session) -> Self {
		Self {
			uni: Default::default(),
			bi: Default::default(),
			held_uni: Default::default(),
			held_bi: Default::default(),
			ready_uni: kio::Queue::new(),
			ready_bi: kio::Queue::new(),
			split: Default::default(),
			split_responses: Default::default(),
			acceptor: Mutex::new(acceptor),
		}
	}

	/// Move every stream the transport has accepted to the held or ready queue,
	/// returning the transport's error once it has none left.
	fn route(&self, session: &memory::Session, waiter: &kio::Waiter) -> Option<memory::Error> {
		let mut unis = self.uni.lock().unwrap();
		let uni_err = loop {
			match poll::Session::poll_accept_uni(session, waiter) {
				Poll::Ready(Ok(recv)) => {
					let line = unis.pop_front().expect("opened");
					let held = line.held;
					let stream = (recv, line);
					match self.held_uni.lock().unwrap().as_mut() {
						Some(list) if held => list.push(stream),
						_ => drop(self.ready_uni.try_push(stream)),
					}
				}
				Poll::Ready(Err(err)) => break Some(err),
				Poll::Pending => break None,
			}
		};
		drop(unis);

		let mut bis = self.bi.lock().unwrap();
		let bi_err = loop {
			match poll::Session::poll_accept_bi(session, waiter) {
				Poll::Ready(Ok((send, recv))) => {
					let [forward, back] = bis.pop_front().expect("opened");
					let held = forward.held;
					let stream = ((send, back), (recv, forward));
					match self.held_bi.lock().unwrap().as_mut() {
						Some(list) if held => list.push(stream),
						_ => drop(self.ready_bi.try_push(stream)),
					}
				}
				Poll::Ready(Err(err)) => break Some(err),
				Poll::Pending => break None,
			}
		};
		uni_err.or(bi_err)
	}

	/// Sort every stream opened so far, so a release sees them all.
	fn settle(&self) {
		let acceptor = self.acceptor.lock().unwrap();
		self.route(&acceptor, &kio::Waiter::noop());
	}

	/// Deliver held uni streams in the order `pick` leaves them, and stop holding.
	fn release_unis(&self, pick: impl FnOnce(&mut Vec<Uni>)) {
		self.settle();
		let mut held = self.held_uni.lock().unwrap().take().unwrap_or_default();
		pick(&mut held);
		for stream in held {
			let _ = self.ready_uni.try_push(stream);
		}
	}
}

// ── SendStream ──────────────────────────────────────────────────────

/// An outgoing bidi becomes identifiable at its first successful write.
enum Bidi {
	New(Arc<History>),
	Started(Arc<History>, u8, Option<usize>),
}

/// Every byte written on one stream, shared with the session that opened it.
/// One write accepted by the simulated link.
#[derive(Clone, Debug)]
pub struct WriteEvent {
	pub at: Instant,
	pub order: usize,
	pub bytes: Vec<u8>,
}

type WriteLog = Arc<Mutex<Vec<WriteEvent>>>;

fn bytes(log: &WriteLog) -> Vec<u8> {
	log.lock()
		.unwrap()
		.iter()
		.flat_map(|event| event.bytes.iter().copied())
		.collect()
}

fn payload_events(log: &WriteLog) -> Vec<WriteEvent> {
	let mut events = log.lock().unwrap().clone();
	if let Some(first) = events.first_mut()
		&& !first.bytes.is_empty()
	{
		first.bytes.remove(0);
	}
	events.retain(|event| !event.bytes.is_empty());
	events
}

/// A send stream with the knobs of the side that holds it.
pub struct MockSendStream {
	inner: memory::SendStream,
	line: Arc<Line>,
	peer: Option<Arc<Line>>,
	conn: Arc<Conn>,
	pipe: Arc<Pipe>,
	/// Waits for the session close while FIN acknowledgements are held.
	session: memory::Session,
	/// Every code the owning side reset a stream with.
	resets: Resets,
	/// Drop this stream's FIN, as a peer that never completes it (see
	/// [`MockSession::withhold_bidi_fins`]).
	withhold_fin: Option<Arc<AtomicBool>>,
	/// Whether the FIN was withheld, so the drop delivers it instead of a reset.
	withheld: bool,
	bidi: Option<Bidi>,
	/// Re-polling the same blocked write is not another stall.
	blocked: bool,
	/// Where to log every byte written (see [`MockSession::uni_writes`] and
	/// [`MockSession::bidi_writes`]).
	log: Option<WriteLog>,
	/// The groups this side cuts short, for a uni stream (see [`MockSession::cut_group`]).
	cuts: Option<Cuts>,
	/// Reset by the mock, so whatever the session writes next is swallowed.
	cut: bool,
	/// This side's [`MockSession::lose_groups`] count when a group stream opened, `None` for any
	/// other stream.
	losses: Option<usize>,
	side_losses: Arc<AtomicUsize>,
	/// What to say ahead of the session's next write (see [`MockSession::interject`]).
	interjected: Interjected,
	/// See [`MockSession::plain_resets`].
	plain_resets: Arc<AtomicBool>,
	/// Finished or reset.
	done: bool,
	/// Finished, so the FIN is acknowledged when [`Self::ack`] says so.
	finished: bool,
	/// Acknowledge the FIN as soon as it is sent, for a stream the peer's transport holds
	/// back from its application (see [`MockSession::hold_unis`]).
	ack: bool,
}

impl MockSendStream {
	fn record_reset(&self, code: u32) {
		self.resets.lock().unwrap().push(code);
		if code == moq_net::StreamError::Cancel.to_code()
			&& self
				.peer
				.as_ref()
				.is_none_or(|peer| !peer.ended.load(Ordering::Relaxed))
			&& let Some(Bidi::Started(history, _, Some(index))) = &self.bidi
		{
			let mut sent = history.sent.lock().unwrap();
			sent[*index].1 = Some(sent.len());
		}
	}

	fn record_end(&self) {
		if let Some(Bidi::Started(history, _, Some(index))) = &self.bidi {
			let mut sent = history.sent.lock().unwrap();
			sent[*index].2 = Some(sent.len());
		}
	}

	/// What to say ahead of the write at hand, once, on a stream already under way.
	fn interjected(&self) -> Option<Vec<u8>> {
		let mut interjected = self.interjected.lock().unwrap();
		let (kind, _) = interjected.as_ref()?;
		let first = self.log.as_ref()?.lock().unwrap().first()?.clone();
		(lite_kind(&self.session, first.bytes.first().copied().expect("logged write")) == *kind)
			.then(|| interjected.take())
			.flatten()
			.map(|(_, bytes)| bytes)
	}

	/// Log the first byte, then stamp each accepted write with its arrival.
	fn wrote(
		&mut self,
		first: Option<u8>,
		bytes: Option<&[u8]>,
		written: Poll<Result<usize, memory::Error>>,
	) -> Poll<Result<usize, memory::Error>> {
		if written.is_pending() && !self.blocked {
			*self.conn.blocked_writes.lock() += 1;
		}
		self.blocked = written.is_pending();
		if let Poll::Ready(Ok(size)) = written
			&& size > 0
		{
			if let Some(Bidi::New(history)) = &self.bidi {
				let kind = lite_kind(&self.session, first.expect("non-empty write"));
				history.opened.lock().push(kind);
				let index = self.log.as_ref().map(|log| {
					let mut sent = history.sent.lock().unwrap();
					let index = sent.len();
					sent.push((log.clone(), None, None));
					index
				});
				self.bidi = Some(Bidi::Started(history.clone(), kind, index));
			}
			let departure = self.pipe.departs(size);
			if let Some(log) = &self.log
				&& let Some(bytes) = bytes
			{
				log.lock().unwrap().push(WriteEvent {
					at: departure,
					order: self.conn.events.fetch_add(1, Ordering::Relaxed),
					bytes: bytes[..size].to_vec(),
				});
			}
			let mut arrival = self.conn.lands(departure);
			if self.line.uni {
				arrival = arrival.saturating_add(*self.conn.uni_delay.lock().unwrap());
			}
			self.line.arrivals.lock().unwrap().push_back(arrival);
		}
		written
	}
}

impl poll::SendStream for MockSendStream {
	type Error = memory::Error;
	type Group = poll::Ungrouped;
	type Offset = u64;

	fn offset(&self) -> u64 {
		self.inner.offset()
	}

	fn poll_acked(&self, waiter: &kio::Waiter, offset: &u64) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_acked(waiter, offset)
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		if self.cut {
			return Poll::Ready(Ok(buf.len()));
		}
		if self
			.losses
			.is_some_and(|seen| seen != self.side_losses.load(Ordering::Relaxed))
		{
			poll::SendStream::reset(self, moq_net::StreamError::TooFarBehind.to_code());
			self.cut = true;
			return Poll::Ready(Ok(buf.len()));
		}
		let kind = buf.first().map(|first| lite_kind(&self.session, *first));
		// Taken by the first write, the only one that starts with the stream's type.
		let cuts = (self.cuts.take()).filter(|_| kind == Some(super::lite07::GROUP_STREAM));
		if cuts.is_some() {
			self.losses = Some(self.side_losses.load(Ordering::Relaxed));
		}
		if let Some(header) = cuts.and_then(|cuts| cut_header(&cuts, buf)) {
			let written = ready!(self.inner.poll_write(waiter, &buf[..header]))?;
			assert_eq!(written, header, "the stream takes a GROUP header whole");
			let _ = self.wrote(buf.first().copied(), Some(&buf[..header]), Poll::Ready(Ok(written)));
			self.cut = true;
			let offset = poll::SendStream::offset(self);
			poll::SendStream::reset_at(self, &offset, moq_net::StreamError::TimestampMismatch.to_code());
			*self.line.reset.lock().unwrap() = Some(self.conn.arrival());
			return Poll::Ready(Ok(buf.len()));
		}
		if self.conn.hold_writes.load(Ordering::Relaxed) {
			let written = poll::Session::poll_closed(&self.session, waiter).map(Err);
			return self.wrote(buf.first().copied(), None, written);
		}
		let room = ready!(self.pipe.poll_admit(waiter, &self.line));
		let buf = &buf[..buf.len().min(room)];
		if let Some(mut bytes) = self.interjected() {
			let more = bytes.len();
			bytes.extend_from_slice(buf);
			let written = ready!(self.inner.poll_write(waiter, &bytes))?;
			assert_eq!(written, bytes.len(), "the stream takes what is interjected whole");
			// Arrives as one, and the session counts only what it wrote.
			let _ = self.wrote(bytes.first().copied(), Some(&bytes), Poll::Ready(Ok(written)));
			return Poll::Ready(Ok(written - more));
		}
		let written = self.inner.poll_write(waiter, buf);
		self.wrote(buf.first().copied(), Some(buf), written)
	}

	fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Self::Error>> {
		let first = buf.chunk().first().copied();
		if self.conn.hold_writes.load(Ordering::Relaxed) {
			let written = poll::Session::poll_closed(&self.session, waiter).map(Err);
			return self.wrote(first, None, written);
		}
		// A logged stream writes one chunk at a time, so the log sees each byte, and one behind a
		// bottleneck a burst at a time.
		if self.log.is_some() || self.pipe.limit.lock().unwrap().is_some() {
			let written = poll::SendStream::poll_write(self, waiter, buf.chunk());
			if let Poll::Ready(Ok(size)) = written {
				buf.advance(size);
			}
			return written;
		}
		let written = self.inner.poll_write_buf(waiter, buf);
		self.wrote(first, None, written)
	}

	fn set_priority(&mut self, order: i64) {
		self.line.priority.store(order, Ordering::Relaxed);
		self.pipe.rank(&self.line, order);
		self.inner.set_priority(order);
	}

	fn set_group(&mut self, group: &Self::Group) {
		match *group {}
	}

	fn finish(&mut self) -> Result<(), Self::Error> {
		if self.cut {
			return Ok(());
		}
		if self
			.withhold_fin
			.as_ref()
			.is_some_and(|flag| flag.load(Ordering::Relaxed))
		{
			self.withheld = true;
			return Ok(());
		}
		self.inner.finish()?;
		self.done = true;
		self.finished = true;
		self.line.ended.store(true, Ordering::Relaxed);
		self.record_end();
		let arrival = self.conn.lands(self.pipe.departs(0));
		self.line.arrivals.lock().unwrap().push_back(arrival);
		self.conn.finishes.fetch_add(1, Ordering::Relaxed);
		Ok(())
	}

	fn reset(&mut self, code: u32) {
		self.pipe.forget(&self.line);
		if !self.done {
			self.done = true;
			self.record_reset(code);
			self.line.ended.store(true, Ordering::Relaxed);
			self.record_end();
			*self.line.reset.lock().unwrap() = Some(self.conn.arrival());
			self.inner.reset(code);
		}
	}

	fn reset_at(&mut self, offset: &u64, code: u32) {
		if self.plain_resets.load(Ordering::Relaxed) {
			return poll::SendStream::reset(self, code);
		}
		if !self.done {
			self.done = true;
			self.record_reset(code);
			self.line.ended.store(true, Ordering::Relaxed);
			self.record_end();
			*self.line.reset.lock().unwrap() = Some(self.conn.arrival());
			self.inner.reset_at(offset, code);
		}
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		if self.conn.hold_fins.load(Ordering::Relaxed) {
			return Poll::Ready(Err(ready!(poll::Session::poll_closed(&self.session, waiter))));
		}
		if self.finished && (self.ack || self.conn.ack_fins.load(Ordering::Relaxed)) {
			return Poll::Ready(Ok(()));
		}
		self.inner.poll_closed(waiter)
	}
}

impl Drop for MockSendStream {
	fn drop(&mut self) {
		self.pipe.forget(&self.line);
		if let Some(Bidi::Started(history, kind, _)) = &self.bidi {
			history.retired.lock().push(*kind);
		}
		// A withheld FIN goes out when the stream does, as a peer that only finishes on teardown.
		if self.withheld && poll::SendStream::finish(&mut self.inner).is_ok() {
			self.line.ended.store(true, Ordering::Relaxed);
			self.record_end();
			self.line.arrivals.lock().unwrap().push_back(self.conn.arrival());
		}
	}
}

/// The moq-lite-07 type of the stream `first` begins, which a Kixel link shifts into its MoQ
/// service's range. The link's own Route and PROBE Streams count as the Announce and PROBE Streams
/// they stand in for, and the rest as no moq-lite type.
fn lite_kind(session: &memory::Session, first: u8) -> u8 {
	let moq = kixel_net::link::Service::Moq.types();
	match poll::Session::protocol(session) {
		Some(kixel_net::ALPN) if moq.contains(&u64::from(first)) => first - *moq.start() as u8,
		Some(kixel_net::ALPN) if matches!(first, super::lite07::ANNOUNCE_STREAM | 4) => first,
		Some(kixel_net::ALPN) => first | 0x80,
		_ => first,
	}
}

/// The kind of uni stream to say something on, and what.
type Interjected = Arc<Mutex<Option<(u8, Vec<u8>)>>>;

/// How many more streams of each group a side cuts short, by group start.
type Cuts = Arc<Mutex<BTreeMap<u64, usize>>>;

/// How many bytes of `buf`, a uni stream's first write, are its lite-07 GROUP header, if
/// `cuts` has that group cut short once more.
fn cut_header(cuts: &Cuts, buf: &[u8]) -> Option<usize> {
	let mut cuts = cuts.lock().unwrap();
	if cuts.is_empty() {
		return None;
	}
	let (start, header) = super::lite07::group_header(buf)?;
	let left = cuts.get_mut(&start).filter(|left| **left > 0)?;
	*left -= 1;
	Some(header)
}

// ── RecvStream ──────────────────────────────────────────────────────

/// What the transport handed over: a chunk, the FIN, or an error.
type Event = Result<Option<Bytes>, memory::Error>;

/// A receive stream that delivers each event once its arrival has passed.
pub type MockRecvStream = poll::Buffered<MockChunks>;

/// The plain reads of a [`MockRecvStream`].
pub struct MockChunks {
	/// Taken once this side stops reading.
	inner: Option<memory::RecvStream>,
	line: Arc<Line>,
	conn: Arc<Conn>,
	/// The next event, read from the transport but still crossing the link.
	flight: Option<(Instant, Event)>,
	/// The arrival a wake is already scheduled for, so each flight schedules one.
	landing: Option<Instant>,
	/// The rest of a chunk a smaller read split.
	buf: Bytes,
	/// Data chunks handed to the reader so far.
	chunks: usize,
}

impl MockChunks {
	fn new(inner: memory::RecvStream, line: Arc<Line>, conn: Arc<Conn>) -> Self {
		Self {
			inner: Some(inner),
			line,
			conn,
			flight: None,
			landing: None,
			buf: Bytes::new(),
			chunks: 0,
		}
	}

	/// The next whole chunk, FIN, or error, once it has arrived.
	fn poll_event(&mut self, waiter: &kio::Waiter) -> Poll<Event> {
		let held = self.line.split.as_ref().is_some_and(|split| {
			self.chunks > 0
				&& split
					.poll(waiter, |released| match **released {
						true => Poll::Ready(()),
						false => Poll::Pending,
					})
					.is_pending()
		});

		if self.flight.is_none() {
			let Some(inner) = self.inner.as_mut() else {
				return Poll::Ready(Err(memory::Error::Closed));
			};
			let event = match held {
				// The held rest never arrives, but a reset or the connection's close still does.
				true => Err(ready!(poll::RecvStream::poll_reset(inner, waiter))),
				// Below the buffering, so each event is one whole message the writer sent.
				false => ready!(poll::Chunks::poll_read_chunk(inner.get_mut(), waiter, usize::MAX)),
			};
			let arrival = match &event {
				Err(memory::Error::Reset(_)) => self.line.reset.lock().unwrap().take(),
				Ok(_) => self.line.arrivals.lock().unwrap().pop_front(),
				Err(_) => None,
			};
			self.flight = Some((arrival.unwrap_or_else(now), event));
		}

		let arrival = self.flight.as_ref().expect("flight set above").0;
		if arrival > now() {
			if self.landing != Some(arrival) {
				self.landing = Some(arrival);
				let waker = waiter.waker().clone();
				deliver(async move {
					kio::clock::sleep_until(arrival).await;
					waker.wake();
				});
			}
			return Poll::Pending;
		}

		let (_, event) = self.flight.take().expect("flight set above");
		if let Ok(Some(_)) = event {
			self.chunks += 1;
		}
		Poll::Ready(event)
	}

	/// Stop reading, telling the writer once the latency has passed.
	fn stop_after_latency(&mut self, code: u32) {
		let Some(mut inner) = self.inner.take() else {
			return;
		};
		let latency = self.conn.latency();
		if latency.is_zero() {
			poll::RecvStream::stop(&mut inner, code);
			return;
		}
		deliver(async move {
			kio::clock::sleep(latency).await;
			poll::RecvStream::stop(&mut inner, code);
		});
	}
}

impl poll::Chunks for MockChunks {
	type Error = memory::Error;

	fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
		if max == 0 {
			return Poll::Ready(Ok(Some(Bytes::new())));
		}
		if self.buf.is_empty() {
			match ready!(self.poll_event(waiter))? {
				Some(chunk) => self.buf = chunk,
				None => return Poll::Ready(Ok(None)),
			}
		}
		let size = max.min(self.buf.len());
		Poll::Ready(Ok(Some(self.buf.split_to(size))))
	}

	fn stop(&mut self, code: u32) {
		self.stop_after_latency(code);
	}

	// Unlike data, a reset skips the link's latency: no test times one.
	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		match &mut self.inner {
			Some(inner) => poll::RecvStream::poll_reset(inner, waiter),
			None => Poll::Ready(memory::Error::Closed),
		}
	}
}

impl Drop for MockChunks {
	fn drop(&mut self) {
		self.stop_after_latency(0);
	}
}

// ── MockSession ─────────────────────────────────────────────────────

/// The stream reset codes one side has sent.
type Resets = Arc<Mutex<Vec<u32>>>;

/// Positions in one opener's recorded first writes. A CANCEL at position n
/// precedes the write at n, since exactly n streams had started at cancellation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BidiSpan {
	pub start: usize,
	pub cancelled: Option<usize>,
	pub ended: Option<usize>,
}

/// Stream types in first-write and sender-drop order.
type Sent = (WriteLog, Option<usize>, Option<usize>);

#[derive(Default)]
struct History {
	opened: kio::Shared<Vec<u8>>,
	retired: kio::Shared<Vec<u8>>,
	/// Recorded requests in first-write order, with how many had started at each CANCEL.
	sent: Mutex<Vec<Sent>>,
}

/// One side's knobs.
struct Side {
	conn: Arc<Conn>,
	/// What this side sends through; see [`MockSession::set_bottleneck`].
	pipe: Arc<Pipe>,
	/// Streams this side opens.
	out: Arc<Link>,
	/// Streams the peer opens.
	inc: Arc<Link>,
	/// Whether the peer has withheld uni stream credit, parking every open.
	withheld: AtomicBool,
	/// Whether this side reports no datagram support, as a stream-only transport does.
	no_datagrams: AtomicBool,
	/// Whether this side drops the FIN of the bidi streams it opens.
	withhold_bidi_fins: Arc<AtomicBool>,
	history: Arc<History>,
	/// What this side wrote on each uni stream it opened.
	uni_writes: Mutex<Vec<WriteLog>>,
	/// What each side wrote on each bidi stream this one opened since
	/// [`MockSession::record_bidi_writes`], this side first.
	bidi_writes: Mutex<Option<Vec<[WriteLog; 2]>>>,
	/// Stream resets sent by this side.
	resets: Resets,
	/// See [`MockSession::cut_group`].
	cuts: Cuts,
	/// How many times [`MockSession::lose_groups`] was called.
	losses: Arc<AtomicUsize>,
	/// What [`poll::Session::metrics`] reports.
	stats: Mutex<MockStats>,
	/// How many times the stats were read.
	stats_reads: AtomicUsize,
	/// Whether reading the stats panics; see [`MockSession::panic_on_stats`].
	panic_on_stats: AtomicBool,
	/// Run on every stats read; see [`MockSession::on_stats`].
	on_stats: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
	/// The wire counters [`poll::Session::wire`] exposes, which a test updates as a transport would.
	wire: moq_net::transport::Wire,
	/// Whether [`poll::Session::probe`] reports a sender; see [`MockSession::set_probe`].
	probing: AtomicBool,
	/// The sender's target, which the session sets.
	probe: moq_net::transport::Probe,
	/// What [`poll::Session::receive_window`] reports instead of the memory transport's, if set.
	receive_window: Mutex<Option<Option<moq_net::transport::ReceiveWindow>>>,
	/// Whether this side's own close goes unconfirmed; see [`MockSession::withhold_close_confirmation`].
	withhold_close: AtomicBool,
	/// Whether this side closed the transport.
	closed_here: AtomicBool,
	/// See [`MockSession::interject`].
	interjected: Interjected,
	/// See [`MockSession::plain_resets`].
	plain_resets: Arc<AtomicBool>,
}

/// The connection statistics a [`MockSession`] reports. Unavailable by default.
#[derive(Clone, Copy, Default)]
pub struct MockStats {
	/// The congestion controller's send-rate estimate, in bits per second.
	pub estimated_send_rate: Option<u64>,
	/// The smoothed round-trip time.
	pub rtt: Option<Duration>,
}

impl moq_net::transport::Metrics for MockStats {
	fn estimated_send_rate(&self) -> Option<moq_net::bandwidth::Rate> {
		self.estimated_send_rate.map(moq_net::bandwidth::Rate::from_bps)
	}

	fn rtt(&self) -> Option<Duration> {
		self.rtt
	}
}

/// One end of an in-memory session pair, with fault knobs. Created by
/// [`create_mock_session_pair`].
#[derive(Clone)]
pub struct MockSession {
	inner: memory::Session,
	/// Parks withheld opens on the close, apart from the session's own close poll.
	closer: memory::Session,
	side: Arc<Side>,
}

impl MockSession {
	fn send(&self, inner: memory::SendStream, line: Arc<Line>, peer: Option<Arc<Line>>) -> MockSendStream {
		MockSendStream {
			inner,
			log: line.log.clone(),
			line,
			peer,
			conn: self.side.conn.clone(),
			pipe: self.side.pipe.clone(),
			session: self.inner.clone(),
			resets: self.side.resets.clone(),
			withhold_fin: None,
			withheld: false,
			bidi: None,
			blocked: false,
			cuts: None,
			cut: false,
			losses: None,
			side_losses: self.side.losses.clone(),
			interjected: self.side.interjected.clone(),
			plain_resets: self.side.plain_resets.clone(),
			done: false,
			finished: false,
			ack: false,
		}
	}

	fn recv(&self, inner: memory::RecvStream, line: Arc<Line>) -> MockRecvStream {
		poll::Buffered::new(MockChunks::new(inner, line, self.side.conn.clone()))
	}
}

impl poll::Session for MockSession {
	type SendStream = MockSendStream;
	type RecvStream = MockRecvStream;
	type Error = memory::Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
		let err = self.side.inc.route(&self.inner, waiter);
		if let Poll::Ready(Ok((recv, line))) = self.side.inc.ready_uni.poll_pop(waiter) {
			return Poll::Ready(Ok(self.recv(recv, line)));
		}
		err.map_or(Poll::Pending, |err| Poll::Ready(Err(err)))
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(Self::SendStream, Self::RecvStream), Self::Error>> {
		let err = self.side.inc.route(&self.inner, waiter);
		if let Poll::Ready(Ok(((send, back), (recv, forward)))) = self.side.inc.ready_bi.poll_pop(waiter) {
			return Poll::Ready(Ok((
				self.send(send, back, Some(forward.clone())),
				self.recv(recv, forward),
			)));
		}
		err.map_or(Poll::Pending, |err| Poll::Ready(Err(err)))
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<(Self::SendStream, Self::RecvStream), Self::Error>> {
		let link = &self.side.out;
		let mut lines = link.bi.lock().unwrap();
		let (send, recv) = ready!(self.inner.poll_open_bi(waiter, Default::default()))?;
		let held = link.held_bi.lock().unwrap().is_some();
		let [forward_log, back_log] = match self.side.bidi_writes.lock().unwrap().as_mut() {
			Some(logs) => {
				let log: [WriteLog; 2] = Default::default();
				logs.push(log.clone());
				log.map(Some)
			}
			None => [None, None],
		};
		let forward = Arc::new(Line {
			held,
			log: forward_log,
			..Default::default()
		});
		let back = Arc::new(Line {
			split: self.side.inc.split_responses.lock().unwrap().clone(),
			log: back_log,
			..Default::default()
		});
		lines.push_back([forward.clone(), back.clone()]);
		drop(lines);

		let mut send = self.send(send, forward, Some(back.clone()));
		poll::SendStream::set_priority(&mut send, options.priority);
		send.withhold_fin = Some(self.side.withhold_bidi_fins.clone());
		if !self.side.conn.skip_history.load(Ordering::Relaxed) {
			send.bidi = Some(Bidi::New(self.side.history.clone()));
		}
		Poll::Ready(Ok((send, self.recv(recv, back))))
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<Self::SendStream, Self::Error>> {
		if self.side.withheld.load(Ordering::Relaxed) {
			return Poll::Ready(Err(ready!(self.closer.poll_closed(waiter))));
		}

		let link = &self.side.out;
		let mut lines = link.uni.lock().unwrap();
		let send = ready!(self.inner.poll_open_uni(waiter, Default::default()))?;
		let line = Arc::new(Line {
			uni: true,
			held: link.held_uni.lock().unwrap().is_some(),
			split: link.split.lock().unwrap().clone(),
			..Default::default()
		});
		lines.push_back(line.clone());
		drop(lines);

		let mut send = self.send(send, line, None);
		poll::SendStream::set_priority(&mut send, options.priority);
		send.ack = send.line.held;
		send.cuts = Some(self.side.cuts.clone());
		if !self.side.conn.skip_history.load(Ordering::Relaxed) {
			let log = Arc::new(Mutex::new(Vec::new()));
			self.side.uni_writes.lock().unwrap().push(log.clone());
			send.log = Some(log);
		}
		Poll::Ready(Ok(send))
	}

	fn send_group(&self, _: i64) -> Option<poll::Ungrouped> {
		None
	}

	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Result<(), Self::Error> {
		if self.side.no_datagrams.load(Ordering::Relaxed) {
			return Ok(());
		}
		self.inner.send_datagram_buf(payload, options)
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Self::Error>> {
		self.inner.poll_recv_datagram(waiter)
	}

	fn max_datagram_size(&self) -> usize {
		if self.side.no_datagrams.load(Ordering::Relaxed) {
			return 0;
		}
		self.inner.max_datagram_size()
	}

	fn address(&self) -> moq_net::transport::Address {
		self.inner.address()
	}

	fn protocol(&self) -> Option<&str> {
		self.inner.protocol()
	}

	fn close(&self, code: u32, reason: &str) {
		self.side.closed_here.store(true, Ordering::Relaxed);
		self.inner.close(code, reason);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		if self.side.withhold_close.load(Ordering::Relaxed) && self.side.closed_here.load(Ordering::Relaxed) {
			return Poll::Pending;
		}
		self.inner.poll_closed(waiter)
	}

	fn metrics(&self) -> impl moq_net::transport::Metrics {
		assert!(
			!self.side.panic_on_stats.load(Ordering::Relaxed),
			"injected transport panic"
		);
		self.side.stats_reads.fetch_add(1, Ordering::Relaxed);
		// Cloned out so the hook may call back into this session.
		let hook = self.side.on_stats.lock().unwrap().clone();
		if let Some(hook) = hook {
			hook();
		}
		*self.side.stats.lock().unwrap()
	}

	fn wire(&self) -> Option<moq_net::transport::Wire> {
		Some(self.side.wire.clone())
	}

	fn probe(&self) -> Option<moq_net::transport::Probe> {
		self.side
			.probing
			.load(Ordering::Relaxed)
			.then(|| self.side.probe.clone())
	}

	fn receive_window(&self) -> Option<moq_net::transport::ReceiveWindow> {
		match *self.side.receive_window.lock().unwrap() {
			Some(window) => window,
			None => self.inner.receive_window(),
		}
	}

	fn reliable_reset(&self) -> bool {
		self.inner.reliable_reset() && !self.side.plain_resets.load(Ordering::Relaxed)
	}
}

impl MockSession {
	/// Stop saving bytes and stream types for new streams in either direction.
	pub fn stop_recording(&self) {
		self.side.conn.skip_history.store(true, Ordering::Relaxed);
	}

	/// Writes that parked on the in-memory stream's byte window.
	pub fn blocked_writes(&self) -> usize {
		*self.side.conn.blocked_writes.read()
	}

	/// Wait until a write parks after the supplied count, without polling or sleeping.
	pub async fn blocked_after(&self, before: usize) {
		kio::wait(|waiter| {
			self.side.conn.blocked_writes.poll(waiter, |count| {
				if **count > before {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			})
		})
		.await;
	}

	/// Streams whose FIN was sent before the connection closed.
	pub fn finished_streams(&self) -> usize {
		self.side.conn.finishes.load(Ordering::Relaxed)
	}

	/// Report `stats` from now on.
	pub fn set_stats(&self, stats: MockStats) {
		*self.side.stats.lock().unwrap() = stats;
	}

	/// Report a sender from now on, which a session reads once as it starts.
	pub fn set_probe(&self, probing: bool) {
		self.side.probing.store(probing, Ordering::Relaxed);
	}

	/// The target the session hands this side's sender, or zero without one.
	pub fn probe_target(&self) -> moq_net::bandwidth::Rate {
		self.side.probe.target()
	}

	/// Report `window` as the receive windows in force, as a transport whose limits changed.
	pub fn set_receive_window(&self, window: Option<moq_net::transport::ReceiveWindow>) {
		*self.side.receive_window.lock().unwrap() = Some(window);
	}

	/// How many times the stats were read.
	pub fn stats_reads(&self) -> usize {
		self.side.stats_reads.load(Ordering::Relaxed)
	}

	/// The wire counters this side's transport exposes.
	pub fn wire(&self) -> &moq_net::transport::Wire {
		&self.side.wire
	}

	/// Panic on the driver's next stats sample, which a [`moq_net::Session::stats`]
	/// read requests.
	pub fn panic_on_stats(&self) {
		self.side.panic_on_stats.store(true, Ordering::Relaxed);
	}

	/// Run `hook` whenever the session reads this side's transport stats, as a transport that
	/// reads the session's own stats while reporting its metrics would.
	pub fn on_stats(&self, hook: impl Fn() + Send + Sync + 'static) {
		*self.side.on_stats.lock().unwrap() = Some(Arc::new(hook));
	}

	/// Never confirm a close this side makes, as a transport waiting on a peer that is gone
	/// to acknowledge its close might not.
	pub fn withhold_close_confirmation(&self) {
		self.side.withhold_close.store(true, Ordering::Relaxed);
	}

	/// Drop the FIN of the bidi streams this side opens, keeping them open.
	pub fn withhold_bidi_fins(&self) {
		self.side.withhold_bidi_fins.store(true, Ordering::Relaxed);
	}

	/// Acknowledge every FIN as soon as it is sent, before the peer reads it, as QUIC does.
	pub fn ack_fins(&self) {
		self.side.conn.ack_fins.store(true, Ordering::Relaxed);
	}

	/// Hold every stream write until the session closes, as a peer with a full receive window.
	pub fn hold_writes(&self) {
		self.side.conn.hold_writes.store(true, Ordering::Relaxed);
	}

	/// Withhold FIN acknowledgements while continuing to deliver stream data.
	pub fn hold_fin_acknowledgements(&self) {
		self.side.conn.hold_fins.store(true, Ordering::Relaxed);
	}

	/// Hold back the uni streams this side opens from now on.
	///
	/// The peer's transport has them, so a FIN is acknowledged at once, but its application
	/// does not see them until [`Self::release_unis`]. That is QUIC delivering streams out of
	/// order: a publisher can see a group stream acknowledged and end the subscription
	/// before the subscriber has read the group's header.
	pub fn hold_unis(&self) {
		self.side.out.held_uni.lock().unwrap().get_or_insert_default();
	}

	/// Deliver the held uni streams to the peer in the order they were opened, and stop
	/// holding.
	pub fn release_unis(&self) {
		self.side.out.release_unis(|_| {});
	}

	/// Deliver only the newest held uni stream, and keep holding the rest. Returns how
	/// many are still held.
	pub fn release_newest_uni(&self) -> usize {
		let link = &self.side.out;
		link.settle();
		let mut held = link.held_uni.lock().unwrap();
		let held = held.as_mut().expect("not holding");
		if let Some(stream) = held.pop() {
			let _ = link.ready_uni.try_push(stream);
		}
		held.len()
	}

	/// How many uni streams this side opened are held back.
	pub fn held_unis(&self) -> usize {
		let link = &self.side.out;
		link.settle();
		link.held_uni.lock().unwrap().as_ref().map_or(0, Vec::len)
	}

	/// Drop overflow from the tail of the stalled stream queue, keeping the oldest streams.
	pub fn trim_unis(&self, capacity: usize) -> usize {
		let link = &self.side.out;
		link.settle();
		let mut held = link.held_uni.lock().unwrap();
		let queue = held.as_mut().expect("not holding");
		let before = queue.len();
		queue.truncate(capacity);
		before - queue.len()
	}

	/// Deliver only the oldest held uni stream, and keep holding the rest.
	pub fn release_oldest_uni(&self) {
		let link = &self.side.out;
		link.settle();
		let mut held = link.held_uni.lock().unwrap();
		let held = held.as_mut().expect("not holding");
		if !held.is_empty() {
			let _ = link.ready_uni.try_push(held.remove(0));
		}
	}

	/// Deliver the held uni streams newest first, and stop holding.
	pub fn release_unis_reversed(&self) {
		self.side.out.release_unis(|held| held.reverse());
	}

	/// Deliver the held uni streams highest send order first, as a congested sender
	/// would transmit them, and stop holding. Equal send orders keep their open order.
	pub fn release_unis_by_priority(&self) {
		self.side.out.release_unis(|held| {
			held.sort_by_key(|(_, line)| std::cmp::Reverse(line.priority.load(Ordering::Relaxed)))
		});
	}

	/// Lose the held uni streams, as if each were reset before its header arrived, and
	/// stop holding.
	pub fn drop_unis(&self) {
		self.side.out.release_unis(|held| held.clear());
	}

	/// Hold back the bidi streams this side opens from now on, until
	/// [`Self::release_bidis`]: QUIC does not order streams, so the peer may see a later
	/// stream's data before an earlier stream arrives at all.
	pub fn hold_bidis(&self) {
		self.side.out.held_bi.lock().unwrap().get_or_insert_default();
	}

	/// Deliver the held bidi streams to the peer in the order they were opened, and stop
	/// holding.
	pub fn release_bidis(&self) {
		let link = &self.side.out;
		link.settle();
		for stream in link.held_bi.lock().unwrap().take().unwrap_or_default() {
			let _ = link.ready_bi.try_push(stream);
		}
	}

	/// Deliver only the oldest held bidi stream, and keep holding the rest.
	pub fn release_oldest_bidi(&self) {
		let link = &self.side.out;
		link.settle();
		let mut held = link.held_bi.lock().unwrap();
		let held = held.as_mut().expect("not holding");
		if !held.is_empty() {
			let _ = link.ready_bi.try_push(held.remove(0));
		}
	}

	/// Deliver only the newest held bidi stream, and keep holding the rest.
	pub fn release_newest_bidi(&self) {
		let link = &self.side.out;
		link.settle();
		let newest = link.held_bi.lock().unwrap().as_mut().expect("not holding").pop();
		if let Some(stream) = newest {
			let _ = link.ready_bi.try_push(stream);
		}
	}

	/// Deliver the held bidi streams newest first, and stop holding.
	pub fn release_bidis_reversed(&self) {
		let link = &self.side.out;
		link.settle();
		for stream in link
			.held_bi
			.lock()
			.unwrap()
			.take()
			.unwrap_or_default()
			.into_iter()
			.rev()
		{
			let _ = link.ready_bi.try_push(stream);
		}
	}

	/// Park every uni stream this side opens from now on, like a peer that has granted
	/// no more stream credit.
	pub fn withhold_unis(&self) {
		self.side.withheld.store(true, Ordering::Relaxed);
	}

	/// Deliver only the first write of each uni stream this side opens from now on, holding
	/// the rest until [`Self::release_split`]. A group stream's first write is its header,
	/// so the header lands before the group's first frame, as QUIC may split them across
	/// packets. A reset or the connection's close still ends the stream.
	pub fn split_unis(&self) {
		*self.side.out.split.lock().unwrap() = Some(Arc::default());
	}

	/// Deliver the first write of new bidi responses, holding the rest until `release_split`.
	pub fn split_responses(&self) {
		*self.side.out.split_responses.lock().unwrap() = Some(Arc::default());
	}

	/// Deliver what `split_unis` or `split_responses` held, and stop splitting.
	pub fn release_split(&self) {
		for gate in [
			self.side.out.split.lock().unwrap().take(),
			self.side.out.split_responses.lock().unwrap().take(),
		]
		.into_iter()
		.flatten()
		{
			*gate.lock() = true;
		}
	}

	/// Reset the next `times` lite-07 group streams this side opens for the group starting at
	/// `start` right after their GROUP header, as a publisher that keeps failing one group.
	pub fn cut_group(&self, start: u64, times: usize) {
		self.side.cuts.lock().unwrap().insert(start, times);
	}

	/// Reset every lite-07 group stream this side has open at its next write, as a publisher
	/// making room for a higher priority one does.
	pub fn lose_groups(&self) {
		self.side.losses.fetch_add(1, Ordering::Relaxed);
	}

	/// Have this side's resets lose what the peer has not read, as over WebTransport.
	pub fn plain_resets(&self) {
		self.side.plain_resets.store(true, Ordering::Relaxed);
	}

	/// How many more streams of the group starting at `start` will be cut.
	pub fn cuts_left(&self, start: u64) -> usize {
		self.side.cuts.lock().unwrap().get(&start).copied().unwrap_or(0)
	}

	/// Report no datagram support from now on, as qmux or WebSocket does.
	pub fn disable_datagrams(&self) {
		self.side.no_datagrams.store(true, Ordering::Relaxed);
	}

	/// Delay stream data and STOP_SENDING sent from now on by `latency` in each direction,
	/// keeping each stream in order. Measured on the simulated clock, so tests advance
	/// through it without sleeping.
	pub fn set_latency(&self, latency: Duration) {
		*self.side.conn.latency.lock().unwrap() = latency;
	}

	/// Send at `rate` bits per second from now on, behind a queue holding up to `queue` of delay.
	pub fn set_bottleneck(&self, rate: u64, queue: Duration) {
		*self.side.pipe.limit.lock().unwrap() = Some((rate, queue));
	}

	/// Delay subsequent unidirectional writes so bidirectional requests can overtake them.
	pub fn delay_unis(&self, delay: Duration) {
		*self.side.conn.uni_delay.lock().unwrap() = delay;
	}

	/// The code and reason the connection was closed with, once either side closed it.
	pub fn close_reason(&self) -> Option<(u32, String)> {
		let waiter = &kio::Waiter::noop();
		match poll::Session::poll_closed(&self.inner.clone(), waiter) {
			Poll::Ready(err) => moq_net::transport::Error::session_error(&err),
			Poll::Pending => None,
		}
	}

	/// The first byte, the stream type, of every bidi stream this side has written to,
	/// in the order each was first written.
	pub fn bidi_types(&self) -> Vec<u8> {
		self.side.history.opened.read().clone()
	}

	/// How many bidi streams of `kind` this side opened and still sends on.
	pub fn open_bidis(&self, kind: u8) -> usize {
		let count = |types: &kio::Shared<Vec<u8>>| types.read().iter().filter(|typ| **typ == kind).count();
		count(&self.side.history.opened) - count(&self.side.history.retired)
	}

	/// Whether it carries a Kixel link rather than a session of its own.
	pub fn is_link(&self) -> bool {
		poll::Session::protocol(&self.inner) == Some(kixel_net::ALPN)
	}

	/// What this side wrote, after the stream type, on each uni stream it opened whose
	/// first byte is `kind`.
	pub fn uni_writes(&self, kind: u8) -> Vec<Vec<u8>> {
		self.writes(&self.side.uni_writes.lock().unwrap(), kind)
	}

	/// The writes behind [`Self::uni_writes`], each with its simulated send instant.
	pub fn uni_events(&self, kind: u8) -> Vec<Vec<WriteEvent>> {
		let streams = self.side.uni_writes.lock().unwrap();
		(streams.iter())
			.filter(|log| self.is_kind(&bytes(log), kind))
			.map(payload_events)
			.collect()
	}

	/// Say `bytes` on the uni stream of `kind` this side has open, ahead of what its session next
	/// writes there, as a peer that breaks the protocol.
	pub fn interject(&self, kind: u8, bytes: &[u8]) {
		*self.side.interjected.lock().unwrap() = Some((kind, bytes.to_vec()));
	}

	/// Log what each side writes on each bidi stream this one opens from now on (see
	/// [`Self::bidi_writes`] and [`Self::bidi_replies`]).
	pub fn record_bidi_writes(&self) {
		self.side.bidi_writes.lock().unwrap().get_or_insert_default();
	}

	/// What this side wrote, after the stream type, on each bidi stream it opened since
	/// [`Self::record_bidi_writes`] whose first byte is `kind`.
	pub fn bidi_writes(&self, kind: u8) -> Vec<Vec<u8>> {
		let logs = self.side.bidi_writes.lock().unwrap();
		let sent = logs.iter().flatten().map(|[sent, _]| sent.clone()).collect::<Vec<_>>();
		self.writes(&sent, kind)
	}

	/// Only a CANCEL by the opener ends a span, even if the writer has gone away.
	pub fn bidi_spans(&self, kind: u8) -> Vec<(Vec<u8>, BidiSpan)> {
		self.side
			.history
			.sent
			.lock()
			.unwrap()
			.iter()
			.enumerate()
			.filter_map(|(start, (log, cancelled, ended))| {
				let bytes = bytes(log);
				self.is_kind(&bytes, kind).then(|| {
					(
						bytes[1..].to_vec(),
						BidiSpan {
							start,
							cancelled: *cancelled,
							ended: *ended,
						},
					)
				})
			})
			.collect()
	}

	/// What the peer wrote back on each stream [`Self::bidi_writes`] counts.
	pub fn bidi_replies(&self, kind: u8) -> Vec<Vec<u8>> {
		let logs = self.side.bidi_writes.lock().unwrap();
		(logs.iter().flatten())
			.filter(|[sent, _]| self.is_kind(&bytes(sent), kind))
			.map(|[_, reply]| bytes(reply))
			.collect()
	}

	/// The writes on each recorded bidi stream, with their simulated send instants.
	pub fn bidi_events(&self, kind: u8) -> Vec<[Vec<WriteEvent>; 2]> {
		let logs = self.side.bidi_writes.lock().unwrap();
		(logs.iter().flatten())
			.filter(|[sent, _]| self.is_kind(&bytes(sent), kind))
			.map(|[sent, reply]| [payload_events(sent), reply.lock().unwrap().clone()])
			.collect()
	}

	fn is_kind(&self, bytes: &[u8], kind: u8) -> bool {
		(bytes.first()).is_some_and(|first| lite_kind(&self.inner, *first) == kind)
	}

	fn writes(&self, streams: &[WriteLog], kind: u8) -> Vec<Vec<u8>> {
		streams
			.iter()
			.map(bytes)
			.filter(|bytes| self.is_kind(bytes, kind))
			.map(|bytes| bytes[1..].to_vec())
			.collect()
	}

	/// Wait for `count` streams of `kind` to reach the wire.
	pub async fn bidi_count(&self, kind: u8, count: usize) {
		Self::wait_count(&self.side.history.opened, kind, count).await
	}

	/// Wait until the sender has dropped these streams and can no longer UPDATE them.
	pub async fn retired_bidis(&self, kind: u8, count: usize) {
		Self::wait_count(&self.side.history.retired, kind, count).await
	}

	async fn wait_count(streams: &kio::Shared<Vec<u8>>, kind: u8, count: usize) {
		kio::wait(|waiter| {
			streams.poll(waiter, |types| {
				if types.iter().filter(|&&byte| byte == kind).count() >= count {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			})
		})
		.await;
	}

	/// Every code this side has reset a stream with, in order.
	pub fn resets(&self) -> Vec<u32> {
		self.side.resets.lock().unwrap().clone()
	}
}

// ── Pair constructor ────────────────────────────────────────────────

/// Create a pair of connected mock sessions.
///
/// Streams opened on `client` appear in `server.accept_*()` and vice versa.
/// Both sides report `config.protocol` from
/// [`moq_net::transport::poll::Session::protocol`], matching ALPN negotiation
/// behavior.
pub fn create_mock_session_pair(config: memory::Config) -> (MockSession, MockSession) {
	let (client, server) = memory::pair(config);

	let conn = Arc::new(Conn::default());
	let to_server = Arc::new(Link::new(server.clone()));
	let to_client = Arc::new(Link::new(client.clone()));

	let side = |inner: memory::Session, out: &Arc<Link>, inc: &Arc<Link>| MockSession {
		closer: inner.clone(),
		inner,
		side: Arc::new(Side {
			conn: conn.clone(),
			pipe: Default::default(),
			out: out.clone(),
			inc: inc.clone(),
			withheld: Default::default(),
			no_datagrams: Default::default(),
			withhold_bidi_fins: Default::default(),
			history: Default::default(),
			uni_writes: Default::default(),
			bidi_writes: Default::default(),
			resets: Default::default(),
			cuts: Default::default(),
			losses: Default::default(),
			stats: Default::default(),
			stats_reads: Default::default(),
			panic_on_stats: Default::default(),
			on_stats: Default::default(),
			receive_window: Default::default(),
			wire: Default::default(),
			probing: Default::default(),
			probe: Default::default(),
			withhold_close: Default::default(),
			closed_here: Default::default(),
			interjected: Default::default(),
			plain_resets: Default::default(),
		}),
	};

	(
		side(client, &to_server, &to_client),
		side(server, &to_client, &to_server),
	)
}
