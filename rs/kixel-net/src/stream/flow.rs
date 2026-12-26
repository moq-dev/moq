//! One direction of a tunnel across one hop.

use std::{
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::{Poll, ready},
	time::Duration,
};

use bytes::{Buf, Bytes};

use super::Limits;
use crate::{
	clock::Instant,
	link::ResetCode,
	transport::{
		Error as _, ReceiveWindow,
		poll::{RecvStream, SendStream},
	},
};

/// The most bytes one read takes.
const CHUNK: usize = 64 * 1024;

/// What a stream's end failed with, for the stream on the other side of the hop.
pub(super) fn code(err: &impl crate::transport::Error) -> ResetCode {
	err.stream_error().map_or(ResetCode::SESSION_CLOSED, ResetCode)
}

/// Carries what `recv` reads to `send` as it came: the bytes, the end, and a reset or stop with
/// its code. It holds one chunk, and reads no more until `send` takes it.
pub(super) struct Flow<R, W: SendStream> {
	recv: R,
	/// The window `recv` is read under, unless its transport shapes none.
	window: Option<u64>,
	/// Whether `recv` has that window. While `send` is blocked it has none, so what it leaves
	/// unread never keeps the transport from freeing a stuck window.
	open: bool,
	send: W,
	held: Bytes,
	/// Where the head ends, once it is written. A reset leaves the peer all of it.
	head: Option<W::Offset>,
	/// Bytes read so far.
	read: u64,
	over: bool,
	/// It ended with all of it given to `send`, rather than cut.
	finished: bool,
	budget: kio::coop::Budget,
}

impl<R: RecvStream, W: SendStream> Flow<R, W> {
	/// Carry `recv` to `send`, after `head`, reading it under `window` if its transport shapes one.
	pub fn new(recv: R, window: Option<u64>, send: W, head: Bytes) -> Self {
		Self {
			recv,
			window,
			open: false,
			send,
			held: head,
			head: None,
			read: 0,
			over: false,
			finished: false,
			budget: kio::coop::Budget::new(16),
		}
	}

	/// End both sides with `code`, unless the direction ended already: what arrived whole is
	/// delivered whole.
	pub fn cut(&mut self, code: ResetCode) {
		if std::mem::replace(&mut self.over, true) {
			return;
		}
		match &self.head {
			Some(head) => self.send.reset_at(head, code.0),
			None => self.send.reset(code.0),
		}
		self.recv.stop(code.0);
	}

	pub fn read(&self) -> u64 {
		self.read
	}

	/// Read `recv` under `window` from now on.
	pub fn set_window(&mut self, window: u64) {
		self.window = Some(window);
		if self.open {
			self.recv.set_window(window);
		}
	}

	/// Give `recv` its window to read it, or none while it is left unread.
	fn open(&mut self, open: bool) {
		if let Some(window) = self.window
			&& self.open != open
		{
			self.open = open;
			self.recv.set_window(if open { window } else { 0 });
		}
	}

	/// Ready once the direction ended, however it did.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		while !self.over {
			ready!(self.budget.poll_yield(waiter));
			if self.held.has_remaining() {
				match self.send.poll_write_buf(waiter, &mut self.held) {
					Poll::Ready(Ok(_)) => {}
					Poll::Ready(Err(err)) => self.cut(code(&err)),
					// A reset overtakes what it cut short.
					Poll::Pending => {
						self.open(false);
						let err = ready!(self.recv.poll_reset(waiter));
						// What arrived before the session closed is still there to read, for as
						// long as whoever runs the flow lets it.
						if err.session_error().is_some() {
							return Poll::Pending;
						}
						self.cut(code(&err));
					}
				}
				continue;
			}
			if self.head.is_none() {
				self.head = Some(self.send.offset());
			}
			self.open(true);
			match self.recv.poll_read_chunk(waiter, CHUNK) {
				Poll::Ready(Ok(Some(chunk))) => {
					self.read += chunk.len() as u64;
					self.held = chunk;
				}
				Poll::Ready(Ok(None)) => {
					// It fails only on a stream the peer stopped, with nothing left to say.
					self.finished = self.send.finish().is_ok();
					self.over = true;
				}
				Poll::Ready(Err(err)) => self.cut(code(&err)),
				Poll::Pending => match ready!(self.send.poll_closed(waiter)) {
					Err(err) => self.cut(code(&err)),
					// Unfinished here, so closed by nothing this hop did.
					Ok(()) => self.cut(ResetCode::CANCELLED),
				},
			}
		}
		Poll::Ready(())
	}

	/// What it finished and the peer may not have yet, once it ended. `None` if it was cut.
	pub fn into_tail(self) -> Option<W> {
		self.finished.then_some(self.send)
	}
}

/// The connection credit a link's tunnels hold beyond their base windows.
#[derive(Default)]
pub(super) struct Pool(AtomicU64);

/// One tunnel's receive window, so tunnels nobody reads never stall the link's other streams.
///
/// A stream's unread bytes count against the window the whole connection shares, and credit once
/// granted cannot be taken back. So for each end that dials, a quarter of that window is split among
/// as many tunnels as it may have open, which every one gets. A tunnel read as fast as its window lets it be grows
/// into another quarter, to at most half of what others leave there.
pub(super) struct Window {
	size: u64,
	base: u64,
	pool: Arc<Pool>,
	/// What it took from the pool.
	extra: u64,
	/// When it last looked at what was read, and how much that was.
	since: (Instant, u64),
}

impl Window {
	/// The window a stream starts with. `None` where the link's streams share none.
	pub fn new(receive: &ReceiveWindow, pool: &Arc<Pool>, limits: &Limits, now: Instant) -> Option<Self> {
		let base = limits
			.initial_window(receive.connection?)
			.get()
			.min(receive.stream.max(1));
		Some(Self {
			size: base,
			base,
			pool: pool.clone(),
			extra: 0,
			since: (now, 0),
		})
	}

	pub fn size(&self) -> u64 {
		self.size
	}

	/// Whether half a window was read since [`Self::grow`] last looked, `read` bytes in.
	pub fn due(&self, read: u64) -> bool {
		read.saturating_sub(self.since.1) >= self.size.div_ceil(2)
	}

	/// Double the window if what was read took no longer than two round trips would have at full
	/// speed. Returns the size it grew to.
	pub fn grow(&mut self, receive: &ReceiveWindow, rtt: Option<Duration>, now: Instant, read: u64) -> Option<u64> {
		let (since, before) = std::mem::replace(&mut self.since, (now, read));
		let windows = read.saturating_sub(before) as f64 / self.size as f64;
		if now.saturating_duration_since(since).as_secs_f64() > rtt?.as_secs_f64() * 4.0 * windows {
			return None;
		}
		let quarter = quarter(receive)?;
		let size = self.size.saturating_mul(2).min(receive.stream);
		let extra = size.saturating_sub(self.base);
		let taken = self.pool.0.try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
			let others = held.saturating_sub(self.extra);
			let free = quarter.saturating_sub(others);
			(extra > self.extra && extra <= free / 2).then_some(others.saturating_add(extra))
		});
		taken.ok()?;
		self.extra = extra;
		self.size = size;
		Some(size)
	}
}

impl Drop for Window {
	/// Give back what it took, once the stream is over.
	fn drop(&mut self) {
		self.pool.0.fetch_sub(self.extra, Ordering::AcqRel);
	}
}

fn quarter(receive: &ReceiveWindow) -> Option<u64> {
	Some(receive.connection?.get() / 4)
}
