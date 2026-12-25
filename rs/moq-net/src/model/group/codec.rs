use super::*;

/// What a compressed group keeps beside its stored DEFLATE slices.
pub(super) struct Flate {
	// A pending inflater belongs to this delivery even when its Plain is shared.
	pub(super) release: Option<Arc<Release>>,
	// Compresses a local producer's frames, created by its first write. A received group
	// stores what arrived and never recompresses.
	pub(super) encoder: Option<flate::Encoder>,
	// The inflated copy every plain reader shares, built on first demand.
	pub(super) plain: Arc<Plain>,
}

pub(super) struct Release {
	pub(super) error: kio::Mutex<Option<Error>>,
	pub(super) bill: cache::Extra,
}

impl Release {
	pub(super) fn new(bill: cache::Extra) -> Arc<Self> {
		bill.add(Flate::RELEASE_HEAP);
		Arc::new(Self {
			error: kio::Mutex::default(),
			bill,
		})
	}
}

impl Flate {
	pub(super) const RELEASE_HEAP: u64 = (2 * size_of::<usize>() + size_of::<Release>()) as u64;

	pub(super) fn new(plain: Arc<Plain>, bill: cache::Extra) -> Self {
		Self {
			release: Some(Release::new(bill)),
			encoder: None,
			plain,
		}
	}

	/// Compress a locally written frame, returning its stored slice.
	pub(super) fn deflate(&mut self, payload: &[u8]) -> Bytes {
		let plain = &self.plain;
		let encoder = self.encoder.get_or_insert_with(|| plain.bill.take_encoder());
		encoder.frame(payload)
	}

	/// Park the encoder once no frame follows at `fin`, and drop the decoder if its readers
	/// already inflated every frame.
	pub(super) fn finish(&mut self, fin: Option<usize>) {
		if let Some(encoder) = self.encoder.take() {
			self.plain.bill.park_encoder(encoder);
		}
		let Some(fin) = fin else {
			return;
		};
		let mut plain = self.plain.lock();
		plain.fin = Some(fin);
		if plain.base + plain.frames.len() == fin {
			self.plain.drop_decoder(&mut plain);
		}
	}

	/// Drop everything but how the group is read, failing a late inflater with `err`.
	pub(super) fn release(&mut self, err: Error, shared: bool) {
		// Wait for at most the frame currently inflating, just as Plain::release did.
		if let Some(release) = self.release.take() {
			*release.error.lock() = Some(err.clone());
		}
		if !shared {
			self.encoder = None;
			self.plain.release(err);
			return;
		}
		if self.encoder.take().is_some() {
			self.plain.bill.sub_state(flate::ENCODER_HEAP);
		}
	}
}

/// A compressed group's inflated copy, shared by its plain readers.
///
/// A reader takes the slices it needs under the group's guard and inflates them under
/// only this lock ([`Inflate`]), so a cold read never holds up the group's writer.
pub(super) struct Plain {
	// Frames inflated so far, shed or not, so a reader under the group's guard takes only the slices
	// past it without waiting on an inflater.
	pub(super) len: AtomicUsize,
	// The inflated bytes and the group's codec state, counted toward its eviction size
	// once they exist. Changed only under `state`, or the group's lock for the encoder.
	pub(super) bill: cache::Extra,
	pub(super) state: Mutex<PlainState>,
	// Every frame builds on the first failure. A receiver watches it separately so it
	// never waits on a reader holding the decoder lock for an entire frame.
	pub(super) receivers: Mutex<Result<kio::WaiterList>>,
}

#[derive(Default)]
pub(super) struct PlainState {
	// Inflates the stored slices in order. Dropped once a finished group is fully inflated.
	pub(super) decoder: Option<flate::Decoder>,
	// Inflated frames, from the group's first not shed, each with the timestamp and fields
	// its slice arrived with, so a reader still gets them once the slice is shed.
	pub(super) frames: VecDeque<Entry>,
	// The index of the first frame in `frames`: those before it were shed.
	pub(super) base: usize,
	// What `frames` costs (see [`Plain::cost`]), shed from the front past
	// [`MAX_CACHE_BYTES`].
	pub(super) bytes: u64,
	// The group's frame count once finished, so the decoder drops after the last frame.
	// Kept here rather than taken with the slices, which may predate the finish.
	pub(super) fin: Option<usize>,
	// The first frame each inflate job in flight still needs, which no shed passes: the job
	// reads its frames back only after the group's guard is released.
	pub(super) pins: Vec<usize>,
	// Why the group released its frames, failing a late inflater rather than billing past
	// the release.
	pub(super) released: Option<Error>,
}

impl PlainState {
	/// The lowest frame an inflate job in flight still needs, or none.
	fn pinned(&self) -> usize {
		self.pins.iter().copied().min().unwrap_or(usize::MAX)
	}
}

impl Plain {
	pub(super) fn new(bill: cache::Extra) -> Self {
		Self {
			len: AtomicUsize::new(0),
			bill,
			state: Mutex::default(),
			receivers: Mutex::new(Ok(kio::WaiterList::new())),
		}
	}

	pub(super) fn receivers(&self) -> MutexGuard<'_, Result<kio::WaiterList>> {
		self.receivers.lock().unwrap_or_else(PoisonError::into_inner)
	}

	pub(super) fn lock(&self) -> MutexGuard<'_, PlainState> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Drop `state`'s decoder, which no frame needs any more.
	fn drop_decoder(&self, state: &mut PlainState) {
		if state.decoder.take().is_some() {
			self.bill.sub_state(flate::DECODER_HEAP);
		}
	}

	/// Inflated local frame `local`, or why it is not.
	pub(super) fn get(&self, local: usize) -> Result<Payload> {
		let state = self.lock();
		if let Some(err) = &state.released {
			return Err(err.clone());
		}
		let Some(at) = local.checked_sub(state.base) else {
			return Err(Error::Stream(StreamError::Evicted));
		};
		match state.frames.get(at) {
			Some(entry) => Ok(entry.frame.payload.clone()),
			None => Err(self.receivers().as_ref().err().cloned().unwrap_or(Error::Dropped)),
		}
	}

	/// Whether inflated frame `local` is held.
	pub(super) fn holds(&self, local: usize) -> bool {
		let state = self.lock();
		state.released.is_none() && (state.base..state.base + state.frames.len()).contains(&local)
	}

	/// Whether inflated frame `local` was shed, so no plain read can take it again.
	pub(super) fn shed_past(&self, local: usize) -> bool {
		let state = self.lock();
		state.released.is_none() && local < state.base
	}

	/// Push the inflated frames held in `local..end` into `prefetch`, returning how many.
	pub(super) fn fill(&self, prefetch: &mut Prefetch, local: usize, end: usize) -> usize {
		let state = self.lock();
		if state.released.is_some() {
			return 0;
		}
		// Shed since the caller checked it held `local`.
		let Some(start) = local
			.checked_sub(state.base)
			.filter(|start| *start < state.frames.len())
		else {
			return 0;
		};
		for entry in state.frames.range(start..).take(end.saturating_sub(local)) {
			prefetch.push(entry, false);
		}
		prefetch.len()
	}

	/// Shed the oldest inflated frames past [`MAX_CACHE_BYTES`], keeping the newest, once
	/// the frames a read asked for were taken out.
	pub(super) fn trim(&self) {
		let mut state = self.lock();
		while state.bytes > MAX_CACHE_BYTES && state.frames.len() > 1 {
			self.pop(&mut state);
		}
	}

	/// Inflated frame `local` as a ready source, if held.
	pub(super) fn source(&self, local: usize) -> Option<Source> {
		let state = self.lock();
		let entry = state.frames.get(local.checked_sub(state.base)?)?;
		let (header, source) = entry.read(false);
		Some(Source::Ready(header, source))
	}

	/// What holding an inflated frame costs: its payload, its slot, and its fields.
	pub(super) fn cost(entry: &Entry) -> u64 {
		let fields = entry.fields.as_ref().map_or(0, |fields| fields.heap());
		entry.frame.payload.len() as u64 + size_of::<Entry>() as u64 + fields
	}

	/// Shed the oldest inflated frame, returning what it cost.
	fn pop(&self, state: &mut PlainState) -> u64 {
		let bytes = state.frames.pop_front().map_or(0, |entry| Self::cost(&entry));
		state.base += 1;
		state.bytes -= bytes;
		self.bill.sub(bytes);
		bytes
	}

	/// Shed inflated frames from the front toward `debt`, freeing at most about `cap`, as
	/// [`GroupState::shed`] does, keeping the newest when `open`.
	pub(super) fn shed(&self, debt: u64, cap: u64, open: bool) -> u64 {
		let mut state = self.lock();
		let keep = usize::from(open);
		let mut freed = 0;
		while state.frames.len() > keep
			&& freed < cap
			&& state
				.frames
				.front()
				.is_some_and(|entry| Self::cost(entry) <= debt - freed)
		{
			freed += self.pop(&mut state);
		}
		// Each frame billed its slot, not the deque's spare room: free that too once empty.
		if state.frames.is_empty() {
			state.frames = VecDeque::new();
		}
		freed
	}

	/// Shed the oldest inflated frames a reader took, those ending at or below `read` on the
	/// group copy's pace scale, as [`GroupState::shed_taken`] does for the slices. Stops short of
	/// frame `held`, whose slice is still stored, and of every frame an inflate job in flight
	/// has yet to take. Returns the bytes freed.
	pub(super) fn shed_taken(&self, read: u64, held: usize) -> u64 {
		let mut state = self.lock();
		let mut freed = 0;
		while state.base < held.min(state.pinned())
			&& state
				.frames
				.front()
				.is_some_and(|entry| entry.end != 0 && entry.end <= read)
		{
			freed += self.pop(&mut state);
		}
		if state.frames.is_empty() {
			state.frames = VecDeque::new();
		}
		freed
	}

	/// Whether inflating failed on the group's content, rather than its release.
	pub(super) fn malformed(&self) -> bool {
		// Stopping the stream releases the copy, but no replacement can repair its content.
		self.receivers().is_err()
	}

	/// Drop the inflated copy, failing its readers with `err`, and return the bytes freed.
	pub(super) fn release(&self, err: Error) -> u64 {
		let mut state = self.lock();
		let freed = self.bill.size();
		state.decoder = None;
		state.frames = VecDeque::new();
		state.bytes = 0;
		state.released = Some(err);
		self.len.store(0, Ordering::Release);
		self.bill.clear();
		freed
	}
}

/// The stored slices a plain read of a compressed group inflates once the group's guard
/// is released.
pub(super) struct Inflate {
	pub(super) release: Arc<Release>,
	pub(super) plain: Arc<Plain>,
	// The group copy's reader progress, told when inflating lets a reclaim shed more slices.
	pub(super) pace: Arc<Pace>,
	// Local index of the first slice: the copy's inflated length when the read took them.
	pub(super) from: usize,
	// The first frame the read needs, pinned in `plain` until this job drops, so no shed of
	// the inflated copy passes it.
	pub(super) keep: usize,
	// Each stored slice, with its declared inflated size.
	pub(super) slices: Vec<Entry>,
	// Where the last frame the read takes ends on the pace scale, zero while it takes none.
	pub(super) taken: u64,
}

/// What a read inflated so far in this poll. One further past the inflated copy than
/// [`Self::LIMIT`] yields and goes on in the next.
#[derive(Clone, Copy, Default)]
pub(super) struct InflateBudget {
	// Narrow, so a cursor keeps it in its padding: at most the limit, or one frame.
	pub(super) spent: u32,
}

impl InflateBudget {
	/// What one poll inflates, unless a single frame is larger.
	pub(super) const LIMIT: u64 = frame::SEGMENT as u64;

	/// Spend `cost` if it fits, or if nothing was spent yet, so every poll makes progress.
	pub(super) fn spend(&mut self, cost: u64) -> bool {
		let total = cost.saturating_add(self.spent.into());
		let fits = self.spent == 0 || total <= Self::LIMIT;
		if fits {
			self.spent = total.try_into().unwrap_or(u32::MAX);
		}
		fits
	}
}

impl Inflate {
	/// One past the last frame this job inflates: at or below the frame its read wants while
	/// the inflated copy still catches up.
	pub(super) fn end(&self) -> usize {
		self.from + self.slices.len()
	}

	/// Whether the inflated copy reached [`Self::end`], or why it never will.
	pub(super) fn reached(&self) -> Result<()> {
		if let Some(err) = self.release.error.lock().as_ref() {
			return Err(err.clone());
		}
		let state = self.plain.lock();
		match &state.released {
			Some(err) => Err(err.clone()),
			None if state.base + state.frames.len() >= self.end() => Ok(()),
			None => Err(self.plain.receivers().as_ref().err().cloned().unwrap_or(Error::Dropped)),
		}
	}

	/// Inflate the slices, skipping any a concurrent reader already did, then read local
	/// frames back with [`Self::get`]. `meter` counts the bytes this read inflated.
	///
	/// Locks per frame, so a release waits on at most one frame's inflation. Call with no
	/// lock held, since settling the debt takes the track's.
	pub(super) fn run(&self, meter: &stats::Meter) {
		let advanced = self.inflate(meter);
		// Only once inflated, so a shed of what readers took never takes a slice still wanted.
		self.pace.took(self.taken);
		// Slices a raw reader took that a taken-frame shed kept for this copy may go now.
		self.pace.retake();
		// The inflated copy is shared by every copy of the group, the live edge's too.
		if advanced {
			self.pace.decoded();
		}
		// The inflated bytes are written like a producer's, so they pay the pool's debt the
		// same way: a finished track has no writer left to settle it.
		self.plain.bill.settle();
	}

	/// [`Self::run`] without settling the pool's debt, so the group's guard may be held.
	///
	/// The inflated copy keeps at most [`MAX_CACHE_BYTES`], shedding its oldest frames past
	/// that, but never one an inflate job in flight needs, this one's [`Self::keep`] on.
	/// Returns whether it inflated a frame.
	pub(super) fn inflate(&self, meter: &stats::Meter) -> bool {
		let mut advanced = false;
		for (index, slice) in (self.from..).zip(&self.slices) {
			let released = self.release.error.lock();
			if released.is_some() {
				break;
			}
			let mut state = self.plain.lock();
			if state.released.is_some() || self.plain.receivers().is_err() {
				break;
			}
			if state.base + state.frames.len() > index {
				continue;
			}
			let frame = usize::try_from(slice.inflated)
				.map_err(|_| Error::Stream(StreamError::FrameTooLarge))
				.and_then(|size| {
					let bill = &self.plain.bill;
					let decoder = state.decoder.get_or_insert_with(|| {
						bill.add_state(flate::DECODER_HEAP);
						flate::Decoder::new()
					});
					decoder.frame(&slice.frame.payload, size)
				});
			match frame {
				Ok(frame) => {
					meter.inflated(frame.len() as u64);
					let entry = Entry {
						owner: kio::Mutex::new(None),
						frame: Cached {
							payload: frame,
							..slice.frame.clone()
						},
						fields: slice.fields.clone(),
						inflated: 0,
						end: slice.end,
					};
					let cost = Plain::cost(&entry);
					self.plain.bill.add(cost);
					state.bytes += cost;
					state.frames.push_back(entry);
					advanced = true;
					while state.bytes > MAX_CACHE_BYTES && state.base < state.pinned().min(index) {
						self.plain.pop(&mut state);
					}
					let len = state.base + state.frames.len();
					self.plain.len.store(len, Ordering::Release);
					if state.fin == Some(len) {
						self.plain.drop_decoder(&mut state);
					}
				}
				Err(err) => {
					self.plain.drop_decoder(&mut state);
					let receivers = std::mem::replace(&mut *self.plain.receivers(), Err(err));
					drop(state);
					drop(released);
					if let Ok(mut receivers) = receivers {
						receivers.wake();
					}
					break;
				}
			}
		}
		advanced
	}

	/// Inflated local frame `local`, or why it is not.
	pub(super) fn get(&self, local: usize) -> Result<Payload> {
		let released = self.release.error.lock();
		if let Some(err) = released.as_ref() {
			return Err(err.clone());
		}
		self.plain.get(local)
	}
}

impl Drop for Inflate {
	fn drop(&mut self) {
		let held_back = {
			let mut state = self.plain.lock();
			if let Some(at) = state.pins.iter().position(|pin| *pin == self.keep) {
				state.pins.swap_remove(at);
			}
			// A reclaim that visited the copy meanwhile left the frames this job pinned, and with
			// the slices shed there is nothing else to list it for.
			state.base < state.pinned()
				&& state
					.frames
					.front()
					.is_some_and(|entry| entry.end != 0 && entry.end <= self.pace.read())
		};
		if held_back {
			self.pace.retake_inflated();
		}
	}
}

/// A frame resolved under the group's guard, by [`GroupState::poll_frame_source`].
pub(super) enum Source {
	/// Ready to hand out.
	Ready(frame::Header, frame::Source),
	/// A plain read of a compressed group: local frame `local` once `job` inflates it, or a
	/// later one does if `job` ends short of it.
	Inflate {
		job: Inflate,
		local: usize,
		timestamp: Timestamp,
		fields: Option<Arc<super::super::object::Fields>>,
	},
}
