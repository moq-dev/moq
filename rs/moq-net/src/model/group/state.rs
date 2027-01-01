use super::*;

/// The in-flight (tail) frame being written. At most one exists at a time, since a
/// group is a single ordered stream.
pub(in crate::model) struct Partial {
	pub(super) timestamp: Timestamp,
	pub(super) fields: Option<Arc<super::super::object::Fields>>,
	pub(super) buf: FrameBuf,
	// How much of `buf` has been charged to the cache so far.
	pub(super) charged: u64,
	// A received DEFLATE slice's inflated size, on a compressed group.
	pub(super) inflated: Option<u64>,
	// Plain bytes a local producer streams into a compressed group: compressed when the
	// frame commits, so no payload reader sees them, and uncharged until then.
	pub(super) scratch: bool,
}

/// What [`Producer::write_stored`] writes as one whole frame.
pub(super) enum Stored {
	/// A payload frame's bytes.
	Payload(Bytes),
	/// A metadata copy's frame header: its declared plain size, and the object fields it
	/// arrived with.
	Header {
		size: u64,
		fields: Option<Arc<super::super::object::Fields>>,
	},
}

/// A completed frame as a group stores it, with what egress needs beside it.
pub(in crate::model) struct Entry {
	pub(super) owner: kio::Mutex<Option<frame::Shared>>,
	pub(super) frame: Cached,
	// The IETF object fields it arrived with, for a relay to forward.
	pub(super) fields: Option<Arc<super::super::object::Fields>>,
	// A compressed group's inflated size of the stored slice, or a metadata copy's declared
	// frame size beside its empty payload; zero on a plain group.
	pub(super) inflated: u64,
	// Where the frame ends on its copy's [`Pace`] scale, set as it enters the log.
	pub(super) end: u64,
}

impl Clone for Entry {
	fn clone(&self) -> Self {
		Self {
			owner: kio::Mutex::new(self.owner.lock().clone()),
			frame: self.frame.clone(),
			fields: self.fields.clone(),
			inflated: self.inflated,
			end: self.end,
		}
	}
}

impl Entry {
	pub(super) fn release(&self) -> u64 {
		let owner = self.owner.lock().take();
		owner.map_or(0, frame::Shared::release)
	}

	/// Where the frame sits on its copy's [`Pace`] scale: its payload, metadata, and slot,
	/// as the live tail charges it, so a paced writer of tiny frames is bounded too.
	pub(super) fn cost(&self) -> u64 {
		self.frame_bytes() + ENTRY_HEAP
	}

	/// Eviction budgets payload and metadata separately from log storage.
	pub(super) fn frame_bytes(&self) -> u64 {
		self.frame.payload.len() as u64 + self.fields.as_ref().map_or(0, |fields| fields.heap())
	}

	/// A frame without object fields.
	pub(super) fn plain(frame: Cached, inflated: u64) -> Self {
		Self {
			owner: kio::Mutex::new(None),
			frame,
			fields: None,
			inflated,
			end: 0,
		}
	}

	/// The header and whole payload a reader gets: on a `sized` group (compressed, or a
	/// metadata copy), the stored slice with its declared plain size.
	pub(super) fn read(&self, sized: bool) -> (frame::Header, frame::Source) {
		let info = frame::Info {
			size: self.frame.payload.len() as u64,
			timestamp: self.frame.timestamp,
		};
		let header = frame::Header {
			info,
			fields: self.fields.clone(),
			inflated: sized.then_some(self.inflated),
		};
		(header, frame::Source::Complete(self.frame.payload.clone()))
	}
}

/// The frames from 0 a warm-start head would keep and what they cost: frames until they reach
/// [`WARM`], never past [`WARM_MAX`].
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Prefix {
	pub(super) end: usize,
	pub(super) cost: u64,
	// No later frame joins it: it reached [`WARM`], or the next would pass [`WARM_MAX`].
	pub(super) full: bool,
}

impl Prefix {
	/// Count frame `index`, costing `cost`, if it is the next from frame 0.
	pub(super) fn push(&mut self, index: usize, cost: u64) {
		if self.full || index != self.end {
			return;
		}
		match self.cost.saturating_add(cost) {
			total if total > WARM_MAX => self.full = true,
			total => {
				self.end += 1;
				self.cost = total;
				self.full = total >= WARM;
			}
		}
	}
}

/// A copy's warm-start head through its life.
pub(super) enum Warm {
	/// Counted as frames from 0 commit, so a write under pressure never walks them, until a
	/// shed past them keeps them.
	Counting(Prefix),
	/// Kept below the gap a shed left, with what its frames cost.
	Kept { entries: Box<[Entry]>, cost: u64 },
	/// Dropped (Tier 1) or released: never refilled.
	Gone,
}

impl Default for Warm {
	fn default() -> Self {
		Self::Counting(Prefix::default())
	}
}

pub(in crate::model) type ChannelState = SendCell<GroupState>;

/// A copy's committed frames, looked up with its log locked: [`GroupState::frames`].
pub(super) struct Frames<'a> {
	pub(super) state: &'a GroupState,
	pub(super) log: log::Read<'a, Entry>,
}

impl Frames<'_> {
	/// The committed frame at `index`, while the copy holds it.
	pub(super) fn get(&self, index: usize) -> Option<&Entry> {
		if let Some(entry) = self.state.warm().get(index) {
			return Some(entry);
		}
		if index < self.state.log.base() {
			return self.state.front.get(index.checked_sub(self.state.held())?);
		}
		self.log.get(index)
	}

	/// The committed frames held in `start..end`, in order and without a gap: from the first
	/// held at or past `start`, stopping where the warm head ends if it starts in it.
	pub(super) fn range(&self, start: usize, end: usize) -> impl Iterator<Item = &Entry> {
		let first = match start < self.state.warm().len() {
			true => start,
			false => start.max(self.state.held()),
		};
		(first..end.min(self.state.committed())).map_while(|index| self.get(index))
	}
}

/// Shared group state. Model-visible so [`frame`] handles can observe its outcome
/// while streaming a partial frame.
#[derive(Default)]
pub(in crate::model) struct GroupState {
	pub(super) content: Option<Arc<Content>>,
	// Writes completed frames, each a contiguous payload, into [`Pace::log`] from where this
	// copy started (see [`Producer::start_at`]). Its end is one past the last frame fully
	// written. Cursors read them without this state's lock. A compressed group stores DEFLATE
	// slices here.
	pub(super) log: log::Writer<Entry>,
	// Frames adopted from below the log's first, up to it (see [`Handle::adopt_head`]).
	// Shedding pops them first, so they start at `offset` until the group sheds.
	pub(super) front: VecDeque<Entry>,
	// The warm-start head: frames from 0 (about [`WARM`] bytes) a reflyable copy keeps when it
	// sheds the frames after them, so a reader joining at frame 0 reads them at once and boards
	// a flight where they end.
	pub(super) warm: Warm,
	// IETF relay state, boxed so a group that never carries any pays one pointer.
	pub(super) relay: Option<Box<Relay>>,
	// Compressed-track state, boxed so a plain group pays one pointer.
	pub(super) flate: Option<Box<Flate>>,
	// Whether this is a metadata copy: each frame its header alone, an empty payload with
	// its declared size beside it (see [`Producer::write_header`]).
	pub(super) meta: bool,

	// The single in-flight frame, if one is open.
	pub(in crate::model) partial: Option<Partial>,

	// Index of the first frame this handle holds: any the group deliberately started
	// past (see [`Producer::start_at`]). The frames are not here: reading below it
	// fetches them (see [`Consumer::fetches_from`]) or is [`Error::Lagged`]. Frames shed from the front since sit between it and
	// [`Self::held`], and reading them is `Error::Stream(StreamError::Evicted)`.
	pub(in crate::model) offset: usize,

	// The index the next frame written will get. Tracked separately from `frames` so it
	// survives the cache being released: a route taking the track over needs to know where
	// production stopped, and an abort is exactly when it asks.
	pub(super) next_index: usize,

	// Exclusive cap on `next_index`, set when the track ends inside this group: a write
	// past the track's end is refused rather than served as content that does not exist.
	pub(super) limit: Option<usize>,
	// A transport stopped this copy here; FIN does not declare the original group complete.
	pub(super) range_end: Option<usize>,

	// The total size (in bytes) of all cached frames plus what the in-flight frame has
	// written so far.
	pub(in crate::model) cache: u64,
	// Every payload byte this copy held, shed or not: how far the group grew past frame 0,
	// which a shed middle behind the warm head must not hide.
	pub(super) written: u64,
	// The largest cost of a frame committed to the log: a writer within its pacing window may
	// still commit a frame this large past it, so a reader boards no closer to the cap.
	pub(super) largest: u64,
	// Whether the live tail ever passed [`MAX_CACHE_BYTES`], so a reflyable copy nobody reads
	// any more keeps only [`FLOOR`] of it: a pool shed of its front alone never sets it.
	pub(super) overflowed: bool,
	// A live-tail cap below [`MAX_CACHE_BYTES`], so a test sheds without filling the real one.
	#[cfg(test)]
	pub(super) small_tail: Option<u64>,

	// Bills payload and frame-slot growth to the track's shared cache pool, so its bytes count
	// against the byte budget tracks evict toward.
	pub(super) charge: cache::Charge,

	// Where the group sits in presentation time, settled by its first frame. Kept here
	// rather than read off `frames` so an abort doesn't erase it.
	pub(super) timeline: Timeline,

	// How the track judged the start against its neighbors' when frame 0 landed.
	pub(super) origin: Origin,

	// Whether a timed frame 0 must sit at the group's key: a group handed out empty, whose
	// writer stamps frame 0 itself (see [`Producer::keyed`]).
	pub(super) keyed: bool,

	// How its span is checked against its neighbors' (see [`Producer::mark_received`]).
	pub(super) rule: track::Rule,

	// How the group ended, if it did. The finished count outlives an abort that frees the
	// cache. Mirrored into `Alive::fall` by the one abort path, `Handle::commit_abort`:
	// anything else ending it would leave track scans reading a group as live.
	pub(in crate::model) outcome: Outcome,

	// The readers that could resume this group on another route. A release that is no
	// cache policy moves the frames to them rather than dropping them.
	pub(super) handoff: Mutex<Weak<Handoff>>,

	// Whether this copy's ingest wrote a frame itself, which it does only after settling the
	// relay state; adopted frames (see [`Handle::adopt_head`]) prove nothing about it.
	pub(super) wrote: bool,

	// The start of the latest head this copy could not take for what it holds: too large beside
	// the live tail, which only grows, or not this group's content. One from there or lower
	// holds the same frames, so [`Self::adopts`] refuses it unread.
	pub(super) unfit: Option<usize>,

	// Whether an adopted head (see [`Handle::adopt_head`]) begins at the group's first
	// object, for a wire header that arrives after it.
	pub(super) adopted: Option<bool>,

	// The log's frames, and how far readers got, which each one entering is measured against.
	pub(super) pace: Arc<Pace>,

	// Set under this lock once a reader first holds the group, after it counts as one, so a
	// writer that reads it before the count sees the reader in one or the other: until then
	// the group is owed to the cursors that admit it (see [`Handle::poll_unowed`]). Atomic only
	// so a read guard sets it without waking every consumer.
	pub(super) held: AtomicBool,

	// One count per cursor that gave this copy back unread. Independent of the group
	// channel so waiting for another hand-out never pins the copy in the cache.
	pub(super) returned: OnceLock<kio::Producer<()>>,

	// The last frame index whose moq-timestamp Object ID was derived from frame 0, and that ID,
	// so each join's Largest Object resumes the derivation instead of redoing it (see
	// [`Consumer::last_object_edge`]). A frame's ID never changes once derived: frames are
	// immutable and each ID depends only on those before it. A mutex so a read guard fills it.
	#[cfg(feature = "async")]
	pub(super) timed_last: Mutex<Option<(usize, u64)>>,
}

/// How far a group got toward its end; each step replaces the last.
#[derive(Clone, Debug, Default)]
pub(in crate::model) enum Outcome {
	/// Frames may still be written.
	#[default]
	Open,
	/// Finished with this many frames, and where it ends in its track's timescale when its
	/// producer said it is whole: `None` when it finished without an end (see [`Producer::finish`]).
	Finished(usize, Option<u64>),
	/// Finished with this many frames and the end it finished at, then aborted to free its
	/// cache: a reader that took every frame got every frame the group finished with, and one
	/// short of it gets the error.
	Released(usize, Option<u64>, Abort),
	/// Aborted before it finished.
	Aborted(Abort),
}

impl Outcome {
	/// The total number of frames, once finished.
	pub(in crate::model) fn frames(&self) -> Option<usize> {
		match self {
			Self::Finished(frames, _) | Self::Released(frames, ..) => Some(*frames),
			Self::Open | Self::Aborted(_) => None,
		}
	}

	/// The error the group was aborted with, before or after it finished.
	pub(in crate::model) fn error(&self) -> Option<&Error> {
		match self {
			Self::Released(.., abort) | Self::Aborted(abort) => Some(abort.error()),
			Self::Open | Self::Finished(..) => None,
		}
	}

	/// Preserve the origin of OLD even after the track forgets its drop.
	pub(in crate::model) fn failure(&self, err: &Error) -> Cause {
		match self {
			Self::Aborted(Abort::LegacyDrop) => Cause::LegacyDrop,
			_ => Cause::Failed(err.clone()),
		}
	}

	/// Whether the pool evicted this copy, so a reader short of its end is owed the frames
	/// it freed, which a flight of the group brings.
	pub(in crate::model) fn evicted(&self) -> bool {
		matches!(self, Self::Released(.., Abort::Evicted) | Self::Aborted(Abort::Evicted))
	}
}

/// Why a copy was aborted: recorded where the abort is decided, so a reader never tells the
/// pool's eviction from a failure by the error it reads.
#[derive(Clone, Debug)]
pub(in crate::model) enum Abort {
	/// The pool evicted it, read as `Error::Stream(StreamError::Evicted)`.
	Evicted,
	/// The peer reset the stream with this code. A policy code there is the upstream's
	/// cache policy, not this node's, so the copy is abandoned and lends its frames on.
	Received(Error),
	/// An untyped subscription drop ended this delivery before any stream reset.
	LegacyDrop,
	/// Anything else: the copy failed, was given up, or aged out.
	Failed(Error),
}

// What a reader of an evicted copy reads, borrowed like any other abort's error.
static EVICTED: Error = Error::Stream(StreamError::Evicted);

impl Abort {
	pub(super) fn error(&self) -> &Error {
		match self {
			Self::Evicted => &EVICTED,
			Self::LegacyDrop => &Error::Stream(StreamError::Old),
			Self::Received(err) | Self::Failed(err) => err,
		}
	}
}

impl From<Error> for Abort {
	fn from(err: Error) -> Self {
		Self::Failed(err)
	}
}

/// Whether and why a group was aborted, as track scans read it without taking the group
/// lock: one atomic phase in [`Alive`], so a scan never sees part of an abort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Fall {
	/// Not aborted.
	Live,
	/// Freed by cache policy (`Old`, `Timeout`, `Evicted`), or after it finished: it aged
	/// out of a cache rather than failed.
	Released,
	/// Torn down before it finished: its writer aborted or skipped it, a reader cancelled, or
	/// a copy failed. Like an eviction, it leaves nothing behind on the track.
	Abandoned,
}

impl Fall {
	pub(super) fn from_u8(phase: u8) -> Self {
		match phase {
			0 => Self::Live,
			1 => Self::Released,
			_ => Self::Abandoned,
		}
	}
}

/// A head [`Handle::take_head`] adopted, still to settle with the track and the cache; see
/// [`Handle::settle_head`].
#[must_use]
pub(in crate::model) struct Adopted {
	pub(super) now: Option<u64>,
	pub(super) latest: Option<Timestamp>,
}

/// The frames a copy of a group holds, from where it starts, which a successor copy of
/// the same group on another route adopts below where it starts.
pub(in crate::model) struct Head {
	pub(in crate::model) extent: Extent,
	// Whether it starts at the group's first object.
	pub(super) first_object: bool,
	pub(super) entries: Vec<Entry>,
}

/// What a [`Head`] holds, read without building one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::model) struct Extent {
	pub(super) start: usize,
	pub(super) end: usize,
	// Whether its frames are a compressed group's stored slices.
	pub(super) compressed: bool,
	// Whether its frames are a metadata copy's headers, which no payload copy adopts.
	pub(super) meta: bool,
	// At most what holding it costs: payloads, fields, and their slots.
	pub(in crate::model) bytes: u64,
}

impl Extent {
	/// How many frames it holds from the group's first, or `None` when it starts later.
	pub(in crate::model) fn frames_from_first(&self) -> Option<u64> {
		(self.start == 0 && self.end > 0).then_some(self.end as u64)
	}

	/// The frames it holds.
	#[cfg(all(test, feature = "async"))]
	pub(in crate::model) fn frames(&self) -> std::ops::Range<u64> {
		self.start as u64..self.end as u64
	}
}

/// A copy's [`Head`], shared by every reader that could resume its group elsewhere.
///
/// Read from the copy while it holds its frames. Once it fails, its release moves them
/// here instead, so a plain consumer of the failed copy still reads the abort and pins
/// nothing, and the frames go with the last reader holding this. A loan (see
/// [`Self::lent`]) holds a head with no copy behind it.
pub(in crate::model) struct Handoff {
	pub(super) state: Option<kio::ConsumerPassive<ChannelState>>,
	pub(super) salvaged: Mutex<Option<Salvage>>,
}

/// A failed copy's head, billed to its pool while held; see [`cache::Track::hold`].
pub(super) struct Salvage {
	head: Arc<Head>,
	bill: cache::Bill,
}

impl Handoff {
	/// The copy's head, if it holds any frames, or held them when it failed. Clones every
	/// frame of a live copy: ask [`Self::extent`] whether it is of use first.
	pub(in crate::model) fn head(&self) -> Option<Arc<Head>> {
		self.read(Arc::clone, |state| state.head().map(Arc::new))
	}

	/// What [`Self::head`] holds, in constant time.
	pub(in crate::model) fn extent(&self) -> Option<Extent> {
		self.read(|head| head.extent, GroupState::extent)
	}

	/// Whether the failed copy has released a head for recovery.
	pub(in crate::model) fn salvaged(&self) -> bool {
		self.salvaged.lock().unwrap_or_else(PoisonError::into_inner).is_some()
	}

	pub(super) fn read<R>(
		&self,
		salvaged: impl FnOnce(&Arc<Head>) -> R,
		live: impl FnOnce(&GroupState) -> Option<R>,
	) -> Option<R> {
		// The group's lock first, in `release`'s order: under it the frames are either
		// still in the copy or already moved here, never in neither.
		let state = self.state.as_ref().map(|state| state.read());
		let salvaged = (self.salvaged.lock().unwrap_or_else(PoisonError::into_inner))
			.as_ref()
			.map(|salvage| salvaged(&salvage.head));
		salvaged.or_else(|| state.and_then(|state| live(&state)))
	}

	/// Hold `head` for a copy of its group still to arrive, which adopts it then, billed to
	/// that copy's pool and reclaimed like a failed copy's head: under capacity pressure, or
	/// once idle. `None` when the pool has no room for it.
	pub(in crate::model) fn lent(head: Arc<Head>, cache: &Arc<cache::Track>) -> Option<Arc<Self>> {
		let bill = cache.hold(head.extent.bytes)?;
		let handoff = Arc::new(Self {
			state: None,
			salvaged: Mutex::new(Some(Salvage { head, bill })),
		});
		cache.pool().hold_head(&handoff);
		Some(handoff)
	}

	/// Drop the held head when `reclaim`, or once the pool's idle window passed, returning
	/// whether none is held any more.
	pub(in crate::model) fn expire(&self, reclaim: bool) -> bool {
		let mut salvaged = self.salvaged.lock().unwrap_or_else(PoisonError::into_inner);
		if salvaged
			.as_ref()
			.is_some_and(|salvage| reclaim || salvage.bill.expired())
		{
			*salvaged = None;
		}
		salvaged.is_none()
	}
}

/// What an IETF relay keeps beside a group's frames.
#[derive(Default)]
pub(super) struct Relay {
	// Known before frames arrive.
	pub(super) wire: Option<Wire>,
	// GROUP_FIN is a normal object on the wire, but occupies no frame ordinal.
	pub(super) group_fin: Option<(u64, Arc<super::super::object::Fields>)>,
	// The terminal object, learned at the stream tail.
	pub(super) end_object: Option<Arc<super::super::object::Fields>>,
	// The newest object ID before the terminal object, which a publisher's Largest names
	// instead of the terminal object it sends past it.
	pub(super) last_before_end: Option<u64>,
	// Heap charged for this box, its frames' fields, and the terminal object.
	pub(super) bytes: u64,
}

/// The IETF header state that cannot be inferred from a plain frame list.
#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
#[derive(Clone, Debug)]
pub(crate) struct Wire {
	/// Object IDs differ from the public frame ordinals, so ordinal recovery cannot stitch.
	pub sparse: bool,
	pub first_object: bool,
	pub first_id: u64,
	pub extensions: bool,
	pub has_end: bool,
	/// The first frame of an untimed copy that follows an Object ID it lacks with no gap mark.
	/// The frames before it keep their place in the group; it and every frame after don't.
	/// A FETCH copy whose head is not yet known, timed or not, holds `Some(0)` until its
	/// first kept object names where it starts.
	pub hole: Option<u64>,
	pub last: Option<u64>,
}

#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
impl Wire {
	/// Whether every Object ID this copy lacks is accounted for, so a FETCH of any part of it
	/// gets what upstream would answer.
	pub fn fetchable(&self) -> bool {
		self.hole.is_none()
	}
}

/// Where a group sits in presentation time.
///
/// Its first frame settles which: an empty group has not presented anything yet, which
/// is a different answer from a group on an untimed track, whose frames carry no time.
#[derive(Clone, Copy, Debug, Default)]
pub(super) enum Timeline {
	/// No frame opened yet.
	#[default]
	Empty,
	/// The track is untimed, so the group has no place in media time.
	Untimed,
	/// `start` is the first frame's timestamp, never revised. `latest` is the highest
	/// frame's: the group's presentation end so far, which a reader that has taken
	/// every frame sits at and a drift budget measures it against.
	Timed { start: Timestamp, latest: Timestamp },
}

/// How far a write admitting frame 0 took its group's span once it committed: its start, if
/// frame 0 bound it, and its latest frame, which the group after it starts past, unless the copy
/// started mid-group and so was never checked (see [`Origin::Unchecked`]). A later frame
/// raises the span as its check passes ([`track::Spans::frame`]), so it leaves nothing here.
#[derive(Clone, Copy, Default)]
pub(super) struct Reached {
	pub(super) bound: Option<u64>,
	pub(super) latest: Option<u64>,
}

impl Reached {
	/// A write that took a group to `latest`, which when `admitted` checked its frame 0 and,
	/// when `bound`, started it there.
	pub(super) fn new(checked: Checked, bound: Option<u64>, latest: u64) -> Self {
		Self {
			bound,
			latest: (checked.admitted && checked.origin != Origin::Unchecked).then_some(latest),
		}
	}
}

/// What a frame write's check found: how the group holds its start, and whether this write
/// admitted frame 0, whose span its commit then binds and raises.
#[derive(Clone, Copy)]
pub(super) struct Checked {
	pub(super) origin: Origin,
	pub(super) admitted: bool,
}

/// How a group's start was checked against its neighbors' (see [`track::Spans::neighbors`]), which
/// decides whether it bounds theirs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::model) enum Origin {
	/// Not checked: started past frame 0, or written with no open track. A start read off a
	/// later frame is not where the group began, so it bounds nothing, and its later frames
	/// are not checked either.
	#[default]
	Unchecked,
	/// Frame 0 fit between its neighbors, so its start bounds theirs.
	Bound,
	/// Frame 0 landed at or below the track's eviction watermark, but sits at the group's own
	/// key, which proves its start without a lower bound. Drives media-time expiry; the
	/// watermark already bounds the groups above it, so it adds no bound of its own.
	Verified,
	/// Frame 0 landed at or below the track's eviction watermark, where its lower bound
	/// may be gone, off a key that proves nothing. Accepted so backfill keeps working, but it neither bounds a neighbor
	/// nor drives media-time expiry.
	Unverified,
}

impl GroupState {
	/// No frame may follow GROUP_FIN or reach past the track's end.
	pub(super) fn admit(&self, next_index: usize) -> Result<()> {
		if self.relay.as_ref().is_some_and(|relay| relay.group_fin.is_some()) {
			return Err(Error::MalformedTrack);
		}
		match self.limit {
			Some(limit) if next_index > limit => Err(Error::Closed),
			_ => Ok(()),
		}
	}

	/// One past the last frame that was fully written. Trails `next_index` while a chunked
	/// frame is in flight, which is the frame a replacement route has to redeliver: only
	/// its opener saw the payload, and only partly. Outlives the frames' release.
	pub(super) fn committed(&self) -> usize {
		self.log.end()
	}

	/// How many frames this copy shows the group holds, if past `at`, where another copy closed
	/// it, to a reader at `index`: it started past the reader, or wrote a frame at or past `at`,
	/// even one still arriving or let go since. Starting where the reader asked shows nothing.
	pub(super) fn shown_past(&self, at: usize, index: usize) -> Option<usize> {
		(self.offset > index || self.next_index > at.max(self.offset)).then_some(self.next_index)
	}

	/// The index of the first committed frame this copy still holds: `offset`, unless its
	/// front was shed.
	pub(super) fn held(&self) -> usize {
		self.log.base() - self.front.len()
	}

	/// The warm head's frames, from frame 0, while the copy keeps one.
	pub(super) fn warm(&self) -> &[Entry] {
		match &self.warm {
			Warm::Kept { entries, .. } => entries,
			Warm::Counting(_) | Warm::Gone => &[],
		}
	}

	/// Whether this copy holds frame `index` as one of its warm head's, or past where its tail
	/// run starts.
	pub(super) fn holds(&self, index: usize) -> bool {
		index < self.warm().len() || index >= self.held()
	}

	/// Whether every frame this copy committed from `start` is still held, for a raw read and a
	/// plain one alike: a shed front, or one past a warm head, leaves a gap a read meets as
	/// evicted.
	pub(super) fn resident_from(&self, start: usize) -> bool {
		self.offset <= start
			&& self.held() <= start.max(self.warm().len())
			&& self.plain(false).is_none_or(|plain| !plain.shed_past(start))
	}

	/// Refuse a read at `index`: below where the copy started, or shed from its front. A
	/// plain read of a compressed group still finds a shed slice's frame in the inflated
	/// copy, while that holds it, and loses one the inflated copy shed, or can no longer reach
	/// (see [`Self::severed`]), even while the slice stays.
	pub(super) fn check_read(&self, index: usize, raw: bool) -> Result<()> {
		if index < self.offset {
			return Err(Error::Lagged);
		}
		let plain = self.plain(raw);
		let shed = match !self.holds(index) {
			true => plain.is_none_or(|plain| !plain.holds(index)),
			false => self.severed(index, raw) || plain.is_some_and(|plain| plain.shed_past(index)),
		};
		if shed {
			return Err(self
				.outcome
				.error()
				.cloned()
				.unwrap_or(Error::Stream(StreamError::Evicted)));
		}
		Ok(())
	}

	/// Whether a plain read of frame `index` builds on slices this copy shed before inflating
	/// them. A copy that never held them, starting past frame 0, lags instead, and
	/// the end of a settled group builds on none.
	pub(super) fn severed(&self, index: usize, raw: bool) -> bool {
		self.offset == 0
			&& self.outcome.frames().is_none_or(|end| index < end)
			&& self.plain(raw).is_some_and(|plain| {
				let len = plain.len.load(Ordering::Acquire);
				len <= index && len < self.held()
			})
	}

	/// The inflated copy a plain read of a compressed group takes frames from.
	pub(super) fn plain(&self, raw: bool) -> Option<&Plain> {
		self.flate.as_ref().filter(|_| !raw).map(|flate| &*flate.plain)
	}

	/// Lock the log to look up committed frames. Take it once for a run of them.
	pub(super) fn frames(&self) -> Frames<'_> {
		Frames {
			state: self,
			log: self.pace.log.read(),
		}
	}

	/// Each frame's moq-timestamp Object ID in order, from frame 0 through any in flight, for
	/// the group starting at `start`; `None` once this copy no longer holds frame 0.
	///
	/// Derived from timestamps alone, so every copy holding frame 0 agrees on them, while a
	/// copy without it cannot know where a run of tied timestamps pushed the IDs.
	#[cfg(feature = "async")]
	pub(super) fn timed_ids(&self, start: u64) -> Option<impl Iterator<Item = u64> + '_> {
		// Timestamp IDs skip ticks with no gap mark, so only a relayed copy from the group's
		// first object whose IDs match the derived ones vouches for holding every frame.
		let whole = self.wire().is_none_or(|wire| wire.first_object && !wire.sparse);
		if self.held() != 0 || !whole {
			return None;
		}
		let partial = self.partial.as_ref().map(|partial| partial.timestamp);
		let frames = self.frames();
		let stamps = (0..self.committed()).map_while(move |index| Some(frames.get(index)?.frame.timestamp));
		let mut prior = None;
		Some(stamps.chain(partial).map(move |timestamp| {
			let (id, _) = crate::ietf::object::timestamp_object_id(start, prior, timestamp.value());
			prior = Some(id);
			id
		}))
	}

	/// The moq-timestamp Object ID of frame `last`, as [`Self::timed_ids`] derives it, resumed
	/// from the last one derived.
	#[cfg(feature = "async")]
	pub(super) fn timed_id(&self, start: u64, last: usize) -> Option<u64> {
		// The same proof `timed_ids` asks for.
		let whole = self.wire().is_none_or(|wire| wire.first_object && !wire.sparse);
		if self.held() != 0 || !whole {
			return None;
		}
		let mut memo = self.timed_last.lock().unwrap_or_else(PoisonError::into_inner);
		let (from, mut prior) = match *memo {
			Some((index, id)) if index <= last => (index + 1, Some(id)),
			_ => (0, None),
		};
		let frames = self.frames();
		for index in from..=last {
			let timestamp = match frames.get(index) {
				Some(entry) if index < self.committed() => entry.frame.timestamp,
				_ if index == self.committed() => self.partial.as_ref()?.timestamp,
				_ => return None,
			};
			let (id, _) = crate::ietf::object::timestamp_object_id(start, prior, timestamp.value());
			prior = Some(id);
			*memo = Some((index, id));
		}
		match *memo {
			Some((index, id)) if index == last => Some(id),
			_ => None,
		}
	}

	/// What holding `entry` charges the group: its payload unless canonical content owns
	/// it, and its fields' heap.
	pub(super) fn entry_bytes(&self, entry: &Entry) -> u64 {
		let payload = entry.frame.payload.len() as u64;
		let fields = entry.fields.as_ref().map_or(0, |fields| fields.heap());
		let payload = if self.content.is_none() { payload } else { 0 };
		payload + fields
	}

	/// The bytes the live tail holds: every committed frame, their fields, and the
	/// in-flight frame at its declared size.
	pub(super) fn tail(&self) -> u64 {
		self.cache + self.relay.as_ref().map_or(0, |relay| relay.bytes) + self.unwritten()
	}

	/// The frame slots the tail holds beyond the log's inline one, so a group of empty
	/// frames is bounded too.
	pub(super) fn slots(&self) -> u64 {
		(self.log.heap() + (self.front.capacity() + self.warm().len()) * size_of::<Entry>()) as u64
	}

	/// Stop counting a shed frame's bytes, returning what it charged.
	pub(super) fn unhold(&mut self, entry: &Entry) -> u64 {
		let fields = entry.fields.as_ref().map_or(0, |fields| fields.heap());
		self.forget(entry.frame.payload.len() as u64, fields);
		self.entry_bytes(entry)
	}

	/// Stop counting `payload` and `fields` bytes of shed frames.
	pub(super) fn forget(&mut self, payload: u64, fields: u64) {
		self.cache -= payload;
		if let Some(relay) = &mut self.relay {
			relay.bytes -= fields;
		}
	}

	/// Shed every committed frame held below `end`, oldest first, and return the bytes
	/// that frees.
	///
	/// A received compressed group inflates nothing to do it. Slices its plain copy has yet to
	/// inflate strand that copy, which can never inflate past them: it is released, decoder
	/// included, and its readers read the rest as evicted. One that inflated them already keeps
	/// going, as nothing it would decode next is gone.
	///
	/// A group a local producer is still compressing into inflates them first instead, once its
	/// plain copy started, so its plain readers carry on past them.
	pub(super) fn shed_to(&mut self, end: usize) -> u64 {
		self.shed_frames(end, true)
	}

	/// [`Self::shed_to`], keeping a warm head only when `warm`.
	pub(super) fn shed_frames(&mut self, end: usize, warm: bool) -> u64 {
		let end = end.min(self.committed());
		if warm && let Some(warm) = self.warm_end() {
			if end <= warm {
				return 0;
			}
			self.keep_warm(warm);
		}
		if end <= self.held() {
			return 0;
		}
		let mut released = 0;
		if let Some(flate) = &self.flate
			&& (1..end).contains(&flate.plain.len.load(Ordering::Acquire))
		{
			if flate.encoder.is_some() {
				// Inflated under the guard: the slices are gone once it is released. Settled by
				// the next write, which takes the track's lock first.
				if let Ok(job) = self.inflate(flate, end - 1, end - 1, None) {
					job.inflate(&stats::Meter::default());
				}
			} else if self.content.is_none() {
				// Copies sharing content share the inflated one, which another may still feed.
				released += flate.plain.release(Error::Stream(StreamError::Evicted));
			}
		}
		let mut freed = 0;
		while self.held() < end
			&& let Some(entry) = self.front.pop_front()
		{
			freed += self.unhold(&entry);
			released += entry.release();
		}
		// An adopted head's slots were billed by capacity, so the emptied deque frees them.
		if self.front.is_empty() && self.front.capacity() > 0 {
			freed += (self.front.capacity() * size_of::<Entry>()) as u64;
			self.front = VecDeque::new();
		}
		if self.log.base() < end {
			let before = self.log.heap();
			let evicted = self.log.evict(&self.pace.log, end);
			let (mut payload, mut fields, mut shed) = (0, 0, 0);
			for entry in evicted.iter() {
				shed = entry.end;
				freed += self.entry_bytes(entry);
				released += entry.release();
				payload += entry.frame.payload.len() as u64;
				fields += entry.fields.as_ref().map_or(0, |fields| fields.heap());
			}
			self.forget(payload, fields);
			self.pace.shed(shed);
			freed += (before - self.log.heap()) as u64;
		}
		self.charge.sub(freed);
		freed + released
	}

	/// Whether the cache sheds what this copy's readers took before cold groups, and a reader
	/// reaching a shed frame boards a flight for it: a plain group whose track has a handler
	/// that refills part of a live group. A compressed group's flight starts at frame 0, so it
	/// sheds as a group no flight serves.
	pub(super) fn reflies(&self) -> bool {
		self.flate.is_none() && !self.meta && self.charge.account().is_some_and(|track| track.reflyable())
	}

	/// Whether a shed past this copy's front keeps a warm head: it reflies, holds the group
	/// from frame 0, and its ordinals stand for frames.
	pub(super) fn warms(&self) -> bool {
		self.offset == 0 && !self.sparse() && self.reflies()
	}

	/// Where the warm head ends if a shed keeps one now: `None` unless it is due, the copy
	/// warming and holding its front, and frame 0 fits [`WARM_MAX`].
	pub(super) fn warm_end(&self) -> Option<usize> {
		let Warm::Counting(prefix) = &self.warm else {
			return None;
		};
		if self.held() != 0 || !self.warms() {
			return None;
		}
		(prefix.end > 0).then_some(prefix.end)
	}

	/// The first frame a shed from the front may take: past the warm head it keeps.
	pub(super) fn shed_start(&self) -> usize {
		self.warm_end().unwrap_or_else(|| self.held())
	}

	/// What the warm head costs, kept or due: its frames' payloads, fields, and slots.
	pub(super) fn warm_bytes(&self) -> u64 {
		match &self.warm {
			Warm::Kept { cost, .. } => *cost,
			Warm::Counting(prefix) if self.warm_end().is_some() => prefix.cost,
			Warm::Counting(_) | Warm::Gone => 0,
		}
	}

	/// Move frames `0..end` from the front and the log into the warm head, ahead of a shed
	/// taking what follows them. Their bytes stay billed; only their slots move.
	pub(super) fn keep_warm(&mut self, end: usize) {
		let before = self.slots();
		let mut warm = Vec::with_capacity(end);
		while self.held() < end
			&& let Some(entry) = self.front.pop_front()
		{
			warm.push(entry);
		}
		if self.front.is_empty() {
			self.front = VecDeque::new();
		}
		let base = self.log.base();
		if base < end {
			let log = self.pace.log.read();
			warm.extend((base..end).map(|index| log.get(index).expect("committed below the end").clone()));
		}
		self.warm = Warm::Kept {
			cost: warm.iter().map(Entry::cost).sum(),
			entries: warm.into_boxed_slice(),
		};
		if base < end {
			self.evict_log(end);
		}
		let after = self.slots();
		match after.checked_sub(before) {
			Some(grown) => {
				self.charge.add(grown);
			}
			None => self.charge.sub(before - after),
		}
	}

	/// Drop the warm head (Tier 1), returning the bytes it freed: a reader joining at frame 0
	/// boards a flight from there instead.
	pub(super) fn drop_warm(&mut self) -> u64 {
		let warm = match std::mem::replace(&mut self.warm, Warm::Gone) {
			Warm::Kept { entries, .. } => entries,
			other => {
				self.warm = other;
				return 0;
			}
		};
		let mut released = 0;
		let mut freed = (warm.len() * size_of::<Entry>()) as u64;
		for entry in &warm {
			freed += self.unhold(entry);
			released += entry.release();
		}
		self.charge.sub(freed);
		freed + released
	}

	/// Shed whole frames from the front below frame `end`, keeping the warm head, toward
	/// `debt` and freeing at most about `cap`: a frame larger than what is left of the debt
	/// stays, and so does everything after it. Returns the bytes freed.
	pub(super) fn shed_below(&mut self, end: usize, debt: u64, cap: u64) -> u64 {
		if self.outcome.error().is_some() {
			return 0;
		}
		let end = end.min(self.committed());
		let mut stop = self.shed_start();
		let mut size = 0u64;
		let frames = self.frames();
		while stop < end
			&& size < cap
			&& let Some(entry) = frames.get(stop)
		{
			// Budget for the payload even if another delivery may keep it.
			let bytes = entry.frame_bytes();
			if bytes > debt - size {
				break;
			}
			size += bytes;
			stop += 1;
		}
		drop(frames);
		self.shed_to(stop)
	}

	/// One past the last frame from the shed start that ends at or below `read` on the pace
	/// scale: what the fastest reader took.
	pub(super) fn taken_end(&self, read: u64) -> usize {
		let mut end = self.shed_start();
		let frames = self.frames();
		while let Some(entry) = frames.get(end)
			&& entry.end != 0
			&& entry.end <= read
		{
			end += 1;
		}
		end
	}

	/// One past the last frame from the shed start that ends a whole pacing window
	/// ([`super::super::pace::AHEAD`]) or more below where the writer got: frames a writer that ran
	/// past its pacing left outside its fastest reader's window.
	pub(super) fn outrun_end(&self) -> usize {
		let floor = self.pace.written().saturating_sub(super::super::pace::AHEAD);
		let mut end = self.shed_start();
		let frames = self.frames();
		while let Some(entry) = frames.get(end)
			&& entry.end != 0
			&& entry.end <= floor
		{
			end += 1;
		}
		end
	}

	/// The first of the newest committed frames that fit [`FLOOR`], what a copy nobody reads
	/// keeps of its tail run.
	pub(super) fn floor_end(&self) -> usize {
		let start = self.shed_start();
		let mut end = self.committed();
		let mut kept = 0u64;
		let frames = self.frames();
		while end > start
			&& let Some(entry) = frames.get(end - 1)
		{
			kept = kept.saturating_add(entry.cost());
			if kept > FLOOR {
				break;
			}
			end -= 1;
		}
		end
	}

	/// Evict the log below `end`, returning the canonical content that lets go of.
	pub(super) fn evict_log(&mut self, end: usize) -> u64 {
		let evicted = self.log.evict(&self.pace.log, end);
		evicted.iter().map(Entry::release).sum()
	}

	/// The most the live tail holds with its slots: [`MAX_CACHE_BYTES`].
	fn tail_cap(&self) -> u64 {
		#[cfg(test)]
		if let Some(cap) = self.small_tail {
			return cap;
		}
		MAX_CACHE_BYTES
	}

	/// Make room for one frame, its slot included: one that needs a new segment counts the
	/// whole segment in this trim.
	pub(super) fn trim_frame(&mut self, extra: u64, wanted: bool) {
		let slots = self.log.reserve() as u64;
		if slots > 0 {
			self.charge.add(slots);
		}
		self.trim(extra, wanted);
	}

	/// Shed the oldest committed frames until `extra` more bytes fit the live tail
	/// ([`MAX_CACHE_BYTES`]) with their slots, or until none is left. A lone frame is always
	/// admitted, so the tail can pass the cap by what [`check_size`] lets a frame pass it
	/// (a slice's DEFLATE overhead), plus its fields and slot, all bounded per frame.
	///
	/// Each shed frame credits the slots its eviction frees, which the log frees a segment
	/// at a time, and an adopted head frees its slots once all of it goes.
	///
	/// A reflyable copy keeps its warm head, and once past the cap with nobody reading it any
	/// more (a reader held it and every one left, `wanted` false) keeps only [`FLOOR`] of its
	/// tail run beside that head from then on: a reader arriving later boards a flight.
	pub(super) fn trim(&mut self, extra: u64, wanted: bool) {
		let mut tail = self.tail().saturating_add(extra);
		let mut slots = self.slots();
		self.overflowed |= tail.saturating_add(slots) > self.tail_cap();
		let floor = self.overflowed
			&& self.reflies()
			&& self.held.load(Ordering::Relaxed)
			&& !wanted
			&& !self.returned.get().is_some_and(kio::Producer::wanted);
		let cap = match floor {
			true => FLOOR.saturating_add(self.warm_bytes()),
			false => self.tail_cap(),
		};
		if tail.saturating_add(slots) <= cap {
			return;
		}
		// A head due to be kept is kept before predicting the rest, since keeping it moves its
		// frames' slots out of the log.
		if let Some(warm) = self.warm_end()
			&& warm < self.committed()
		{
			self.keep_warm(warm);
			slots = self.slots();
		}
		let mut end = self.shed_start();
		let warm = std::mem::size_of_val(self.warm());
		let frames = self.frames();
		while tail.saturating_add(slots) > cap
			&& let Some(entry) = frames.get(end)
		{
			tail -= entry.frame_bytes();
			end += 1;
			// The log evicts only past its base; frames below it are the adopted head's.
			let front = match end < self.log.base() {
				true => self.front.capacity() * size_of::<Entry>(),
				false => 0,
			};
			slots = (self.log.heap_after(end) + front + warm) as u64;
		}
		drop(frames);
		self.shed_to(end);
		// Crediting what each eviction frees predicts the slots left exactly.
		debug_assert!(
			self.slots() == slots,
			"predicted {slots} slot bytes, left {}",
			self.slots()
		);
	}

	/// Shed whole frames from the front toward `debt`, freeing at most about `cap`, and
	/// return the bytes freed.
	///
	/// An open group keeps its newest committed frame, for the reader about to take it. A
	/// frame larger than what is left of `debt` stays, and so does everything after it,
	/// carrying the debt over as a whole group does. A compressed group's plain copy sheds
	/// its front the same way.
	pub(super) fn shed(&mut self, debt: u64, cap: u64) -> u64 {
		if self.outcome.error().is_some() {
			return 0;
		}
		let last = match self.outcome.frames() {
			Some(_) => self.committed(),
			None => self.committed().saturating_sub(1),
		};
		let mut end = self.shed_start();
		let mut size = 0u64;
		let frames = self.frames();
		while end < last
			&& size < cap
			&& let Some(entry) = frames.get(end)
		{
			// Budget for the payload even if another delivery may keep it.
			let bytes = entry.frame_bytes();
			if bytes > debt - size {
				break;
			}
			size += bytes;
			end += 1;
		}
		drop(frames);
		let mut freed = self.shed_to(end);
		if let Some(flate) = &self.flate
			&& freed < cap
			&& freed < debt
		{
			freed += flate
				.plain
				.shed(debt - freed, cap - freed, self.outcome.frames().is_none());
		}
		freed
	}

	/// [`Self::shed`] an open group no handler refills while a reader is owed it: only what
	/// its fastest reader took, up to `read` on the pace scale, or what a writer that ran past
	/// its pacing left behind. Any other frame would be lost to that reader for good.
	pub(super) fn shed_owed(&mut self, read: u64, debt: u64, cap: u64) -> u64 {
		let end = self.taken_end(read).max(self.outrun_end());
		let mut freed = self.shed_below(end.min(self.committed().saturating_sub(1)), debt, cap);
		if let Some(flate) = &self.flate
			&& self.content.is_none()
			&& freed < cap
			&& freed < debt
		{
			// Copies sharing content share the inflated frames, and their readers are not on
			// this copy's pace scale.
			freed += flate.plain.shed_taken(read, self.held());
		}
		freed
	}

	/// Shed every committed frame, an open group's newest too, keeping the timeline the
	/// frames presented. A reader of a shed frame reads it as `Error::Stream(StreamError::Evicted)`.
	///
	/// The plain copy sheds every frame too, and is released, its content shared or not, once
	/// stranded as [`Self::shed_to`] describes.
	pub(super) fn shed_all(&mut self) {
		if self.outcome.error().is_some() {
			return;
		}
		let compressing = self.flate.as_ref().is_some_and(|flate| flate.encoder.is_some());
		let (held, end) = (self.held(), self.committed());
		self.drop_warm();
		self.shed_frames(end, false);
		if let Some(flate) = &self.flate {
			let stranded = !compressing && held < end && flate.plain.len.load(Ordering::Acquire) < end;
			match stranded {
				true => flate.plain.release(Error::Stream(StreamError::Evicted)),
				false => flate.plain.shed(u64::MAX, u64::MAX, false),
			};
		}
	}

	/// Shed the front frames the fastest reader took, those ending at or below `read` on the
	/// pace scale: a reader on the group loses nothing it has yet to take, though a slower one
	/// falls off as after any shed. Frames adopted from a head are off that scale, so the shed
	/// stops at them. So does a started plain copy's inflated prefix: a raw reader's progress
	/// never costs a plain one the slices it has yet to inflate.
	///
	/// The plain copy's own front goes with them: each inflated frame whose slice that reader
	/// took, by the `end` it kept. A long group's tail shed leaves inflated frames past `read`
	/// to the plain reader owed them, so the slice front does not bound this. A copy whose
	/// content other copies share leaves them: those readers' progress is not on its scale.
	///
	/// The warm head goes too once that reader took it: the session's live-edge budget bills
	/// it, so keeping it would leave the budget to shed frames readers have yet to take.
	pub(super) fn shed_taken(&mut self, read: u64) {
		if self.outcome.error().is_some() {
			return;
		}
		let inflated = match &self.flate {
			Some(flate) => match flate.plain.len.load(Ordering::Acquire) {
				0 => usize::MAX,
				len => len,
			},
			None => usize::MAX,
		};
		if self
			.warm()
			.last()
			.is_some_and(|entry| entry.end != 0 && entry.end <= read)
		{
			self.drop_warm();
		}
		let mut end = self.held();
		let frames = self.frames();
		while end < inflated
			&& let Some(entry) = frames.get(end)
			&& entry.end != 0
			&& entry.end <= read
		{
			end += 1;
		}
		drop(frames);
		self.shed_frames(end, false);
		if let Some(flate) = &self.flate
			&& self.content.is_none()
		{
			flate.plain.shed_taken(read, self.held());
		}
	}

	/// Whether a frame still arriving bills the session: its payload or its header's fields.
	pub(super) fn arriving(&self) -> bool {
		self.partial
			.as_ref()
			.is_some_and(|partial| !partial.scratch && (partial.charged > 0 || partial.fields.is_some()))
	}

	/// Whether this copy holds no committed frame.
	pub(super) fn is_empty(&self) -> bool {
		self.front.is_empty() && self.warm().is_empty() && self.log.base() == self.log.end()
	}

	/// Append a completed frame after charging its slot and payload, so the pacing
	/// snapshot can pin them immediately.
	pub(super) fn push(&mut self, mut entry: Entry) {
		let cost = entry.cost();
		self.largest = self.largest.max(cost);
		let index = self.committed();
		if let Warm::Counting(prefix) = &mut self.warm {
			prefix.push(index, cost);
		}
		entry.end = self.pace.commit(cost);
		self.log.push(&self.pace.log, entry);
	}

	/// Store a whole frame: count its bytes, extend the timeline, and charge its slot plus,
	/// unless canonical content already owns the payload, its bytes.
	///
	/// Returns the coarse tick it stamped, like [`cache::Charge::add`].
	pub(super) fn commit(&mut self, entry: Entry) -> Option<u64> {
		let size = entry.frame.payload.len() as u64;
		self.cache += size;
		self.written += size;
		self.stamp(entry.frame.timestamp);
		let slots = self.log.reserve() as u64;
		let now = self.charge.add(slots + if self.content.is_none() { size } else { 0 });
		self.push(entry);
		now
	}

	/// The recorded abort reason, or [`Error::Dropped`] if the group closed without one.
	pub(super) fn abort_reason(&self) -> Error {
		self.outcome.error().cloned().unwrap_or(Error::Dropped)
	}

	/// Whether a compressed group's content failed to inflate.
	pub(super) fn malformed(&self) -> bool {
		self.flate.as_ref().is_some_and(|flate| flate.plain.malformed())
	}

	/// Whether the first frame opened, or the group ended without one.
	#[cfg(debug_assertions)]
	pub(super) fn started(&self) -> bool {
		!matches!(self.timeline, Timeline::Empty) || self.outcome.frames().is_some() || self.outcome.error().is_some()
	}

	/// The bytes the in-flight frame declared but has not written yet, which its open
	/// already admitted.
	pub(super) fn unwritten(&self) -> u64 {
		self.partial
			.as_ref()
			.map_or(0, |partial| partial.buf.size() as u64 - partial.charged)
	}

	/// Content still available to a reader of this group.
	///
	/// Counts the in-flight frame at its declared size, like [`Self::content_range`]: a
	/// reader that skips it misses the whole frame, however much has arrived.
	pub(super) fn content(&self) -> stats::Content {
		stats::Content {
			bytes: self.cache + self.unwritten(),
			// The warm head's frames, then the tail run past the gap a shed left after them.
			frames: (self.warm().len() + self.next_index.saturating_sub(self.held())) as u64,
			groups: 1,
		}
	}

	/// Content in the half-open frame range that is still cached here.
	pub(in crate::model) fn content_range(&self, start: usize, end: usize) -> stats::Content {
		// What the warm head holds of the range, then the tail run, never the gap between.
		let warm = start..end.min(self.warm().len());
		let start = start.max(self.held());
		let end = end.min(self.next_index);
		let tail = start..end;

		let frames = self.frames();
		let mut bytes = warm
			.clone()
			.chain(tail.clone())
			.filter_map(|index| frames.get(index))
			.map(|entry| entry.frame.payload.len() as u64)
			.sum();
		let committed = self.committed();
		if start <= committed
			&& committed < end
			&& let Some(partial) = &self.partial
		{
			bytes += partial.buf.size() as u64;
		}

		stats::Content {
			bytes,
			frames: (warm.len() + tail.len()) as u64,
			groups: 0,
		}
	}

	/// The slices a plain read of a compressed group still needs inflated to reach frame
	/// `last`, within any `budget`, to inflate once the guard is released. The inflated copy sheds
	/// nothing from `first` on while it runs, so the reader gets every frame it reached.
	///
	/// [`Error::Lagged`] when the group started past frame 0: its first slice builds on
	/// frames it never held. `Error::Stream(StreamError::Evicted)` when the slices it needs were shed first.
	pub(super) fn inflate(
		&self,
		flate: &Flate,
		first: usize,
		last: usize,
		mut budget: Option<&mut InflateBudget>,
	) -> Result<Inflate> {
		if self.offset != 0 {
			return Err(Error::Lagged);
		}
		let from = flate.plain.len.load(Ordering::Acquire).min(last + 1);
		// The slices the plain copy needs next were shed before it inflated them.
		if from <= last && from < self.held() {
			return Err(self
				.outcome
				.error()
				.cloned()
				.unwrap_or(Error::Stream(StreamError::Evicted)));
		}
		let release = flate
			.release
			.clone()
			.ok_or_else(|| self.outcome.error().cloned().unwrap_or(Error::Dropped))?;
		// Under the group's guard, so a shed that takes it sees the pin or finds no job.
		flate.plain.lock().pins.push(first);
		Ok(Inflate {
			release,
			plain: flate.plain.clone(),
			pace: self.pace.clone(),
			from,
			keep: first,
			slices: (self.frames().range(from, last + 1))
				.take_while(|slice| {
					let cost = slice.inflated + size_of::<Entry>() as u64;
					budget.as_deref_mut().is_none_or(|budget| budget.spend(cost))
				})
				.cloned()
				.collect(),
			taken: 0,
		})
	}

	/// Resolve the source for the frame at `index`: a completed frame (whole) or the
	/// in-flight tail (streamed). Used by [`Consumer::poll_next_frame`].
	///
	/// A compressed group hands a plain reader each frame whole once it completes, as the
	/// slices to inflate, and a `raw` one the stored slice, streaming one still arriving.
	/// A header reader can also take the declared header of a local scratch frame on open.
	/// A frame handed out counts as taken, pacing the writer (see [`Pace`]). Those slices stop
	/// at `budget`, short of the frame while the inflated copy is further behind it.
	pub(super) fn poll_frame_source(
		&self,
		index: usize,
		raw: bool,
		header_only: bool,
		budget: &mut InflateBudget,
	) -> Poll<Result<Option<Source>>> {
		self.check_read(index, raw)?;
		if index < self.held()
			&& let Some(plain) = self.plain(raw)
		{
			self.charge.refresh();
			return Poll::Ready(plain.source(index).map(Some).ok_or(Error::Stream(StreamError::Evicted)));
		}
		// Nothing committed there leaves the log unlocked, as [`Prefetch::fill`] does.
		if index < self.committed()
			&& let Some((end, (header, source))) =
				(self.frames().get(index)).map(|entry| (entry.end, entry.read(self.sized())))
		{
			// A frame read is a cache access: stamp it so expiry and the eviction
			// walk spare a group a consumer is actively draining.
			self.charge.refresh();
			let source = match self.flate.as_ref().filter(|_| !raw) {
				Some(flate) => {
					let mut job = self.inflate(flate, index, index, Some(budget))?;
					if job.end() > index {
						job.taken = end;
					}
					Source::Inflate {
						job,
						local: index,
						timestamp: header.info.timestamp,
						fields: header.fields,
					}
				}
				None => {
					self.pace.took(end);
					Source::Ready(header, source)
				}
			};
			return Poll::Ready(Ok(Some(source)));
		}
		if index == self.committed()
			&& let Some(p) = &self.partial
			&& (header_only || !p.scratch)
			&& (raw || self.flate.is_none())
		{
			self.charge.refresh();
			// A reader streaming the open frame is at the writer's edge.
			self.pace.took_committed();
			let info = frame::Info {
				size: p.buf.size() as u64,
				timestamp: p.timestamp,
			};
			return Poll::Ready(Ok(Some(Source::Ready(
				frame::Header {
					info,
					fields: p.fields.clone(),
					inflated: p.inflated,
				},
				frame::Source::Partial(p.buf.clone()),
			))));
		}
		ready!(self.poll_terminal(index))?;
		Poll::Ready(Ok(None))
	}

	/// The size and timestamp a whole read of the frame at `index` returns, `None` until it is
	/// complete. A compressed frame answers with the plain size its slice declares, which
	/// inflating it holds it to.
	pub(super) fn peek_frame(&self, index: usize, raw: bool) -> Result<Option<frame::Info>> {
		self.check_read(index, raw)?;
		let plain = self.plain(raw);
		if index < self.held()
			&& let Some(plain) = plain
		{
			self.charge.refresh();
			return match plain.source(index) {
				Some(Source::Ready(header, _)) => Ok(Some(header.info)),
				_ => Err(Error::Stream(StreamError::Evicted)),
			};
		}
		if index >= self.committed() {
			return Ok(None);
		}
		// Its first slice builds on frames it never held, so the read can't inflate it either.
		if plain.is_some() && self.offset != 0 {
			return Err(Error::Lagged);
		}
		let Some(info) = self.frames().get(index).map(|entry| frame::Info {
			size: match plain {
				Some(_) => entry.inflated,
				None => entry.frame.payload.len() as u64,
			},
			timestamp: entry.frame.timestamp,
		}) else {
			return Ok(None);
		};
		self.charge.refresh();
		Ok(Some(info))
	}

	/// Resolve the group's terminal state for a reader positioned at `index`.
	///
	/// A finished group is still aborted once its frames are released to free memory
	/// (idle past the cache pool's expiry window, or evicted under its byte target). A reader
	/// that already consumed every frame is missing nothing, so it gets the clean end of
	/// group; one that fell short sees the abort rather than a silently truncated stream.
	/// A copy cut short at the back holds nothing past its cut, which a reader reaches only
	/// with its cap past it (one capped there ends before asking), so the frames it wants
	/// are missing rather than the group ended.
	pub(super) fn poll_terminal(&self, index: usize) -> Poll<Result<()>> {
		if self.past_cut(index) {
			return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
		}
		match &self.outcome {
			Outcome::Released(total, _, abort) if index < *total => Poll::Ready(Err(abort.error().clone())),
			Outcome::Finished(..) | Outcome::Released(..) => Poll::Ready(Ok(())),
			Outcome::Aborted(abort) => Poll::Ready(Err(abort.error().clone())),
			Outcome::Open => {
				// Waiting on frames the writer has yet to commit, wherever the reader skipped
				// to, so it holds the writer back from none of them.
				if index >= self.committed() {
					self.pace.took_committed();
				}
				Poll::Pending
			}
		}
	}

	/// Where this copy settled at the back cut its transport bound made. One that finished
	/// short of its bound holds the whole group, which ends there.
	pub(super) fn cut(&self) -> Option<usize> {
		self.outcome.frames().filter(|&frames| self.range_end == Some(frames))
	}

	/// Whether this copy settled at its back cut, with `index` at or past it.
	pub(super) fn past_cut(&self, index: usize) -> bool {
		self.cut().is_some_and(|cut| index >= cut)
	}

	/// The relay state once the ingest has settled it, which it does before the first frame,
	/// the end object, or the close: a group is visible before its header is read.
	#[cfg(feature = "async")]
	pub(super) fn poll_wire(&self) -> Poll<Result<Option<Wire>>> {
		let settled = self.wrote
			|| self.partial.is_some()
			|| self.relay.as_ref().is_some_and(|relay| relay.end_object.is_some())
			|| !matches!(self.outcome, Outcome::Open);
		match settled {
			true => Poll::Ready(Ok(self.wire().cloned())),
			false => Poll::Pending,
		}
	}

	/// Whether the pool evicted this copy before its ingest settled the relay state, so nothing
	/// here says whether the group has any.
	#[cfg(feature = "async")]
	pub(super) fn lost_wire(&self) -> bool {
		// A finished group settled its state, evicted since or not.
		matches!(self.outcome, Outcome::Aborted(Abort::Evicted))
			&& !self.wrote
			&& self.partial.is_none()
			&& self.wire().is_none()
	}

	/// The first time the group can't yet place: none once finished, else its newest frame's
	/// timestamp, or 0 with no timed frame. A frame past a time puts the group's End past it
	/// too, and an aborted copy may have lost the End its group was sent with.
	pub(super) fn unplaced_from(&self) -> Option<u64> {
		match (self.poll_outcome(), &self.timeline) {
			(Poll::Ready(Ok(())), _) => None,
			(_, Timeline::Timed { latest, .. }) => Some(latest.value()),
			_ => Some(0),
		}
	}

	/// Whether the group places `time`; see [`Self::unplaced_from`].
	pub(super) fn places(&self, time: u64) -> bool {
		self.unplaced_from().is_none_or(|from| time < from)
	}

	/// The group's outcome once final: `Ok` once finished, which a later abort only frees
	/// the cache of, or the abort error.
	pub(super) fn poll_outcome(&self) -> Poll<Result<()>> {
		match &self.outcome {
			Outcome::Finished(..) | Outcome::Released(..) => Poll::Ready(Ok(())),
			Outcome::Aborted(abort) => Poll::Ready(Err(abort.error().clone())),
			Outcome::Open => Poll::Pending,
		}
	}

	/// Resolve whether a reader at `index`, which already prefetched the frames below
	/// `unread`, can still make progress, answering the same question as a read without
	/// consuming anything.
	/// A cut short of the reader's cap `end` leaves the frames past it missing, whatever
	/// the reader reads before it.
	pub(super) fn poll_end(&self, index: usize, unread: usize, raw: bool, end: Option<usize>) -> Poll<Result<()>> {
		self.check_read(unread, raw)?;
		if self.cut().is_some_and(|cut| end.is_none_or(|end| end > cut)) {
			return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
		}
		self.poll_terminal(index)
	}

	/// Check the next frame's `timestamp`, returning how to record the group's start.
	///
	/// A group's timestamps never decrease, so lite-07 carries them as unsigned deltas and a
	/// moq-transport Object ID as their offset from the group's start: a frame below its
	/// predecessor is [`StreamError::TimestampMismatch`].
	///
	/// On a [keyed](Producer::keyed) group, a timed frame 0 off the group's `key` is
	/// [`StreamError::TimestampMismatch`] too, since lite-07 could not carry it.
	///
	/// Frame 0 checked under an open local track (`admit`) must start at or past the span
	/// below and before the start above, and its start then bounds its neighbors'; every frame
	/// after it stays below the start above. Any other frame 0 is unchecked, including a
	/// relayed copy's first object when it starts mid-group: with no known start, that copy's
	/// frames are neither checked nor a bound.
	///
	/// `latest` is the highest frame the write carries, `timestamp`'s own for a single frame,
	/// which the start above caps. A later frame raises the group's span past it as it passes.
	pub(super) fn check_frame(
		&self,
		spans: &mut track::Spans,
		admit: bool,
		key: u64,
		timestamp: Timestamp,
		latest: Timestamp,
	) -> Result<Checked> {
		if let Timeline::Timed { latest, .. } = self.timeline
			&& timestamp.value() < latest.value()
		{
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		let first = self.next_index == 0 && !self.wire().is_some_and(|wire| !wire.first_object);
		if first && self.keyed && timestamp.timed().is_some_and(|start| start.value() != key) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		let origin = match (first && admit, self.origin) {
			(true, _) => {
				let neighbors = spans.neighbors(key, self.rule);
				let origin = neighbors.admit(timestamp.value())?;
				neighbors.frame(latest.value())?;
				origin
			}
			(false, Origin::Unchecked) => Origin::Unchecked,
			(false, origin) => spans.frame(key, latest.value(), self.rule).map(|()| origin)?,
		};
		Ok(Checked {
			origin,
			admitted: first && admit,
		})
	}

	/// Settle how the group holds its start, returning whether frame 0 just became a bound.
	pub(super) fn settle(&mut self, origin: Origin) -> bool {
		let bound = origin == Origin::Bound && self.origin != Origin::Bound;
		self.origin = origin;
		bound
	}

	/// Record a frame's place in presentation time: the first frame starts the group,
	/// and later frames can extend a timed group's end. Every frame matches its track
	/// ([`track::Info::rescale`]), so a group never mixes the two.
	pub(super) fn stamp(&mut self, timestamp: Timestamp) {
		self.timeline = match (self.timeline, timestamp.timed()) {
			(Timeline::Timed { start, latest }, Some(timestamp)) => Timeline::Timed {
				start,
				latest: latest.later(timestamp),
			},
			(_, Some(start)) => Timeline::Timed { start, latest: start },
			(_, None) => Timeline::Untimed,
		};
	}

	/// The relay state, charging its box the first time a group needs it.
	pub(super) fn relay(&mut self) -> &mut Relay {
		let charge = &mut self.charge;
		self.relay.get_or_insert_with(|| {
			let bytes = size_of::<Relay>() as u64;
			charge.add(bytes);
			Box::new(Relay {
				bytes,
				..Default::default()
			})
		})
	}

	pub(in crate::model) fn wire(&self) -> Option<&Wire> {
		self.relay.as_ref()?.wire.as_ref()
	}

	/// See [`Handle::last_data_object`].
	pub(super) fn last_data_object(&self) -> Option<u64> {
		match self.wire() {
			Some(wire) => match self.relay.as_ref().filter(|relay| relay.end_object.is_some()) {
				Some(relay) => relay.last_before_end,
				None => wire.last,
			},
			None => (self.next_index as u64).checked_sub(1),
		}
	}

	pub(super) fn wire_mut(&mut self) -> Option<&mut Wire> {
		self.relay.as_mut()?.wire.as_mut()
	}

	/// Record a relayed object's wire `id` at frame `index` of the group starting at `start`.
	///
	/// A copy stays aligned while each ID is its ordinal, or, on a `timed` track, the
	/// moq-timestamp ID its timestamp takes after the previous object's (see
	/// [`crate::ietf::object::timestamp_object_id`]): either way the same frame has the same ID
	/// on every copy from frame 0. Anything else, or a copy whose first object is not the
	/// group's, is sparse.
	pub(super) fn relayed(&mut self, id: u64, index: u64, start: u64, timestamp: Timestamp, timed: bool) {
		let offset = self.offset;
		let Some(wire) = self.wire_mut() else {
			return;
		};
		let prior = wire.last.replace(id);
		let derived = timed && id == crate::ietf::object::timestamp_object_id(start, prior, timestamp.value()).0;
		if offset == 0 {
			wire.sparse |= (id != index && !derived) || (!wire.first_object && wire.first_id > 0);
		} else if !timed {
			wire.sparse |= id != index;
		}
	}

	pub(super) fn canonicalize(&self, index: usize, entry: &mut Entry) -> Result<()> {
		let Some(content) = &self.content else {
			return Ok(());
		};
		let key = Content::key(index, entry.fields.as_deref(), self.wire().is_some());
		let input = match entry.owner.lock().clone() {
			Some(row) => Input::Adopt(row),
			None => Input::Whole(entry.frame.payload.clone()),
		};
		let row = content.row(
			Spec {
				key,
				size: entry.frame.payload.len() as u64,
				inflated: self.sized().then_some(entry.inflated),
			},
			input,
			&self.charge,
			None,
		)?;
		entry.frame.payload = row.freeze();
		*entry.owner.lock() = Some(row);
		Ok(())
	}

	/// The cache account of the track this copy belongs to, kept after its frames are freed.
	pub(in crate::model) fn account(&self) -> Option<&Arc<cache::Track>> {
		self.charge.account()
	}

	/// Whether each entry carries a declared plain size beside its stored payload: a
	/// compressed group's slices, or a metadata copy's headers.
	pub(super) fn sized(&self) -> bool {
		self.flate.is_some() || self.meta
	}

	/// Whether Object IDs left the frame ordinals, so ordinal recovery cannot stitch.
	pub(in crate::model) fn sparse(&self) -> bool {
		self.wire().is_some_and(|wire| wire.sparse)
	}

	/// Charge the in-flight frame's bytes written since its last charge, as a write access.
	///
	/// Returns the coarse tick it stamped, like [`cache::Charge::add`].
	pub(super) fn charge_partial(&mut self) -> Option<u64> {
		let written = match &mut self.partial {
			// Scratch is charged as the slice it commits as.
			Some(partial) if partial.scratch => 0,
			Some(partial) => {
				let written = partial.buf.written(Ordering::Acquire) as u64;
				written - std::mem::replace(&mut partial.charged, written)
			}
			None => 0,
		};
		self.cache += written;
		self.written += written;
		let slots = match &self.partial {
			Some(_) => self.log.reserve() as u64,
			None => 0,
		};
		self.charge
			.add(slots + if self.content.is_none() { written } else { 0 })
	}

	/// Whether the frames held start at the group's first object.
	pub(super) fn first_object(&self) -> bool {
		self.wire().map_or(self.offset == 0, |wire| wire.first_object)
	}

	/// What the committed frames span, for a successor copy to adopt. Sparse Object IDs
	/// refuse ordinal recovery, so they lend nothing.
	pub(super) fn extent(&self) -> Option<Extent> {
		if self.is_empty() || self.sparse() {
			return None;
		}
		let (start, end) = (self.held(), self.committed());
		let payload = match self.content {
			Some(_) => 0,
			None => self.cache - self.partial.as_ref().map_or(0, |partial| partial.charged),
		};
		let fields = self.relay.as_ref().map_or(0, |relay| relay.bytes);
		Some(Extent {
			start,
			end,
			compressed: self.flate.is_some(),
			meta: self.meta,
			bytes: payload + fields + ((end - start) * size_of::<Entry>()) as u64,
		})
	}

	/// The committed frames, for a successor copy to adopt.
	pub(super) fn head(&self) -> Option<Head> {
		let extent = self.extent()?;
		let entries: Vec<_> = self.frames().range(extent.start, extent.end).cloned().collect();
		debug_assert_eq!(entries.len(), extent.end - extent.start, "the tail holds every frame");
		Some(Head {
			extent,
			first_object: extent.start == self.offset && self.first_object(),
			entries,
		})
	}

	/// Whether this copy can take a head of `extent` below where it starts: one of its form
	/// that starts below it and reaches it, while it still holds every frame from there. The
	/// frames must then also fit; see [`Handle::take_head`].
	pub(super) fn adopts(&self, extent: &Extent) -> bool {
		self.outcome.error().is_none()
			&& !self.sparse()
			&& extent.compressed == self.flate.is_some()
			&& extent.meta == self.meta
			// A copy that shed its front holds no run from `offset` for the head to precede.
			&& self.held() == self.offset
			&& extent.start < self.offset
			&& self.offset <= extent.end
			&& self.unfit.is_none_or(|unfit| extent.start > unfit)
	}

	/// Drop the cached frames (and any in-flight tail) and release their pool charge.
	///
	/// With `salvage`, the committed frames move to the readers that could resume the
	/// group elsewhere, if any are left, instead of being dropped.
	///
	/// The log frees its frames now, whether or not a cursor ever reads again.
	pub(super) fn release(&mut self, salvage: bool) {
		let handoff = match salvage && !self.is_empty() && !self.sparse() {
			true => self.handoff.lock().unwrap_or_else(PoisonError::into_inner).upgrade(),
			false => None,
		};
		let head = handoff.as_ref().and_then(|_| self.head());
		let shared = self.content.is_some();
		if let Some(flate) = &mut self.flate {
			flate.release(self.outcome.error().cloned().unwrap_or(Error::Dropped), shared);
		}
		self.front = VecDeque::new();
		self.warm = Warm::Gone;
		self.evict_log(self.log.end());
		self.partial = None;
		let content = self.content.take();
		if let Some(content) = &content {
			content.detach(self.outcome.error().cloned().unwrap_or(Error::Dropped));
		}
		self.cache = 0;
		self.charge.clear();
		// Frames this copy wrote first may be what a live sibling still holds.
		if let Some(content) = content {
			content.siblings.update(&self.charge);
		}
		// The header state and terminal object outlive the frames.
		if let Some(relay) = &mut self.relay {
			relay.bytes = size_of::<Relay>() as u64
				+ relay.end_object.as_ref().map_or(0, |fields| fields.heap())
				+ relay.group_fin.as_ref().map_or(0, |(_, fields)| fields.heap());
			self.charge.add(relay.bytes);
		}
		// Billed once the group's own charge is gone, so the head only takes its place.
		if let (Some(handoff), Some(head)) = (handoff, head)
			&& let Some(track) = self.charge.account()
			&& let Some(bill) = track.hold(head.extent.bytes)
		{
			let salvage = Salvage {
				head: Arc::new(head),
				bill,
			};
			*handoff.salvaged.lock().unwrap_or_else(PoisonError::into_inner) = Some(salvage);
			// Only once it is held: a sweep finding the hand-off empty forgets it.
			track.pool().hold_head(&handoff);
		}
	}
}

impl Drop for GroupState {
	fn drop(&mut self) {
		if let Some(content) = self.content.take() {
			content.detach(Error::Dropped);
			self.charge.clear();
			content.siblings.update(&self.charge);
		}
		// The log lives on in whatever still holds the pace, such as an inflate job.
		self.log.evict(&self.pace.log, self.log.end());
	}
}

pub(super) fn modify(state: &kio::Producer<ChannelState>) -> Result<kio::Mut<'_, ChannelState>> {
	state
		.write()
		.map_err(|r| r.outcome.error().cloned().unwrap_or(Error::Dropped))
}
