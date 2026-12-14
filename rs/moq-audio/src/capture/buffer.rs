//! Preallocated handoff from the microphone callback to the async capture loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use moq_net::clock::Instant;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{CachingCons, CachingProd, HeapCons, HeapProd, HeapRb};
use tokio::sync::mpsc;

use super::{Samples, Select};

/// Roughly 80 ms at the common 10 ms callback cadence.
const DEPTH: usize = 8;

/// Process unusually large host buffers in fixed pieces rather than growing a
/// scratch allocation on the realtime thread.
const CHUNK_FRAMES: usize = 4096;

/// The relay polls so the callback never participates in a blocking wakeup.
const RELAY_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Drops are logged at most this often, so a sustained stall does not spam.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// Create a pool and its bounded filled-buffer queue for a device capturing
/// `stride` channels, of which `select` picks the delivered ones (all when `None`).
///
/// `aec` must be attached for the delivered channels.
pub(super) fn channel(
	stride: usize,
	select: Option<Select>,
	sample_rate: u32,
	#[cfg(all(feature = "capture", feature = "playback"))] aec: Option<crate::aec::Attachment>,
) -> (Writer, Reader) {
	let delivered = select.as_ref().map_or(stride, |select| select.channels() as usize);
	let samples = CHUNK_FRAMES * delivered;
	let (filled, pending) = HeapRb::<Filled>::new(DEPTH).split();
	let (tx, rx) = mpsc::channel(1);

	let mut recycle = Vec::with_capacity(DEPTH);
	let mut free = Vec::with_capacity(DEPTH);
	for slot in 0..DEPTH {
		let ring = Arc::new(HeapRb::new(1));
		let recycled = CachingCons::new(ring.clone());
		recycle.push(RecycleSlot { ring, recycled });
		free.push(Buffer {
			data: Vec::with_capacity(samples),
			slot,
		});
	}

	// Polling isolates Tokio's wakeup and linked-block allocations from the
	// callback, which only produces into a fixed lock-free SPSC ring.
	std::thread::Builder::new()
		.name("moq-audio-capture".into())
		.spawn(move || relay(pending, tx))
		.expect("failed to spawn audio capture handoff");

	let dropped = Arc::new(AtomicU64::new(0));
	let writer = Writer {
		filled,
		recycle,
		free,
		pending_gap: false,
		pending_samples: 0,
		lost: Gap::default(),
		dropped: dropped.clone(),
		stride,
		delivered,
		select,
		sample_rate,
		capture: Instant::now(),
		#[cfg(all(feature = "capture", feature = "playback"))]
		aec,
	};
	let reader = Reader {
		rx,
		dropped,
		unreported: 0,
		last_report: None,
	};

	(writer, reader)
}

/// Move filled buffers into Tokio without waking from the callback.
fn relay(mut pending: HeapCons<Filled>, tx: mpsc::Sender<Filled>) {
	loop {
		if let Some(filled) = pending.try_pop() {
			if tx.blocking_send(filled).is_err() {
				return;
			}
			continue;
		}

		if !pending.write_is_held() {
			return;
		}
		#[expect(
			clippy::disallowed_methods,
			reason = "the device thread runs outside any runtime, so it blocks on the host clock"
		)]
		std::thread::sleep(RELAY_POLL_INTERVAL);
	}
}

/// One callback allocation and the recycle slot that owns it.
struct Buffer {
	data: Vec<f32>,
	slot: usize,
}

/// One buffer submitted to the async capture pipeline.
struct Filled {
	data: Vec<f32>,
	gap: bool,
	dropped_samples: u64,
	captured: Instant,
	slot: usize,
	recycle: HeapProd<Vec<f32>>,
}

/// A dedicated SPSC return path for one pool allocation.
struct RecycleSlot {
	ring: Arc<HeapRb<Vec<f32>>>,
	recycled: HeapCons<Vec<f32>>,
}

/// Audio the device lost outside the callback, such as an overrun the host recovered from,
/// reported from its error callback so the next buffer carries a gap.
#[derive(Clone, Default)]
pub(super) struct Gap(Arc<AtomicBool>);

impl Gap {
	/// The device lost audio before its next callback.
	pub(super) fn mark(&self) {
		self.0.store(true, Ordering::Relaxed);
	}
}

/// The callback-owned half of the pool.
pub(super) struct Writer {
	filled: HeapProd<Filled>,
	recycle: Vec<RecycleSlot>,
	free: Vec<Buffer>,
	pending_gap: bool,
	pending_samples: u64,
	lost: Gap,
	dropped: Arc<AtomicU64>,
	/// Channels per device frame.
	stride: usize,
	/// Channels per delivered frame.
	delivered: usize,
	/// Picks the delivered channels out of each device frame, or `None` for all.
	select: Option<Select>,
	sample_rate: u32,
	/// Capture instant of the next chunk's first sample.
	capture: Instant,
	#[cfg(all(feature = "capture", feature = "playback"))]
	aec: Option<crate::aec::Attachment>,
}

impl Writer {
	/// The handle the stream's error callback marks lost audio through.
	pub(super) fn gap(&self) -> Gap {
		self.lost.clone()
	}

	/// Copy native `f32` samples into preallocated buffers.
	///
	/// `captured` is the instant of `input`'s first sample. Each chunk keeps its
	/// own, so a split callback does not stamp every piece at the first one.
	pub(super) fn write_f32(&mut self, input: &[f32], captured: Instant) {
		self.capture = captured;
		self.write(input, |sample| sample);
	}

	/// Convert native signed samples into preallocated buffers.
	pub(super) fn write_i16(&mut self, input: &[i16], captured: Instant) {
		self.capture = captured;
		self.write(input, |sample| sample as f32 / 32768.0);
	}

	/// Convert native 32-bit signed samples, as multichannel interfaces often
	/// capture, into preallocated buffers.
	pub(super) fn write_i32(&mut self, input: &[i32], captured: Instant) {
		self.capture = captured;
		self.write(input, |sample| sample as f32 / 2_147_483_648.0);
	}

	/// Convert native unsigned samples into preallocated buffers.
	pub(super) fn write_u16(&mut self, input: &[u16], captured: Instant) {
		self.capture = captured;
		self.write(input, |sample| (sample as f32 - 32768.0) / 32768.0);
	}

	/// Convert and submit one host callback without touching the allocator.
	fn write<T: Copy>(&mut self, input: &[T], convert: impl Fn(T) -> f32) {
		if self.lost.0.swap(false, Ordering::Relaxed) {
			self.pending_gap = true;
			#[cfg(all(feature = "capture", feature = "playback"))]
			if let Some(aec) = &self.aec {
				aec.mark_discontinuous();
			}
		}
		let chunk_samples = CHUNK_FRAMES * self.stride;
		let complete = input.len() - input.len() % self.stride;

		for input in input[..complete].chunks(chunk_samples) {
			let frames = input.len() / self.stride;
			#[cfg_attr(
				not(all(feature = "capture", feature = "playback")),
				expect(unused_mut, reason = "only echo cancellation back-dates a chunk")
			)]
			let mut captured = self.capture;
			self.advance_capture(frames);
			let Some(mut output) = self.take() else {
				self.drop_one(frames);
				continue;
			};

			debug_assert!(output.data.capacity() >= frames * self.delivered);
			match &self.select {
				Some(select) => select.extend(input, &convert, &mut output.data),
				None => output.data.extend(input.iter().copied().map(&convert)),
			}

			#[cfg(all(feature = "capture", feature = "playback"))]
			if let Some(aec) = &self.aec {
				// The canceller hands back audio it held from earlier chunks, so the buffer opens
				// that much before this chunk did. Stamping it at the chunk would let audio
				// captured while muted pass the mute check right after an unmute.
				let delay = aec.process(&mut output.data);
				let delay = delay.checked_div(self.delivered).unwrap_or(0);
				captured = captured.checked_sub(self.span(delay)).unwrap_or(captured);
			}

			let recycle = CachingProd::new(self.recycle[output.slot].ring.clone());
			let filled = Filled {
				data: output.data,
				gap: self.pending_gap,
				dropped_samples: self.pending_samples,
				captured,
				slot: output.slot,
				recycle,
			};

			match self.filled.try_push(filled) {
				Ok(()) => {
					self.pending_gap = false;
					self.pending_samples = 0;
				}
				Err(filled) => {
					self.restore(filled);
					if !self.filled.read_is_held() {
						return;
					}
					self.drop_one(frames);
				}
			}
		}

		// A partial frame holds no whole sample instant, but it still breaks continuity.
		if complete != input.len() {
			self.pending_gap = true;
			#[cfg(all(feature = "capture", feature = "playback"))]
			if let Some(aec) = &self.aec {
				aec.mark_discontinuous();
			}
		}
	}

	/// Take an empty buffer without waiting for the async reader.
	fn take(&mut self) -> Option<Buffer> {
		self.reclaim();
		let mut output = self.free.pop()?;
		output.data.clear();
		Some(output)
	}

	/// Recover buffers whose downstream borrower has released them.
	fn reclaim(&mut self) {
		for (slot, recycle) in self.recycle.iter_mut().enumerate() {
			if recycle.recycled.write_is_held() {
				continue;
			}
			if let Some(mut data) = recycle.recycled.try_pop() {
				data.clear();
				self.free.push(Buffer { data, slot });
			}
		}
	}

	/// Put a failed submission directly back in the callback-owned pool.
	fn restore(&mut self, filled: Filled) {
		let Filled {
			mut data,
			slot,
			recycle,
			..
		} = filled;
		drop(recycle);
		data.clear();
		self.free.push(Buffer { data, slot });
	}

	/// Move the next chunk's capture instant forward by `frames`.
	fn advance_capture(&mut self, frames: usize) {
		if let Some(next) = self.capture.checked_add(self.span(frames)) {
			self.capture = next;
		}
	}

	/// How long `frames` frames last.
	fn span(&self, frames: usize) -> Duration {
		if self.sample_rate == 0 {
			return Duration::ZERO;
		}
		let micros = (frames as u128).saturating_mul(1_000_000) / u128::from(self.sample_rate);
		Duration::from_micros(u64::try_from(micros).unwrap_or(u64::MAX))
	}

	/// Count `frames` lost before the next submitted buffer, in delivered samples.
	fn drop_one(&mut self, frames: usize) {
		let samples = (frames as u64).saturating_mul(self.delivered as u64);
		self.pending_samples = self.pending_samples.saturating_add(samples);
		self.pending_gap = true;
		#[cfg(all(feature = "capture", feature = "playback"))]
		if let Some(aec) = &self.aec {
			aec.mark_discontinuous();
		}
		self.dropped.fetch_add(1, Ordering::Relaxed);
	}
}

/// The async half of the pool.
pub(super) struct Reader {
	rx: mpsc::Receiver<Filled>,
	dropped: Arc<AtomicU64>,
	unreported: u64,
	last_report: Option<Instant>,
}

impl Reader {
	/// Await one filled buffer and arrange to recycle it when the samples leave
	/// the capture pipeline.
	pub(super) async fn recv(&mut self) -> Option<Samples> {
		let filled = self.rx.recv().await?;
		self.observe();
		Some(Samples::pooled(
			filled.data,
			filled.gap,
			filled.dropped_samples,
			filled.captured,
			filled.recycle,
		))
	}

	/// Fold callback drops into a throttled log.
	fn observe(&mut self) {
		let dropped = self.dropped.swap(0, Ordering::Relaxed);
		if dropped == 0 {
			return;
		}
		self.unreported += dropped;

		let now = Instant::now();
		if self
			.last_report
			.is_none_or(|last| now.duration_since(last) >= REPORT_INTERVAL)
		{
			tracing::warn!(
				dropped = self.unreported,
				capacity = DEPTH,
				"dropped audio capture buffers"
			);
			self.last_report = Some(now);
			self.unreported = 0;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::mpsc::sync_channel;

	use super::*;
	use crate::allocation::activity;

	fn create(channels: usize) -> (Writer, Reader) {
		channel(
			channels,
			None,
			48_000,
			#[cfg(all(feature = "capture", feature = "playback"))]
			None,
		)
	}

	#[cfg(all(feature = "capture", feature = "playback"))]
	fn create_with_aec(channels: usize) -> (Writer, Reader, crate::aec::Control) {
		let aec = crate::aec::Control::new(
			Arc::new(crate::playback::Shared::default()),
			crate::aec::Config::default(),
		)
		.unwrap();
		let attachment = aec.attach(48_000, channels as u32).unwrap();
		let (writer, reader) = channel(channels, None, 48_000, Some(attachment));
		(writer, reader, aec)
	}

	#[test]
	fn every_sample_format_uses_the_preallocated_pool() {
		let (mut writer, _reader) = create(2);
		let f32s = vec![0.25f32; 960 * 2];
		let i16s = vec![8192i16; 960 * 2];
		let i32s = vec![1 << 29; 960 * 2];
		let u16s = vec![40960u16; 960 * 2];

		assert_eq!(activity(|| writer.write_f32(&f32s, Instant::now())), 0);
		assert_eq!(activity(|| writer.write_i16(&i16s, Instant::now())), 0);
		assert_eq!(activity(|| writer.write_i32(&i32s, Instant::now())), 0);
		assert_eq!(activity(|| writer.write_u16(&u16s, Instant::now())), 0);
	}

	#[tokio::test]
	async fn sustained_handoff_never_allocates_on_the_writer() {
		let (mut writer, mut reader) = create(1);
		let input = vec![0.25f32; 480];

		for _ in 0..128 {
			assert_eq!(activity(|| writer.write_f32(&input, Instant::now())), 0);
			drop(reader.recv().await.unwrap());
		}
	}

	#[test]
	fn stalled_reader_never_blocks_or_allocates_on_the_writer() {
		let (mut writer, _reader) = create(1);
		let input = vec![0.25f32; 480];
		let (done, wait) = sync_channel(1);
		let thread = std::thread::spawn(move || {
			let activity = activity(|| {
				for _ in 0..DEPTH * 4 {
					writer.write_f32(&input, Instant::now());
				}
			});
			done.send(activity).unwrap();
		});

		assert_eq!(wait.recv_timeout(Duration::from_secs(1)).unwrap(), 0);
		thread.join().unwrap();
	}

	#[tokio::test]
	async fn recycles_buffers_after_the_pipeline_releases_them() {
		let (mut writer, mut reader) = create(1);
		let input = vec![0.5; 480];

		writer.write_f32(&input, Instant::now());
		let released = reader.recv().await.unwrap();
		let address = released.data.as_ptr();
		drop(released);

		writer.write_f32(&input, Instant::now());
		let reused = reader.recv().await.unwrap();
		assert_eq!(reused.data.as_ptr(), address);
	}

	#[tokio::test]
	async fn overflow_marks_the_first_recovery_buffer_as_a_gap() {
		let (mut writer, mut reader) = create(1);
		let backlog = vec![0.5; 480];

		for _ in 0..DEPTH {
			writer.write_f32(&backlog, Instant::now());
		}
		writer.write_f32(&[0.75; 480], Instant::now());

		let first = reader.recv().await.unwrap();
		assert!(!first.gap);
		assert_eq!(first.data[0], 0.5);
		drop(first);
		writer.write_f32(&[1.0; 480], Instant::now());

		for _ in 1..DEPTH {
			let backlog = reader.recv().await.unwrap();
			assert!(!backlog.gap);
			assert_eq!(backlog.data[0], 0.5);
		}
		let recovered = reader.recv().await.unwrap();
		assert!(recovered.gap);
		assert_eq!(recovered.data[0], 1.0);
	}

	#[cfg(all(feature = "capture", feature = "playback"))]
	#[tokio::test]
	async fn overflow_discards_partial_aec_frames() {
		let (mut writer, mut reader, aec) = create_with_aec(1);

		writer.write_f32(&[0.5; 512], Instant::now());
		for _ in 1..DEPTH {
			writer.write_f32(&[0.5; 480], Instant::now());
		}
		assert_eq!(aec.pending_samples(), 32);

		writer.write_f32(&[0.75; 512], Instant::now());
		drop(reader.recv().await.unwrap());
		writer.write_f32(&[1.0; 448], Instant::now());

		assert_eq!(
			aec.pending_samples(),
			448,
			"samples buffered before overflow leaked into the recovery callback"
		);
	}

	/// A selecting writer delivers only its inputs and counts a dropped callback in
	/// delivered samples, so the gap stays frame-aligned downstream.
	#[tokio::test]
	async fn selection_delivers_and_counts_drops_in_delivered_samples() {
		let select = Select::new(4, &crate::capture::Inputs::stereo(3, 1)).unwrap();
		let (mut writer, mut reader) = channel(
			4,
			Some(select),
			48_000,
			#[cfg(all(feature = "capture", feature = "playback"))]
			None,
		);
		let frames: Vec<f32> = (0..480 * 4).map(|sample| sample as f32).collect();

		assert_eq!(activity(|| writer.write_f32(&frames, Instant::now())), 0);
		for _ in 1..DEPTH {
			writer.write_f32(&frames, Instant::now());
		}
		// The queue is full, so these 480 frames are lost.
		writer.write_f32(&frames, Instant::now());

		let first = reader.recv().await.unwrap();
		assert_eq!(first.data.len(), 480 * 2);
		assert_eq!(&first.data[..4], [3.0, 1.0, 7.0, 5.0]);
		drop(first);
		writer.write_f32(&frames, Instant::now());
		for _ in 1..DEPTH {
			drop(reader.recv().await.unwrap());
		}
		let recovered = reader.recv().await.unwrap();
		assert!(recovered.gap);
		assert_eq!(recovered.dropped_samples, 480 * 2);
	}

	/// The canceller holds back a partial 10 ms frame and hands it out with the next callback, so
	/// that buffer opens with audio captured before the callback's own first sample.
	#[cfg(all(feature = "capture", feature = "playback"))]
	#[tokio::test]
	async fn aec_stamps_each_buffer_at_the_audio_it_hands_back() {
		let (mut writer, mut reader, aec) = create_with_aec(1);
		let start = Instant::now();

		// 512 frames: one 480-frame processing frame comes back, 32 are held.
		writer.write_f32(&[0.5; 512], start);
		assert_eq!(aec.pending_samples(), 32);
		let first = reader.recv().await.unwrap();

		// The next callback starts at frame 512, but its buffer opens with frame 480.
		let next = start.saturating_add(Duration::from_micros(10_666));
		writer.write_f32(&[0.5; 480], next);
		let second = reader.recv().await.unwrap();

		assert_eq!(second.captured, start.saturating_add(Duration::from_millis(10)));
		assert_eq!(
			first.captured.saturating_add(Duration::from_micros(10_666)),
			second.captured,
			"the stamps leave a hole or overlap between buffers"
		);
	}

	#[test]
	fn oversized_callbacks_are_chunked_without_allocating() {
		let (mut writer, _reader) = create(2);
		let input = vec![0.25f32; (CHUNK_FRAMES * 2) + 960];

		assert_eq!(activity(|| writer.write_f32(&input, Instant::now())), 0);
	}

	/// A callback larger than one pool buffer is several reads. Each read's first
	/// sample is later than the callback's, by the samples already handed off.
	#[tokio::test]
	async fn chunked_callbacks_stamp_each_piece_at_its_first_sample() {
		let (mut writer, mut reader) = create(2);
		let captured = Instant::now();
		let frames = CHUNK_FRAMES * 2 + 2;
		let input = vec![0.25f32; frames * 2];
		writer.write_f32(&input, captured);

		let step = Duration::from_micros(1_000_000 * CHUNK_FRAMES as u64 / 48_000);
		for index in 0..3 {
			let samples = reader.recv().await.unwrap();
			assert_eq!(samples.captured, captured.saturating_add(step * (index as u32)));
		}
	}
}
