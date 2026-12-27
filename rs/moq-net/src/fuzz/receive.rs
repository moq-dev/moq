//! Bench hooks into the receive paths of frames and groups.

use super::*;

/// Frames arriving on concurrent group streams, as the frame bench times them: one
/// frame per stream, read a chunk per stream per poll turn so the streams interleave
/// the way a session's do.
///
/// `budget` is what the session may allocate up front, so `Some(usize::MAX)` allocates
/// every declared size when the first byte lands and `Some(0)` grows every buffer with
/// the bytes received.
pub struct FrameRecv {
	streams: Vec<Option<Stream>>,
	chunk: usize,
	// Keeps the groups' track alive.
	_track: track::Producer,
	_broadcast: broadcast::Producer,
}

impl FrameRecv {
	/// `streams` frames of `size` bytes, delivered `chunk` bytes at a time.
	/// `None` gives the session's default budget.
	pub fn new(streams: usize, size: usize, chunk: usize, budget: Option<usize>) -> Self {
		// Unbounded, so eviction never aborts a group mid-frame.
		let mut info = broadcast::Info::new();
		info.pool = cache::Pool::unbounded();
		info.frames = budget.map(frame::Budget::new).unwrap_or_default();
		let broadcast = info.produce();
		let track = broadcast
			.create_track(
				"frames",
				crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
			)
			.unwrap();
		let payload = bytes::Bytes::from(vec![0u8; size]);

		let streams = (0..streams)
			.map(|_| {
				let group = track.append_next().unwrap();
				// Each group starts at its own key, so the starts increase.
				let info = frame::Info {
					size: size as u64,
					timestamp: crate::Timestamp::from_millis(group.start).unwrap(),
				};
				let frame = group.create_frame(info).unwrap();
				let stream = Chunks {
					payload: payload.clone(),
					chunk,
					ready: true,
				};
				Some(Stream {
					reader: coding::Reader::new(crate::transport::poll::Buffered::new(stream), lite::Version::Lite05),
					frame,
					readers: Vec::new(),
				})
			})
			.collect();

		Self {
			streams,
			chunk,
			_track: track,
			_broadcast: broadcast,
		}
	}

	/// Add `readers` subscribers to each stream, reading its frame after every chunk it
	/// receives.
	pub fn with_readers(mut self, readers: usize) -> Self {
		for stream in self.streams.iter_mut().flatten() {
			let size = stream.frame.size as usize;
			// A read ends at the bytes published or its segment's end, whichever is first.
			let reads = size.div_ceil(self.chunk) + size.div_ceil(frame::SEGMENT);
			stream.readers = (0..readers)
				.map(|_| FrameRead {
					group: stream.frame.group().consume(),
					frame: None,
					held: Vec::with_capacity(reads),
				})
				.collect();
		}
		self
	}

	/// Receive every frame, round-robin a chunk at a time, then drop them. Returns the
	/// chunks the readers read.
	pub fn run(mut self) -> usize {
		let waiter = &kio::Waiter::noop();
		let mut open = self.streams.len();
		let mut reads = 0;
		while open > 0 {
			for slot in &mut self.streams {
				let Some(stream) = slot else { continue };
				let received = stream.reader.poll_read_frame(waiter, &mut stream.frame);
				for reader in &mut stream.readers {
					reads += reader.read(waiter);
				}
				if let std::task::Poll::Ready(res) = received {
					res.unwrap();
					let stream = slot.take().unwrap();
					let group = stream.frame.finish().unwrap();
					group.finish().unwrap();
					open -= 1;
				}
			}
		}
		reads
	}
}

/// One group's stream on a receiving session, as the backing bench feeds it: each frame's
/// payload arrives as the chunks given, exactly as a transport hands them over, and passes
/// through the session's frame reader into the cache.
///
/// A chunk keeps whatever allocation it was sliced from, so the bench can see which
/// receive buffers the cached frames keep alive.
pub struct GroupRecv {
	reader: coding::Reader<crate::transport::poll::Buffered<Queue>, lite::Version>,
	queue: std::rc::Rc<std::cell::RefCell<std::collections::VecDeque<Bytes>>>,
	group: Option<group::Producer>,
}

impl GroupRecv {
	/// Receive frames into `group`.
	pub fn new(group: group::Producer) -> Self {
		let queue = std::rc::Rc::default();
		let stream = Queue(std::rc::Rc::clone(&queue));
		Self {
			reader: coding::Reader::new(crate::transport::poll::Buffered::new(stream), lite::Version::Lite05),
			queue,
			group: Some(group),
		}
	}

	/// Receive one frame whose payload is `chunks`, in order, and commit it.
	pub fn frame(&mut self, timestamp: crate::Timestamp, chunks: impl IntoIterator<Item = Bytes>) -> crate::Result<()> {
		let mut size = 0;
		self.queue
			.borrow_mut()
			.extend(chunks.into_iter().inspect(|chunk| size += chunk.len()));
		let group = self.group.take().ok_or(crate::Error::Closed)?;
		let mut frame = group.create_frame(frame::Info {
			size: size as u64,
			timestamp,
		})?;
		match self.reader.poll_read_frame(&kio::Waiter::noop(), &mut frame) {
			std::task::Poll::Ready(Ok(())) => {}
			std::task::Poll::Ready(Err(err)) => return Err(err),
			std::task::Poll::Pending => unreachable!("every chunk of the frame is queued"),
		}
		self.group = Some(frame.finish()?);
		Ok(())
	}

	/// Finish the group, which stays cached until dropped or aborted.
	pub fn finish(mut self) -> crate::Result<group::Finished> {
		self.group.take().ok_or(crate::Error::Closed)?.finish()
	}
}

/// The chunks queued by [`GroupRecv::frame`], handed over one at a time without copying.
struct Queue(std::rc::Rc<std::cell::RefCell<std::collections::VecDeque<Bytes>>>);

impl crate::transport::poll::Chunks for Queue {
	type Error = NoError;

	fn poll_read_chunk(
		&mut self,
		_waiter: &kio::Waiter,
		max: usize,
	) -> std::task::Poll<Result<Option<bytes::Bytes>, NoError>> {
		let mut queue = self.0.borrow_mut();
		let Some(front) = queue.front_mut() else {
			return std::task::Poll::Pending;
		};
		let chunk = match front.len() > max {
			true => front.split_to(max),
			false => queue.pop_front().expect("front exists"),
		};
		std::task::Poll::Ready(Ok(Some(chunk)))
	}

	fn stop(&mut self, _code: u32) {}
}
