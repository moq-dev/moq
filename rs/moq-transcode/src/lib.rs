//! Just-in-time live transcoding for hang broadcasts.
//!
//! [`run`] consumes a source broadcast and fills a derivative broadcast: a
//! catalog advertising video rungs and optional [`Config::audio`] targets,
//! plus references back to the source renditions, and one output track per
//! rung. Audio-only sources need no video encoder or video track. The catalog
//! advertises the codecs each encoder opens before any media is encoded:
//!
//! - A subscription reaching the live edge attaches the rung to a shared decode
//!   (one subscription and one decoder per source, no matter how many rungs
//!   are active); each rung resizes and encodes its own copy, group for group,
//!   finishing the current group unless it stalls after live demand ends.
//!   A [`Lifecycle`] can keep the session encoding across brief gaps in live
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
//! Linux, VideoToolbox on macOS, Media Foundation on Windows), with default
//! `kodecs-h264` software H.264 decoding and opt-in software H.264 encoding
//! (`openh264` or `kodecs-h264-encode`). NVDEC can deinterlace
//! before scaling and pass CUDA frames directly to NVENC. Other decoders
//! use a CPU filter when deinterlacing. Set [`Config::output`] to `Output::Cpu`
//! to always decode to CPU pixels and resize there.

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

pub mod active;
pub mod decoded;
pub mod ladder;

mod audio;
mod catalog;
mod config;
mod error;
mod feed;
mod pipeline;
mod rung;
mod thumbnail;
mod warm;
use thumbnail::Thumbnail;
#[cfg(test)]
mod testing;

use moq_mux::catalog::Stream as _;

pub use config::{AudioRung, Config, Decoder, Encoder, Lifecycle, Sessions};
pub use ladder::{Ladder, ResolveOptions, Rung};
pub use moq_video::Deinterlace;

pub use error::Error;

/// How [`run`] or [`Transcoder::run`] stopped without an error.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOutcome {
	/// Serving stopped after usable media appeared.
	///
	/// The derivative is finalized only when the source catalog ended cleanly. An
	/// aborted source or an expired closing grace period leaves the derivative
	/// unfinished even though serving has stopped.
	Finished,
	/// The source ended before it advertised usable media.
	NoSource,
}

/// Transcode `source` into `output` as described by [`Transcoder::run`].
///
/// A shorthand for [`Transcoder::new`] followed by [`Transcoder::run`], for a
/// caller with nothing to observe.
pub async fn run(
	source: moq_net::broadcast::Consumer,
	output: moq_net::broadcast::Producer,
	config: Config,
) -> Result<RunOutcome, Error> {
	Transcoder::new(source, output, config)?.run().await
}

/// A transcoder, split from the future that drives it.
///
/// Reads the source catalog, publishes the derivative catalog (selected rungs
/// plus source renditions referenced via [`Config::source`]),
/// and starts encoding each rung when a consumer asks for it. By default
/// the rung finishes its open group unless it stalls after demand ends. [`Config::lifecycle`]
/// can keep it encoding across gaps, or its encoder open for the next viewer.
/// The caller chooses where to announce `output`.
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
	/// also returns [`RunOutcome::Finished`] once serving, leaving the derivative
	/// unfinished. A catalog that ends before advertising usable media returns
	/// [`RunOutcome::NoSource`].
	pub async fn run(mut self) -> Result<RunOutcome, Error> {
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
					if state != State::Serving || source.is_closed() {
						request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
					} else if let Some(rung) = video.rung(request.name()) {
						tasks.spawn(rung::serve(rung, request));
					} else if let Some(task) = derived.audio.serve(source, request, config.lifecycle.linger()) {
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
					Ok(None) if state == State::Waiting => {
						output.close();
						return Ok(RunOutcome::NoSource);
					}
					Ok(None) => {
						moving = None;
						video.end();
						derived.audio.end();
						finished_thumbnail = thumbnail.finish()?;
						derived.finish()?;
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
		Ok(RunOutcome::Finished)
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
mod tests;
