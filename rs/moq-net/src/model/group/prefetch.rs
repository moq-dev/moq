use super::{Entry, GroupState, Inflate, MAX_CACHE_BYTES, Pace};
use crate::frame::{self, Cached, Payload};
use crate::model::object::Fields;
use crate::{Error, Result, StreamError, stats};
use bytes::Bytes;
use std::mem::MaybeUninit;
use std::sync::Arc;

/// A small batch of completed frames, drained from the shared group state under one
/// lock and then handed out without re-locking.
///
/// Each [`super::Consumer::poll_read_frame`] otherwise takes the group mutex and allocates a
/// waker just to clone one `Bytes`; draining a batch amortizes both across `CAP`
/// frames. Storage is uninitialized and allocated by the first non-empty fill, so a
/// consumer that never reads whole frames, or drains through a higher-level buffer,
/// pays nothing. Inline storage would triple the size of every [`super::Consumer`], which
/// moves by value through each layer that hands out a group.
///
/// The frame buffer's allocation also holds its cursor and optional metadata pointers,
/// keeping an empty prefetch to one pointer without another allocation on the first fill.
/// Slots hold the public [`frame::Frame`], with a segmented payload set aside in `chains`,
/// so a whole read of a small frame moves it out of its slot as it did before segments.
#[derive(Default)]
pub(super) struct Prefetch {
	batch: Option<Box<Batch>>,
}

struct Batch {
	// Initialized, not-yet-taken frames are `frames[pos..len]`; the rest are uninitialized.
	// A slot whose frame is in `chains` holds an empty payload.
	frames: [MaybeUninit<frame::Frame>; Prefetch::CAP],
	// Segmented payloads for `frames`, allocated by the first batch that carries one.
	chains: Option<Box<[Option<frame::Chain>; Prefetch::CAP]>>,
	// Relay metadata for `frames`, allocated by the first batch that carries any.
	fields: Option<Box<[Option<Arc<Fields>>; Prefetch::CAP]>>,
	// Inflated sizes for `frames`, filled only by a batch of a compressed group's stored slices.
	inflated: Option<Box<[u64; Prefetch::CAP]>>,
	pos: usize,
	len: usize,
}

impl Prefetch {
	/// The maximum number of frames buffered at once.
	pub(super) const CAP: usize = 8;

	/// The inflated size of the stored slice [`Self::pop`] just returned.
	pub(super) fn take_inflated(&self) -> Option<u64> {
		let batch = self.batch.as_ref()?;
		batch.inflated.as_ref()?.get(batch.pos.checked_sub(1)?).copied()
	}

	/// Take the next buffered frame whole, copying a segmented payload into one buffer.
	// Every small-frame read comes through here, so the chain copy stays out of line:
	// with it inline, this measured ~30 more instructions a frame on `group_read_frames`.
	#[inline(always)]
	pub(super) fn pop(&mut self) -> Option<frame::Frame> {
		let mut frame = self.take()?;
		if self.batch.as_ref().is_some_and(|batch| batch.chains.is_some()) {
			self.join_chain(&mut frame);
		}
		Some(frame)
	}

	#[cold]
	#[inline(never)]
	fn join_chain(&mut self, frame: &mut frame::Frame) {
		if let Some(chain) = self.take_chain() {
			frame.payload = chain.concat();
		}
	}

	/// Take the next buffered frame as stored, keeping a segmented payload in segments.
	pub(super) fn pop_cached(&mut self) -> Option<Cached> {
		let frame = self.take()?;
		Some(Cached {
			timestamp: frame.timestamp,
			payload: self.take_chain().map_or(Payload::Whole(frame.payload), Payload::Chain),
			created: frame.created,
		})
	}

	#[inline]
	fn take(&mut self) -> Option<frame::Frame> {
		let batch = self.batch.as_mut()?;
		if batch.pos == batch.len {
			return None;
		}
		// SAFETY: `pos < len`, so this slot was written by `push` and not yet taken.
		let frame = unsafe { batch.frames[batch.pos].assume_init_read() };
		batch.pos += 1;
		Some(frame)
	}

	/// The segmented payload of the frame [`Self::take`] just returned.
	#[inline]
	fn take_chain(&mut self) -> Option<frame::Chain> {
		let batch = self.batch.as_mut()?;
		batch.chains.as_mut()?.get_mut(batch.pos.checked_sub(1)?)?.take()
	}

	/// The relay metadata of the frame [`Self::pop`] just returned.
	pub(super) fn take_fields(&mut self) -> Option<Arc<Fields>> {
		let batch = self.batch.as_mut()?;
		batch.fields.as_mut()?.get_mut(batch.pos.checked_sub(1)?)?.take()
	}

	/// Empty a drained batch (`pop` returned `None`) for a refill, which keeps inflated
	/// sizes beside its frames when it reads a compressed group's stored slices.
	fn reset(&mut self, inflated: bool) {
		let Some(batch) = &mut self.batch else {
			return;
		};
		debug_assert_eq!(batch.pos, batch.len, "a refill of a non-empty batch would leak frames");
		batch.pos = 0;
		batch.len = 0;
		if !inflated {
			batch.inflated = None;
		}
	}

	/// The number of frames filled, including any already taken.
	pub(super) fn len(&self) -> usize {
		self.batch.as_ref().map_or(0, |batch| batch.len)
	}

	/// Whether every buffered frame was taken.
	pub(super) fn is_drained(&self) -> bool {
		self.batch.as_ref().is_none_or(|batch| batch.pos == batch.len)
	}

	/// Buffer `entry` at the end of the batch, with its inflated size if `inflated`,
	/// returning where it ends on the group's pace scale.
	pub(super) fn push(&mut self, entry: &Entry, inflated: bool) -> u64 {
		let batch = self.batch.get_or_insert_with(|| {
			Box::new(Batch {
				frames: [const { MaybeUninit::uninit() }; Self::CAP],
				chains: None,
				fields: None,
				inflated: None,
				pos: 0,
				len: 0,
			})
		});
		let at = batch.len;
		let payload = match (&entry.frame.payload, &mut batch.chains) {
			(Payload::Whole(bytes), Some(slots)) => {
				slots[at] = None;
				bytes.clone()
			}
			(Payload::Whole(bytes), None) => bytes.clone(),
			(Payload::Chain(chain), slots) => {
				slots.get_or_insert_default()[at] = Some(chain.clone());
				Bytes::new()
			}
		};
		batch.frames[at].write(frame::Frame {
			timestamp: entry.frame.timestamp,
			payload,
			created: entry.frame.created,
		});
		// Plain frames never allocate the metadata table.
		match (&entry.fields, &mut batch.fields) {
			(Some(fields), slots) => slots.get_or_insert_default()[at] = Some(fields.clone()),
			(None, Some(slots)) => slots[at] = None,
			(None, None) => {}
		}
		if inflated {
			batch.inflated.get_or_insert_default()[at] = entry.inflated;
		}
		batch.len += 1;
		entry.end
	}

	/// Refill with up to `budget` of the completed frames from `index` on, under the
	/// group's guard.
	///
	/// A compressed group fills its stored slices, with `raw` their inflated sizes beside
	/// them, and otherwise returns the job [`Self::inflate`] runs once the guard is released.
	pub(super) fn fill(
		&mut self,
		state: &GroupState,
		index: usize,
		budget: usize,
		raw: bool,
	) -> Result<Option<Inflate>> {
		let sized = state.sized();
		self.reset(sized && (raw || state.meta));
		let end = index.saturating_add(budget.min(Self::CAP));
		// Below the stored slices, a plain read takes the inflated copy's frames as they are.
		if index < state.held()
			&& let Some(plain) = state.plain(raw)
		{
			return match plain.fill(self, index, end.min(state.held())) {
				0 => Err(Error::Stream(StreamError::Evicted)),
				_ => Ok(None),
			};
		}
		// A plain read of a compressed group takes at most one tail's worth of inflated
		// bytes, which the inflated copy holds until the batch takes them out.
		let mut inflated = 0u64;
		let count = state
			.entries(index, end)
			.enumerate()
			.take_while(|(at, entry)| {
				inflated = inflated.saturating_add(entry.inflated);
				*at == 0 || raw || state.meta || inflated <= MAX_CACHE_BYTES
			})
			.count();
		// Taken before any slot is written, so a refusal leaves the batch empty.
		let job = match &state.flate {
			Some(flate) if !raw && count > 0 => Some(state.inflate(flate, index, index + count - 1)?),
			_ => None,
		};
		let mut end = 0;
		for entry in state.entries(index, index + count) {
			end = self.push(entry, sized && (raw || state.meta));
		}
		// The batch is the reader's whatever the group sheds, so it counts as taken.
		state.pace.took(end);
		Ok(job)
	}

	/// Refill with up to `budget` of the completed frames from `index` on, reading the
	/// log without the group's guard, and return how many. A plain read of a `compressed`
	/// group inflates under the guard instead, through [`Self::fill`].
	///
	/// The batch is the reader's whatever the group sheds, so it reports it taken to `pace`.
	pub(super) fn fill_log(
		&mut self,
		log: &mut kio::log::Reader<Entry>,
		pace: &Pace,
		index: usize,
		budget: usize,
		compressed: bool,
	) -> usize {
		self.reset(compressed);
		let mut read = log.read();
		let mut end = 0;
		for index in (index as u64..=u64::MAX).take(budget.min(Self::CAP)) {
			// Evicted or not yet committed: the guard resolves which.
			let Ok(Some(entry)) = read.get(index) else {
				break;
			};
			end = self.push(entry, compressed);
		}
		pace.took(end);
		self.len()
	}

	/// Replace a filled batch's stored slices, from local frame `local`, with their inflated
	/// frames. A frame that fails to inflate ends the batch, failing it if first.
	pub(super) fn inflate(&mut self, job: &Inflate, local: usize, meter: &stats::Meter) -> Result<()> {
		job.run(meter);
		let Some(batch) = &mut self.batch else {
			return Ok(());
		};
		for i in batch.pos..batch.len {
			match job.get(local + i) {
				Ok(payload) => {
					// SAFETY: slots in `pos..len` are initialized (written by `push`, not yet popped).
					let slot = unsafe { batch.frames[i].assume_init_mut() };
					// A frame inflated past one segment stays in segments, as `push` keeps one.
					slot.payload = match (payload, &mut batch.chains) {
						(Payload::Whole(bytes), Some(chains)) => {
							chains[i] = None;
							bytes
						}
						(Payload::Whole(bytes), None) => bytes,
						(Payload::Chain(chain), chains) => {
							chains.get_or_insert_default()[i] = Some(chain);
							Bytes::new()
						}
					};
				}
				Err(err) => {
					for slot in &mut batch.frames[i..batch.len] {
						// SAFETY: as above, and `len` drops below them right after.
						unsafe { slot.assume_init_drop() };
					}
					batch.len = i;
					job.plain.trim();
					return if i == batch.pos { Err(err) } else { Ok(()) };
				}
			}
		}
		// Taken out, so the inflated copy may shed them past its tail.
		job.plain.trim();
		Ok(())
	}

	/// `(frame count, total payload bytes)` of the buffered, not-yet-taken frames.
	/// Read once per fill to bump the egress payload counters for the whole batch.
	pub(super) fn buffered(&self) -> (u64, u64) {
		let mut bytes = 0u64;
		let Some(batch) = &self.batch else {
			return (0, 0);
		};
		for slot in &batch.frames[batch.pos..batch.len] {
			// SAFETY: slots in `pos..len` are initialized (written by `push`, not yet popped).
			bytes += unsafe { slot.assume_init_ref() }.payload.len() as u64;
		}
		if let Some(chains) = &batch.chains {
			bytes += chains[batch.pos..batch.len]
				.iter()
				.flatten()
				.map(|chain| chain.len() as u64)
				.sum::<u64>();
		}
		((batch.len - batch.pos) as u64, bytes)
	}
}

impl Drop for Batch {
	fn drop(&mut self) {
		for slot in &mut self.frames[self.pos..self.len] {
			// SAFETY: slots in `pos..len` are initialized and were never taken.
			unsafe { slot.assume_init_drop() };
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::model::flate;
	use crate::{Timestamp, cache, track};

	#[test]
	fn drop_with_partial_batch() {
		let mut prefetch = Prefetch::default();
		let owner = Arc::<[u8]>::from(&b"frame"[..]);
		for _ in 0..2 {
			let payload = Bytes::from_owner(owner.clone());
			let entry = Entry::plain(frame::Frame::new(Timestamp::ZERO, payload).into(), 0);
			prefetch.push(&entry, false);
		}
		assert_eq!(prefetch.buffered(), (2, 10));

		let first = prefetch.pop().unwrap();
		assert_eq!(prefetch.buffered(), (1, 5));
		assert_eq!(Arc::strong_count(&owner), 3);
		drop(prefetch);
		assert_eq!(Arc::strong_count(&owner), 2);
		assert_eq!(first.payload.as_ref(), b"frame");
		drop(first);
		assert_eq!(Arc::strong_count(&owner), 1);
	}

	#[kio::test]
	async fn inflation_failure_truncates_the_batch() {
		let mut group = super::super::Producer::new(
			0u64.into(),
			track::Info::default().with_compression(track::Compression::Deflate),
			cache::Track::new(
				cache::Pool::unbounded(),
				Default::default(),
				Default::default(),
				kio::Weak::new(),
			),
		);
		let mut encoder = flate::Encoder::new();
		for (payload, declared) in [(b"first", 5), (b"wrong", 6), (b"third", 5)] {
			let slice = encoder.frame(payload);
			let header = frame::Header {
				info: frame::Info {
					size: slice.len() as u64,
					timestamp: Timestamp::unscaled(0),
				},
				fields: None,
				inflated: Some(declared),
			};
			let mut frame = group.create_object(header).unwrap();
			frame.write(slice).unwrap();
			group = frame.finish().unwrap();
		}
		let group = group.finish().unwrap();

		let mut prefetch = Prefetch::default();
		let job = {
			let state = group.handle.state.read();
			prefetch.fill(&state, 0, Prefetch::CAP, false).unwrap().unwrap()
		};
		assert_eq!(prefetch.buffered().0, 3);
		prefetch.inflate(&job, 0, &stats::Meter::default()).unwrap();
		assert_eq!(prefetch.buffered(), (1, 5));
		assert_eq!(prefetch.pop().unwrap().payload.as_ref(), b"first");
		assert!(prefetch.pop().is_none());
	}
}
