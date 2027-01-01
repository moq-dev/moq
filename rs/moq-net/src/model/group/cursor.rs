use super::*;

/// The read cursor over a [`Producer`]'s shared state.
pub(super) struct Cursor {
	// Shared state with the producer, locked only for the edge, the adopted front, and a
	// compressed group's plain reads: committed frames come from the copy's log without it.
	pub(super) state: kio::Consumer<ChannelState>,

	// The index of the next frame to read.
	// NOTE: Cloned readers inherit this offset, but then run in parallel.
	pub(super) index: usize,

	// Exclusive cap on `index`, set by [`Consumer::with_range`]. Reads end cleanly at it.
	pub(super) end: Option<usize>,

	// A batch of completed frames drained ahead under one lock (whole-frame reads only).
	pub(super) prefetch: Prefetch,

	// Read a compressed group's stored slices rather than its inflated copy.
	pub(super) raw: bool,

	// Whether the last frame handed out to stream from this copy was still being written,
	// until a skip past it or a header read gives up its payload. Left uncommitted when the
	// copy fails, it is torn. A whole read
	// after it follows its commit, so it can leave this set.
	pub(super) partial: bool,

	// Why the last read that found nothing did.
	pub(super) stall: Stall,

	// Whether the group is compressed, so a plain read inflates under the state's lock.
	pub(super) compressed: bool,

	// What the read under way may still inflate, renewed with each one.
	pub(super) budget: InflateBudget,

	// Record prefetched reads without entering the group's state on every frame, through
	// the group's access stamp, and report the frames taken to its pace.
	pub(super) cache: Arc<cache::Track>,
	pub(super) alive: Arc<Alive>,
	// Where this cursor reads next, as its copy's pace sees it: frames below every cursor's
	// are shed first under memory pressure. Synced at each refill, so it trails `index` by at
	// most a batch it already holds.
	pub(super) reading: super::super::pace::Reading,
}

impl Clone for Cursor {
	fn clone(&self) -> Self {
		// A clone shares the channel and inherits `index`, but starts with an empty
		// prefetch: it re-reads its batch from the shared state, in parallel.
		Self {
			state: self.state.clone(),
			index: self.index,
			end: self.end,
			prefetch: Prefetch::default(),
			raw: self.raw,
			partial: self.partial,
			stall: Stall::Waiting,
			compressed: self.compressed,
			budget: InflateBudget::default(),
			cache: self.cache.clone(),
			alive: self.alive.clone(),
			reading: self.alive.pace.join(self.index),
		}
	}
}

impl Drop for Cursor {
	fn drop(&mut self) {
		self.alive.pace.leave(&self.reading);
	}
}

impl Cursor {
	/// Register with the copy's pace that this cursor reads frame `index` next.
	#[inline]
	pub(super) fn at(&self, index: usize) {
		self.alive.pace.at(&self.reading, index);
	}

	/// Forget how the last read ended, and renew what this one may inflate.
	pub(super) fn start_read(&mut self) {
		self.stall = Stall::Waiting;
		self.budget = InflateBudget::default();
	}

	/// Wake the task to read on, having spent the budget short of the frame it wants. Ready, with
	/// the budget renewed, only when the caller should read on now.
	pub(super) fn poll_yield(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.stall = Stall::Yielded;
		ready!(kio::coop::Budget::new(0).poll_yield(waiter));
		self.start_read();
		Poll::Ready(())
	}

	/// Whether this cursor still has unread content or may receive another frame.
	pub(super) fn expiry_pending(&self) -> bool {
		if self.capped() {
			return false;
		}

		let state = self.state.read();
		state.outcome.error().is_none() && state.outcome.frames().is_none_or(|fin| self.index < fin)
	}

	/// Content this cursor has neither returned nor already counted in a prefetch batch.
	pub(super) fn unread_content(&self) -> stats::Content {
		let prefetched = self.prefetch.buffered().0 as usize;
		let start = self.index.saturating_add(prefetched);
		let end = self.end.unwrap_or(usize::MAX);
		self.state.read().content_range(start, end)
	}

	/// Record a read without the group's lock, updating the eviction rank once per sampled tick.
	pub(super) fn refresh_if_stale(&self) {
		self.alive.access.refresh(self.cache.pool());
	}

	// A helper to automatically apply Dropped if the state is closed without an error.
	pub(super) fn poll<F, R>(&self, waiter: &kio::Waiter, f: F) -> Poll<Result<R>>
	where
		F: FnOnce(&kio::Ref<'_, ChannelState>) -> Poll<Result<R>>,
	{
		Poll::Ready(match ready!(self.state.poll(waiter, f)) {
			Ok(res) => res,
			// We try to clone abort just in case the function forgot to check for terminal state.
			Err(state) => Err(state.outcome.error().cloned().unwrap_or(Error::Dropped)),
		})
	}

	/// Whether the cursor has passed the `end_at` cap.
	pub(super) fn capped(&self) -> bool {
		self.end.is_some_and(|end| self.index >= end)
	}

	pub(super) fn start_at(&mut self, index: u64) {
		let index = usize::try_from(index).unwrap_or(usize::MAX);
		let index = index.max(self.state.read().offset);
		if index <= self.index {
			return;
		}
		self.index = index;
		self.at(index);
		// The batch was drained from below the new cursor, so it can't be reused.
		self.prefetch = Prefetch::default();
		self.partial = false;
	}

	pub(super) fn skip_to(&mut self, index: u64) {
		let index = usize::try_from(index).unwrap_or(usize::MAX);
		if index <= self.index {
			return;
		}
		self.index = index;
		self.at(index);
		self.prefetch = Prefetch::default();
		// The frame handed out partly is given up below the skip, so a failure tears nothing.
		self.partial = false;
	}

	pub(super) fn poll_next_frame<const HEADER: bool>(
		&mut self,
		waiter: &kio::Waiter,
		stats: &mut stats::Meter,
		expiry: Option<frame::Expiry>,
	) -> Poll<Result<Option<frame::Consumer>>> {
		if self.capped() {
			return Poll::Ready(Ok(None));
		}
		let end = self.end.unwrap_or(usize::MAX);

		// Hand out any frames a prior read_frame prefetched before touching the tail.
		// Their bytes were already counted at the batch fill, so the frame::Consumer
		// carries no meter.
		if let Some(frame) = self.prefetch.pop_cached() {
			self.refresh_if_stale();
			self.index += 1;
			self.partial = false;
			let tail = self.index.saturating_add(self.prefetch.buffered().0 as usize)..end;
			let info = frame::Info {
				size: frame.payload.len() as u64,
				timestamp: frame.timestamp,
			};
			let source = frame::Source::Complete(frame.payload);
			let header = frame::Header {
				info,
				fields: self.prefetch.take_fields(),
				inflated: self.prefetch.take_inflated(),
			};
			let frame = frame::Consumer::new(self.state.clone(), header, source);
			return Poll::Ready(Ok(Some(match expiry {
				Some(expiry) => frame.with_expiry(expiry.for_frame(tail, false)),
				None => frame,
			})));
		}

		let (index, raw) = (self.index, self.raw || HEADER);
		// A committed frame comes from the log without the lock, unless a plain read of a
		// compressed group has to inflate it under the lock.
		let committed = match !self.compressed || raw {
			true => {
				let sized = self.compressed || self.alive.meta;
				let log = self.alive.pace.log.read_from(index);
				(log.as_ref().and_then(|log| log.get(index))).map(|entry| (entry.end, entry.read(sized)))
			}
			false => None,
		};
		let (info, source) = match committed {
			Some((end, read)) => {
				self.alive.pace.took(end);
				self.refresh_if_stale();
				read
			}
			None => loop {
				let mut budget = self.budget;
				let source = self.poll(waiter, |state| state.poll_frame_source(index, raw, HEADER, &mut budget));
				self.budget = budget;
				match ready!(source)? {
					None => return Poll::Ready(Ok(None)),
					Some(Source::Ready(info, source)) => break (info, source),
					// Inflated with the group's guard released.
					Some(Source::Inflate {
						job,
						local,
						timestamp,
						fields,
					}) => {
						job.run(stats);
						if job.end() <= local {
							job.reached()?;
							ready!(self.poll_yield(waiter));
							continue;
						}
						let payload = job.get(local);
						job.plain.trim();
						let payload = payload?;
						let info = frame::Info {
							size: payload.len() as u64,
							timestamp,
						};
						let header = frame::Header {
							info,
							fields,
							inflated: None,
						};
						break (header, frame::Source::Complete(payload));
					}
				}
			},
		};

		self.index += 1;
		self.at(self.index);
		// A header reader has no in-flight payload to lose if this copy fails.
		self.partial = !HEADER && matches!(source, frame::Source::Partial(_));
		// A direct read (not prefetched): count the frame here; the frame::Consumer
		// counts its bytes per chunk as they're read out.
		stats.frames(1);
		let frame = frame::Consumer::new(self.state.clone(), info, source).with_meter(stats.clone());
		Poll::Ready(Ok(Some(match expiry {
			Some(expiry) => frame.with_expiry(expiry.for_frame(self.index..end, true)),
			None => frame,
		})))
	}

	/// The next complete frame's size and timestamp, as [`Self::poll_read_frame`] would return it,
	/// leaving the frame where it is: nothing is inflated, buffered, or counted as read.
	pub(super) fn poll_peek_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Info>>> {
		if self.capped() {
			return Poll::Ready(Ok(None));
		}
		if let Some(info) = self.prefetch.peek() {
			return Poll::Ready(Ok(Some(info)));
		}
		let (index, raw) = (self.index, self.raw);
		// Every frame below was handed out: a shed may take them.
		self.at(index);
		let stall = &mut self.stall;
		Poll::Ready(
			match ready!(self.state.poll(waiter, |state| {
				let peeked = state.peek_frame(index, raw)?;
				if peeked.is_some() {
					return Poll::Ready(Ok(peeked));
				}
				if state.partial.is_some() {
					*stall = Stall::Partial;
				}
				state.poll_terminal(index).map_ok(|()| None)
			})) {
				Ok(res) => res,
				Err(state) => Err(state.outcome.error().cloned().unwrap_or(Error::Dropped)),
			},
		)
	}

	/// Read the next complete frame, buffering at most `batch` frames with it included.
	pub(super) fn poll_read_frame<T>(
		&mut self,
		waiter: &kio::Waiter,
		batch: usize,
		stats: &mut stats::Meter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		if self.capped() {
			return Poll::Ready(Ok(None));
		}

		// Fast path: serve from the prefetched batch without locking or allocating a waker.
		if let Some(frame) = take(&mut self.prefetch) {
			self.refresh_if_stale();
			self.index += 1;
			return Poll::Ready(Ok(Some(frame)));
		}

		let index = self.index;
		// Never buffer past the cap: `end_at` can be raised later, and those frames must
		// come from the shared state then, not from a batch drained under the old cap.
		let frames = self.end.map_or(batch, |end| end.saturating_sub(index).min(batch));

		// Every frame below the batch was handed out: a shed may take them.
		self.at(index);
		// The batch is drained: refill it from the log without the lock, unless a plain
		// read of a compressed group has to inflate under it.
		if (!self.compressed || self.raw)
			&& self
				.prefetch
				.fill_log(&self.alive.pace, index, frames, self.compressed || self.alive.meta)
				> 0
		{
			// The batch is the reader's whatever the copy sheds, as `pace` counts it.
			self.at(index + self.prefetch.len());
			self.refresh_if_stale();
			let (frames, bytes) = self.prefetch.buffered();
			stats.frames(frames);
			stats.bytes(bytes);
			return Poll::Ready(Ok(take(&mut self.prefetch).inspect(|_| {
				self.index += 1;
			})));
		}

		// Nothing committed at `index` in the log: refill under a single lock, registering
		// the waiter if nothing is ready. Borrow the fields disjointly so the closure can fill.
		let raw = self.raw;
		loop {
			let (prefetch, budget, stall) = (&mut self.prefetch, &mut self.budget, &mut self.stall);
			let job = match ready!(self.state.poll(waiter, |state| {
				state.check_read(index, raw)?;
				// Frames committed since the log was read, or adopted below it. `fill` always
				// resets the batch, so an empty one leaves `len == 0` and the terminal checks
				// below resolve abort/fin/pending.
				let job = prefetch.fill(state, index, frames, raw, budget)?;
				if prefetch.len() > 0 || job.is_some() {
					// One stamp covers the whole batch: frames popped from the prefetch
					// don't re-stamp until the next refill, which `CAP` bounds.
					state.charge.refresh();
					return Poll::Ready(Ok(job));
				}
				// Nothing completed at `index`: an in-flight tail waits, otherwise resolve
				// the terminal state (whole-frame reads never stream the partial).
				if state.partial.is_some() {
					*stall = Stall::Partial;
				}
				state.poll_terminal(index).map_ok(|()| None)
			})) {
				Ok(job) => job?,
				Err(state) => return Poll::Ready(Err(state.outcome.error().cloned().unwrap_or(Error::Dropped))),
			};
			let Some(job) = job else {
				break;
			};
			// Inflated with the group's guard released. Only a group from frame 0 inflates.
			self.prefetch.inflate(&job, index, stats)?;
			if self.prefetch.len() > 0 {
				break;
			}
			job.reached()?;
			// Still behind `index`: the next poll inflates on.
			ready!(self.poll_yield(waiter));
		}

		self.at(index + self.prefetch.len());

		// A fresh batch was just filled (empty only on a clean end). Count the whole
		// batch once here, under no lock, so the drained pops that follow stay free.
		let (frames, bytes) = self.prefetch.buffered();
		stats.frames(frames);
		stats.bytes(bytes);

		Poll::Ready(Ok(take(&mut self.prefetch).inspect(|_| {
			self.index += 1;
		})))
	}
}
