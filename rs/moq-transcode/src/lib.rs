//! Just-in-time live transcoding for hang broadcasts.
//!
//! [`run`] consumes a source broadcast and fills a derivative broadcast: a
//! catalog advertising video rungs and optional [`Config::audio`] targets,
//! plus references back to the source renditions, and one output track per
//! rung. Audio-only sources need no video encoder or video track. The catalog
//! advertises the codecs each encoder opens before any media is encoded:
//!
//! - A reader of a rung's [timestamps](moq_net::broadcast::Consumer::timestamps) gets
//!   its source groups' boundaries and no frame entries, since neither encoder keeps the
//!   source's frames one for one. It opens no decoder or encoder and does not extend
//!   [`Config::linger`]. An audio rung's payload skips a group too short to release a
//!   packet, so its timing may name a group whose fetch is a skip. A hop that needs exact frame sizes takes the payload instead.
//! - A payload subscription reaching the live edge attaches the rung to a shared decode
//!   (one subscription and one decoder per source, no matter how many rungs
//!   are active); each rung resizes and encodes its own copy, group for group,
//!   finishing the current group unless it stalls after live demand ends.
//!   [`Config::linger`] keeps the session encoding across brief gaps in live
//!   demand. Track-info queries, past-only subscriptions and specific group
//!   fetches neither start nor extend it.
//! - A [`decoded::Consumer`] pull handle reads the newest picture of that same
//!   shared decode, keeping it running without any rung encoding.
//! - Fetching a specific group fetches that same group from the source and
//!   transcodes just that group, unless every caller leaves before the
//!   request is accepted, in which case nothing is encoded. Output groups
//!   use source group keys, so players can switch renditions at the same cut.
//!
//! Audio uses `moq-audio`. A continuous live source keeps its decoder, sample
//! converter and encoder across cuts. Each group carries the packets readied
//! by its input, with their own presentation timestamps. A group too short
//! to release any packet has its start skipped. The transport cache holds
//! the only replayable copies of live spans. After 64 spans the smallest
//! idle gap is sealed too, bounding history without reopening live keys.
//! Elsewhere a standalone fetch drains a fresh pipeline and marks the end
//! before padded terminal packets.
//!
//! Video uses `moq-video`: hardware where available (NVDEC + NVENC on
//! Linux, VideoToolbox on macOS, Media Foundation on Windows), with an H.264
//! software fallback, faster with the opt-in `openh264` feature. NVDEC can deinterlace
//! before scaling and pass CUDA frames directly to NVENC. Other decoders
//! use a CPU filter when deinterlacing. Set [`Config::output`] to `Output::Cpu`
//! to always decode to CPU pixels and resize there.

#![warn(missing_docs)]

pub mod active;
pub mod decoded;
pub mod ladder;

mod audio;
mod catalog;
mod config;
mod error;
mod feed;
mod metadata;
mod pipeline;
mod rung;
mod thumbnail;
mod warm;
use thumbnail::Thumbnail;
#[cfg(test)]
mod testing;

use moq_mux::catalog::Stream as _;

pub use config::{AudioRung, Config, Decoder, Encoder, Sessions};
pub use ladder::{Ladder, ResolveOptions, Rung};
pub use moq_video::Deinterlace;

pub use error::Error;

/// Transcode `source` into `output` as described by [`Transcoder::run`].
///
/// A shorthand for [`Transcoder::new`] followed by [`Transcoder::run`], for a
/// caller with nothing to observe.
pub async fn run(
	source: moq_net::broadcast::Consumer,
	output: moq_net::broadcast::Producer,
	config: Config,
) -> Result<(), Error> {
	Transcoder::new(source, output, config)?.run().await
}

/// A transcoder, split from the future that drives it.
///
/// Reads the source catalog, publishes the derivative catalog (selected rungs
/// plus source renditions referenced via [`Config::source`]),
/// and starts encoding each rung when a consumer asks for it. By default
/// the rung finishes its open group unless it stalls after demand ends. [`Config::linger`]
/// keeps it encoding across gaps. The caller chooses where to announce `output`.
///
/// The split exists so a caller can attach [`active`] and [`decoded`] before any
/// encoding starts. [`run`](Self::run) consumes the transcoder, so take the cursors
/// and pull handles you want first.
///
/// Dropping this handle or its run future cancels its catalog, including when the future was
/// never polled, but leaves `output` open: whoever holds it decides when it ends, so a caller
/// replacing this transcoder can keep the path announced until the successor is. [`run`](Self::run)
/// closes `output` itself after shutdown.
pub struct Transcoder {
	source: moq_net::broadcast::Consumer,
	output: moq_net::broadcast::Producer,
	config: Config,
	derived: catalog::Derived,
	// Consumers asking for a rung before (or after) it exists queue here.
	dynamic: moq_net::broadcast::Requests,
	active: active::Producer,
	/// Created by the first [`Self::decoded`], so a transcoder without a pull handle keeps no slot.
	decoded: std::sync::OnceLock<decoded::Producer>,
}

/// Ends every [`decoded::Consumer`], releasing the decode and picture the slot holds, which a
/// decode task still running would otherwise keep.
impl Drop for Transcoder {
	fn drop(&mut self) {
		if let Some(decoded) = self.decoded.get() {
			decoded.close();
		}
	}
}

impl Transcoder {
	/// Register the catalog tracks and the on-demand rung handler on `output`.
	///
	/// Synchronous, and everything a consumer can race is in place by the time
	/// it returns, so announce `output` after this rather than before.
	///
	/// Fails on invalid quantizer bounds or an unavailable audio target before
	/// registering anything on `output`.
	pub fn new(
		source: moq_net::broadcast::Consumer,
		mut output: moq_net::broadcast::Producer,
		config: Config,
	) -> Result<Self, Error> {
		if config.linger > std::time::Duration::ZERO && config.sessions.is_set() {
			return Err(Error::LingerWithSessions);
		}
		if config.encoder.warm && config.sessions.is_set() {
			return Err(Error::WarmWithSessions);
		}
		config.encoder.qp.validate()?;
		for (index, target) in config.audio.iter().enumerate() {
			if config.audio[..index].contains(target) {
				return Err(moq_audio::Error::Unsupported(format!("duplicate audio rung: {target:?}")).into());
			}
			target.probe()?;
		}

		// The catalog starts empty and fills in during `run`, exactly like a
		// media importer that hasn't seen parameter sets yet.
		let derived = catalog::Derived::new(&mut output, config.source.clone())?;
		output.serve_timestamps();
		let dynamic = output.requests();

		Ok(Self {
			source,
			output,
			config,
			derived,
			dynamic,
			active: active::Producer::default(),
			decoded: std::sync::OnceLock::new(),
		})
	}

	/// A cursor over video renditions only. Audio uses no video sessions or meters.
	///
	/// Each call returns an independent cursor, positioned before the ladder so
	/// it reports every rendition once and everything already encoding. See
	/// [`active::Consumer`].
	pub fn active(&self) -> active::Consumer {
		self.active.consume()
	}

	/// A pull handle on the newest decoded video picture, sharing the rungs' decode.
	///
	/// Holding it keeps the source subscription and video decoder running even
	/// with no rung encoding, and even with no video rung configured. It follows
	/// the ladder across source switches, waits out a source track that finished
	/// for the next one, and ends once the transcoder does. Opt-in: a transcoder
	/// never handed one out does no work for it. See [`decoded::Consumer`].
	pub fn decoded(&self) -> decoded::Consumer {
		self.decoded.get_or_init(decoded::Producer::default).consume()
	}

	/// Serve the ladder until the source catalog ends.
	///
	/// After broadcast closure, allow three seconds for an in-flight catalog FIN.
	/// Only FIN finishes the derivative catalog and drains active media tracks,
	/// which the publisher must finish or drop. An abort or expired grace period
	/// also returns `Ok(())` once serving, leaving the derivative unfinished.
	pub async fn run(mut self) -> Result<(), Error> {
		let Self {
			source,
			output,
			config,
			derived,
			dynamic,
			active,
			decoded,
		} = &mut self;
		let mut thumbnail = if config.thumbnail && !config.ladder.rungs().is_empty() {
			decoded.get_or_init(decoded::Producer::default);
			Thumbnail::Waiting
		} else {
			Thumbnail::Off
		};
		let outputs = pipeline::Outputs {
			active: active.clone(),
			decoded: decoded.get().cloned(),
		};

		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(source.track(hang::Catalog::DEFAULT_NAME)?);
		let mut video = pipeline::VideoState::Waiting(catalog::Decoders::new(config.decoder()));
		// Queue early track requests until there is a catalog to answer from.
		#[derive(PartialEq)]
		enum State {
			Waiting,
			Serving,
			Closing(kio::clock::Instant),
			Draining,
		}
		let mut state = State::Waiting;
		// Every name served as a rung. A retired one may still be encoding its last group, so
		// its payload must never be read for its timing.
		let mut rungs = std::collections::HashSet::new();
		// Fires once the output's own tracks have finished.
		let finishing = rung::Retire::channel();
		let mut finished_thumbnail = None;

		// Serve rung requests and follow source catalog updates until the source ends.
		let mut tasks = tokio::task::JoinSet::new();
		// A move onto another source track, waiting on its timescale, with the snapshot that
		// asked for it. A newer snapshot drops it.
		let mut moving: Option<Moving> = None;
		// With no video rung, video serves only the pull handles: it is followed only while one
		// is open, its failures never stop the audio, and only audio puts the transcoder in service.
		let audio_only = config.ladder.rungs().is_empty() && !config.audio.is_empty();
		let previewing = || outputs.decoded.as_ref().is_some_and(decoded::Producer::wanted);
		// Once the catalog ends, serving rungs drain their source tracks and idle ones stop.
		while state != State::Draining || !tasks.is_empty() {
			tokio::select! {
				result = thumbnail.run(&video) => {
					if let Err(err) = result {
						tracing::warn!(%err, "thumbnail unavailable");
					}
					thumbnail = Thumbnail::Off;
					derived.observe(output)?;
				},
				request = dynamic.requested_track(), if state != State::Waiting => {
					let Ok(request) = request else { break };
					let name = request.name().to_string();
					if state != State::Serving || source.is_closed() {
						request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
					} else if let Some(rung) = video.rung(&name) {
						rungs.insert(name);
						tasks.spawn(rung::serve(rung, request));
					} else if request.meta() && !rungs.contains(&name) && !derived.audio.serves(&name) {
						// The output's own tracks, its catalogs among them, have payload alone.
						let mirror = metadata::mirror(output.consume(), request, finishing.1.clone());
						tasks.spawn(async move { mirror.await; Ok(()) });
					} else if let Some(task) = derived.audio.serve(source, request, config.effective_linger()) {
						rungs.insert(name);
						tasks.spawn(task);
					}
				},
				// Withdrawal can overtake FIN on another stream. Bound the wait even if
				// the publisher keeps sending snapshots after withdrawing.
				() = source.closed(), if state == State::Serving => {
					moving = None;
					state = State::Closing(kio::clock::now().saturating_add(std::time::Duration::from_secs(3)));
				},
				() = async {
					match state {
						State::Closing(deadline) => kio::clock::sleep_until(deadline).await,
						_ => std::future::pending().await,
					}
				} => break,
				update = kio::wait(|waiter| {
					let closed = state == State::Waiting && source.poll_closed(waiter).is_ready();
					let update = catalogs.poll_next(waiter);
					if closed && update.is_pending() {
						return std::task::Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::Cancel).into()));
					}
					update
				}), if state != State::Draining => match update {
					Ok(Some(mut snapshot)) => {
						let audio = derived.audio.follow(source, &snapshot.value.audio, config)?;
						// A pending video timescale must never hold an audio snapshot back.
						moving = None;
						let next = if audio_only && !previewing() {
							None
						} else {
							match video.follow(&snapshot.value).await {
								Ok(next) => next,
								Err(err) if audio || state != State::Waiting || audio_only => {
									tracing::warn!(%err, "could not select a video source, keeping audio live");
									None
								}
								Err(err) => return Err(err),
							}
						};
						if audio || state != State::Waiting {
							derived.publish(&mut snapshot, video.rungs())?;
							thumbnail.follow(&video, output, derived)?;
							if state == State::Waiting {
								state = State::Serving;
							}
						}
						if let Some(next) = next.filter(|_| !source.is_closed()) {
							let scale = Box::pin(pipeline::timescale(source, next.track()));
							moving = Some(Moving { next, scale, snapshot });
						}
					}
					// The source is ending: so does the derivative catalog, but a rung mid-group
					// still finishes it, and a rung finishes its track once its source track does.
					Ok(None) if state == State::Waiting => return Err(Error::NoSource),
					Ok(None) => {
						moving = None;
						video.end();
						derived.audio.end();
						finished_thumbnail = thumbnail.finish()?;
						derived.finish()?;
						finishing.0.send_replace(true);
						state = State::Draining;
					}
					// The catalog track died, which says nothing of the source media: wind down.
					Err(err) if state == State::Waiting => return Err(err.into()),
					Err(err) => {
						tracing::debug!(%err, "source catalog ended");
						break;
					}
				},
				scale = Moving::scale(&mut moving) => {
					let Moving { next, mut snapshot, .. } = moving.take().expect("resolved a move");
					match scale {
						// Republished just past the snapshot that asked for the move.
						Ok(scale) => {
							if let Err(err) = video.adopt(next, scale, source, config, &outputs).await {
								if state == State::Waiting && !audio_only {
									return Err(err);
								}
								// Audio is already advertised. Video stays waiting until the next snapshot.
								tracing::warn!(%err, "could not start the video ladder, keeping audio live");
								continue;
							}
							if !audio_only {
								derived.publish(&mut snapshot, video.rungs())?;
								thumbnail.follow(&video, output, derived)?;
								state = State::Serving;
							}
						}
						// Keep serving the ladder that works; the next snapshot tries again.
						Err(err) => tracing::warn!(%err, "could not resolve the new source's timescale"),
					}
				},
				// A move only the pull handles wanted asks upstream for nothing once they are gone.
				() = async {
					match &outputs.decoded {
						Some(decoded) => decoded.unwanted().await,
						None => std::future::pending().await,
					}
				}, if audio_only && moving.is_some() => moving = None,
				Some(result) = tasks.join_next() => match result {
					Ok(Ok(())) => {}
					Ok(Err(err)) => tracing::warn!(%err, "rung failed"),
					Err(err) => tracing::warn!(%err, "rung panicked"),
				}
			}
		}

		// On failure the media may stay live indefinitely. A clean end already joined every rung.
		tasks.shutdown().await;
		output.close();
		drop(finished_thumbnail);
		Ok(())
	}
}

/// A move onto another source track, waiting on that track's timescale.
struct Moving {
	next: pipeline::Move,
	scale: std::pin::Pin<Box<dyn Future<Output = Result<moq_net::Timescale, Error>> + Send>>,
	/// The source catalog snapshot to publish the moved ladder with.
	snapshot: moq_json::Timed<moq_mux::catalog::hang::Catalog>,
}

impl Moving {
	/// The timescale of the move in `moving`, never resolving without one.
	async fn scale(moving: &mut Option<Self>) -> Result<moq_net::Timescale, Error> {
		match moving {
			Some(moving) => moving.scale.as_mut().await,
			None => std::future::pending().await,
		}
	}
}

#[cfg(test)]
mod tests {
	mod decoded;
	mod deinterlace;
	mod demand;
	mod export;
	mod framerate;
	#[cfg(not(target_os = "linux"))]
	mod hardware;
	mod linger;
	mod metadata;
	#[cfg(all(target_os = "linux", feature = "nvidia"))]
	#[path = "hardware.rs"]
	mod nvidia;
	mod passthrough;
	#[cfg(all(target_os = "linux", feature = "vaapi"))]
	mod vaapi_gpu;
	mod warm;

	use moq_net::frame::Frame;

	use super::*;
	use crate::testing::{self, *};

	/// Constructing a transcoder registers its catalog synchronously, so even an unpolled
	/// run future owns published state, which it drops unfinished when abandoned. The
	/// output itself stays open while the caller holds it.
	#[tokio::test(start_paused = true)]
	async fn an_unpolled_run_drops_its_registered_catalog() {
		let source = moq_net::broadcast::Info::new().produce();
		let output = moq_net::broadcast::Info::new().produce();
		let consumer = output.consume();
		let transcoder = Transcoder::new(source.consume(), output.clone(), Default::default()).unwrap();
		let mut catalog = consumer
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		drop(transcoder.run());
		assert!(matches!(catalog.recv_group().await, Err(moq_net::Error::Dropped)));
		assert!(
			!consumer.is_closed(),
			"the caller's handle decides the output's lifetime"
		);
		drop(output);
		assert!(consumer.is_closed());
	}

	/// Quantizer bounds no encoder opens with fail the constructor, rather than every
	/// rung's encoder once a source arrives.
	#[test]
	fn a_qp_floor_above_its_ceiling_is_refused() {
		let source = moq_net::broadcast::Info::new().produce();
		let output = moq_net::broadcast::Info::new().produce();
		let mut config = Config::default();
		config.encoder.qp = moq_video::encode::Qp::default().with_min(30).with_max(20);
		let err = Transcoder::new(source.consume(), output, config)
			.err()
			.expect("refused");
		assert!(
			matches!(err, Error::Video(moq_video::Error::UnsupportedConfig(_))),
			"{err:?}"
		);
	}

	#[test]
	fn linger_and_sessions_are_refused_together() {
		let source = moq_net::broadcast::Info::new().produce();
		let output = moq_net::broadcast::Info::new().produce();
		let config = Config {
			linger: std::time::Duration::from_secs(1),
			sessions: Sessions::new(std::num::NonZeroUsize::MIN),
			..Default::default()
		};
		let err = match Transcoder::new(source.consume(), output, config) {
			Err(err) => err,
			Ok(_) => panic!("accepted linger with sessions"),
		};
		assert!(matches!(err, Error::LingerWithSessions));
	}

	#[test]
	fn warm_encoders_and_sessions_are_refused_together() {
		let source = moq_net::broadcast::Info::new().produce();
		let output = moq_net::broadcast::Info::new().produce();
		let mut config = Config {
			sessions: Sessions::new(std::num::NonZeroUsize::MIN),
			..Default::default()
		};
		config.encoder.warm = true;
		let refused = Transcoder::new(source.consume(), output, config).err();
		assert!(matches!(refused, Some(Error::WarmWithSessions)));
	}

	/// A live source broadcast, whose producers keep its tracks open.
	struct Source {
		broadcast: moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer,
		_track: moq_net::track::Producer,
		/// The picture the catalog currently advertises, so a republish that only
		/// changes the description keeps it.
		size: (u32, u32),
	}

	impl Source {
		/// Publish the source video rendition at `width`x`height`, replacing
		/// whatever the catalog said before. An importer does exactly this when
		/// the picture changes size: the next keyframe's SPS is republished.
		fn resize(&mut self, width: u32, height: u32) {
			self.publish(width, height, None);
		}

		/// Republish the current rendition with new out-of-band parameter sets,
		/// which is a new decode stream at the same picture.
		fn describe(&mut self, description: Option<bytes::Bytes>) {
			let (width, height) = self.size;
			self.publish(width, height, description);
		}

		fn publish(&mut self, width: u32, height: u32, description: Option<bytes::Bytes>) {
			let mut video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
				in_band: true,
				profile: 0x42,
				constraints: 0,
				level: 30,
			});
			video.coded_width = Some(width);
			video.coded_height = Some(height);
			video.bitrate = Some(1_000_000);
			video.framerate = Some(30.0);
			video.description = description;
			self.size = (width, height);

			let mut guard = self.catalog.modify(None).unwrap();
			guard.video = hang::catalog::Video::default();
			guard.video.insert("video", video).unwrap();
		}
	}

	/// A source broadcast carrying a catalog and an empty video track: enough to
	/// resolve a ladder, since no rung encodes until someone asks.
	fn source_catalog(width: u32, height: u32) -> Source {
		source_catalog_on(moq_net::broadcast::Info::default().produce(), width, height)
	}

	fn source_catalog_on(mut broadcast: moq_net::broadcast::Producer, width: u32, height: u32) -> Source {
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();

		let mut source = Source {
			broadcast,
			catalog,
			_track: track,
			size: (width, height),
		};
		source.resize(width, height);
		source
	}

	/// A source whose catalog is written by hand: a [`moq_mux::catalog::Producer`] refuses to change
	/// its `sync.clock` once published, which is exactly what a misbehaving publisher does.
	struct RawSource {
		broadcast: moq_net::broadcast::Producer,
		catalog: moq_net::track::Producer,
		_track: moq_net::track::Producer,
		updates: u64,
	}

	impl RawSource {
		fn new() -> Self {
			let broadcast = moq_net::broadcast::Info::default().produce();
			let catalog = broadcast
				.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
				.unwrap();
			let track = broadcast
				.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
				.unwrap();
			Self {
				broadcast,
				catalog,
				_track: track,
				updates: 0,
			}
		}

		/// Publish a catalog advertising `clock` and a picture of `width` x `height`.
		fn publish(&mut self, clock: Option<hang::catalog::Clock>, width: u32, height: u32) {
			let mut video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
				in_band: true,
				profile: 0x42,
				constraints: 0,
				level: 30,
			});
			video.coded_width = Some(width);
			video.coded_height = Some(height);
			video.bitrate = Some(1_000_000);
			video.framerate = Some(30.0);

			let mut catalog = hang::Catalog::<()>::default();
			catalog.video.insert("video", video).unwrap();
			catalog.sync.clock = clock;

			self.updates += 1;
			let at = Self::stamp(self.updates);
			let group = self
				.catalog
				.append_group(Frame::new(at, catalog.to_json().unwrap()))
				.unwrap();
			group.finish().unwrap();
		}

		/// The timestamp of the `update`th catalog published, counting from one.
		fn stamp(update: u64) -> moq_net::Timestamp {
			moq_net::Timestamp::from_millis(update).unwrap()
		}
	}

	/// A `sync.clock` whose PTS zero is `secs` after the moq epoch, long before any host's now.
	fn clock_at(secs: u64) -> hang::catalog::Clock {
		hang::catalog::Clock::new(moq_net::Timestamp::from_micros(secs * 1_000_000).unwrap()).unwrap()
	}

	/// Run a transcoder over `source` and follow its derived catalog.
	fn follow_raw(
		source: &RawSource,
	) -> (
		tokio::task::JoinHandle<Result<(), Error>>,
		moq_mux::catalog::Consumer<()>,
	) {
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: Some(moq_net::path::Relative::new(".").unwrap()),
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = Transcoder::new(source.broadcast.consume(), output, config).unwrap();
		let track = consumer.track(hang::Catalog::DEFAULT_NAME).unwrap();
		let transcoder = tokio::spawn(transcoder.run());
		(transcoder, moq_mux::catalog::Consumer::<()>::hang(track))
	}

	/// A source catalog with no `sync.clock` is mirrored as is, with no wall clock invented for the
	/// derivative, and the transcoder keeps following the source when the source later declares one:
	/// the derivative already published under none.
	#[tokio::test(start_paused = true)]
	async fn a_clockless_source_yields_a_clockless_derivative() {
		let mut source = RawSource::new();
		source.publish(None, 640, 360);
		let (transcoder, mut catalogs) = follow_raw(&source);

		let derived = await_catalog(&mut catalogs, |snapshot| !snapshot.video.renditions.is_empty()).await;
		assert_eq!(derived.sync.clock, None, "the derivative invented a clock");

		// The source declares one later, and then resizes: the resize is the proof the run lives.
		source.publish(Some(clock_at(1_000_000)), 640, 360);
		source.publish(Some(clock_at(1_000_000)), 320, 180);
		let derived = await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.get("video").and_then(|v| v.coded_width) == Some(320)
		})
		.await;
		assert_eq!(derived.sync.clock, None, "a published clock does not change");
		assert!(!transcoder.is_finished(), "the clock change ended the transcoder");
		transcoder.abort();
	}

	/// A source clock adopted at the start is mirrored, and a later change or removal of it keeps the
	/// one the derivative published under without ending the transcoder.
	#[tokio::test(start_paused = true)]
	async fn a_clock_changed_after_publishing_keeps_the_first() {
		let first = clock_at(1_000_000);
		let mut source = RawSource::new();
		source.publish(Some(first), 640, 360);
		let (transcoder, mut catalogs) = follow_raw(&source);

		let derived = await_catalog(&mut catalogs, |snapshot| !snapshot.video.renditions.is_empty()).await;
		assert_eq!(derived.sync.clock, Some(first), "the source's clock is mirrored");

		source.publish(Some(clock_at(2_000_000)), 480, 270);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.get("video").and_then(|v| v.coded_width) == Some(480)
		})
		.await;
		source.publish(None, 320, 180);
		let derived = await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.get("video").and_then(|v| v.coded_width) == Some(320)
		})
		.await;
		assert_eq!(derived.sync.clock, Some(first));
		assert!(!transcoder.is_finished(), "the clock change ended the transcoder");
		transcoder.abort();
	}

	/// A source clock ahead of the local host is informal metadata, so mirroring it does not end
	/// the transcoder with an unmappable timestamp.
	#[tokio::test(start_paused = true)]
	async fn a_future_source_clock_is_mirrored() {
		let first = clock_at(1_000_000_000);
		let mut source = RawSource::new();
		source.publish(Some(first), 640, 360);
		let (transcoder, mut catalogs) = follow_raw(&source);

		let derived = await_catalog(&mut catalogs, |snapshot| !snapshot.video.renditions.is_empty()).await;
		assert_eq!(derived.sync.clock, Some(first));
		assert!(
			!transcoder.is_finished(),
			"the future source clock ended the transcoder"
		);
		transcoder.abort();
	}

	/// The derivative republishes the source's media timestamps, so each catalog change is stamped
	/// where the source stamped it, whatever clock (if any) the source advertises: never on the
	/// derivative's own clock, whose reading has nothing to do with the source's media.
	#[tokio::test(start_paused = true)]
	async fn catalog_changes_keep_the_source_timestamps() {
		let width = |width| {
			move |snapshot: &hang::Catalog<()>| {
				snapshot.video.renditions.get("video").and_then(|v| v.coded_width) == Some(width)
			}
		};
		for clock in [None, Some(clock_at(1_000_000))] {
			let mut source = RawSource::new();
			source.publish(clock, 640, 360);
			let (transcoder, mut catalogs) = follow_raw(&source);

			let first = await_timed(&mut catalogs, width(640)).await;
			assert_eq!(first.at, RawSource::stamp(1), "{clock:?}: the first catalog moved");

			source.publish(clock, 320, 180);
			let resized = await_timed(&mut catalogs, width(320)).await;
			assert_eq!(resized.at, RawSource::stamp(2), "{clock:?}: the resize moved");
			transcoder.abort();
		}
	}

	/// Read derived catalog snapshots until one satisfies `ready`, so a test
	/// doesn't race the transcoder's own catalog writes.
	async fn await_catalog(
		catalogs: &mut moq_mux::catalog::Consumer<()>,
		ready: impl Fn(&moq_mux::catalog::hang::Catalog) -> bool,
	) -> moq_mux::catalog::hang::Catalog {
		await_timed(catalogs, ready).await.value
	}

	/// [`await_catalog`], with the timestamp the update was published at.
	async fn await_timed(
		catalogs: &mut moq_mux::catalog::Consumer<()>,
		ready: impl Fn(&moq_mux::catalog::hang::Catalog) -> bool,
	) -> moq_json::Timed<moq_mux::catalog::hang::Catalog> {
		loop {
			let next = catalogs.next().await.unwrap().unwrap();
			if ready(&next.value) {
				return next;
			}
		}
	}

	/// Subscribe to a derived track, waiting for the transcoder to register it.
	async fn subscribe(consumer: &moq_net::broadcast::Consumer, name: &str) -> moq_net::track::Subscriber {
		let track = loop {
			match consumer.track(name) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("track {name}: {err}"),
			}
		};
		track.subscribe(None).await.unwrap()
	}

	/// H.264 NAL unit types in an Annex-B buffer, found via 3-byte start codes (a
	/// 4-byte `00 00 00 01` code contains `00 00 01` too, so this catches both).
	fn nal_types(annexb: &[u8]) -> Vec<u8> {
		let mut types = Vec::new();
		let mut i = 0;
		while i + 3 < annexb.len() {
			if annexb[i..i + 3] == [0, 0, 1] {
				types.push(annexb[i + 3] & 0x1f);
				i += 3;
			} else {
				i += 1;
			}
		}
		types
	}

	/// Write one gray 320x240 keyframe into `group`, so a fetch of it has something
	/// to decode while the group is still open.
	fn write_keyframe(group: &mut moq_net::group::Producer) {
		let mut encoder = moq_video::encode::Encoder::new(&{
			let mut config = moq_video::encode::Config::new(320, 240, moq_video::FrameRate::new(30, 1).unwrap());
			config.backend = moq_video::encode::Backend::Software;
			config
		})
		.unwrap();
		encoder.cut().unwrap();
		let gray = vec![0x80u8; 320 * 240 * 4];
		// At the group's start, the source's microseconds: a group's first frame starts it.
		encoder.encode(&gray_frame(&gray, group.start)).unwrap();
		while let Some(encoded) = encoder.receive().unwrap() {
			hang::container::Frame {
				timestamp: encoded.timestamp,
				payload: encoded.payload,
			}
			.write_to(group)
			.unwrap();
		}
	}

	/// Wrap a gray 320x240 RGBA buffer as a raw frame at `timestamp` microseconds.
	fn gray_frame(rgba: &[u8], timestamp: u64) -> moq_video::Frame {
		let surface = moq_video::Surface::rgba(rgba, moq_video::Size::new(320, 240)).unwrap();
		moq_video::Frame::new(moq_net::Timestamp::from_micros(timestamp).unwrap(), surface)
	}

	/// Build a 320x240 avc3 source broadcast: a catalog plus a video track with
	/// `groups` groups of `frames` gray frames each, encoded with openh264.
	fn source_broadcast(groups: u64, frames: u64) -> Source {
		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		source_broadcast_on(groups, frames, info)
	}

	/// [`source_broadcast`] on a track described by `info`.
	fn source_broadcast_on(groups: u64, frames: u64, info: moq_net::track::Info) -> Source {
		let mut broadcast = moq_net::broadcast::Info::default().produce();
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

		let mut video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0,
			level: 30,
		});
		video.coded_width = Some(320);
		video.coded_height = Some(240);
		video.bitrate = Some(1_000_000);
		video.framerate = Some(30.0);
		catalog.modify(None).unwrap().video.insert("video", video).unwrap();

		let track = broadcast.create_track("video", info).unwrap();
		for sequence in 0..groups {
			let group = media_group(&track, Open::Append, testing::frames(sequence * frames, frames));
			group.finish().unwrap();
		}

		Source {
			broadcast,
			catalog,
			_track: track,
			size: (320, 240),
		}
	}

	async fn live_ladder(config: Config) -> (Source, pipeline::Pipeline) {
		let source = source_catalog(320, 240);
		// Probe as the transcoder does. Without a decoder, a live rung would
		// wait for a decodable group that this fixture will never publish.
		let mut decoders = catalog::Decoders::new(config.decoder());
		let (name, rendition) = catalog::choose_source(&source.catalog.snapshot().video, &mut decoders)
			.await
			.expect("decode the live source");
		let ladder = pipeline::Pipeline::new(
			source.broadcast.consume(),
			config,
			pipeline::Outputs::default(),
			decoders,
			name,
			rendition,
			hang::container::TIMESCALE,
			Default::default(),
		)
		.await
		.unwrap();

		(source, ladder)
	}

	/// Drive the real ladder's live handlers one source group at a time. Native
	/// codec threads don't participate in tokio's paused-clock idle detection, so
	/// only the test may advance time or publish the next group.
	async fn live_groups(config: Config, names: &[&str]) {
		let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
		let (source, mut ladder) = live_ladder(config).await;
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let mut requests = output.requests();
		let mut tasks = tokio::task::JoinSet::new();
		let mut subscribers = Vec::new();
		for &name in names {
			let track = consumer.track(name).unwrap();
			let mut subscribing = std::pin::pin!(track.subscribe(None));
			assert!(futures::poll!(&mut subscribing).is_pending());
			let request = requests.requested_track().await.unwrap();
			assert_eq!(request.name(), name);
			let mut serving = Box::pin(rung::serve(ladder.rung(name).unwrap(), request));
			subscribers.push((name, subscribing.await.unwrap().ordered()));
			// With demand present and no source group, this poll attaches the rung
			// to the shared feed before parking. No startup sleep can guarantee that.
			assert!(futures::poll!(&mut serving).is_pending());
			tasks.spawn(serving);
		}

		for sequence in 0..3 {
			let group = media_group(&source._track, Open::Append, frames(sequence * 5, 5));
			let timestamps: Vec<_> = (0..5).map(|index| (sequence * 5 + index) * FRAME).collect();
			group.finish().unwrap();

			for (name, subscriber) in &mut subscribers {
				let mut group = subscriber.next_group().await.unwrap().unwrap();
				assert_eq!(group.start, timestamps[0], "{name} changed the group start");
				let mut received = Vec::new();
				while let Some(payload) = group.read_frame().await.unwrap() {
					let frame = hang::container::Frame::decode(payload.payload).unwrap();
					assert!(
						frame.payload.starts_with(&[0, 0, 0, 1]) || frame.payload.starts_with(&[0, 0, 1]),
						"{name} output is not Annex-B"
					);
					received.push(frame.timestamp.as_micros().unwrap() as u64);
				}
				assert_eq!(group.frame_count(), 5, "{name} dropped frames");
				assert_eq!(received, timestamps, "{name} changed frame timestamps");
			}
			// Both rungs reached FIN. A newer group may now supersede this one
			// without invalidating a read or overrunning the bounded live feed.
			clock.advance(std::time::Duration::from_micros(5 * 33_333)).unwrap();
		}

		tasks.abort_all();
		while let Some(result) = tasks.join_next().await {
			assert!(result.unwrap_err().is_cancelled());
		}
	}

	/// Two rungs subscribed at once ride one shared live decode (the feed):
	/// both must produce complete groups mirroring the source sequences.
	#[tokio::test(start_paused = true)]
	async fn live_multi_rung() {
		let config = Config {
			ladder: Ladder::new([
				Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000)),
				Rung::new(60, moq_net::bandwidth::Rate::from_bps(50_000)),
			])
			.unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		live_groups(config, &["video/120p", "video/60p"]).await;
	}

	/// Serving encoders share the session budget: a rung's live encoder holds one while it
	/// serves, and a second rung waits for it rather than opening a session past the budget.
	#[tokio::test(start_paused = true)]
	async fn encoders_share_the_session_budget() {
		let source = source_broadcast(2, 5);
		let sessions = Sessions::new(std::num::NonZeroUsize::MIN);
		let config = Config {
			ladder: Ladder::new([
				Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000)),
				Rung::new(60, moq_net::bandwidth::Rate::from_bps(50_000)),
			])
			.unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			sessions: sessions.clone(),
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p") && snapshot.video.renditions.contains_key("video/60p")
		})
		.await;
		assert_eq!(sessions.available(), 1, "a catalog probe took a serving session");

		let mut first = subscribe(&consumer, "video/120p").await;
		let mut group = first.recv_group().await.unwrap().unwrap();
		assert!(group.read_frame().await.unwrap().is_some());
		assert_eq!(sessions.available(), 0, "the serving encoder holds no session");

		// The second rung's viewer waits for the session the first one's encoder holds.
		let mut second = subscribe(&consumer, "video/60p").await;
		drop(group);
		drop(first);
		let mut group = second.recv_group().await.unwrap().unwrap();
		assert!(group.read_frame().await.unwrap().is_some());
		assert_eq!(sessions.available(), 0);

		drop(group);
		drop(second);
		transcoder.abort();
	}

	/// A source that resizes while viewers hold the whole budget still gets its new ladder: the
	/// probe for the fresh rung never waits on the serving encoders, which retire only once
	/// that probe has resolved the new ladder.
	#[tokio::test(start_paused = true)]
	async fn a_full_budget_still_follows_a_source_resize() {
		let mut source = source_catalog(640, 360);
		let sessions = Sessions::new(std::num::NonZeroUsize::MIN);
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			sessions: sessions.clone(),
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let track = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		// A viewer's live encoder takes the only serving session and keeps it.
		let _viewer = subscribe(&consumer, "video/120p").await;
		while sessions.available() > 0 {
			tokio::task::yield_now().await;
		}

		// Same height, wider pixels: the rung retires and a fresh one needs a probe.
		// A probe waiting on that session would hang here: the rung holding it retires only
		// once the probe has resolved the new ladder.
		source.resize(480, 360);
		let derived = await_catalog(&mut catalogs, |snapshot| {
			!snapshot.video.renditions.contains_key("video/120p")
		})
		.await;
		assert!(derived.video.renditions.contains_key("video/120p.2"));

		transcoder.abort();
	}

	/// A fetch alone leaves the only session free for its own encoder.
	#[tokio::test(start_paused = true)]
	async fn a_fetch_alone_takes_the_only_session() {
		let source = source_catalog(320, 240);
		let source_fetches = source._track.requests();
		let sessions = Sessions::new(std::num::NonZeroUsize::MIN);
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			sessions,
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		// A past group, the only demand on the rung.
		let rung = consumer.track("video/120p").unwrap();
		let fetching = rung.fetch_group(7, None);
		let request = source_fetches
			.requested_fill()
			.await
			.expect("the source track closed")
			.expect("a live track");
		let mut group = request.accept(7, None).unwrap().expect("a fresh group");
		write_keyframe(&mut group);
		group.finish().unwrap();

		// A live encode holding the session would hang this.
		let mut fetched = fetching.await.unwrap();
		while fetched.read_frame().await.unwrap().is_some() {}
		assert!(fetched.finished().await.unwrap() > 0, "the fetch produced no frames");
		assert!(
			source._track.subscription().is_none(),
			"the fetch started a live encode"
		);

		transcoder.abort();
	}

	/// A subscription over past groups, as a lite-07 relay sends for a run of fills,
	/// leaves the only session free for the fills even with a newer source group open.
	#[tokio::test(start_paused = true)]
	async fn a_subscriber_over_past_groups_leaves_the_session_to_its_fills() {
		let source = source_catalog(320, 240);
		let source_fetches = source._track.requests();
		// The live edge, left open: a live encode that opened its copy would hold the session
		// until it ends, which it never does here.
		let live = media_group(&source._track, Open::Create(&source_fetches), frames(9, 1));

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			sessions: Sessions::new(std::num::NonZeroUsize::MIN),
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		let past = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(3)).with_end(4)]);
		let rung = consumer.track("video/120p").unwrap();
		let _subscriber = rung.subscribe(past).await.unwrap();

		tokio::spawn(async move {
			while let Ok(Some(request)) = source_fetches.requested_fill().await {
				let mut group = request
					.accept(request.start().group, None)
					.unwrap()
					.expect("a fresh group");
				write_keyframe(&mut group);
				group.finish().unwrap();
			}
		});

		// A fill reaches the rung's fetch path like any fetch. A live encode the subscription
		// kept would hold the session and hang this.
		let mut fetched = rung.fetch_group(3, None).await.unwrap();
		while fetched.read_frame().await.unwrap().is_some() {}
		assert!(fetched.finished().await.unwrap() > 0, "the fill produced no frames");
		assert!(
			source._track.subscription().is_none(),
			"the subscription kept a live encode"
		);

		drop(live);
		transcoder.abort();
	}

	/// On a paused source there is no group to place the edge by. A live encode
	/// started for history would hold the only session indefinitely, starving fills.
	#[tokio::test]
	async fn a_past_subscription_of_a_paused_source_leaves_the_session_to_its_fills() {
		kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
		let source = source_catalog(320, 240);
		let source_fetches = source._track.requests();
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			sessions: Sessions::new(std::num::NonZeroUsize::MIN),
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		let past = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(3)).with_end(4)]);
		let rung = consumer.track("video/120p").unwrap();
		let _subscriber = rung.subscribe(past).await.unwrap();

		tokio::spawn(async move {
			while let Ok(Some(request)) = source_fetches.requested_fill().await {
				let mut group = request
					.accept(request.start().group, None)
					.unwrap()
					.expect("a fresh group");
				write_keyframe(&mut group);
				group.finish().unwrap();
			}
		});

		let fetched = kio::clock::timeout(std::time::Duration::from_secs(10), async {
			let mut fetched = rung.fetch_group(3, None).await.unwrap();
			while fetched.read_frame().await.unwrap().is_some() {}
			fetched.finished().await.unwrap()
		})
		.await
		.expect("a live encode held the only session");
		assert!(fetched > 0, "the fill produced no frames");
		assert!(
			source._track.subscription().is_none(),
			"the subscription started a live encode"
		);

		transcoder.abort();
	}

	/// A source whose catalog finishes cleanly is ending, not gone: a rung mid-group finishes
	/// that group and then its track with its source track, rather than being cut off with the
	/// catalog. An idle rung ends at once, and the derivative catalog finishes, so the transcoder
	/// ends with its last serving rung even if the source goes offline mid-group.
	#[tokio::test(start_paused = true)]
	async fn a_finished_catalog_lets_the_rungs_drain() {
		let mut source = source_catalog(320, 240);
		let config = Config {
			ladder: Ladder::new([
				Rung::new(60, moq_net::bandwidth::Rate::from_bps(50_000)),
				Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000)),
			])
			.unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		// A viewer who came and went leaves its rung idle.
		drop(subscribe(&consumer, "video/60p").await);
		let mut rung = subscribe(&consumer, "video/120p").await;
		let mut timing = consumer
			.timestamps("video/120p")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(consumer.track(hang::Catalog::DEFAULT_NAME).unwrap());
		let group = media_group(&source._track, Open::Append, frames(0, 1));
		let mut output = rung.recv_group().await.unwrap().expect("the rung's first group");

		let mut boundary = timing.recv_group().await.unwrap().unwrap();
		assert_eq!(boundary.start, output.start);

		// The source ends its catalog while its media is still mid-group.
		source.catalog.finish().unwrap();
		while catalogs.next().await.expect("the derivative catalog failed").is_some() {}
		source.broadcast.close();
		tokio::task::yield_now().await;

		group.finish().unwrap();
		drop(source._track.clone().finish().unwrap());
		let mut frames = 0;
		while output.read_frame().await.expect("the open group was cut off").is_some() {
			frames += 1;
		}
		assert_eq!(frames, 1, "the open group lost its frame");
		assert!(
			rung.recv_group().await.expect("the rung was cut off").is_none(),
			"the rung finishes with its source"
		);
		assert!(boundary.next_frame().await.unwrap().is_none());
		assert!(timing.recv_group().await.unwrap().is_none());
		let wait = std::time::Duration::from_secs(10);
		kio::clock::timeout(wait, transcoder)
			.await
			.expect("the transcoder outlived its rungs")
			.unwrap()
			.unwrap();
	}

	#[tokio::test]
	async fn end_to_end() {
		kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
		let source = source_broadcast(2, 5);

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: Some(moq_net::path::Relative::new(".").unwrap()),
			..Default::default()
		};

		// The passthrough reference (`..`) resolves against the output broadcast's path, so
		// the output must be minted through an origin: a standalone producer has no path, and
		// `..` from it would escape, failing the catalog read below.
		let origin = moq_tokio::origin::spawn();
		let output = origin
			.route("room/transcode", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let consumer = output.broadcast().consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output.broadcast().clone(), config));

		// The derivative catalog appears before anything is encoded, with the
		// rung sized against the source and the passthrough reference. Yield
		// until the spawned transcoder has run its synchronous prologue (the
		// catalog tracks and dynamic handler register before its first await).
		let track = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
		// The catalog track exists from the start but may open empty; the rung
		// appears once the transcoder has read the source catalog.
		let derived = loop {
			let snapshot = catalogs.next().await.unwrap().unwrap().value;
			if snapshot.video.renditions.contains_key("video/120p") {
				break snapshot;
			}
		};

		let rung = derived.video.renditions.get("video/120p").expect("rung missing");
		assert_eq!(rung.coded_width, Some(160));
		assert_eq!(rung.coded_height, Some(120));
		assert_eq!(rung.bitrate, Some(100_000));
		assert!(rung.codec.to_string().starts_with("avc3."));

		let passthrough = derived.video.renditions.get("video").expect("passthrough missing");
		assert_eq!(passthrough.broadcast.as_ref().map(|b| b.as_ref()), Some("."));

		// Subscribing to the rung starts the live loop, which mirrors source
		// group keys 1:1.
		let mut subscriber = consumer
			.track("video/120p")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap()
			.ordered();
		let mut group = subscriber.next_group().await.unwrap().unwrap();
		assert!(group.start <= 5 * FRAME, "unexpected key {}", group.start);
		let payload = group.read_frame().await.unwrap().unwrap();
		let frame = hang::container::Frame::decode(payload.payload).unwrap();
		assert!(
			frame.payload.starts_with(&[0, 0, 0, 1]) || frame.payload.starts_with(&[0, 0, 1]),
			"rung output is not Annex-B"
		);

		// Fetching a specific past group transcodes source group 0 on demand.
		let mut fetched = consumer
			.track("video/120p")
			.unwrap()
			.fetch_group(0, None)
			.await
			.unwrap();
		let mut timestamps = Vec::new();
		let mut first_payload = None;
		while let Some(payload) = fetched.read_frame().await.unwrap() {
			let frame = hang::container::Frame::decode(payload.payload).unwrap();
			assert!(!frame.payload.is_empty());
			timestamps.push(frame.timestamp.as_micros().unwrap());
			first_payload = first_payload.or(Some(frame.payload));
		}

		// The group has to open on an IDR, or a subscriber starting here decodes
		// nothing: the rung asks its encoder for one at every group boundary. An
		// Annex-B start code alone doesn't prove it, since a delta frame has one too,
		// so check the NAL types: SPS (7) and PPS (8) inline ahead of an IDR (5),
		// which is what avc3 promises.
		let types = nal_types(&first_payload.expect("the group had no frames"));
		assert!(types.contains(&7), "group does not open with an SPS: {types:?}");
		assert!(types.contains(&8), "group does not open with a PPS: {types:?}");
		assert!(types.contains(&5), "group does not open with an IDR: {types:?}");
		// Each output frame keeps the presentation time of the source frame it was
		// transcoded from, including the tail the encoder drains at the end of the
		// group. Collapsing them onto one instant would stall playback here.
		assert_eq!(timestamps, (0..5).map(|i| i * 33_333).collect::<Vec<u128>>());
		// The fetched group is complete: the source group had 5 frames, and a
		// finished transcode carries them all through.
		let total = fetched.finished().await.unwrap();
		assert_eq!(total, 5);

		transcoder.abort();
	}

	/// A source rendition keyed apart from its track is read from the track, on
	/// both the live path and the fetch path.
	#[tokio::test(start_paused = true)]
	async fn a_source_keyed_apart_from_its_track() {
		let mut source = source_broadcast(2, 5);
		source
			.catalog
			.mutate(
				|catalog| {
					let mut video = catalog.video.renditions.remove("video").unwrap();
					video.track = Some("video".to_string());
					catalog.video.renditions.insert("main".to_string(), video);
				},
				None,
			)
			.unwrap();

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		let mut fetched = consumer
			.track("video/120p")
			.unwrap()
			.fetch_group(0, None)
			.await
			.unwrap();
		let mut frames = 0;
		while fetched.read_frame().await.unwrap().is_some() {
			frames += 1;
		}
		assert_eq!(frames, 5);

		let mut live = consumer
			.track("video/120p")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap()
			.ordered();
		let mut group = live.next_group().await.unwrap().unwrap();
		assert!(group.read_frame().await.unwrap().is_some());

		transcoder.abort();
	}

	/// The whole point of [`active`]: a caller metering or pricing the work is
	/// handed the ladder, sees each rendition start and stop, and can bill the
	/// seconds in between. Nothing else distinguishes a transcoder publishing a
	/// catalog from one saturating a GPU.
	#[tokio::test(start_paused = true)]
	async fn reports_active_rungs() {
		let source = source_broadcast(2, 5);

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};

		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = Transcoder::new(source.broadcast.consume(), output, config).unwrap();
		let mut active = transcoder.active();
		let driver = tokio::spawn(transcoder.run());

		// The ladder arrives once resolved, before anyone has asked for a rung.
		let update = active.next().await.unwrap();
		let rendition = update.rendition;
		assert_eq!(rendition.name(), "video/120p");
		assert_eq!(rendition.size().height, 120);
		assert_eq!(rendition.bitrate(), moq_net::bandwidth::Rate::from_bps(100_000));
		assert!(!update.encoding, "encoding before anyone asked");
		assert_eq!(rendition.frames(), 0);

		// Metadata must advance without touching the codec or consuming a session.
		let mut metadata = consumer
			.timestamps("video/120p")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap()
			.ordered();
		let mut group = metadata.next_group().await.unwrap().unwrap();
		assert_eq!(group.start, 5 * FRAME);
		assert!(group.next_frame().await.unwrap().is_none());
		assert!(active.try_next().is_none());
		assert_eq!(rendition.frames(), 0);
		for catalog in [hang::Catalog::DEFAULT_NAME, "catalog"] {
			let mut catalog = consumer.timestamps(catalog).unwrap().subscribe(None).await.unwrap();
			let mut group = catalog.recv_group().await.unwrap().unwrap();
			assert!(group.next_frame().await.unwrap().is_some());
		}

		let mut subscriber = consumer
			.track("video/120p")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap()
			.ordered();
		let update = active.next().await.unwrap();
		assert_eq!(update.rendition.name(), "video/120p");
		assert!(update.encoding);

		// Real frames, so the counters are counting encoding rather than intent.
		let mut group = subscriber.next_group().await.unwrap().unwrap();
		while group.read_frame().await.unwrap().is_some() {}
		assert_eq!(rendition.frames(), 5);
		assert_eq!(rendition.lateness().p99(), None, "cached join");
		assert!(rendition.bytes() > 0);

		media_group(&source._track, Open::Append, testing::frames(10, 5))
			.finish()
			.unwrap();
		let mut group = subscriber.next_group().await.unwrap().unwrap();
		while group.read_frame().await.unwrap().is_some() {}
		assert_eq!(rendition.frames(), 10);
		assert!(rendition.lateness().p99().is_some(), "live after catch-up");

		// Demand gone: the rung stops encoding and the cursor reports the edge.
		drop(group);
		drop(subscriber);
		let update = active.next().await.unwrap();
		assert_eq!(update.rendition.name(), "video/120p");
		assert!(!update.encoding);

		// The rendition is idle, but the totals survive for the final bill.
		assert!(rendition.frames() > 0);
		assert!(rendition.bytes() > 0);

		// Keeping the playlist open cannot extend encoder demand.
		media_group(&source._track, Open::Append, testing::frames(15, 5))
			.finish_at(20 * FRAME)
			.unwrap();
		let mut next = metadata.next_group().await.unwrap().unwrap();
		assert_eq!(next.start, 10 * FRAME);
		assert!(next.next_frame().await.unwrap().is_none());
		let mut next = metadata.next_group().await.unwrap().unwrap();
		assert_eq!(next.start, 15 * FRAME);
		assert!(next.next_frame().await.unwrap().is_none());
		assert_eq!(next.end(), Some(20 * FRAME));
		assert_eq!(rendition.frames(), 10);
		assert!(active.try_next().is_none());

		driver.abort();
	}

	/// A source that resizes mid-stream takes the ladder with it.
	///
	/// A source that changes aspect ratio keeps every rung height while moving
	/// every rung width, so a rung retires and its replacement serves the same
	/// height. That replacement must not reuse the retired track's name: it is a
	/// different picture, and a name always means the same content.
	#[tokio::test(start_paused = true)]
	async fn a_resized_rung_takes_a_fresh_name() {
		let mut source = source_catalog(640, 360);

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};

		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let track = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);

		let derived = await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;
		assert_eq!(
			derived.video.renditions.get("video/120p").and_then(|v| v.coded_width),
			Some(212),
			"640x360 should give 120p a 212 wide picture"
		);
		let mut retired = subscribe(&consumer, "video/120p").await;

		// Same height, wider pixels: 120p stays 120 tall and goes from 212 to 160.
		source.resize(480, 360);

		let derived = await_catalog(&mut catalogs, |snapshot| {
			!snapshot.video.renditions.contains_key("video/120p")
		})
		.await;
		let replacement = derived
			.video
			.renditions
			.get("video/120p.2")
			.expect("the resized rung was not republished under a fresh name");
		assert_eq!(replacement.coded_width, Some(160));
		assert_eq!(replacement.coded_height, Some(120));

		// The retired name is refused rather than finished: its source did not finish. Dropped
		// while read, it is asked for again, and the ladder no longer serves it.
		let ended = kio::clock::timeout(std::time::Duration::from_secs(5), retired.recv_group())
			.await
			.expect("the retired rung never ended its track");
		assert!(
			matches!(ended, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
			"a retired rung is refused as NotFound, since only a source finish ends it: {:?}",
			ended.as_ref().err()
		);

		// The replacement serves under its own name.
		subscribe(&consumer, "video/120p.2").await;

		transcoder.abort();
	}

	/// capture derives its geometry from the window on each open, so the picture a
	/// transcoder advertises a ladder for is routinely not the one it ends up
	/// carrying. The rungs that no longer fit have to retire, the ones that still
	/// do have to keep serving, and the passthrough entry has to follow.
	#[tokio::test]
	async fn ladder_follows_a_source_resize() {
		kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
		let mut source = source_catalog(640, 360);

		let config = Config {
			// 360p is admitted at 640x360 only because its bitrate undercuts the
			// source's; 240p and 120p fit outright.
			ladder: Ladder::new([
				Rung::new(360, moq_net::bandwidth::Rate::from_bps(900_000)),
				Rung::new(240, moq_net::bandwidth::Rate::from_bps(300_000)),
				Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000)),
			])
			.unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: Some(moq_net::path::Relative::new(".").unwrap()),
			..Default::default()
		};

		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let track = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);

		let derived = await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/360p")
		})
		.await;
		assert!(derived.video.renditions.contains_key("video/240p"));
		assert!(derived.video.renditions.contains_key("video/120p"));
		assert_eq!(
			derived.video.renditions.get("video").and_then(|v| v.coded_width),
			Some(640),
			"the passthrough entry should describe the source"
		);

		// Two live subscribers: one on a rung the smaller picture has no room for,
		// one on a rung that survives it unchanged.
		let mut retired = subscribe(&consumer, "video/240p").await;
		let mut kept = subscribe(&consumer, "video/120p").await;

		// 320x180 keeps the source aspect ratio, so 120p stays 212x120 while 360p
		// and 240p are now taller than the source.
		source.resize(320, 180);

		let derived = await_catalog(&mut catalogs, |snapshot| {
			!snapshot.video.renditions.contains_key("video/360p")
		})
		.await;
		assert!(
			!derived.video.renditions.contains_key("video/240p"),
			"240p outlived the resize"
		);
		let rung = derived
			.video
			.renditions
			.get("video/120p")
			.expect("120p was retired too");
		assert_eq!(rung.coded_width, Some(212));
		assert_eq!(rung.coded_height, Some(120));
		assert_eq!(
			derived.video.renditions.get("video").and_then(|v| v.coded_width),
			Some(320),
			"the passthrough entry should follow the source"
		);

		// The retired rung ends its track, so a subscriber reselects rather than
		// stalling. It is refused as NotFound, since its source did not finish and the ladder no
		// longer serves its name.
		let ended = kio::clock::timeout(std::time::Duration::from_secs(5), retired.recv_group())
			.await
			.expect("the retired rung never ended its track");
		assert!(
			matches!(ended, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
			"a retired rung is refused as NotFound, since only a source finish ends it: {:?}",
			ended.as_ref().err()
		);

		// The rung the new picture still fits keeps serving: its subscriber sees
		// nothing at all, since the source has no media. Paused, so the timeout
		// fires only once every task has run; no codec works without media.
		tokio::time::pause();
		assert!(
			kio::clock::timeout(std::time::Duration::from_millis(100), kept.recv_group())
				.await
				.is_err(),
			"a rung that still fits was retired anyway"
		);

		transcoder.abort();
	}

	/// A fetch dropped before its group is encoded never opens that encode, and
	/// the request goes with it. A later fetch of the same group is a new
	/// request: the abandoned one must not still be encoding into the cache,
	/// where this accept would come back `None`.
	#[tokio::test]
	async fn an_abandoned_fetch_encodes_nothing() {
		kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
		let source = source_catalog(320, 240);
		// Held, not served, until the abandoned fetch has let go of it.
		let source_fetches = source._track.requests();

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		// No live groups, so group 7 misses and reaches the fetch handler.
		let rung = consumer.track("video/120p").unwrap();
		rung.info().await.unwrap();

		let fetching = rung.fetch_group(7, None);
		let mut abandoned = kio::clock::timeout(std::time::Duration::from_secs(5), source_fetches.requested_fill())
			.await
			.expect("the fetch never reached the source")
			.expect("the source track closed")
			.expect("a live track");
		assert_eq!(abandoned.start().group, 7);

		// Leave before a single source frame exists. Encoding can only happen
		// if the handler keeps this fetch.
		drop(fetching);
		kio::clock::timeout(std::time::Duration::from_secs(5), async {
			while abandoned.wanted_changed().await.is_some() {}
		})
		.await
		.expect("the abandoned fetch kept its source fetch");

		// The handler dropped the output request with the caller, so this is a
		// fresh request rather than a join of the one still encoding.
		let retry = rung.fetch_group(7, None);
		let fresh = kio::clock::timeout(std::time::Duration::from_secs(5), source_fetches.requested_fill())
			.await
			.expect("the retry never fetched the source")
			.expect("the source track closed")
			.expect("a live track");
		assert_eq!(fresh.start().group, 7);
		drop(abandoned);

		let mut group = fresh
			.accept(7, None)
			.expect("the fresh request lost to the abandoned encode")
			.expect("a fresh group");
		write_keyframe(&mut group);
		group.finish().unwrap();

		let mut fetched = kio::clock::timeout(std::time::Duration::from_secs(5), retry)
			.await
			.expect("the retry stalled")
			.expect("the retry was answered by the abandoned fetch");
		let mut frames = 0;
		while fetched.read_frame().await.expect("the retry's group failed").is_some() {
			frames += 1;
		}
		assert!(frames > 0, "the fresh fetch produced no frames");

		transcoder.abort();
	}

	/// A source group the subscription loses mid-stream costs the rungs that
	/// group alone. A relay gives up a superseded group it could not deliver in
	/// time, which a moq-lite-06 peer reads as `Old`; the shared decode carries
	/// on at the next group instead of ending every rung with it.
	#[tokio::test(start_paused = true)]
	async fn a_lost_source_group_costs_only_that_group() {
		let source = source_catalog(320, 240);

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		// A viewer is the rung's demand, so its live path attaches to the feed.
		let _viewer = subscribe(&consumer, "video/120p").await;
		let mut source_demand = source._track.demand();
		while !source_demand.wanted_changed().await.unwrap() {}
		// What the hop upstream acts on: a superseded group is still worth
		// delivering, so its tail is not given up just because the next one began,
		// but the publisher's history is not: a cold start begins at the live edge.
		let asked = source._track.subscription().expect("the feed's subscription");
		let [
			moq_net::track::Range {
				start: moq_net::track::Start::Live { min, max },
				end: None,
				..
			},
		] = asked.ranges[..]
		else {
			panic!("the feed asks one live join: {:?}", asked.ranges);
		};
		assert_eq!(
			min,
			Some(std::time::Duration::ZERO),
			"a cold start begins at the live edge"
		);
		assert_ne!(
			max,
			Some(std::time::Duration::ZERO),
			"the feed gives up every superseded group"
		);
		assert!(max.is_some(), "the feed asks for its publisher's history");

		// The live path opens output group 0 on the source's first frame.
		let lost = media_group(&source._track, Open::Append, frames(0, 2));
		let rung = consumer.track("video/120p").unwrap();
		let mut edge = rung.clone();
		while edge.largest().await.map(|position| (position.group, position.frame)) != Some((0, 1)) {}

		// The group is lost before its end. The rung aborts its copy right away
		// rather than at a next group that may never come, and never finishes it
		// short: a group name always means the same content.
		lost.abort();
		let partial = async {
			let mut partial = rung.fetch_group(0, None).await?;
			while partial.read_frame().await?.is_some() {}
			moq_net::Result::Ok(())
		};
		assert!(partial.await.is_err(), "the lost group was finished short");

		// The next group arrives whole.
		let next = media_group(&source._track, Open::Append, frames(2, 2));
		next.finish().unwrap();

		loop {
			match edge.largest().await {
				Some(position) if (position.group, position.frame) >= (2 * FRAME, 1) => break,
				Some(_) => {}
				None => panic!("the rung ended with its lost source group"),
			}
		}
		let mut fetched = rung.fetch_group(2 * FRAME, None).await.unwrap();
		let mut frames = 0;
		while fetched.read_frame().await.expect("the next group failed").is_some() {
			frames += 1;
		}
		assert_eq!(frames, 2, "the next group lost frames");

		transcoder.abort();
	}

	/// A rung declares the starts its source skipped between media-timed groups, across a pause
	/// past a whole group's End and past a lost group, so a lite-07 reader of the rung never waits
	/// on them, and ends each group where its source group ended.
	#[tokio::test(start_paused = true)]
	async fn a_rung_skips_what_its_source_skips() {
		const FRAME: u64 = 33_333;
		let source = source_catalog(320, 240);

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));
		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		let viewer = subscribe(&consumer, "video/120p").await;
		let mut source_demand = source._track.demand();
		while !source_demand.wanted_changed().await.unwrap() {}
		let rung = consumer.track("video/120p").unwrap();
		let mut edge = rung.clone();
		let mut reach = async |group: u64| {
			while edge.largest().await.map(|position| position.group) != Some(group) {}
		};

		// Two frames, then a pause: the group ends whole two seconds before the next one starts.
		let first = media_group(&source._track, Open::Append, frames(0, 2));
		first.finish_at(2 * FRAME).unwrap();
		reach(0).await;
		let lost = media_group(&source._track, Open::Append, frames(60, 2));
		reach(60 * FRAME).await;
		lost.abort();
		let last = media_group(&source._track, Open::Append, frames(150, 2));
		last.finish().unwrap();
		reach(150 * FRAME).await;

		assert!(viewer.is_skipped(1..60 * FRAME), "the pause after the whole group");
		assert!(viewer.is_skipped(60 * FRAME + 1..150 * FRAME), "past the lost group");
		assert!(
			!viewer.is_skipped(60 * FRAME..60 * FRAME + 1),
			"the lost group is still a group"
		);

		let mut whole = rung.fetch_group(0, None).await.unwrap();
		while whole.read_frame().await.unwrap().is_some() {}
		assert_eq!(
			whole.end(),
			Some(2 * FRAME),
			"the rung's group ends where its source's did"
		);

		transcoder.abort();
	}

	/// Two transcoders fed the same source publish groups that mirror the
	/// source's keys and timestamps rather than anything numbered per
	/// instance.
	#[tokio::test(start_paused = true)]
	async fn two_instances_mirror_source_groups() {
		let source = source_broadcast(2, 5);
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};

		// Mirrored from the source, not numbered by either instance.
		let expected: Vec<_> = (0..2u64)
			.map(|sequence| {
				(
					sequence * 5 * FRAME,
					(0..5).map(|i| (sequence * 5 + i) as u128 * 33_333).collect::<Vec<_>>(),
				)
			})
			.collect();

		for _ in 0..2 {
			let output = moq_net::broadcast::Info::default().produce();
			let consumer = output.consume();
			let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config.clone()));

			let track = loop {
				match consumer.track(hang::Catalog::DEFAULT_NAME) {
					Ok(track) => break track,
					Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
					Err(err) => panic!("catalog track: {err}"),
				}
			};
			let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
			await_catalog(&mut catalogs, |snapshot| {
				snapshot.video.renditions.contains_key("video/120p")
			})
			.await;

			let rung = consumer.track("video/120p").unwrap();
			let mut groups = Vec::new();
			for sequence in 0..2 {
				let mut fetched = rung.fetch_group(sequence * 5 * FRAME, None).await.unwrap();
				let mut timestamps = Vec::new();
				while let Some(payload) = fetched.read_frame().await.unwrap() {
					let frame = hang::container::Frame::decode(payload.payload).unwrap();
					timestamps.push(frame.timestamp.as_micros().unwrap());
				}
				groups.push((fetched.start, timestamps));
			}

			assert_eq!(groups, expected);
			transcoder.abort();
		}
	}

	/// A source on a nanosecond track keeps its timescale on every rung, so a cold fetch of an
	/// output group transcodes the source group live serves at the same key.
	#[tokio::test(start_paused = true)]
	async fn a_finer_source_fetches_the_group_live_serves() {
		let info = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(moq_net::Timescale::NANO);
		let source = source_broadcast_on(2, 5, info);
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		let instance = || async {
			let output = moq_net::broadcast::Info::default().produce();
			let consumer = output.consume();
			let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config.clone()));
			let track = loop {
				match consumer.track(hang::Catalog::DEFAULT_NAME) {
					Ok(track) => break track,
					Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
					Err(err) => panic!("catalog track: {err}"),
				}
			};
			let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
			await_catalog(&mut catalogs, |snapshot| {
				snapshot.video.renditions.contains_key("video/120p")
			})
			.await;
			let rung = consumer.track("video/120p").unwrap();
			let info = rung.info().await.unwrap();
			assert_eq!(
				info.timescale,
				Some(moq_net::Timescale::NANO),
				"the rung keeps its source's keys"
			);
			(rung, transcoder)
		};
		let timestamps = |mut group: moq_net::group::Consumer| async move {
			let mut timestamps = Vec::new();
			while let Some(payload) = group.read_frame().await.unwrap() {
				let frame = hang::container::Frame::decode(payload.payload).unwrap();
				timestamps.push(frame.timestamp.as_micros().unwrap());
			}
			(group.start, timestamps)
		};
		let expected = |sequence: u64| -> Vec<u128> { (0..5).map(|i| (sequence * 5 + i) as u128 * 33_333).collect() };

		// The live loop serves the latest source group, at its key.
		let (rung, live) = instance().await;
		let mut subscriber = rung
			.subscribe(
				moq_net::track::Subscription::default()
					.with_ranges([moq_net::track::Range::from(moq_net::track::Start::LATEST)]),
			)
			.await
			.unwrap()
			.ordered();
		let group = subscriber.next_group().await.unwrap().unwrap();
		let served = timestamps(group).await;
		assert_eq!(served, (166_665_000, expected(1)));
		live.abort();

		// A fresh instance has neither group cached, so each fetch fills from the source.
		let (rung, cold) = instance().await;
		let fetched = timestamps(rung.fetch_group(166_665_000, None).await.unwrap()).await;
		assert_eq!(fetched, served, "a cold fetch serves what live served at the same key");
		let first = timestamps(rung.fetch_group(0, None).await.unwrap()).await;
		assert_eq!(first, (0, expected(0)));
		cold.abort();
	}

	/// A source moving onto a track that never answers keeps the transcoder serving: rung requests
	/// are still answered, and a newer catalog snapshot drops the move.
	#[tokio::test(start_paused = true)]
	async fn an_unanswered_source_track_leaves_the_ladder_serving() {
		let mut source = source_catalog(320, 240);
		// Serves any track nothing created, and answers none of them.
		let _withheld = source.broadcast.requests();
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: Some(moq_net::path::Relative::new(".").unwrap()),
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));
		let track = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;

		// The source rendition moves onto a track whose info never resolves.
		let mut moved = source.catalog.snapshot().video.renditions["video"].clone();
		moved.track = Some("withheld".into());
		source
			.catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert("video".into(), moved);
		let track = |snapshot: &moq_mux::catalog::hang::Catalog| snapshot.video.renditions["video"].track.clone();
		let wait = std::time::Duration::from_secs(5);
		let derived = kio::clock::timeout(wait, await_catalog(&mut catalogs, |snapshot| track(snapshot).is_some()))
			.await
			.expect("the transcoder follows the snapshot");
		assert!(
			derived.video.renditions.contains_key("video/120p"),
			"the ladder keeps serving until the move resolves"
		);

		kio::clock::timeout(wait, consumer.track("video/120p").unwrap().info())
			.await
			.expect("a rung request is answered while the move waits")
			.unwrap();

		source.resize(320, 240);
		kio::clock::timeout(wait, await_catalog(&mut catalogs, |snapshot| track(snapshot).is_none()))
			.await
			.expect("a newer snapshot drops the move");

		transcoder.abort();
	}

	/// A source that closes while the transcoder waits on its track's timescale ends the
	/// transcoder, even though its catalog track stays open.
	#[tokio::test]
	async fn a_source_closed_before_its_timescale_ends_the_transcoder() {
		kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
		let mut source = source_catalog(320, 240);
		let mut withheld = source.broadcast.requests();
		let mut moved = source.catalog.snapshot().video.renditions["video"].clone();
		moved.track = Some("withheld".into());
		source
			.catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert("video".into(), moved);
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let wait = std::time::Duration::from_secs(5);
		let request = kio::clock::timeout(wait, withheld.requested_track())
			.await
			.expect("the transcoder asks for the source track")
			.unwrap();
		assert_eq!(request.name(), "withheld");
		source.broadcast.close();
		let result = kio::clock::timeout(wait, transcoder)
			.await
			.expect("closing the source ends the transcoder")
			.unwrap();
		assert!(result.is_err(), "a source gone before its ladder is no clean end");
		drop(request);
	}

	/// A source whose codec description changes rebuilds the shared decode, so
	/// every rung retires with it. The picture may not have moved at all, so shape
	/// alone would hand the replacements the names that just ended. They have to be
	/// fresh names for the same reason a resized rung's is.
	#[tokio::test(start_paused = true)]
	async fn a_rebuilt_decode_renames_every_rung() {
		let mut source = source_catalog(320, 240);

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};

		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		let track = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
		await_catalog(&mut catalogs, |snapshot| {
			snapshot.video.renditions.contains_key("video/120p")
		})
		.await;
		let mut retired = subscribe(&consumer, "video/120p").await;

		// Same picture, new out-of-band parameter sets: the rungs still resolve to
		// 160x120, but their decoder is rebuilt so none of them survives.
		source.describe(Some(bytes::Bytes::from_static(&[0x01, 0x42, 0x00, 0x1e])));

		let derived = kio::clock::timeout(
			std::time::Duration::from_secs(5),
			await_catalog(&mut catalogs, |snapshot| {
				snapshot.video.renditions.contains_key("video/120p.2")
			}),
		)
		.await
		.expect("the rebuilt decode kept the retired rung name");
		assert!(
			!derived.video.renditions.contains_key("video/120p"),
			"the retired name is still advertised"
		);
		assert_eq!(
			derived.video.renditions.get("video/120p.2").and_then(|v| v.coded_width),
			Some(160),
			"the replacement should serve the same picture under a new name"
		);

		let ended = kio::clock::timeout(std::time::Duration::from_secs(5), retired.recv_group())
			.await
			.expect("the retired rung never ended its track");
		assert!(
			matches!(ended, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
			"a retired rung is refused as NotFound, since only a source finish ends it: {:?}",
			ended.as_ref().err()
		);
		subscribe(&consumer, "video/120p.2").await;

		transcoder.abort();
	}

	/// A source broadcast whose catalog offers a 1080p H.265 rendition next to a
	/// 360p H.264 one, the way a simulcasting publisher would. The tracks exist
	/// but carry no media, since no rung encodes until someone asks.
	fn mixed_codec_source() -> (
		moq_net::broadcast::Producer,
		moq_mux::catalog::Producer,
		[moq_net::track::Producer; 2],
	) {
		let mut broadcast = moq_net::broadcast::Info::default().produce();
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

		let mut hevc = hang::catalog::VideoConfig::new(hang::catalog::H265 {
			in_band: true,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 120,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		});
		hevc.coded_width = Some(1920);
		hevc.coded_height = Some(1080);
		hevc.bitrate = Some(6_000_000);

		let mut avc = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0,
			level: 30,
		});
		avc.coded_width = Some(640);
		avc.coded_height = Some(360);
		avc.bitrate = Some(1_000_000);

		let mut guard = catalog.modify(None).unwrap();
		guard.video.insert("hevc", hevc).unwrap();
		guard.video.insert("avc", avc).unwrap();
		guard.commit().unwrap();

		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		let tracks = [
			broadcast.create_track("hevc", info.clone()).unwrap(),
			broadcast.create_track("avc", info).unwrap(),
		];
		(broadcast, catalog, tracks)
	}

	/// A larger rendition this host can't decode must not win the source. With
	/// only the software decoder, the 1080p H.265 entry would be chosen, sized a
	/// ladder the H.264 one can't serve, and failed the moment a rung was asked for.
	#[tokio::test(start_paused = true)]
	async fn an_undecodable_larger_rendition_is_not_the_source() {
		let (broadcast, _catalog, _tracks) = mixed_codec_source();

		let config = Config {
			ladder: Ladder::new([
				Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
				Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000)),
			])
			.unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};

		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(broadcast.consume(), output, config));

		let track = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
		let derived = await_catalog(&mut catalogs, |snapshot| !snapshot.video.renditions.is_empty()).await;

		// Sized against the 640x360 H.264 rendition: no room for 720p, and 120p is
		// 212 wide either way.
		let names: Vec<_> = derived.video.renditions.keys().map(String::as_str).collect();
		assert_eq!(
			names,
			["video/120p"],
			"the ladder was sized against the H.265 rendition"
		);

		transcoder.abort();
	}

	/// A decoder forced by name that this build doesn't have leaves nothing to
	/// transcode from, and `run` has to say so rather than wait forever.
	#[tokio::test]
	async fn a_missing_decoder_is_refused() {
		kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
		let (broadcast, _catalog, _tracks) = mixed_codec_source();

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Named("missing".to_string()),
				..Default::default()
			},
			source: None,
			..Default::default()
		};

		let output = moq_net::broadcast::Info::default().produce();
		let result = kio::clock::timeout(
			std::time::Duration::from_secs(5),
			run(broadcast.consume(), output, config),
		)
		.await
		.expect("run kept waiting for a source it can never decode");

		match result {
			// Why the largest rendition's decoder refused.
			Err(Error::Video(moq_video::Error::UnknownDecoder { name, codec, .. })) => {
				assert_eq!(name, "missing");
				assert_eq!(codec, moq_video::decode::Codec::H265);
			}
			other => panic!("expected the decoder's refusal, got {other:?}"),
		}
	}

	/// `run` must terminate (not hang in its shutdown drain) when the source
	/// broadcast goes away, even with a rung task that was never subscribed.
	#[tokio::test(start_paused = true)]
	async fn shuts_down_on_source_end() {
		let source = source_broadcast(1, 3);

		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};

		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

		// Wait until the derivative catalog is up, so the transcoder is past
		// startup and into its serve loop.
		let track = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
		catalogs.next().await.unwrap().unwrap();

		// Drop the source: the catalog track ends and the broadcast closes, so
		// `run` should observe the end and return rather than block in the drain.
		drop(source);

		let result = kio::clock::timeout(std::time::Duration::from_secs(5), transcoder).await;
		result.expect("run did not shut down within 5s").unwrap().unwrap();
	}

	/// A source that closes while its catalog track stays open still ends a serving transcoder.
	#[tokio::test(start_paused = true)]
	async fn a_closed_source_ends_the_serve_loop() {
		let source = source_broadcast(1, 3);
		let config = Config {
			ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			decoder: crate::Decoder {
				backend: moq_video::decode::Backend::Software,
				..Default::default()
			},
			source: None,
			..Default::default()
		};
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));
		let catalog = loop {
			match consumer.track(hang::Catalog::DEFAULT_NAME) {
				Ok(track) => break track,
				Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
				Err(err) => panic!("catalog track: {err}"),
			}
		};
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(catalog);
		await_catalog(&mut catalogs, |snapshot| !snapshot.video.renditions.is_empty()).await;

		source.broadcast.close();
		let result = kio::clock::timeout(std::time::Duration::from_secs(5), transcoder).await;
		result
			.expect("closing the source ends the transcoder")
			.unwrap()
			.unwrap();
		assert!(catalogs.next().await.is_err(), "offline is not a catalog FIN");
		drop(source);
	}

	/// A rung finishes only when its source track finishes. Any other end, here
	/// the source dropping, drops the rung: a finish would declare an end that a
	/// later serve of the same name, starting over, could fall below.
	#[tokio::test(start_paused = true)]
	async fn a_rung_finishes_only_with_its_source() {
		for finish in [true, false] {
			let source = source_catalog(320, 240);
			let config = Config {
				ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
				encoder: crate::Encoder {
					backend: moq_video::encode::Backend::Software,
					..Default::default()
				},
				decoder: crate::Decoder {
					backend: moq_video::decode::Backend::Software,
					..Default::default()
				},
				source: None,
				..Default::default()
			};
			let output = moq_net::broadcast::Info::default().produce();
			let consumer = output.consume();
			let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

			let mut rung = subscribe(&consumer, "video/120p").await;
			let group = media_group(&source._track, Open::Append, frames(0, 1));
			group.finish().unwrap();
			match finish {
				true => drop(source._track.clone().finish().unwrap()),
				false => drop(source._track),
			}

			let ended = loop {
				match rung.recv_group().await {
					Ok(Some(_)) => continue,
					ended => break ended,
				}
			};
			match finish {
				true => assert!(ended.is_ok(), "a finished source finishes the rung"),
				false => assert!(
					ended.is_err(),
					"a dropped source drops the rung: {:?}",
					ended.map(|_| ())
				),
			}
			transcoder.abort();
		}
	}
}
