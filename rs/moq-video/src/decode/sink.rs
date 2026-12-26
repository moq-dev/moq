//! A [`Decoder`](super::Decoder) that owns the thread it runs on, so any thread
//! (or task) can drive it.
//!
//! The decode-side mirror of [`encode::Sink`](crate::encode::Sink), for the same
//! reason: the Windows backend is a Media Foundation transform whose COM handles
//! must be created, driven, and dropped all on one thread (COM apartments are
//! per-thread). Backends are `!Send` and the synchronous `Decoder` inherits it;
//! confinement is enforced by that plus the `Worker` below, which keeps the
//! whole codec lifetime on one thread. A decoder held across `.await` in a
//! plain task does not keep it: the future migrates between executor workers,
//! so the apartment is opened on one and closed on another.
//!
//! macOS and iOS run on a thread too, for the caller's sake rather than the
//! codec's: VideoToolbox decode and the NV12 download cost enough per picture
//! that several 1080p60 streams decoded inline starve whichever executor drives
//! them.

use bytes::Bytes;
use hang::catalog::VideoConfig;
use moq_net::Timestamp;

use super::decoder::Config;
use crate::{Error, Frame};

use threaded::Inner;

/// A [`Decoder`](super::Decoder) confined to one thread, driven from anywhere.
///
/// Same shape as [`Decoder`](super::Decoder), except that
/// [`decode`](Self::decode) and [`flush`](Self::flush) are `async` and `decode`
/// takes its payload by value (it may cross a thread). [`receive`](Self::receive)
/// stays synchronous: each `decode` and `flush` has already moved what the codec
/// readied to this side. Reach for this instead of a `Decoder` whenever the decoder
/// outlives a single thread's stack: a spawned task, an object shared across
/// threads, an FFI handle. A `Decoder` you build, drive, and drop inside one
/// function needs none of it.
///
/// [`Consumer`](super::Consumer) is built on one, so a caller reading a
/// subscribed track from a task already gets this and needs nothing here.
///
/// # Cancellation
///
/// Not cancel-safe, and it says so rather than letting it slide. A queued request
/// runs whether or not anyone is still waiting, so dropping the future (racing it
/// in a `select!`, giving it a timeout) can leave the decoder a step ahead of the
/// caller. Rather than let the next call carry on against a decoder that has moved,
/// the sink refuses every call after a
/// cancelled one. Drop it and open another.
///
/// # Drop
///
/// On macOS and iOS, dropping the sink returns at once: the codec finishes its
/// current call and tears down on its own thread, so a reader closing
/// mid-decode never parks the executor that dropped it behind VideoToolbox.
/// Elsewhere drop blocks until that teardown completes, so the Windows COM
/// apartment and any hardware session are released by the time it returns. A
/// codec wedged in a call stalls the drop there. Cancelling
/// [`open`](Self::open) follows the same rule.
pub struct Sink(Inner);

impl Sink {
	/// Open a decoder for `catalog` on its own thread. Returns once the decoder
	/// is built (or its construction fails), so an unsupported codec surfaces
	/// here rather than on the first frame.
	pub async fn open(catalog: &VideoConfig, config: &Config) -> Result<Self, Error> {
		Ok(Self(Inner::open(catalog, config).await?))
	}

	/// The decoder name in use, e.g. `"mediafoundation"`.
	pub fn name(&self) -> &str {
		self.0.name()
	}

	/// Submit one access unit, waiting until the codec has taken it.
	///
	/// Otherwise [`Decoder::decode`](super::Decoder::decode): its pictures come out
	/// of [`receive`](Self::receive), zero or more of them, since a backend that
	/// reorders holds pictures back. `payload` is a [`Bytes`], so handing it over
	/// is a refcount rather than a copy.
	pub async fn decode(&mut self, payload: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		self.0.decode(payload, timestamp, keyframe).await
	}

	/// Pop the oldest ready frame, or `None` while the decoder holds the rest.
	///
	/// Call until it returns `None` after each [`decode`](Self::decode) and
	/// [`flush`](Self::flush), failed ones included: either can ready pictures and
	/// then fail.
	pub fn receive(&mut self) -> Result<Option<Frame>, Error> {
		self.0.receive()
	}

	/// Mark the end of input, so [`receive`](Self::receive) returns the frames the
	/// decoder still holds once the stream has ended.
	///
	/// Otherwise [`Decoder::flush`](super::Decoder::flush), confined to the codec
	/// thread like [`decode`](Self::decode).
	pub async fn flush(&mut self) -> Result<(), Error> {
		self.0.flush().await
	}

	/// [`Decoder::lost`](super::Decoder::lost) as of the last [`decode`](Self::decode) or [`flush`](Self::flush).
	pub fn lost(&self) -> u64 {
		self.0.lost()
	}
}

mod threaded {
	use bytes::Bytes;
	use hang::catalog::VideoConfig;
	use moq_net::Timestamp;
	use tokio::sync::{mpsc, oneshot};

	use super::super::decoder::{Config, Decoder};
	use crate::worker::{Queue, Ready, Teardown, Worker};
	use crate::{Error, Frame};

	/// Work for the decode thread, in order with the frames around it.
	enum Request {
		Decode {
			payload: Bytes,
			timestamp: Timestamp,
			keyframe: bool,
			resp: oneshot::Sender<Result<Served, Error>>,
		},
		Flush {
			resp: oneshot::Sender<Result<Served, Error>>,
		},
	}

	/// What a request left behind: its own outcome, and [`Decoder::lost`] after it.
	///
	/// The count travels beside the outcome, so a failed request reports it too.
	struct Served {
		outcome: Result<(), Error>,
		lost: u64,
	}

	/// Move everything the decoder has ready into `queue`.
	fn collect(decoder: &mut Decoder, queue: &Queue<Frame>) -> Result<(), Error> {
		let mut queue = queue.lock();
		while let Some(frame) = decoder.receive()? {
			queue.push_back(frame);
		}
		Ok(())
	}

	/// Build a decoder and serve requests until the channel closes. Runs entirely
	/// on the decode thread; see [`crate::worker`].
	fn run(
		catalog: VideoConfig,
		config: Config,
		queue: Queue<Frame>,
		ready: Ready<String>,
		mut requests: mpsc::UnboundedReceiver<Request>,
	) {
		let mut decoder = match Decoder::new(&catalog, &config) {
			Ok(decoder) => decoder,
			Err(err) => return ready.err(err),
		};
		// If the awaiting `open` was cancelled, give up before decoding.
		if !ready.ok(decoder.name().to_owned()) {
			return;
		}

		// Serve each request in arrival order. The decoder and its native handles
		// (COM / MFT, VideoToolbox) are created, used, and dropped only on this thread.
		while let Some(req) = requests.blocking_recv() {
			match req {
				Request::Decode {
					payload,
					timestamp,
					keyframe,
					resp,
				} => {
					// Collected even when the decode failed, so a stream whose every access unit
					// fails leaves no pictures piling up in the decoder.
					let decoded = decoder.decode(&payload, timestamp, keyframe);
					let collected = collect(&mut decoder, &queue);
					let _ = resp.send(Ok(Served {
						outcome: decoded.and(collected),
						lost: decoder.lost(),
					}));
				}
				Request::Flush { resp } => {
					// Collected even when the flush failed, so the pictures it readied come out
					// ahead of whatever the caller queues behind the drain.
					let flushed = decoder.flush();
					let collected = collect(&mut decoder, &queue);
					let _ = resp.send(Ok(Served {
						outcome: flushed.and(collected),
						lost: decoder.lost(),
					}));
				}
			}
		}
		// `decoder` drops here, on this thread, balancing the COM apartment.
	}

	/// A [`Decoder`] running on its own thread. See the module docs.
	pub struct Inner {
		worker: Worker<Request, String>,
		queue: Queue<Frame>,
		/// [`Decoder::lost`] as of the last request served.
		lost: u64,
	}

	impl Inner {
		pub async fn open(catalog: &VideoConfig, config: &Config) -> Result<Self, Error> {
			let catalog = catalog.clone();
			let config = config.clone();
			let queue = Queue::default();
			let filled = queue.clone();
			// See the drop behavior on `Sink`.
			let teardown = if cfg!(apple) { Teardown::Detach } else { Teardown::Join };
			let worker = Worker::open("moq-video-decode", teardown, move |ready, requests| {
				run(catalog, config, filled, ready, requests)
			})
			.await?;
			Ok(Self { worker, queue, lost: 0 })
		}

		pub fn name(&self) -> &str {
			self.worker.info()
		}

		pub async fn decode(&mut self, payload: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
			let served = self
				.worker
				.request(|resp| Request::Decode {
					payload,
					timestamp,
					keyframe,
					resp,
				})
				.await?;
			self.served(served)
		}

		fn served(&mut self, served: Served) -> Result<(), Error> {
			self.lost = served.lost;
			served.outcome
		}

		pub fn lost(&self) -> u64 {
			self.lost
		}

		pub fn receive(&mut self) -> Result<Option<Frame>, Error> {
			Ok(self.queue.pop())
		}

		pub async fn flush(&mut self) -> Result<(), Error> {
			let served = self.worker.request(|resp| Request::Flush { resp }).await?;
			self.served(served)
		}
	}
}

#[cfg(test)]
mod tests {
	use std::collections::HashSet;
	use std::sync::{Arc, Mutex};
	use std::thread::ThreadId;

	use super::super::Backend;
	use super::super::backend::probe;
	use super::*;

	fn probe_catalog() -> VideoConfig {
		let mut catalog = VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0,
			level: 30,
		});
		catalog.coded_width = Some(probe::SIZE.width);
		catalog.coded_height = Some(probe::SIZE.height);
		catalog
	}

	fn probe_config() -> Config {
		let mut config = Config::new();
		config.backend = Backend::Named(probe::NAME.into());
		config
	}

	fn at(index: u64) -> Timestamp {
		Timestamp::from_micros(index * 33_333).unwrap()
	}

	/// Regression: the Windows decoder opens a COM apartment on the thread that
	/// builds it and closes it on the thread that drops it. Every owner holds the
	/// codec across `.await` in a spawned task (`decode::Consumer`'s read loop,
	/// which libmoq drives; moq-transcode's feed and fetch pipeline), so the
	/// future migrates between executor workers and the apartment is opened on
	/// one and closed on another.
	#[test]
	fn the_codec_stays_on_one_thread_however_it_is_driven() {
		let _probe = probe::exclusive();

		let sink = Arc::new(Mutex::new(Some(
			pollster::block_on(Sink::open(&probe_catalog(), &probe_config())).unwrap(),
		)));

		// Drive it the way a migrating task does: a fresh caller thread every
		// time, none of them the one that opened it.
		let mut callers = vec![std::thread::current().id()];
		for index in 0..3u64 {
			let sink = sink.clone();
			let caller = std::thread::spawn(move || {
				let mut guard = sink.lock().unwrap();
				let sink = guard.as_mut().unwrap();
				pollster::block_on(sink.decode(Bytes::from_static(b"au"), at(index), index == 0)).unwrap();
				// The frame really came back, so the assertions below are about a
				// decoder that ran rather than one that no-opped.
				let frame = sink.receive().unwrap().expect("one frame per access unit");
				assert!(sink.receive().unwrap().is_none());
				assert_eq!(frame.timestamp, at(index));
				std::thread::current().id()
			});
			callers.push(caller.join().unwrap());
		}

		// ...and dropped from yet another.
		let closer = std::thread::spawn(move || {
			sink.lock().unwrap().take();
			crate::worker::join_detached();
			std::thread::current().id()
		});
		callers.push(closer.join().unwrap());

		let log = probe::take();
		for what in ["open", "decode", "drop"] {
			assert!(log.iter().any(|(event, _)| *event == what), "no {what} in {log:?}");
		}

		let threads: HashSet<ThreadId> = log.iter().map(|(_, id)| *id).collect();
		assert_eq!(threads.len(), 1, "the codec ran on more than one thread: {log:?}");

		let codec = threads.into_iter().next().unwrap();
		assert!(
			!callers.contains(&codec),
			"the codec ran on a caller's thread rather than its own: {log:?}"
		);
	}

	/// The sink reports its decoder's count as of each call, a mid-stream join adds nothing to it,
	/// and neither a flush nor the next keyframe resets it.
	#[test]
	fn lost_pictures_are_counted_across_recovery_and_flush() {
		let mut config = Config::new();
		config.backend = Backend::Named("kodecs-h264".into());
		let units = super::super::conformance::split(include_bytes!("test_data/seq_64x64_pattern_5f.h264"));
		let mut sink = pollster::block_on(Sink::open(&probe_catalog(), &config)).unwrap();
		let decode = |sink: &mut Sink, index: usize, payload: Bytes| {
			pollster::block_on(sink.decode(payload, at(index as u64), units[index].keyframe)).unwrap();
			sink.lost()
		};
		let clean = |index: usize| units[index].payload.clone();

		assert_eq!(
			decode(&mut sink, 1, clean(1)),
			0,
			"a delta before any keyframe is a join"
		);
		assert_eq!(decode(&mut sink, 0, clean(0)), 0);
		assert_eq!(decode(&mut sink, 1, clean(1).slice(..12)), 1);
		assert_eq!(decode(&mut sink, 2, clean(2)), 2, "its reference is missing");
		assert_eq!(decode(&mut sink, 4, clean(4)), 2, "the next keyframe recovers");
		pollster::block_on(sink.flush()).unwrap();
		assert_eq!(sink.lost(), 2, "a flush resets nothing");
	}

	/// The pictures a failed decode readied come out with its error, so a stream whose every
	/// access unit fails holds none of them in the decoder.
	#[test]
	fn a_failed_decode_hands_over_its_pictures() {
		let mut config = Config::new();
		config.backend = Backend::Named(probe::BUFFERED_NAME.into());
		let mut sink = pollster::block_on(Sink::open(&probe_catalog(), &config)).unwrap();
		let mut decode = |payload: &'static [u8], index| {
			let decoded = pollster::block_on(sink.decode(Bytes::from_static(payload), at(index), true));
			(decoded.is_ok(), sink.receive().unwrap().map(|frame| frame.timestamp))
		};

		assert_eq!(decode(b"au", 0), (true, None));
		assert_eq!(decode(probe::CORRUPT, 1), (false, Some(at(0))));
	}

	/// Regression: a reader closed mid-decode drops its sink on whichever
	/// executor thread ran it. On macOS and iOS that drop returns at once rather
	/// than waiting out the codec's current call, which would park the binding's
	/// host executor or a tokio worker behind VideoToolbox.
	#[cfg(apple)]
	#[test]
	fn dropping_mid_call_leaves_the_codec_to_finish_on_its_own() {
		let mut config = Config::new();
		config.backend = Backend::Named(probe::BLOCKING_FLUSH_NAME.into());
		probe::prepare_blocking_flush();
		let mut sink = pollster::block_on(Sink::open(&probe_catalog(), &config)).unwrap();

		pollster::block_on(async {
			let mut flush = Box::pin(sink.flush());
			assert!(
				futures_util::poll!(flush.as_mut()).is_pending(),
				"the flush should be held"
			);
			probe::flush_entered().await;
		});

		// The codec is still inside the held flush, so a dropping thread that
		// joined it would never come back.
		let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
		let dropper = std::thread::spawn(move || {
			drop(sink);
			let _ = dropped_tx.send(());
			crate::worker::join_detached();
		});
		let dropped = dropped_rx.recv_timeout(std::time::Duration::from_secs(10));
		probe::release_flush();
		dropper.join().unwrap();
		assert!(dropped.is_ok(), "dropping the sink waited on the codec's call");
	}
}
