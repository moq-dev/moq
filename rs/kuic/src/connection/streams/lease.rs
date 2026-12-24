//! Receive leases: bytes a reader has seen but not released, which keep their connection credit,
//! and the eviction that recovers a connection window nobody can make progress in.

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::task::Poll;

use bytes::{Buf, BufMut, Bytes, BytesMut};

use super::recv::{Error, Reader, Stream};
use super::{Recv, Retransmits, StreamId};
use super::{StreamsState, state::Holder, state::get_or_insert_recv};
use crate::VarInt;
use crate::connection::ConnectionTag;
use crate::connection::assembler::Assembler;
use crate::connection::waits::Wait;

#[cfg(test)]
mod test;

/// The bytes of a receive stream read in order but not yet released.
///
/// They keep their connection flow control credit until released, so the connection receive
/// window bounds what every lease on the connection holds together. Handed out as a [`Lease`]
/// by [`Stream::poll_lease()`].
///
/// Bytes the reader has yet to take keep their stream credit too (see [`Self::untaken`]), so a
/// reader that stops leasing holds at most its stream window of them, however much it leased
/// before, besides what it took and has not released.
#[derive(Debug, Default)]
pub(super) struct Leased {
	chunks: Chunks,
	/// Bytes in `chunks`.
	len: u64,
	/// Bytes out in a [`Lease`], until it is handed back.
	lent: u64,
	/// Bytes whose connection credit is withheld: `len`, plus bytes taken or advanced past but
	/// not yet released.
	pub(super) held: u64,
	/// How the stream ended, once the last byte is leased.
	end: Option<End>,
	priority: i64,
	/// The `len` a reader waits for.
	want: Option<u64>,
	/// Data arrived for a waiting reader that has not looked yet.
	ready: bool,
	/// Whether the stream is in [`StreamsState::ranks`].
	ranked: bool,
	/// The chunks are out in a [`Lease`], whose reader may be about to free the window, which
	/// holds eviction off until it comes back.
	out: bool,
}

/// A receive stream's place in the eviction order: lowest priority first, then the newest, which
/// has the higher index.
pub(super) type Rank = (i64, Reverse<StreamId>);

/// Whether a stream's reader may progress without new connection credit: it is not
/// [paused](Recv::is_paused) and has bytes it neither took nor found too few, data arrived while
/// it waited, or it waits behind a gap. A waiting reader's unread bytes all sit past a gap, since
/// its lease took every byte in order, and retransmitting the gap spends no credit. Nothing is
/// evicted meanwhile.
fn unlooked(recv: &Recv) -> bool {
	let lease = &recv.lease;
	let unread = recv.unread_credit() > 0;
	let waiting = lease.want.is_some();
	(!recv.is_paused() && (unread || (lease.len > 0 && !waiting))) || (unread && waiting) || lease.ready || lease.out
}

/// Leased bytes in order, one buffer per chunk, and how much of the first buffer was read.
#[derive(Debug, Default)]
struct Chunks {
	queue: VecDeque<Bytes>,
	/// Bytes read off the front chunk, whose buffer still holds them.
	spent: usize,
}

impl Chunks {
	fn iter(&self) -> impl Iterator<Item = &[u8]> {
		self.queue.iter().map(|chunk| &chunk[..])
	}

	/// Take up to `max` leading bytes without copying, stopping at a chunk boundary.
	fn take(&mut self, max: usize) -> Option<Bytes> {
		let front = self.queue.front_mut()?;
		if front.len() > max {
			self.spent += max;
			return Some(front.split_to(max));
		}
		self.spent = 0;
		self.queue.pop_front()
	}

	/// Drop the `n` leading bytes, which must be there.
	fn advance(&mut self, mut n: usize) {
		while n > 0 {
			let front = self.queue.front_mut().expect("advanced past the leased bytes");
			if front.len() > n {
				front.advance(n);
				self.spent += n;
				break;
			}
			n -= front.len();
			self.queue.pop_front();
			self.spent = 0;
		}
	}

	/// Copy the front chunk out of its buffer once more than half of that was read, so what is
	/// left pins at most twice its own size. Each copy moves fewer bytes than were read since
	/// the last, so a chunk read in small pieces is copied less than once over.
	fn trim(&mut self) {
		if let Some(front) = self.queue.front_mut()
			&& front.len() < self.spent
		{
			// Not `Bytes::copy_from_slice`, whose second caller here would move it out of line for
			// every received DATAGRAM frame.
			*front = BytesMut::from(&front[..]).freeze();
			self.spent = 0;
		}
	}

	/// Append `read`, `len` bytes in all, as one buffer that absorbs each smaller predecessor. A
	/// lone chunk with none to absorb is that buffer already.
	fn extend(&mut self, read: &mut [Bytes], len: usize) {
		let (mut start, mut size) = (self.queue.len(), len);
		while start > 0 && self.queue[start - 1].len() <= size {
			start -= 1;
			size += self.queue[start].len();
		}
		if start == 0 {
			self.spent = 0;
		}
		if start == self.queue.len()
			&& let [chunk] = read
		{
			self.queue.push_back(std::mem::take(chunk));
			return;
		}
		let mut buf = BytesMut::with_capacity(size);
		for chunk in self.queue.drain(start..) {
			buf.extend_from_slice(&chunk);
		}
		for chunk in read {
			buf.extend_from_slice(chunk);
		}
		self.queue.push_back(buf.freeze());
	}

	fn clear(&mut self) {
		self.queue.clear();
		self.spent = 0;
	}
}

#[derive(Debug, Clone, Copy)]
enum End {
	Fin,
	/// The peer's reset, with its code
	Reset(VarInt),
}

impl Leased {
	/// Whether the peer finished the stream right after the leased bytes.
	pub(super) fn is_fin(&self) -> bool {
		matches!(self.end, Some(End::Fin))
	}

	/// The number of leased bytes not out in a [`Lease`].
	#[cfg(test)]
	pub(super) fn len(&self) -> usize {
		self.len as usize
	}

	/// The leased bytes not out in a [`Lease`], one contiguous chunk at a time.
	#[cfg(test)]
	pub(super) fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		self.chunks.iter()
	}

	/// Hand out up to `max` leading bytes without copying, stopping at a chunk boundary, as a
	/// [`Lease`] read of them does.
	#[cfg(test)]
	fn take(&mut self, max: usize) -> Bytes {
		let chunk = self.chunks.take(max).unwrap_or_default();
		self.len -= chunk.len() as u64;
		chunk
	}

	/// Bytes moved out of the receive buffer that the reader has yet to take, here or out in a
	/// [`Lease`]. They have not been read, so they hold back the stream's credit as unread
	/// buffered bytes do.
	pub(super) fn untaken(&self) -> u64 {
		self.len + self.lent
	}

	/// The `len` a reader waits for, or zero.
	pub(super) fn wanted(&self) -> u64 {
		self.want.unwrap_or(0)
	}

	/// Return the credit of every byte read out of a [`Lease`].
	fn release(&mut self) -> u64 {
		let freed = self.held - self.len;
		self.held = self.len;
		freed
	}

	/// Lease `read`, which the assembler already copied out of the datagram buffers it arrived in.
	///
	/// Credit counts the leased bytes, not a buffer and its bookkeeping per chunk, which a peer
	/// splitting a unit into tiny frames would otherwise run up. Absorbing each smaller
	/// predecessor keeps a slowly arriving unit to few chunks while copying each byte only a
	/// logarithmic number of times.
	fn extend(&mut self, read: &mut [Bytes]) {
		let len: usize = read.iter().map(Bytes::len).sum();
		if len == 0 {
			return;
		}
		self.chunks.extend(read, len);
		self.len += len as u64;
		self.held += len as u64;
	}

	pub(super) fn rank(&self, id: StreamId) -> Rank {
		(self.priority, Reverse(id))
	}

	/// Mark the stream ranked, returning its rank if it was not already.
	fn rank_once(&mut self, id: StreamId) -> Option<Rank> {
		(!std::mem::replace(&mut self.ranked, true)).then(|| self.rank(id))
	}

	/// Forget what the reader waited for: it stopped waiting.
	pub(super) fn unwait(&mut self) {
		self.want = None;
		self.ready = false;
	}

	/// Move what `assembler` holds in order into the lease, returning how many bytes.
	fn fill(&mut self, assembler: &mut Assembler) -> u64 {
		self.unwait();
		// Keep short reads inline while still batching larger reads into one copy.
		let mut read = tinyvec::TinyVec::<[Bytes; 4]>::new();
		while let Some(chunk) = assembler.read(usize::MAX) {
			read.push(chunk);
		}
		let len = self.len;
		self.extend(&mut read);
		self.len - len
	}

	/// Discard the leased bytes for an eviction, returning how many. Bytes out in a [`Lease`]
	/// keep their credit until the stop.
	fn evict(&mut self) -> u64 {
		let leased = std::mem::take(&mut self.len);
		self.held -= leased;
		self.chunks.clear();
		self.unwait();
		leased
	}

	/// Discard everything, returning the credit held.
	pub(super) fn discard(&mut self) -> u64 {
		self.len = 0;
		self.lent = 0;
		self.chunks.clear();
		self.unwait();
		std::mem::take(&mut self.held)
	}
}

/// Bytes of a receive stream leased with [`Stream::poll_lease()`], read as a [`Buf`]
///
/// Reading moves past bytes for good. Hand the lease back to the stream it came from with
/// [`Stream::release()`] to return the connection credit of the bytes read, or with
/// [`Stream::restore()`] to keep it, as for a message read only in part. Either way the bytes not
/// read are leased again next time.
///
/// A lease dropped instead leaves its stream leased: the stream keeps the credit of every byte it
/// held, holds eviction off for the whole connection (counted in
/// [`HeldStats::readers`](crate::connection::HeldStats::readers)), and panics on its next lease,
/// until [`Stream::stop()`] discards it.
#[derive(Debug)]
#[must_use = "hand a lease back with `restore` or `release`"]
pub struct Lease {
	/// The stream and connection it came from, the only ones that take it back.
	id: StreamId,
	tag: ConnectionTag,
	chunks: Chunks,
	/// Bytes in `chunks`.
	len: usize,
	fin: bool,
	/// The window to set as the lease is handed back, in the same hold of the connection's
	/// lock as its credit returns.
	window: Option<u64>,
}

impl Lease {
	/// Whether the peer finished the stream right after the leased bytes.
	///
	/// Once this is true, the stream ends at EOF even if the peer resets it before release
	/// ([RFC 9000 §3.2](https://www.rfc-editor.org/rfc/rfc9000#section-3.2), Data Recvd).
	pub fn is_fin(&self) -> bool {
		self.fin
	}

	/// Set the stream's window, as [`Stream::set_window()`] does, when the lease is handed back.
	///
	/// A reader shrinking its window for the bytes it just read does so here rather than
	/// after the hand back: the driver may build a grant from the old window in between, and
	/// credit granted cannot be taken back.
	pub fn set_window(&mut self, window: u64) {
		self.window = Some(window);
	}

	/// The bytes not yet read, in order, one contiguous chunk at a time.
	pub fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		self.chunks.iter()
	}
}

impl Buf for Lease {
	fn remaining(&self) -> usize {
		self.len
	}

	fn chunk(&self) -> &[u8] {
		self.chunks.iter().next().unwrap_or_default()
	}

	fn advance(&mut self, n: usize) {
		assert!(n <= self.len, "advanced {n} past {} leased bytes", self.len);
		self.len -= n;
		self.chunks.advance(n);
	}

	/// Without copying when the bytes lie within one chunk.
	fn copy_to_bytes(&mut self, n: usize) -> Bytes {
		if self.chunk().len() < n {
			let mut bytes = BytesMut::with_capacity(n);
			bytes.put(self.take(n));
			return bytes.freeze();
		}
		self.len -= n;
		self.chunks.take(n).unwrap_or_default()
	}
}

impl Stream<'_> {
	/// Lease the stream's unreleased bytes once at least `want` have arrived in order, or the
	/// stream ended.
	///
	/// The bytes keep their connection credit until the [`Lease`] is handed back with
	/// [`Self::release()`], and those not read are leased again next time. Hand every lease
	/// back before leasing again.
	///
	/// Pending records the `want` and registers `waiter` until more arrives, the stream ends, or
	/// an eviction fails it. Recording the `want` lets a connection window every reader is
	/// waiting on be recovered by evicting the stream ranked lowest by [`Self::set_priority()`].
	/// Bytes that arrived stay leasable after the connection is lost, and only then does this fail
	/// with [`Error::ConnectionLost`]. Once the stream was reset with fewer than `want` bytes left
	/// before it, fails with the peer's [`Error::Truncated`] while some are left, which a smaller
	/// lease still takes, and with [`Error::Reset`] once none are, which frees the stream as
	/// releasing a consumed FIN lease does.
	///
	/// Nothing is evicted while the peer has connection credit left, so while the leased and
	/// unread bytes of every stream together stay below the connection receive window. A receiver
	/// whose window exceeds the most its incomplete units can hold never sees an eviction;
	/// [`CreditStats::evicted`](crate::connection::CreditStats::evicted) counts any that happen.
	///
	/// Eviction also waits for every stream with bytes its reader has not taken, unless it waits
	/// here for more than those, since that reader may be about to free the window, for every
	/// reader waiting behind a gap, which a retransmission fills without new credit, and for
	/// every lease not handed back yet. A reader that leaves a stream unread meanwhile pauses it
	/// with [`Self::set_window(0)`](Self::set_window), which lets a stuck window evict it, and
	/// one that gives up on it stops it.
	///
	/// Releasing a fully consumed FIN lease frees the stream. Use `&kio::Waiter::noop()` to
	/// poll without waiting. A pending poll still records the want, queues stream credit
	/// and runs stuck-window eviction.
	///
	/// # Panics
	/// - when the last lease of the stream was not handed back
	pub fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Lease, Error>> {
		let (result, transmit) = self.lease_inner(want);
		self.transmit(transmit);
		let Some(result) = result else {
			// A stuck window may have evicted this very stream, waking its readers before this
			// one parked.
			if self
				.state
				.recv_mut(self.id)
				.is_some_and(|recv| recv.reader.is_evicted())
			{
				return Poll::Ready(Err(Error::Evicted));
			}
			if self.state.waits.lost().is_some() {
				return Poll::Ready(Err(Error::ConnectionLost));
			}
			self.state.waits.register(self.id, Wait::Read, waiter);
			return Poll::Pending;
		};
		Poll::Ready(result)
	}

	/// [`Self::poll_lease()`] without waiting, for tests and the fuzz target.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn try_lease(&mut self, want: usize) -> Poll<Result<Lease, Error>> {
		self.poll_lease(&kio::Waiter::noop(), want)
	}

	/// [`Self::try_lease()`] when `want` bytes must have arrived, for tests.
	///
	/// # Panics
	/// - when fewer have
	#[cfg(test)]
	pub(crate) fn lease(&mut self, want: usize) -> Result<Lease, Error> {
		match self.try_lease(want) {
			Poll::Ready(result) => result,
			Poll::Pending => panic!("fewer than {want} bytes to lease"),
		}
	}

	/// The lease, `None` while fewer than `want` bytes have arrived, and whether a frame is due.
	fn lease_inner(&mut self, want: usize) -> (Option<Result<Lease, Error>>, bool) {
		// Bytes out in a lease do not count: a unit that outgrows the window with them is one
		// the stuck window evicts by rank, so it gives way like any other rather than failing
		// alone.
		let want = want as u64;
		if want > self.state.receive_window {
			return (Some(Err(Error::TooLarge)), false);
		}
		let tag = self.state.tag;
		let window = self.state.stream_receive_window;
		let recv = match self.state.fill(self.id) {
			Ok(recv) => recv,
			Err(err) => return (Some(Err(err)), false),
		};
		let lease = &mut recv.lease;
		if lease.len >= want || lease.is_fin() {
			lease.out = true;
			lease.lent = lease.len;
			let out = Lease {
				id: self.id,
				tag,
				chunks: std::mem::take(&mut lease.chunks),
				len: std::mem::take(&mut lease.len) as usize,
				fin: lease.is_fin(),
				window: None,
			};
			let transmit = recv.queue_max_stream_data(window, self.pending, self.id);
			// Its reader may be about to free the window.
			self.state.unlooked.insert(self.id);
			return (Some(Ok(out)), transmit);
		}
		match lease.end {
			Some(End::Fin) => unreachable!("handed out above"),
			Some(End::Reset(code)) => {
				// With nothing left to read, the stream is done: free it, returning the credit of
				// bytes taken and not released. A read wanting more than is left frees nothing, so
				// a smaller one can still take the rest.
				if lease.len > 0 {
					// The bytes left may still be read.
					self.state.unlooked.insert(self.id);
					return (Some(Err(Error::Truncated(code))), false);
				}
				let recv = self.state.recv.remove(&self.id).flatten().expect("filled above");
				let credit = self.state.stream_recv_freed(self.id, recv);
				self.pending.max_data |= credit;
				let ids = self.state.queue_max_stream_id(self.pending);
				// The credit returned may only have paid a shrunk window's debt.
				let evicted = self.unstick();
				(Some(Err(Error::Reset(code))), credit || ids || evicted)
			}
			None => {
				lease.want = Some(want);
				// A unit larger than the stream window needs room for the rest of it.
				let credit = recv.queue_max_stream_data(window, self.pending, self.id);
				// It may be waiting behind a gap, which holds eviction off until filled.
				self.state.unlooked.insert(self.id);
				// An eviction always has a reader to wake, even with no `MAX_DATA` due yet.
				let evicted = self.unstick();
				(None, credit || evicted)
			}
		}
	}

	/// Hand a lease back, keeping the connection credit of the bytes read from it
	///
	/// They wait for a later [`Self::release()`], as the start of a message read only in part
	/// does. Bytes left unread hold eviction off, so a reader that parks elsewhere meanwhile
	/// pauses the stream with [`Lease::set_window(0)`](Lease::set_window).
	///
	/// # Panics
	/// - when `lease` came from another stream or connection
	pub fn restore(&mut self, lease: Lease) {
		let paused = lease.window == Some(0);
		let credit = self.put_back(lease);
		// Only a pause or a stuck pass that waited reruns: a reader handing back what it looked
		// at is not stuck itself (and may be about to consume it), and one that is waits for more
		// with its next lease.
		let transmit = (paused || self.state.stuck_waiting) && self.unstick();
		self.transmit(credit || transmit);
	}

	/// Hand a lease back, returning the connection credit of every byte read from it or from an
	/// earlier one. Releasing a consumed FIN frees the receive half and its stream slot.
	///
	/// # Panics
	/// - when `lease` came from another stream or connection
	pub fn release(&mut self, lease: Lease) {
		let finished = lease.is_fin() && !lease.has_remaining();
		let credit = self.put_back(lease);
		if finished && let Some(recv) = self.state.recv.remove(&self.id).flatten() {
			self.pending.max_data |= self.state.stream_recv_freed(self.id, recv);
			self.state.queue_max_stream_id(self.pending);
			self.unstick();
			self.state.waits.wake_transmit();
			return;
		}
		let transmit = self.release_credit();
		self.transmit(credit || transmit);
	}

	/// Wake the driver when a frame is due
	fn transmit(&mut self, transmit: bool) {
		if transmit {
			self.state.waits.wake_transmit();
		}
	}

	/// Return the credit of every byte read out of a lease.
	fn release_credit(&mut self) -> bool {
		let Some(recv) = self.state.recv_mut(self.id) else {
			return false;
		};
		let freed = recv.lease.release();
		if recv.reader.is_evicted() {
			self.state.evicted_held -= freed;
		}
		let transmit = self.return_credit(freed);
		transmit || self.unstick()
	}

	/// [`Self::lease()`] and hand it straight back, for tests that read through the lease's
	/// bookkeeping rather than a [`Lease`]: pending while fewer than `want` bytes arrived, and
	/// whether a frame is due.
	#[cfg(test)]
	pub(crate) fn peek(&mut self, want: usize) -> (Poll<Result<(), Error>>, bool) {
		let (lease, transmit) = self.lease_inner(want);
		self.transmit(transmit);
		let peeked = match lease {
			Some(lease) => Poll::Ready(lease.map(|lease| {
				self.put_back(lease);
			})),
			None => Poll::Pending,
		};
		(peeked, transmit)
	}

	/// Read up to `max` leased bytes out, keeping their credit, as reading a [`Lease`] does.
	#[cfg(test)]
	pub(crate) fn take(&mut self, max: usize) -> Bytes {
		self.state
			.recv_mut(self.id)
			.map(|recv| recv.lease.take(max))
			.unwrap_or_default()
	}

	/// Drop `n` leased bytes, keeping their credit, as advancing a [`Lease`] does.
	#[cfg(test)]
	pub(crate) fn advance(&mut self, n: usize) {
		let mut left = n;
		while left > 0 {
			let taken = self.take(left).len();
			assert!(taken > 0, "advanced {n} past the leased bytes");
			left -= taken;
		}
	}

	/// Return the credit of every byte read out, as [`Self::release()`] does.
	#[cfg(test)]
	pub(crate) fn release_taken(&mut self) -> bool {
		let transmit = self.release_credit();
		self.transmit(transmit);
		transmit
	}

	/// Put the bytes `lease` did not read back in front of the stream's lease, returning whether
	/// what the reader took grew the stream's credit enough to send.
	///
	/// Dropped instead once the stream was stopped, which discarded its lease and its credit.
	fn put_back(&mut self, lease: Lease) -> bool {
		// Another stream's byte counts would underflow this one's.
		assert!(
			lease.id == self.id && lease.tag == self.state.tag,
			"lease handed back to another stream"
		);
		let window = self.state.stream_receive_window;
		let Some(recv) = self.state.recv_mut(self.id) else {
			return false;
		};
		let state = &mut recv.lease;
		if !std::mem::take(&mut state.out) {
			return false;
		}
		// An out lease holds eviction off, and nothing fills a lease while it is out.
		debug_assert!(!recv.reader.is_evicted() && state.chunks.queue.is_empty());
		state.chunks = lease.chunks;
		state.chunks.trim();
		state.len = lease.len as u64;
		state.lent = 0;
		// Before the grant the bytes taken queue, which the driver builds from this window.
		if let Some(window) = lease.window {
			recv.set_window(window);
		}
		// Data that arrived while the lease was out may not be ranked yet. A stream resumed here is
		// listed as unlooked already, since its lease was.
		let rank = recv.rank_paused(self.id);
		// What the reader took returns its stream credit.
		let transmit = recv.queue_max_stream_data(window, self.pending, self.id);
		self.state.ranks.extend(rank);
		transmit
	}

	/// Let the peer send at most `window` bytes past what the reader took, rather than the
	/// connection's stream receive window, returning the connection credit the stream may hold
	/// from now on: what arrived and was not released, and what the peer may still send.
	///
	/// A reader about to stop taking shrinks its window first, so the stream holds little
	/// while it waits. Credit already granted stays granted, so a smaller window holds only
	/// once the reader takes what was granted before it. A larger window, up to the
	/// connection's, grants the added credit once it is an eighth of the window, as a read
	/// would, or at once when a reader waits for it. A reader waiting on a larger unit still
	/// gets room for it, unless the window is zero.
	///
	/// A window of zero pauses the stream: its reader is not coming back for what arrived until
	/// it sets another, so a stuck connection window may evict it, right here included. It grants
	/// nothing more, though its reader may still lease what was already granted. Any larger
	/// window, as every stream starts with, holds eviction off while the stream has bytes its
	/// reader has not taken, however long that reader is between polls.
	pub fn set_window(&mut self, window: u64) -> u64 {
		let stream_receive_window = self.state.stream_receive_window;
		let Some(slot) = self.state.recv.get_mut(&self.id) else {
			return 0;
		};
		// A stream this side opened has no receive state until something arrives or reads it.
		let recv = get_or_insert_recv(slot, &self.state.initial_window, self.id);
		recv.set_window(window);
		let mut transmit = recv.queue_max_stream_data(stream_receive_window, self.pending, self.id);
		if recv.is_paused() {
			self.state.ranks.extend(recv.rank_paused(self.id));
			// It may have been all that held eviction off.
			transmit |= self.unstick();
		} else if recv.holds_eviction_off() {
			self.state.unlooked.insert(self.id);
		}
		self.transmit(transmit);
		self.state
			.recv_mut(self.id)
			.map_or(0, |recv| recv.credit(stream_receive_window))
	}

	/// Rank this stream for eviction: when the connection window is stuck, the stream with the
	/// lowest priority goes first, and the newest of those that tie.
	pub fn set_priority(&mut self, priority: i64) {
		let Some(slot) = self.state.recv.get_mut(&self.id) else {
			return;
		};
		let lease = &mut get_or_insert_recv(slot, &self.state.initial_window, self.id).lease;
		if lease.ranked {
			self.state.ranks.remove(&lease.rank(self.id));
			self.state.ranks.insert((priority, Reverse(self.id)));
		}
		lease.priority = priority;
	}

	/// Return `bytes` of withheld connection credit to the peer.
	fn return_credit(&mut self, bytes: u64) -> bool {
		if bytes == 0 {
			return false;
		}
		let transmit = self.state.release(bytes);
		self.pending.max_data |= transmit;
		transmit
	}

	/// Rerun the stuck-window pass after returning credit, which may only have paid a shrunk
	/// window's debt: the peer stays blocked, and the readers that would rerun it may all be
	/// waiting already. Returns whether it evicted anything.
	pub(super) fn unstick(&mut self) -> bool {
		let Some(transmit) = self.state.evict_if_stuck(self.pending) else {
			return false;
		};
		self.pending.max_data |= transmit;
		true
	}
}

impl Recv {
	/// Note that data arrived, waking a waiting reader, and return the stream's rank if it is
	/// paused but not ranked yet. Any other is ranked once its reader leases it: until then what
	/// arrived holds eviction off.
	pub(super) fn arrived(&mut self, id: StreamId) -> Option<Rank> {
		if self.lease.want.take().is_some() {
			self.lease.ready = true;
		}
		self.rank_paused(id)
	}

	/// The rank of a paused stream holding connection credit, if it was not ranked already.
	fn rank_paused(&mut self, id: StreamId) -> Option<Rank> {
		let holds = self.is_paused() && self.reader == Reader::Reading && self.unread_credit() + self.lease.held > 0;
		holds.then(|| self.lease.rank_once(id)).flatten()
	}

	/// Whether the reader may progress without new connection credit, so
	/// [`StreamsState::unlooked`] must list the stream.
	pub(super) fn holds_eviction_off(&self) -> bool {
		self.reader == Reader::Reading && unlooked(self)
	}

	/// Queue a `MAX_STREAM_DATA` if the stream's credit grew enough to send, returning whether.
	fn queue_max_stream_data(&self, window: u64, pending: &mut Retransmits, id: StreamId) -> bool {
		// Short streams have mostly ended by the time they are read, and want no more credit.
		let transmit = self.can_send_flow_control() && self.max_stream_data(window).1;
		if transmit {
			pending.max_stream_data.insert(id);
		}
		transmit
	}
}

impl StreamsState {
	/// Move what has arrived in order from the stream's receive buffer into its lease.
	fn fill(&mut self, id: StreamId) -> Result<&mut Recv, Error> {
		let Some(slot) = self.recv.get_mut(&id) else {
			return Err(Error::Closed);
		};
		let recv = get_or_insert_recv(slot, &self.initial_window, id);
		assert!(!recv.lease.out, "leased again before the last lease was handed back");
		match recv.reader {
			Reader::Reading => {}
			Reader::Evicted { .. } => return Err(Error::Evicted),
			Reader::Stopped => return Err(Error::Closed),
		}
		self.held += recv.lease.fill(&mut recv.assembler);
		if recv.unread_credit() + recv.lease.held > 0 {
			self.ranks.extend(recv.lease.rank_once(id));
		}
		if recv.lease.end.is_none() {
			recv.lease.end = if let Some(code) = recv.reset_at(recv.assembler.bytes_read()) {
				Some(End::Reset(code))
			} else if recv.is_read() {
				Some(End::Fin)
			} else {
				None
			};
		}
		Ok(recv)
	}

	/// The lease of a receive stream, unless its reader stopped it.
	#[cfg(test)]
	pub(super) fn leased(&self, id: StreamId) -> Option<&Leased> {
		let recv = self.recv.get(&id)?.as_deref()?;
		(recv.reader != Reader::Stopped).then_some(&recv.lease)
	}

	/// Whether a stuck window evicted `id`, and its reader has yet to stop it.
	#[cfg(test)]
	pub(super) fn is_evicted(&self, id: StreamId) -> bool {
		self.recv
			.get(&id)
			.and_then(|slot| slot.as_deref())
			.is_some_and(|recv| recv.reader.is_evicted())
	}

	fn recv_mut(&mut self, id: StreamId) -> Option<&mut Recv> {
		self.recv.get_mut(&id)?.as_deref_mut()
	}

	/// Return `bytes` of credit withheld by a lease to the peer.
	pub(super) fn release(&mut self, bytes: u64) -> bool {
		assert!(
			bytes <= self.held,
			"released {bytes} bytes of credit with only {} held",
			self.held
		);
		self.held -= bytes;
		self.add_read_credits(bytes)
	}

	/// Wake every reader waiting for more than the receive window holds, whose next lease fails
	/// with [`Error::TooLarge`].
	pub(super) fn wake_too_large(&mut self) {
		for (&id, slot) in &self.recv {
			if slot
				.as_deref()
				.is_some_and(|recv| recv.lease.wanted() > self.receive_window)
			{
				self.waits.wake(id, Wait::Read);
			}
		}
	}

	/// Take the lease of `id`, stopped or freed, out of the eviction order and return the credit
	/// of the bytes it holds, which `evicted` counts in [`Self::evicted_held`].
	pub(super) fn discard_lease(&mut self, id: StreamId, lease: &mut Leased, evicted: bool) -> bool {
		if std::mem::take(&mut lease.ranked) {
			self.ranks.remove(&lease.rank(id));
		}
		let held = lease.discard();
		if evicted {
			self.evicted_held -= held;
		}
		self.release(held)
	}

	/// Evict the lowest-priority streams holding credit while no reader can make progress: the
	/// peer has no connection credit left, and no reader has data it has yet to take or waits
	/// behind a gap.
	///
	/// Waiting for a stream to be read cannot free the window then, and neither can the peer.
	/// Only a reader that paused its stream with a zero window says it is not coming back for
	/// what arrived, so that stream is a candidate whatever it holds. Any other reader between
	/// polls may be about to read, however long it takes.
	///
	/// Credit freed while a shrunk window is in debt pays that first and may advertise nothing,
	/// so eviction continues until the peer has credit again or no candidate is left. It pauses
	/// while an evicted reader still holds bytes it took, which keep their credit until it stops
	/// the stream, so a pass never evicts more than that stop would have freed.
	///
	/// Candidates come off [`Self::ranks`] in order, and a stream found holding nothing leaves
	/// it until data arrives again, so a pass costs a logarithm per stream it looks at, and each
	/// arrival pays for one look at most.
	///
	/// Returns `None` if nothing was evicted, or whether to transmit the `MAX_DATA` the evictions
	/// freed; each evicted stream's reader wakes.
	pub(super) fn evict_if_stuck(&mut self, pending: &mut Retransmits) -> Option<bool> {
		self.stuck_waiting = false;
		self.holds.by = None;
		// The window, not the credit a rate cap paces, says whether memory is stuck: a capped
		// peer out of credit is waiting on time, not on a reader.
		if self.window_max_data > self.data_recvd {
			return None;
		}
		// An evicted reader has yet to stop its stream, which returns the credit of what it took.
		if self.evicted_held > 0 {
			self.holds.by = Some(Holder::Evicted);
			return None;
		}
		// Checked before any eviction, so a reader about to free the window is waited for.
		if self.trim_unlooked() {
			self.holds.by = Some(Holder::Readers);
			return None;
		}

		let mut transmit = None;
		while self.window_max_data <= self.data_recvd
			&& self.evicted_held == 0
			&& let Some(rank) = self.ranks.pop_first()
		{
			#[cfg(test)]
			{
				self.scans += 1;
			}
			let id = rank.1.0;
			let recv = self
				.recv
				.get_mut(&id)
				.and_then(|slot| slot.as_deref_mut())
				.expect("a freed stream leaves the ranks");
			recv.lease.ranked = false;
			if recv.reader != Reader::Reading || recv.unread_credit() + recv.lease.held == 0 {
				continue;
			}
			debug_assert!(!unlooked(recv), "{id} has data its reader has yet to take");
			transmit = Some(self.evict(id, pending));
		}
		// A victim's reader took bytes whose credit returns only at its stop.
		if self.window_max_data <= self.data_recvd && self.evicted_held > 0 {
			self.holds.by = Some(Holder::Evicted);
		}
		transmit
	}

	/// Whether any stream has data its reader has yet to take, which holds eviction off,
	/// dropping the listed streams that no longer do.
	fn trim_unlooked(&mut self) -> bool {
		let mut stale = Vec::new();
		let mut found = false;
		for &id in &self.unlooked {
			#[cfg(test)]
			{
				self.scans += 1;
			}
			let recv = self
				.recv
				.get(&id)
				.and_then(|slot| slot.as_deref())
				.filter(|recv| recv.holds_eviction_off());
			if let Some(recv) = recv {
				// Nothing else reruns the pass once the lease comes back.
				self.stuck_waiting = recv.lease.out;
				found = true;
				break;
			}
			stale.push(id);
		}
		for id in stale {
			self.unlooked.remove(&id);
		}
		found
	}

	/// Discard everything `id` buffers, returning its credit, and fail its next lease.
	///
	/// The stream stays until the application stops it, which tells the peer, and bytes the
	/// reader took live on outside the connection until then, so their credit stays held too.
	fn evict(&mut self, id: StreamId, pending: &mut Retransmits) -> bool {
		tracing::debug!(%id, "evicting a stream to free a stuck receive window");
		let recv = self
			.recv
			.get_mut(&id)
			.and_then(|slot| slot.as_deref_mut())
			.expect("a candidate is open");
		let leased = recv.lease.evict();
		self.evicted_held += recv.lease.held;
		// The peer hears of it when the application stops the stream with its own code.
		let has_gaps = !recv.assembler.is_contiguous_to(recv.end);
		let (unread, _) = recv.stop().expect("a candidate is not stopped");
		recv.reader = Reader::Evicted { has_gaps };
		pending.drop_max_stream_data(id);
		self.held -= leased;
		self.unlooked.remove(&id);
		self.evicted += 1;
		self.waits.wake(id, Wait::Read);
		self.add_read_credits(leased + unread)
	}

	/// Assert that the lease books balance: [`Self::held`] and [`Self::evicted_held`] sum the
	/// leases, every stream holding credit that a pass could evict is ranked, and every one that
	/// holds eviction off is listed.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn check_leases(&self) {
		let (mut held, mut evicted_held, mut ranked) = (0, 0, 0);
		for (&id, slot) in &self.recv {
			let Some(recv) = slot.as_deref() else {
				continue;
			};
			let lease = &recv.lease;
			held += lease.held;
			if recv.reader.is_evicted() {
				evicted_held += lease.held;
			}
			assert_eq!(lease.ranked, self.ranks.contains(&lease.rank(id)), "{id}");
			ranked += usize::from(lease.ranked);
			if recv.reader == Reader::Reading
				&& (recv.is_paused() || lease.held > 0)
				&& recv.unread_credit() + lease.held > 0
			{
				assert!(lease.ranked, "{id} holds credit unranked");
			}
			if recv.holds_eviction_off() {
				assert!(self.unlooked.contains(&id), "{id} holds eviction off unlisted");
			}
		}
		assert_eq!(held, self.held);
		assert_eq!(evicted_held, self.evicted_held);
		assert_eq!(ranked, self.ranks.len(), "ranks outlived their streams");
	}
}

#[cfg(test)]
mod model;
