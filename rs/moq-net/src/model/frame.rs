//! Frames are the leaf of the model: a sized, timestamped payload within a group.
//!
//! A group is a single ordered stream, so at most one frame is ever in flight.
//! Completed frames are plain data ([`Frame`]); the in-flight frame is written
//! through [`Producer`], which borrows its parent [`group::Producer`] exclusively so
//! the borrow checker enforces that only one frame is open at a time. A [`Consumer`]
//! reads one frame, sharing the group's channel rather than a per-frame one.
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Poll, ready};

#[cfg(any(test, feature = "_fuzz"))]
use arrayvec::ArrayVec;
use bytes::{Buf, Bytes, BytesMut};
// Frame charges count locks inline. The standard mutex allocates separately on macOS.
use kio::Mutex;
#[cfg(verus_keep_ghost)]
use vstd::prelude::View as VerusView;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(not(verus_keep_ghost))]
macro_rules! proof_with {
	($($t:tt)*) => {};
}
#[cfg(not(verus_keep_ghost))]
macro_rules! proof {
	($($t:tt)*) => {};
}

#[cfg(not(verus_keep_ghost))]
macro_rules! open_atomic_invariant {
	($g:expr => $s:ident => $body:block) => {
		$body
	};
}
#[cfg(not(verus_keep_ghost))]
macro_rules! proof_decl {
	($($t:tt)*) => {};
}
mod handoff;
mod publish;
mod write;
mod written;
use handoff::Handoff;

#[cfg(feature = "unsafe")]
mod segment;
#[cfg(not(feature = "unsafe"))]
#[path = "frame/safe.rs"]
mod segment;

#[cfg(feature = "unsafe")]
use segment::{OWNER_HEAP, SEGMENT_HEAP, Segment};
use segment::{Open, SEALED_HEAP};

use crate::cache;
use crate::clock::Instant;
use crate::group::{self, ChannelState};
use crate::util::SendBox;
use crate::{Error, IntoBytes, Result, Timestamp, stats};

/// A chunk of data with an upfront size and a presentation timestamp.
///
/// This is just the header; the payload is carried separately (as a completed
/// [`Frame`] or streamed via [`Producer`] / [`Consumer`]).
#[derive(Clone, Copy, Debug)]
pub struct Info {
	/// Total payload size in bytes. Declared up front so consumers can preallocate.
	pub size: u64,
	/// Presentation timestamp, or on a scale-less track [`Timestamp::unscaled`] at its
	/// group's key. It must match the track ([`StreamError::TimestampMismatch`](crate::StreamError::TimestampMismatch) otherwise).
	///
	/// [`group::Producer::create_frame`] converts it into the parent track's
	/// timescale, so the scale you build it with doesn't have to match the track.
	pub timestamp: Timestamp,
}

/// A completed frame: its timestamp, its full, contiguous payload, and when it
/// was created in this node's cache.
///
/// Reading a frame whole is a zero-copy slice of what its group stores, except for a
/// frame larger than a storage segment that arrived in pieces: the group keeps that as
/// separate segments, so a whole read copies them into one buffer. Streaming it through
/// [`Consumer::poll_read_chunk`] hands out each segment without a copy.
#[derive(Clone, Debug)]
pub struct Frame {
	/// Presentation timestamp, at the parent track's timescale, or on a scale-less track
	/// [`Timestamp::unscaled`] at its group's key.
	pub timestamp: Timestamp,
	/// The full frame payload.
	pub payload: Bytes,
	/// When the frame was created in this node's cache, as its last byte landed, on the
	/// ambient clock; writing the frame to a group replaces any value set here.
	pub created: Instant,
}

impl Frame {
	/// A frame of `payload` presented at `timestamp`, or on a scale-less track at
	/// [`Timestamp::unscaled`] of its group's key.
	pub fn new(timestamp: Timestamp, payload: impl IntoBytes) -> Self {
		Self {
			timestamp,
			payload: payload.into_bytes(),
			// Stamped when written to a group, so building one never reads the clock.
			created: Instant::ZERO,
		}
	}
}

/// Bytes in each sealed segment of a frame larger than one.
///
/// A frame within one segment is stored as a single buffer. A larger one that arrives in
/// pieces is a chain of segments of exactly this size, the last shorter, so segment `i`
/// always holds the frame's bytes from `i * SEGMENT`. Receiving it allocates at most one
/// segment ahead of what arrived, and returns each segment's receive credit as it seals,
/// so a connection window only has to fit a segment rather than a frame.
///
/// Sized from `benches/frame.rs`: smaller segments cost allocations per byte, and larger
/// ones a bigger allocation and credit held ahead of the bytes. Most media frames fit in
/// one, so a whole read of them never copies.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) const SEGMENT: usize = 1024 * 1024;

/// Whether a byte range is wholly inside a frame. The Verus contract is the arithmetic
/// boundary shared by `write_chunk`, segment growth, and the initialized-prefix proof.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	ensures
		r ==> offset <= size && len <= size - offset,
		offset <= size && len <= size - offset ==> r,
))]
const fn within_frame(offset: usize, len: usize, size: usize) -> bool {
	offset <= size && len <= size - offset
}

/// `len` test bytes counting up from `seed` modulo 251, a prime, so the pattern never
/// lines up with a [`SEGMENT`] and a segment out of place shows. Repeated rather than
/// generated byte by byte, which takes Miri minutes for a few segments.
#[cfg(test)]
pub(crate) fn pattern(seed: usize, len: usize) -> Vec<u8> {
	let period: Vec<u8> = (0..251).map(|i| ((seed + i) % 251) as u8).collect();
	let mut bytes = period.repeat(len.div_ceil(period.len()));
	bytes.truncate(len);
	bytes
}

/// A completed frame's payload as its group stores it: one buffer, or the sealed
/// segments of a frame larger than [`SEGMENT`] written in pieces.
///
/// A view, like [`Bytes`]: reading it as a [`Buf`] moves this copy past bytes, never the
/// stored one.
#[derive(Clone, Debug)]
pub(crate) enum Payload {
	Whole(Bytes),
	Chain(Chain),
}

/// A frame's sealed segments, read from `start`.
#[derive(Clone, Debug)]
pub(crate) struct Chain {
	// Each [`SEGMENT`] long but the last, and never empty.
	segments: Arc<[Bytes]>,
	// The frame offset this view starts at.
	start: usize,
}

impl Chain {
	/// The bytes from `start` to the end.
	pub fn len(&self) -> usize {
		self.end() - self.start
	}

	/// The whole chain copied into one buffer.
	#[cold]
	#[inline(never)]
	pub fn concat(self) -> Bytes {
		Payload::Chain(self).contiguous(0)
	}

	/// The frame's length, past which nothing is stored.
	fn end(&self) -> usize {
		let last = self.segments.last().map_or(0, Bytes::len);
		self.segments.len().saturating_sub(1) * SEGMENT + last
	}

	/// The stored bytes from frame offset `at` to the end of its segment, zero-copy.
	fn segment_at(&self, at: usize) -> Bytes {
		let index = at / SEGMENT;
		match self.segments.get(index) {
			Some(segment) => segment.slice(at - index * SEGMENT..),
			None => Bytes::new(),
		}
	}
}

// A chain costs a cached frame nothing over the one buffer it holds otherwise.
const _: () = assert!(size_of::<Payload>() == size_of::<Bytes>());

impl Default for Payload {
	fn default() -> Self {
		Self::Whole(Bytes::new())
	}
}

impl From<Bytes> for Payload {
	fn from(bytes: Bytes) -> Self {
		Self::Whole(bytes)
	}
}

impl Payload {
	/// A payload of `segments`, each [`SEGMENT`] long but the last, which is never empty.
	pub(super) fn from_segments(mut segments: Vec<Bytes>) -> Self {
		debug_assert!(
			segments.iter().rev().skip(1).all(|segment| segment.len() == SEGMENT),
			"only the last segment may be short"
		);
		debug_assert!(
			segments.last().is_none_or(|last| !last.is_empty()),
			"an empty last segment"
		);
		match segments.len() {
			0 => Self::default(),
			1 => Self::Whole(segments.pop().expect("one segment")),
			_ => Self::Chain(Chain {
				segments: segments.into(),
				start: 0,
			}),
		}
	}

	pub fn len(&self) -> usize {
		match self {
			Self::Whole(bytes) => bytes.len(),
			Self::Chain(chain) => chain.len(),
		}
	}

	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}

	/// The bytes from `offset` to the end of the segment holding it, zero-copy.
	pub fn chunk_at(&self, offset: usize) -> Bytes {
		match self {
			Self::Whole(bytes) => bytes.slice(offset..),
			Self::Chain(chain) => chain.segment_at(chain.start + offset),
		}
	}

	/// The bytes from `offset` on in one buffer, copied only when they span segments.
	pub fn contiguous(&self, offset: usize) -> Bytes {
		let len = self.len();
		let first = self.chunk_at(offset);
		if offset + first.len() >= len {
			return first;
		}
		let mut out = BytesMut::with_capacity(len - offset);
		let mut at = offset;
		while at < len {
			let chunk = self.chunk_at(at);
			at += chunk.len();
			out.extend_from_slice(&chunk);
		}
		out.freeze()
	}
}

impl Buf for Payload {
	fn remaining(&self) -> usize {
		self.len()
	}

	fn chunk(&self) -> &[u8] {
		match self {
			Self::Whole(bytes) => bytes,
			Self::Chain(chain) => {
				let index = chain.start / SEGMENT;
				chain
					.segments
					.get(index)
					.map_or(&[], |segment| &segment[chain.start - index * SEGMENT..])
			}
		}
	}

	fn advance(&mut self, cnt: usize) {
		assert!(cnt <= self.len(), "advance past the end of a payload");
		match self {
			Self::Whole(bytes) => bytes.advance(cnt),
			Self::Chain(chain) => chain.start += cnt,
		}
	}

	// Zero-copy within a segment, which is what a transport taking `chunk()` asks for.
	fn copy_to_bytes(&mut self, len: usize) -> Bytes {
		let chunk = self.chunk_at(0);
		let out = match len <= chunk.len() {
			true => chunk.slice(..len),
			false => self.contiguous(0).slice(..len),
		};
		self.advance(len);
		out
	}
}

/// A completed frame as its group stores it.
#[derive(Clone, Debug)]
pub(crate) struct Cached {
	pub timestamp: Timestamp,
	pub payload: Payload,
	// When the frame's last byte landed in this node's cache; see [`Frame::created`].
	pub created: Instant,
}

impl From<Frame> for Cached {
	fn from(frame: Frame) -> Self {
		Self {
			timestamp: frame.timestamp,
			payload: Payload::Whole(frame.payload),
			created: frame.created,
		}
	}
}

/// A frame with the relay metadata its group keeps beside it, read only by wire egress.
#[cfg(feature = "async")]
#[derive(Clone, Debug)]
pub(crate) struct Object {
	pub frame: Cached,
	pub fields: Option<Arc<super::object::Fields>>,
	/// The inflated size of a compressed frame read in its stored form (see
	/// [`group::Consumer::compressed`]), whose `payload` is then the DEFLATE slice.
	pub inflated: Option<u64>,
}

#[cfg(feature = "async")]
impl std::ops::Deref for Object {
	type Target = Cached;
	fn deref(&self) -> &Self::Target {
		&self.frame
	}
}

/// A streamed frame's private header, alongside the unchanged public header.
pub(crate) struct Header {
	pub info: Info,
	pub fields: Option<Arc<super::object::Fields>>,
	/// A received compressed frame's inflated size: `info.size` is then its DEFLATE
	/// slice's. `None` for a plain frame, or one a local producer compresses itself.
	pub inflated: Option<u64>,
}

impl From<Info> for Header {
	fn from(info: Info) -> Self {
		Self {
			info,
			fields: None,
			inflated: None,
		}
	}
}

/// A reusable batch of frames, filled by [`group::Consumer::poll_read_frames`] and drained
/// by [`group::Producer::write_frames`].
///
/// A fixed-capacity inline buffer: `N` frames of stack storage, never a heap
/// allocation and never a spill. Allocate one per task and reuse it for the life of
/// the group rather than one per read.
///
/// `N` defaults to 8. Most reads are not big batches: at the live edge a frame arrives
/// at a time, so the capacity past the first frame or two is idle stack, and a
/// publisher holds one buffer per in-flight group. 8 costs 448 bytes and still reads
/// ~5x faster than a frame at a time (`benches/group.rs`). Ask for a larger `N` when
/// you know you are draining a backlog: 32 is ~8x, for 1.75 KB.
///
/// A default on a const parameter only applies in type position, so name the type to
/// get it: `let buf: frame::Buffer = Buffer::new()`.
///
/// A fill stamps the group's cache access once for the whole batch, which bounds
/// frames rather than elapsed time. A reader that may take longer than the track's
/// `max_age` to work through one batch calls
/// [`group::Consumer::keep_alive`] between frames, or the rest of the group is
/// expired out from under it.
#[cfg(any(test, feature = "_fuzz"))]
#[derive(Debug, Default)]
pub(crate) struct Buffer<const N: usize = 8>(ArrayVec<Frame, N>);

#[cfg(any(test, feature = "_fuzz"))]
impl<const N: usize> AsRef<[Frame]> for Buffer<N> {
	fn as_ref(&self) -> &[Frame] {
		self.filled()
	}
}

#[cfg(any(test, feature = "_fuzz"))]
impl<const N: usize> Buffer<N> {
	/// An empty buffer with room for `N` frames.
	pub fn new() -> Self {
		Self(ArrayVec::new())
	}

	/// How many frames a single fill can hold.
	#[cfg(feature = "async")]
	pub const fn capacity(&self) -> usize {
		N
	}

	/// How many frames the buffer currently holds.
	pub fn len(&self) -> usize {
		self.0.len()
	}

	/// Whether the buffer holds no frames.
	#[cfg(feature = "async")]
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// Whether the buffer is at capacity, so [`Self::push`] would refuse.
	#[cfg(feature = "async")]
	pub(crate) fn is_full(&self) -> bool {
		self.0.is_full()
	}

	/// The frames from the most recent fill, in order.
	pub fn filled(&self) -> &[Frame] {
		&self.0
	}

	/// The frames from the most recent fill, mutably, for the batch a read hands back.
	#[cfg(feature = "async")]
	pub(crate) fn filled_mut(&mut self) -> &mut [Frame] {
		&mut self.0
	}

	/// Append a frame, handing it back if the buffer is already full.
	///
	/// Fill a buffer this way to hand a whole batch to
	/// [`group::Producer::write_frames`].
	pub fn push(&mut self, frame: Frame) -> std::result::Result<(), Frame> {
		self.0.try_push(frame).map_err(|err| err.element())
	}

	/// Move every frame out, leaving the buffer empty.
	///
	/// Frames left in the iterator when it drops are dropped with it, so the buffer
	/// ends up empty either way.
	pub fn drain(&mut self) -> impl ExactSizeIterator<Item = Frame> + '_ {
		self.0.drain(..)
	}

	/// Drop the current batch, leaving the buffer empty.
	#[cfg(feature = "async")]
	pub fn clear(&mut self) {
		self.0.clear();
	}
}

/// Bytes the frames still being written through one origin handle may allocate up front.
///
/// A writer declares each frame's size before sending it, and allocating that size up
/// front saves a reallocation and copy per doubling as the payload arrives. A peer's
/// declaration costs it nothing, though, so without a bound it could commit a
/// [`SEGMENT`] per stream for a single byte. A frame reserves what one segment of it
/// takes, and while that fits what remains each segment is allocated whole; past that,
/// it grows with the bytes received. Each frame returns its share once it completes or
/// aborts.
///
/// Every broadcast, track, and group minted from an [`crate::origin::Producer`] handle shares
/// its budget. The built-in sessions each ingest through a handle with its own.
#[derive(Clone, Default)]
pub(crate) struct Budget(Arc<Remaining>);

struct Remaining(AtomicUsize);

impl Default for Remaining {
	fn default() -> Self {
		Self(AtomicUsize::new(Budget::DEFAULT))
	}
}

impl std::fmt::Debug for Budget {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Budget")
			.field(&self.0.0.load(Ordering::Relaxed))
			.finish()
	}
}

impl Budget {
	/// Enough for a handful of large keyframes in flight at once.
	const DEFAULT: usize = 16 * 1024 * 1024;

	/// A budget of `bytes`, for a benchmark sweeping it.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn new(bytes: usize) -> Self {
		Self(Arc::new(Remaining(AtomicUsize::new(bytes))))
	}

	/// Take `size` bytes of the budget, or `None` if that is more than remains.
	pub(super) fn reserve(&self, size: usize) -> Option<Reservation> {
		let remaining = &self.0.0;
		remaining
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(size))
			.ok()?;
		Some(Reservation {
			budget: self.clone(),
			size,
		})
	}
}

/// A frame's share of a [`Budget`], returned on drop.
pub(super) struct Reservation {
	budget: Budget,
	size: usize,
}

impl Drop for Reservation {
	fn drop(&mut self) {
		self.budget.0.0.fetch_add(self.size, Ordering::Relaxed);
	}
}

/// One delivery's progress over a frame's canonical payload storage.
///
/// A whole-frame [`Bytes`] write is stored directly. Chunked writes are copied into a
/// heap segment, or a chain of them for a frame larger than [`SEGMENT`], each either
/// allocated at its full length by its first byte or grown as bytes arrive (see
/// [`Budget`]). Clones share delivery progress; [`Self::fork`] starts another delivery
/// over the same content. Publication serializes their writes, never rewriting bytes
/// already visible to readers, while each delivery advances only as its bytes arrive.
///
/// The delivery that creates the content keeps its progress in the content itself, so
/// a frame with one delivery, nearly every frame, costs one allocation. Only a fork
/// allocates a [`View`] of its own. Until anything else attaches to the content, that
/// delivery is its only writer, so it publishes without the publication lock or an
/// overlap check (see [`FrameContent::attach`]).
#[derive(Clone)]
pub(super) struct FrameBuf {
	content: Arc<FrameContent>,
	fork: Option<Arc<View>>,
}

/// A forked delivery's progress, shared by its clones.
#[derive(Default)]
struct View {
	received: AtomicUsize,
	bill: OnceLock<cache::Extra>,
}

// TRUSTED: Frame identity, storage and counters are projected by the accessors below.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
struct FrameContent {
	size: usize,
	grow: AtomicBool,
	written: written::Written,
	// The creating delivery's received bytes; a fork counts its own in its [`View`].
	received: AtomicUsize,
	storage: OnceLock<FrameStorage>,
	// Copied storage frozen once, so every delivery shares one payload. Whole storage
	// freezes as itself and leaves this empty.
	frozen: OnceLock<Payload>,
	publication: Mutex<Publication>,
	handoff: Handoff,
	bill: OnceLock<cache::Extra>,
	identity: OnceLock<Identity>,
}

struct Identity {
	owner: Arc<group::Content>,
	key: group::ContentKey,
}

impl FrameContent {
	fn forget(&mut self, original: *const Self) -> u64 {
		let Some(identity) = self.identity.take() else { return 0 };
		let charge = self.bill.get().map_or(0, cache::Extra::size);
		identity
			.owner
			.forget_frame(identity.key, |row| row.0.as_ptr() == original, charge);
		charge
	}
}

impl Drop for FrameContent {
	fn drop(&mut self) {
		self.forget(std::ptr::from_ref(self));
	}
}

#[derive(Clone)]
pub(super) struct Shared(Arc<FrameContent>);

#[derive(Clone)]
pub(super) struct SharedWeak(Weak<FrameContent>);

impl SharedWeak {
	pub(super) fn upgrade(&self) -> Option<Shared> {
		self.0.upgrade().map(Shared)
	}
}

impl Shared {
	/// Credit a shed only if this delivery actually released the canonical bill.
	pub(super) fn release(self) -> u64 {
		// into_inner moves the frame. Keep the original allocation alive and remove
		// its row here, since Drop can no longer identify it by its address.
		let original = self.downgrade();
		let Some(mut frame) = Arc::into_inner(self.0) else {
			return 0;
		};
		frame.forget(original.0.as_ptr())
	}

	pub(super) fn from_payload(payload: Payload) -> Self {
		let size = payload.len();
		let (handoff, written) = Handoff::new(false, size, size);
		Self(Arc::new(FrameContent {
			size,
			grow: AtomicBool::new(false),
			written,
			received: AtomicUsize::new(size),
			storage: OnceLock::from(FrameStorage::Shared(payload)),
			frozen: OnceLock::new(),
			publication: Mutex::default(),
			handoff,
			bill: OnceLock::new(),
			identity: OnceLock::new(),
		}))
	}
	pub(super) fn downgrade(&self) -> SharedWeak {
		SharedWeak(Arc::downgrade(&self.0))
	}
	pub(super) fn fork(&self) -> FrameBuf {
		if !self.0.handoff.attached() {
			self.0.attach(&mut self.0.publication.lock());
		}
		FrameBuf {
			content: self.0.clone(),
			fork: Some(Arc::default()),
		}
	}
	pub(super) fn freeze(&self) -> Payload {
		self.0.freeze()
	}
	pub(super) fn size(&self) -> usize {
		self.0.size
	}
	#[cfg(test)]
	pub(super) fn written(&self) -> usize {
		self.0.written.observe()
	}
	pub(super) fn bill_content(&self, bill: cache::Extra) {
		self.0.bill_content(bill);
	}
	#[cfg(test)]
	pub(super) fn content_size(&self) -> u64 {
		self.0.bill.get().map_or(0, cache::Extra::size)
	}
	pub(super) fn identify(&self, owner: Arc<group::Content>, key: group::ContentKey) -> bool {
		let mut publication = self.0.publication.lock();
		self.0.attach(&mut publication);
		if self
			.0
			.identity
			.set(Identity {
				owner: owner.clone(),
				key,
			})
			.is_err()
		{
			return false;
		}
		owner.charge_frame(self.0.bill.get().map_or(0, cache::Extra::size));
		true
	}
}

impl FrameContent {
	fn bill_content(&self, bill: cache::Extra) {
		let content = self;
		let mut publication = content.publication.lock();
		// Billing reads the published bytes, which the creator's lock-free writes would race.
		content.attach(&mut publication);
		content.bill.get_or_init(|| {
			let written = self.written.load(Ordering::Relaxed) as u64;
			// A lazy owner may take already-billed payload from the original delivery.
			let fresh = written
				.checked_sub(bill.size())
				.expect("transferred payload cannot exceed published bytes");
			bill.add(fresh + (FrameBuf::CONTENT_HEAP + self.storage_heap()) as u64);
			if let Some(identity) = self.identity.get() {
				identity.owner.charge_frame(bill.size());
			}
			bill
		});
	}

	/// Let anything besides the creating delivery reach the content: another delivery, its
	/// cache bill, or an admission taken through the publication. The creator's write in
	/// flight finishes first, and every later one publishes under the lock.
	///
	/// Caller holds `publication`, so attachers are serialized.
	fn attach(&self, publication: &mut Publication) {
		if self.handoff.attach() {
			publication.producers += 1;
		}
	}

	/// Heap the storage holds besides the payload bytes, which are billed as written.
	fn storage_heap(&self) -> usize {
		match self.storage.get() {
			Some(FrameStorage::Chain(segments)) => segments.lock().heap(),
			// The segment, and the readers' owner of it that the frozen payload keeps.
			#[cfg(feature = "unsafe")]
			Some(FrameStorage::Fixed { .. } | FrameStorage::Growing(_)) => SEGMENT_HEAP + OWNER_HEAP,
			Some(FrameStorage::Shared(_)) | None => 0,
		}
	}

	/// Caller holds publication so attachment and growth update one aggregate.
	fn add_charge(&self, bytes: u64) {
		if let Some(bill) = self.bill.get() {
			let before = bill.size();
			bill.add(bytes);
			if let Some(identity) = self.identity.get() {
				identity.owner.charge_frame(bill.size() - before);
			}
		}
	}

	fn freeze(&self) -> Payload {
		debug_assert_eq!(self.written.observe(), self.size);
		// A whole payload is already its own frozen form; only copied storage builds one.
		if let Some(FrameStorage::Shared(payload)) = self.storage.get() {
			return payload.clone();
		}
		self.frozen
			.get_or_init(|| match self.storage.get() {
				Some(FrameStorage::Chain(segments)) => {
					let segments = segments.lock();
					debug_assert!(segments.open.is_none(), "froze a frame mid-segment");
					if let [whole] = segments.sealed.as_slice() {
						return Payload::Whole(whole.clone());
					}
					Payload::Chain(Chain {
						segments: segments.sealed.as_slice().into(),
						start: 0,
					})
				}
				_ => Payload::Whole(self.slice(0, self.size)),
			})
			.clone()
	}
}

/// What a frame's concurrent deliveries share while publishing into its content.
#[derive(Default)]
struct Publication {
	// Producers holding the frame's admission; the last one to end releases it.
	producers: usize,
	// The admission's share of the budget, if it got one. Even a failed reservation is
	// shared, so overlapping deliveries use the same growth strategy without each
	// attempting another admission.
	reserved: Option<Reservation>,
}

/// One producer's hold on its frame's admission, ended by [`FrameBuf::release`]. The
/// reservation returns to the budget once no producer of the frame remains active.
///
/// No admission allocates: every streamed frame takes one, and nearly all have a single
/// producer.
pub(super) enum Admission {
	/// The creating delivery's, taken with its content. It keeps its reservation, and
	/// counts among the publication's producers only once something attaches.
	Creator(Option<Reservation>),
	/// Counted in the [`Publication`], which holds the reservation.
	Shared,
}

enum FrameStorage {
	Shared(Payload),
	// Allocated at the frame's size, so a write never takes the lock; only readers share
	// the owner through it.
	#[cfg(feature = "unsafe")]
	Fixed {
		segment: Arc<Segment>,
		shared: Mutex<Option<Bytes>>,
	},
	// Replaced by a larger copy whenever a write outgrows it.
	#[cfg(feature = "unsafe")]
	Growing(Mutex<Open>),
	// Large frames, and all chunked frames without `unsafe`. A one-segment
	// chain freezes as a whole payload. Boxed to keep whole writes small.
	Chain(Box<Mutex<Segments>>),
}

/// The segments of a frame as it streams in.
#[derive(Default)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
struct Segments {
	// Every full segment so far, in order.
	sealed: Vec<Bytes>,
	// Allocated by the first byte and grown up to the segment boundary.
	open: Option<Open>,
}

#[cfg(verus_keep_ghost)]
verus! {
tracked struct Tail { open: Option<segment::Prefix> }
impl Segments {
	spec fn valid(&self, tail: Option<segment::Prefix>, at: usize, size: usize) -> bool {
		let within = at % SEGMENT;
		let len = if size - (at - within) < SEGMENT { size - (at - within) } else { SEGMENT as int };
		&&& at <= size
		&&& self.sealed@.len() == at / SEGMENT + if at == size && within > 0 { 1int } else { 0int }
		&&& forall|i: int| 0 <= i < self.sealed@.len() ==> {
			let n = size - i * SEGMENT;
			segment::bytes_len(#[trigger] self.sealed@[i]) == if n < SEGMENT { n } else { SEGMENT as int }
		}
		&&& match (self.open, tail) {
			(None, None) => within == 0 || at == size,
			(Some(open), Some(p)) => at < size && p.data() == open.segment.data
				&& p.end() == within && within <= open.segment.capacity <= len,
			_ => false,
		}
	}
}
}

impl Segments {
	/// Heap this holds besides the payload bytes: its box, the sealed list and what each
	/// segment adds, and the list a frozen chain of several segments copies, billed once
	/// the list is sized for the whole frame.
	fn heap(&self) -> usize {
		let list = self.sealed.capacity() * size_of::<Bytes>();
		let frozen = match self.sealed.capacity() > 1 {
			true => 2 * size_of::<usize>() + list,
			false => 0,
		};
		let segments = self.sealed.len() * SEALED_HEAP + self.open.as_ref().map_or(0, |_| Open::HEAP);
		size_of::<Mutex<Self>>() + list + frozen + segments
	}

	/// TRUSTED: reserving vector space changes no payload. The new owner
	/// is appended after all previously sealed segments.
	#[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(
		ensures final(sealed)@ == old(sealed)@.push(bytes),
	))]
	fn seal(sealed: &mut Vec<Bytes>, size: usize, bytes: Bytes) {
		if sealed.is_empty() {
			sealed.reserve_exact(size.div_ceil(SEGMENT));
		}
		sealed.push(bytes);
	}

	/// Copy a suffix in order, ending each segment exactly at its boundary.
	#[cfg_attr(verus_keep_ghost, verus_verify)]
	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(tail): Tracked<&mut Tail>
		requires offset + src.len() <= size, old(self).valid(old(tail).open, offset, size),
		ensures final(self).valid(final(tail).open, (offset + src.len()) as usize, size),
	))]
	fn append(&mut self, mut offset: usize, mut src: &[u8], size: usize, grow: bool) {
		proof_decl! { let ghost end = offset + src.len(); }
		#[cfg_attr(verus_keep_ghost, verus_spec(
			invariant offset + src.len() == end <= size, self.valid(tail.open, offset, size),
			decreases src.len(),
		))]
		while !src.is_empty() {
			let within = offset % SEGMENT;
			let base = offset - within;
			let len = (size - base).min(SEGMENT);
			let take = src.len().min(len - within);
			if self.open.is_none() {
				proof_with!(=> Tracked(prefix));
				let open = Open::new(if grow { 0 } else { len });
				self.open = Some(open);
				proof! { tail.open = Some(prefix); }
			}
			let open = self.open.as_mut().unwrap();
			proof_decl! { let tracked mut prefix = tail.open.tracked_take(); }
			proof_with!(Tracked(&mut prefix));
			open.append(within, &src[..take], len);
			if within + take == len {
				let open = self.open.take().unwrap();
				proof_with!(Tracked(&prefix));
				let sealed = open.seal(len);
				proof_decl! { let ghost old_len = self.sealed@.len(); }
				Self::seal(&mut self.sealed, size, sealed);
				proof! {
					assert forall|i: int| 0 <= i < self.sealed@.len() implies {
						let n = size - i * SEGMENT;
						segment::bytes_len(#[trigger] self.sealed@[i]) == if n < SEGMENT { n } else { SEGMENT as int }
					} by {
						if i == old_len { assert(i * SEGMENT == base); }
					}
				}
			}
			proof! { if within + take != len { tail.open = Some(prefix); } }
			offset += take;
			src = &src[take..];
		}
	}
}

impl FrameBuf {
	pub(super) const CONTENT_HEAP: usize = 2 * size_of::<usize>() + size_of::<FrameContent>();
	pub(super) const VIEW_HEAP: usize = 2 * size_of::<usize>() + size_of::<View>();

	/// A buffer for a frame of `size` bytes, allocated at that size on the first write.
	///
	/// The oversized-frame guard lives in [`group::Producer`], which rejects a declared
	/// size larger than the group's byte budget before calling this.
	pub(super) fn new(size: usize) -> Self {
		Self::with_growth(size, false, false)
	}

	/// A buffer for a frame of `size` bytes that allocates only as bytes arrive.
	#[cfg(test)]
	pub(super) fn growing(size: usize) -> Self {
		Self::with_growth(size, true, false)
	}

	/// A buffer for a frame of `size` bytes with its creating delivery's admission,
	/// allocated at that size on the first write while `budget` covers it, and grown as
	/// bytes arrive otherwise.
	pub(super) fn admitted(size: usize, budget: &Budget) -> (Self, Option<Admission>) {
		if size == 0 {
			return (Self::new(0), None);
		}
		let reserved = budget.reserve(size.min(SEGMENT));
		let buf = Self::with_growth(size, reserved.is_none(), true);
		(buf, Some(Admission::Creator(reserved)))
	}

	fn with_growth(size: usize, grow: bool, admitted: bool) -> Self {
		let (handoff, written) = Handoff::new(admitted, 0, size);
		Self {
			content: Arc::new(FrameContent {
				size,
				grow: AtomicBool::new(grow),
				written,
				received: AtomicUsize::new(0),
				storage: OnceLock::new(),
				frozen: OnceLock::new(),
				publication: Mutex::default(),
				handoff,
				bill: OnceLock::new(),
				identity: OnceLock::new(),
			}),
			fork: None,
		}
	}

	/// Keep an already-complete payload without copying its buffers or segments.
	#[cfg(test)]
	pub(super) fn from_payload(payload: Payload) -> Self {
		Self {
			content: Shared::from_payload(payload).0,
			fork: None,
		}
	}

	pub(super) fn shared(&self) -> Shared {
		Shared(self.content.clone())
	}

	/// Another delivery of the same immutable frame, starting before its first byte.
	#[cfg(test)]
	pub(super) fn fork(&self) -> Self {
		self.shared().fork()
	}

	/// Bill physical content once, including bytes already received before attachment.
	/// The charge follows its buffers even if a cached row lets go before a stream does.
	#[cfg(test)]
	pub(super) fn bill_content(&self, bill: cache::Extra) {
		self.content.bill_content(bill);
	}

	/// One delivery's metadata, retained by its streaming readers and shared by clones.
	/// The creating delivery's lives in its content, so only a fork's is billed here.
	pub(super) fn bill_view(&self, bill: cache::Extra) {
		if let Some(view) = &self.fork {
			view.bill.get_or_init(|| {
				bill.add(Self::VIEW_HEAP as u64);
				bill
			});
		}
	}

	/// The canonical allocation's charge, counted once by its cache owner.
	#[cfg(test)]
	pub(super) fn content_size(&self) -> u64 {
		self.content.bill.get().map_or(0, cache::Extra::size)
	}

	/// This delivery's charge; clones retain the same view allocation.
	pub(super) fn view_size(&self) -> u64 {
		self.fork
			.as_ref()
			.and_then(|view| view.bill.get())
			.map_or(0, cache::Extra::size)
	}

	/// This delivery's received bytes.
	fn received(&self) -> &AtomicUsize {
		match &self.fork {
			Some(view) => &view.received,
			None => &self.content.received,
		}
	}

	/// Share the existing per-frame admission until its last active producer ends.
	/// Complete canonical data is replayed without reserving memory again.
	pub(super) fn admit(&self, budget: &Budget) -> Option<Admission> {
		let content = &self.content;
		let mut publication = content.publication.lock();
		content.attach(&mut publication);
		if self.shared_written(Ordering::Acquire) == self.size() {
			return None;
		}
		if publication.producers == 0 {
			let reserved = budget.reserve(self.size().min(SEGMENT));
			// Existing bytes keep their allocations. A later admission may only make
			// future growth more conservative once storage already exists.
			if reserved.is_none() || content.storage.get().is_none() {
				content.grow.store(reserved.is_none(), Ordering::Relaxed);
			}
			publication.reserved = reserved;
		}
		publication.producers += 1;
		Some(Admission::Shared)
	}

	/// End `admission`, which this delivery took.
	pub(super) fn release(&self, admission: Admission) {
		let content = &self.content;
		let reserved = match admission {
			Admission::Creator(reserved) => {
				// Alone, the creator's reservation is the frame's; see `write_chunk`.
				if content.handoff.release() {
					return;
				}
				reserved
			}
			Admission::Shared => None,
		};
		let mut publication = content.publication.lock();
		publication.producers -= 1;
		if publication.producers == 0 {
			publication.reserved = None;
		} else if publication.reserved.is_none() {
			// Producers still active keep the creator's reservation.
			publication.reserved = reserved;
		}
	}

	/// Whether the frame's active producers hold a share of the budget.
	#[cfg(test)]
	fn reserved(&self) -> bool {
		self.content.publication.lock().reserved.is_some()
	}

	/// The frame's declared size.
	pub(super) fn size(&self) -> usize {
		self.content.size
	}

	/// Bytes this delivery received, independently of other copies' progress.
	pub(super) fn written(&self, ord: Ordering) -> usize {
		self.received().load(ord)
	}

	/// Unique canonical bytes published so far, for shared-content accounting.
	pub(super) fn shared_written(&self, ord: Ordering) -> usize {
		self.content.written.load(ord)
	}

	/// Validate this delivery's overlap, then publish only its unseen suffix.
	pub(super) fn append(&self, src: &[u8]) -> Result<()> {
		self.write_chunk(src)
	}

	/// The completed payload, shared by every delivery without copying its segments.
	/// Called only once the canonical payload is complete. Delivery completion is
	/// checked separately by [`Producer::finish`].
	pub(super) fn freeze(&self) -> Payload {
		self.content.freeze()
	}

	/// A slice of the written region from `start` to `end`, or to the end of
	/// `start`'s segment if that comes first.
	///
	/// `end` must not exceed a shared published value already loaded with `Acquire`.
	/// A delivery's own received count is always within that prefix too.
	fn slice(&self, start: usize, end: usize) -> Bytes {
		self.content.slice(start, end)
	}

	/// Heap bytes the buffer currently holds for the payload.
	#[cfg(test)]
	pub(super) fn allocated(&self) -> usize {
		match self.content.storage.get() {
			Some(FrameStorage::Shared(payload)) => payload.len(),
			#[cfg(feature = "unsafe")]
			Some(FrameStorage::Fixed { segment, .. }) => segment.capacity,
			#[cfg(feature = "unsafe")]
			Some(FrameStorage::Growing(open)) => open.lock().capacity(),
			Some(FrameStorage::Chain(segments)) => {
				let segments = segments.lock();
				let sealed: usize = segments.sealed.iter().map(Bytes::len).sum();
				sealed + segments.open.as_ref().map_or(0, Open::capacity)
			}
			None => 0,
		}
	}
}

/// Writes the payload of a group's single in-flight frame in one or more chunks.
///
/// Created by [`group::Producer::create_frame`], which hands it the group's writer: no
/// other frame can be opened, and the group cannot finish, until [`Self::finish`] returns
/// the writer. Owned rather than borrowed, so a driver can hold it across polls while
/// the payload streams in. [`Self::group`] still reads the group meanwhile.
///
/// The total bytes written must exactly match [`Info::size`]; call [`Self::finish`] to
/// commit the frame (or [`Self::abort`] to give it up). Dropping it without either aborts
/// the group, since an unfinished frame leaves the group's stream broken.
///
/// A single whole-frame [`write`](Self::write) keeps the caller's allocation
/// (zero-copy). Chunked writes copy into one buffer, or a chain of fixed-size segments
/// for a large frame, each allocated whole by its first byte, or grown as bytes arrive
/// once the frames in flight pass the origin's budget. Nothing is allocated past the
/// segment being written, whatever size was declared.
#[must_use = "dropping an unfinished frame aborts its group; call `finish()` or `abort()`"]
pub struct Producer {
	#[cfg(debug_assertions)]
	reuse: Option<Arc<super::track::ReuseCheck>>,
	group: Option<group::Producer>,
	buf: FrameBuf,
	info: Info,
	// Set once the frame is committed (finished) or aborted, so Drop is a no-op.
	done: bool,
	// A scratch frame counts its stored bytes only when the group compresses it.
	scratch: bool,
	// The frame's share of the origin's [`Budget`], if it got one, held until it ends.
	admission: Option<Admission>,
}

impl std::ops::Deref for Producer {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.info
	}
}

impl Producer {
	pub(super) fn new(
		group: group::Producer,
		buf: FrameBuf,
		info: Info,
		admission: Option<Admission>,
		scratch: bool,
	) -> Self {
		Self {
			#[cfg(debug_assertions)]
			reuse: None,
			group: Some(group),
			buf,
			info,
			done: false,
			scratch,
			admission,
		}
	}

	#[cfg(debug_assertions)]
	pub(super) fn with_reuse(mut self, check: Option<Arc<super::track::ReuseCheck>>) -> Self {
		self.reuse = check;
		self
	}

	/// The group this frame belongs to, readable while the frame holds its writer.
	pub fn group(&self) -> &group::Producer {
		self.group.as_ref().expect("frame owns its group")
	}

	/// Bytes still needed to complete the frame.
	pub fn remaining(&self) -> usize {
		self.buf.size() - self.buf.written(Ordering::Acquire)
	}

	/// Bytes still needed to seal the segment being written, which for a frame within one
	/// segment is the rest of the frame.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn unsealed(&self) -> usize {
		self.unsealed_after(0)
	}

	/// [`Self::unsealed`] once `more` bytes are written.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn unsealed_after(&self, more: usize) -> usize {
		let written = self.buf.written(Ordering::Acquire) + more;
		let end = (written / SEGMENT + 1).saturating_mul(SEGMENT).min(self.buf.size());
		end - written
	}

	/// Write a chunk of data to the frame, waking its readers.
	///
	/// Returns [`Error::WrongSize`] if the chunk would exceed the remaining bytes.
	pub fn write<B: IntoBytes>(&mut self, chunk: B) -> Result<()> {
		self.write_deferred(chunk)?;
		self.notify();
		Ok(())
	}

	/// Write a chunk of payload *without* waking consumers; pair it with [`Self::notify`].
	///
	/// The wake is split out because the wire ingest drains every chunk the transport
	/// has already buffered in one poll turn, and a consumer parked on the group cannot
	/// run until that turn yields. Waking per chunk pays a group lock and a clock read
	/// to publish bytes nobody can observe yet.
	///
	/// `coding::Reader::poll_read_frame` owns the pairing and is the only caller.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn write_deferred<B: IntoBytes>(&mut self, chunk: B) -> Result<()> {
		let len = chunk.as_ref().len();
		if len > self.remaining() {
			return Err(Error::WrongSize);
		}
		// Ingress payload: count the chunk's bytes as they're written.
		self.buf.write_chunk(chunk)?;
		if !self.scratch {
			let group = self.group();
			if self.buf.written(Ordering::Relaxed) == len {
				group.produced(self.info.timestamp, len as u64);
			} else {
				group.chunk(len as u64);
			}
		}
		Ok(())
	}

	/// Poll until the group's writer may take more of this frame from upstream, at most
	/// `window` bytes past its fastest reader; see [`group::Producer::poll_paced`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_ready(&self, waiter: &kio::Waiter, window: u64) -> Poll<()> {
		self.group()
			.poll_paced(waiter, self.buf.written(Ordering::Acquire) as u64, window)
	}

	/// How many more bytes of this frame the group's writer may take before
	/// [`Self::poll_ready`] holds it at `window`, or `None` while nothing would, once `more`
	/// bytes are written.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn room(&self, window: u64, more: usize) -> Option<u64> {
		self.group()
			.room((self.buf.written(Ordering::Acquire) + more) as u64, window)
	}

	/// Publish what has been written so far, waking consumers parked on the group.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn notify(&self) {
		self.group().frame_notify();
	}

	/// Commit the frame, verifying that all bytes were written, and return the group's
	/// writer for its next frame or its finish.
	///
	/// Returns [`Error::WrongSize`] if the bytes written don't match [`Info::size`].
	pub fn finish(mut self) -> Result<group::Producer> {
		if self.buf.written(Ordering::Acquire) != self.buf.size() {
			return Err(Error::WrongSize);
		}
		let payload = self.buf.freeze();
		let mut group = self.group.take().expect("frame owns its group");
		#[cfg(debug_assertions)]
		let append = self.reuse.take().map(|check| (check, payload.clone()));
		let committed = group.frame_commit(Cached {
			timestamp: self.info.timestamp,
			payload,
			// Stamped by the commit, once readable.
			created: Instant::ZERO,
		});
		self.done = true;
		committed?;
		#[cfg(debug_assertions)]
		if let Some((check, payload)) = append {
			check.append(self.info.timestamp.value(), payload);
		}
		Ok(group)
	}

	/// Give up the frame and its group, as [`group::Producer::abort`] does, and as dropping
	/// the frame unfinished does.
	pub fn abort(mut self) {
		self.group.as_mut().expect("frame owns its group").frame_abort();
		self.done = true;
	}

	/// Abort the frame and its group with `err`.
	#[cfg(test)]
	pub(crate) fn abort_with(mut self, err: Error) {
		let group = self.group.as_mut().expect("frame owns its group");
		let _ = group.handle().abort(err);
		self.done = true;
	}

	/// Give the frame and its group up as the transport evicted its stream here mid-frame:
	/// lost to the cache, as [`crate::group::Handle::evict_received`] says.
	#[cfg(feature = "async")]
	pub(crate) fn evict(mut self) {
		self.group
			.as_mut()
			.expect("frame owns its group")
			.handle()
			.evict_received();
		self.done = true;
	}

	/// Abort with the error the peer reset the stream with, as the group's
	/// [`abort_received`](crate::group::Producer) does: a policy code there is the upstream's,
	/// not this node's.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn abort_received(mut self, err: Error) {
		self.group
			.as_mut()
			.expect("frame owns its group")
			.frame_abort_received(err);
		self.done = true;
	}

	/// Heap bytes the frame's buffer currently holds for the payload.
	#[cfg(test)]
	pub(super) fn allocated(&self) -> usize {
		self.buf.allocated()
	}
}

impl Drop for Producer {
	fn drop(&mut self) {
		// An unfinished frame leaves the group stream broken, so the group is given up as
		// `abort` does, rather than its readers hanging on the partial forever.
		if !self.done
			&& let Some(group) = self.group.as_mut()
		{
			group.frame_abort();
		}
		if let Some(admission) = self.admission.take() {
			self.buf.release(admission);
		}
	}
}

/// The source of a [`Consumer`]'s payload: a finished frame (whole) or the in-flight
/// tail (streamed).
#[derive(Clone)]
pub(super) enum Source {
	Complete(Payload),
	Partial(FrameBuf),
}

/// Subscriber expiry state carried across the group-to-frame handoff.
#[derive(Clone)]
pub(super) struct Expiry {
	policy: Arc<dyn group::Expiry>,
	stale_stats: stats::Meter,
	delivery: Arc<group::Delivery>,
	tail: Range<usize>,
	count_payload: bool,
}

impl Expiry {
	pub(super) fn new(
		policy: Arc<dyn group::Expiry>,
		stale_stats: stats::Meter,
		delivery: Arc<group::Delivery>,
	) -> Self {
		Self {
			policy,
			stale_stats,
			delivery,
			tail: 0..0,
			count_payload: false,
		}
	}

	pub(super) fn for_frame(mut self, tail: Range<usize>, count_payload: bool) -> Self {
		self.tail = tail;
		self.count_payload = count_payload;
		self
	}
}

/// Reads one frame's payload, streaming as bytes arrive for the in-flight tail.
///
/// Owns a handle to the parent group's channel (not a per-frame one), so a group with
/// many frames doesn't allocate a channel per frame. Cloning yields an independent
/// reader of the same frame.
#[derive(Clone)]
pub struct Consumer {
	// The group's channel, used to park while a partial frame fills.
	state: kio::Consumer<ChannelState>,
	info: Info,
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fields: Option<Arc<super::object::Fields>>,
	/// The inflated size of a compressed frame read in its stored form (see
	/// [`group::Consumer::compressed`]), whose payload is then the DEFLATE slice.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) inflated: Option<u64>,
	source: Source,
	// Byte offset consumed so far.
	read_idx: usize,
	// Egress payload meter, so chunks bump `bytes` exactly once as they're read out.
	// Empty (no-op) for an untagged group.
	stats: stats::Meter,
	// The parent subscription can expire after this frame handle is returned.
	expiry: Option<Expiry>,
	expired: bool,
	// What continues the read once its copy fails.
	resume: Resume,
}

/// What carries a frame's read past the copy it reads. The rare cases are boxed: a frame
/// handed out still arriving, as most a relay forwards are, allocates nothing until its copy
/// fails.
enum Resume {
	/// Nothing: a failure ends the read.
	None,
	/// Handed out still arriving as frame `frame` of group `key`, which a flight of the group
	/// from it continues once the pool evicts the copy.
	Arriving { key: u64, frame: u64 },
	/// A front's logical track, across route changes.
	Route(SendBox<Routed>),
	/// The flight continuing it since the pool evicted the copy.
	Flight(Box<super::track::Refly>),
}

impl Clone for Resume {
	fn clone(&self) -> Self {
		match self {
			Self::None => Self::None,
			Self::Arriving { key, frame } => Self::Arriving {
				key: *key,
				frame: *frame,
			},
			Self::Route(route) => Self::Route(SendBox::new((**route).clone())),
			Self::Flight(flight) => Self::Flight(flight.clone()),
		}
	}
}

/// A frame of a front's logical track.
#[derive(Clone)]
struct Routed {
	recover: super::resume::Recover,
	/// The frame's index in its group.
	index: u64,
	/// The flight continuing it since the pool evicted the copy, while the route serves on.
	flight: Option<super::track::Refly>,
}

impl std::ops::Deref for Consumer {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.info
	}
}

impl Consumer {
	pub(crate) fn header(&self) -> Header {
		Header {
			info: self.info,
			fields: self.fields.clone(),
			inflated: self.inflated,
		}
	}

	pub(super) fn new(state: kio::Consumer<ChannelState>, header: impl Into<Header>, source: Source) -> Self {
		let header = header.into();
		Self {
			state,
			info: header.info,
			fields: header.fields,
			inflated: header.inflated,
			source,
			read_idx: 0,
			stats: stats::Meter::default(),
			expiry: None,
			expired: false,
			resume: Resume::None,
		}
	}

	/// Carry this frame across a front's route changes; see [`super::resume`].
	pub(super) fn with_recover(mut self, recover: super::resume::Recover, index: u64) -> Self {
		self.resume = Resume::Route(SendBox::new(Routed {
			recover,
			index,
			flight: None,
		}));
		self
	}

	/// Continue this frame, handed out still arriving as frame `frame` of group `key`, on a
	/// flight of the group once the pool evicts its copy; see [`super::track::Refly`].
	pub(super) fn with_flight(mut self, key: u64, frame: u64) -> Self {
		self.resume = Resume::Arriving { key, frame };
		self
	}

	/// The flight continuing this frame, asked of its track once the pool evicted the copy.
	fn flight(&mut self) -> Option<&mut super::track::Refly> {
		match &self.resume {
			Resume::Arriving { key, frame } => {
				let refly = self.refly(*key, *frame)?;
				self.resume = Resume::Flight(Box::new(refly));
			}
			Resume::Route(routed) if routed.flight.is_none() => {
				let refly = self.refly(routed.recover.key(), routed.index)?;
				if let Resume::Route(routed) = &mut self.resume {
					routed.flight = Some(refly);
				}
			}
			_ => {}
		}
		match &mut self.resume {
			Resume::Flight(refly) => Some(refly),
			Resume::Route(routed) => routed.flight.as_mut(),
			_ => None,
		}
	}

	/// A flight of group `key` from frame `frame`, asked of the track holding this frame's copy.
	fn refly(&self, key: u64, frame: u64) -> Option<super::track::Refly> {
		let cache = self.state.read().account()?.clone();
		let asking = super::group::asking(self.expiry.as_ref().map(|expiry| &expiry.policy));
		Some(super::track::Refly::new(cache, key, frame, asking))
	}

	/// Poll the flight continuing this frame for the frame and its index, `None` when nothing
	/// can ask one.
	fn poll_flight(&mut self, waiter: &kio::Waiter) -> Option<Poll<Result<(Consumer, u64)>>> {
		let refly = self.flight()?;
		let index = refly.frame();
		Some(refly.poll_frame(waiter).map(|res| res.map(|frame| (frame, index))))
	}

	/// Run `read`, and once this copy fails with its route, or stalls while a newer route
	/// serves, continue from the serving route's copy of the same frame, past the bytes
	/// already read. A copy the pool evicted continues the same way on a flight.
	fn poll_resumed<T>(
		&mut self,
		waiter: &kio::Waiter,
		mut read: impl FnMut(&mut Self, &kio::Waiter) -> Poll<Result<T>>,
	) -> Poll<Result<T>> {
		// A flight evicted before it gave a byte would fare no better asked again now.
		let mut flown = false;
		loop {
			let res = read(self, waiter);
			if self.expired {
				return res;
			}
			// Read to its end: no route is needed for it any more.
			if matches!(res, Poll::Ready(Ok(_))) && self.read_idx >= self.size() {
				self.resume = Resume::None;
			}
			let (cause, evicted) = match &res {
				Poll::Ready(Ok(_)) => return res,
				Poll::Ready(Err(err)) => {
					let state = self.state.read();
					(state.outcome.failure(err), state.outcome.evicted() && !state.sparse())
				}
				Poll::Pending => (super::resume::Cause::Stalled, false),
			};
			let replacement = match &mut self.resume {
				Resume::Route(routed) => {
					// A local eviction waits on its flight like a stalled read, watching
					// for a route change even though the copy already failed.
					let watch = if evicted {
						&super::resume::Cause::Stalled
					} else {
						&cause
					};
					let Routed { recover, index, .. } = &mut **routed;
					let index = *index;
					let moved = recover.wants(watch, waiter);
					if evicted && recover.serves_copy() {
						// An incomplete copy must not stall a flight or send us back to the evicted one.
						recover.held(index, |group| group.committed() as u64 > index)
					} else if moved {
						if self.state.read().sparse() {
							return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
						}
						Some(ready!(recover.poll(index, &cause, waiter))?)
					} else {
						None
					}
					.map(|group| (group, index))
				}
				Resume::None => return res,
				Resume::Arriving { .. } | Resume::Flight(_) => None,
			};
			let (route, frame, index) = match replacement {
				Some((mut replacement, index)) => {
					// A stored compressed frame continues from the replacement's stored form,
					// where the byte offset means the same thing. A flight never carries one.
					if self.inflated.is_some() {
						replacement.group = replacement.group.compressed();
					}
					// A nested fetch can change caches while reading the header. The resulting
					// cache also judges a pending header, but only a frame advances the generation.
					let next = replacement.group.poll_next_frame(waiter);
					if let Some(expiry) = &mut self.expiry {
						expiry.policy = expiry.policy.for_replacement(&replacement);
					}
					match next {
						Poll::Ready(Ok(Some(frame))) => (Some(replacement), frame, index),
						Poll::Ready(Ok(None)) => return Poll::Ready(Err(Error::WrongSize)),
						Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
						Poll::Pending => return self.poll_expired_or(waiter, Poll::Pending),
					}
				}
				// Only the pool's eviction: any other failure is the group's own. It is no route's
				// doing either, so a routed frame takes a flight too, until its route moves.
				None => {
					if !evicted || flown {
						return res;
					}
					match self.poll_flight(waiter) {
						Some(Poll::Ready(Ok((frame, index)))) => {
							flown = true;
							(None, frame, index)
						}
						// The flight's verdict, such as `Old` for a group refused as stale.
						Some(Poll::Ready(Err(err))) => return Poll::Ready(Err(err)),
						// A read waiting on its flight is stalled like one waiting on its bytes.
						Some(Poll::Pending) => return self.poll_expired_or(waiter, Poll::Pending),
						None => return res,
					}
				}
			};
			// This copy was dense through its frame, so the replacement's must be the same
			// Object ID: a copy that begins past a gap holds different content there. A timed
			// copy's are moq-timestamp IDs instead, the same on every copy aligned from frame 0
			// (see `group::GroupState::relayed`), whichever draft each route spoke.
			if let Some(fields) = frame.fields.as_ref()
				&& fields.id != index
				&& self.fields.as_ref().is_none_or(|own| own.id != fields.id)
			{
				let aligned = frame.info.timestamp.scale().is_some() && {
					let state = frame.state.read();
					state.offset == 0 && !state.sparse()
				};
				if !aligned {
					return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
				}
			}
			// Same name, same content: a different size is the routes disagreeing.
			if frame.info.size != self.info.size || frame.inflated != self.inflated {
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			if let (Some(replacement), Resume::Route(routed)) = (&route, &mut self.resume) {
				routed.recover.adopt(replacement);
				// A flight of the replaced copy brings nothing the new copy lacks.
				routed.flight = None;
			}
			self.state = frame.state;
			self.source = frame.source;
		}
	}

	/// `Old` once the drift budget gives up on a stalled read, else `res`.
	fn poll_expired_or<T>(&mut self, waiter: &kio::Waiter, res: Poll<Result<T>>) -> Poll<Result<T>> {
		match self.poll_expired(waiter) {
			true => Poll::Ready(Err(Error::Stream(crate::StreamError::Old))),
			false => res,
		}
	}

	/// Attach an egress meter so read-out chunks bump `bytes`. Used only for frames
	/// read directly from the group (whose bytes weren't counted at a batch fill).
	pub(super) fn with_meter(mut self, meter: stats::Meter) -> Self {
		self.stats = meter;
		self
	}

	pub(super) fn with_expiry(mut self, expiry: Expiry) -> Self {
		self.expiry = Some(expiry);
		self
	}

	fn size(&self) -> usize {
		match &self.source {
			Source::Complete(payload) => payload.len(),
			Source::Partial(_) => self.info.size as usize,
		}
	}

	/// Evaluate the parent subscription's drift budget.
	///
	/// Only called once a read has nothing buffered to return: the budget bounds a
	/// *stalled* payload, so bytes already in hand are always drained rather than
	/// truncated. `self.expired` is sticky, so the answer is only ever computed once.
	fn poll_expired(&mut self, waiter: &kio::Waiter) -> bool {
		if self.expired || self.read_idx >= self.size() {
			return self.expired;
		}
		let Some(expiry) = &self.expiry else {
			return false;
		};
		let recover = match &self.resume {
			Resume::Route(routed) => Some(&routed.recover),
			_ => None,
		};
		if expiry.policy.is_expired(recover, waiter).is_none() {
			return false;
		}

		self.expired = true;
		if !expiry.delivery.stale_counted.swap(true, Ordering::Relaxed) {
			let mut stale = self.state.read().content_range(expiry.tail.start, expiry.tail.end);
			if expiry.count_payload {
				stale.bytes += self.size().saturating_sub(self.read_idx) as u64;
			}
			expiry.stale_stats.stale(stale);
		}
		true
	}

	/// The next chunk of bytes since the last read.
	///
	/// Returns `None` once the frame is finished and all bytes have been consumed.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_read_chunk(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Bytes>>> {
		if matches!(self.resume, Resume::None) {
			return self.poll_read_chunk_once(waiter);
		}
		self.poll_resumed(waiter, Self::poll_read_chunk_once)
	}

	fn poll_read_chunk_once(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Bytes>>> {
		if self.expired {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Old)));
		}
		let size = self.info.size as usize;
		loop {
			// Borrowed rather than cloned: every reader of the frame shares its count.
			let buf = match &self.source {
				Source::Complete(payload) => {
					if self.read_idx >= payload.len() {
						return Poll::Ready(Ok(None));
					}
					let out = payload.chunk_at(self.read_idx);
					self.read_idx += out.len();
					self.stats.bytes(out.len() as u64);
					return Poll::Ready(Ok(Some(out)));
				}
				Source::Partial(buf) => buf,
			};
			let written = buf.written(Ordering::Acquire);
			if written > self.read_idx {
				let out = buf.slice(self.read_idx, written);
				self.read_idx += out.len();
				self.stats.bytes(out.len() as u64);
				return Poll::Ready(Ok(Some(out)));
			}
			if written >= size {
				return Poll::Ready(Ok(None));
			}
			// Nothing buffered and the frame isn't finished: this park is the stall the
			// drift budget exists to bound, and the only place it can apply.
			if self.poll_expired(waiter) {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::Old)));
			}
			let Source::Partial(buf) = &self.source else {
				unreachable!("only a partial frame waits for its bytes");
			};
			let read_idx = self.read_idx;
			// Park on the group's channel; the producer notifies it on each write and
			// on abort. Re-check the atomic on wake.
			ready!(poll_state(&self.state, waiter, |state| {
				if let Some(err) = state.outcome.error() {
					return Poll::Ready(Err(err.clone()));
				}
				let w = buf.written(Ordering::Acquire);
				if w > read_idx || w >= size {
					Poll::Ready(Ok(()))
				} else {
					Poll::Pending
				}
			})?);
		}
	}

	/// Return all remaining bytes once the frame is finished.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_read_all(&mut self, waiter: &kio::Waiter) -> Poll<Result<Bytes>> {
		if matches!(self.resume, Resume::None) {
			return self.poll_read_all_once(waiter);
		}
		self.poll_resumed(waiter, Self::poll_read_all_once)
	}

	fn poll_read_all_once(&mut self, waiter: &kio::Waiter) -> Poll<Result<Bytes>> {
		if self.expired {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Old)));
		}
		let buf = match &self.source {
			Source::Complete(payload) => {
				let out = payload.contiguous(self.read_idx);
				self.read_idx = payload.len();
				self.stats.bytes(out.len() as u64);
				return Poll::Ready(Ok(out));
			}
			Source::Partial(buf) => buf.clone(),
		};

		let size = self.info.size as usize;
		let read_idx = self.read_idx;
		// Waiting on the rest of the payload is a stall; see `poll_read_chunk`.
		if buf.written(Ordering::Acquire) < size && self.poll_expired(waiter) {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Old)));
		}
		ready!(poll_state(&self.state, waiter, |state| {
			if let Some(err) = state.outcome.error() {
				return Poll::Ready(Err(err.clone()));
			}
			if buf.written(Ordering::Acquire) >= size {
				Poll::Ready(Ok(()))
			} else {
				Poll::Pending
			}
		})?);
		let out = buf.freeze().contiguous(read_idx);
		self.read_idx = size;
		self.stats.bytes(out.len() as u64);
		Poll::Ready(Ok(out))
	}
}

/// Poll the group channel, mapping a terminal close without an error to
/// [`Error::Dropped`]. Mirrors [`group::Consumer`]'s internal helper.
fn poll_state<F, R>(state: &kio::Consumer<ChannelState>, waiter: &kio::Waiter, f: F) -> Poll<Result<R>>
where
	F: Fn(&kio::Ref<'_, ChannelState>) -> Poll<Result<R>>,
{
	Poll::Ready(match ready!(state.poll(waiter, f)) {
		Ok(res) => res,
		Err(state) => Err(state.outcome.error().cloned().unwrap_or(Error::Dropped)),
	})
}

#[cfg(test)]
mod tests;
