//! The seam between an SRT byte stream and the MoQ origin.
//!
//! Semantic mode demuxes and remuxes program tracks. Passthrough keeps one
//! track of verbatim packets and releases them on their original PCR clock.

use std::time::Duration;

use bytes::Bytes;
use moq_mux::container::{Frame, export::Delay, ts};
use moq_net::origin;

use crate::Result;

mod join;

/// Which programs of a multi-program MPEG-TS an ingest publishes.
///
/// Without one, a semantic ingest whose PAT lists more than one program fails with
/// [`ts::Error::MultiplePrograms`] rather than merging unrelated clocks onto one broadcast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
	/// Only the program with this PAT program number, on the ingest's path.
	One(u16),
	/// Every program the first PAT lists, each as its own broadcast under the ingest's path:
	/// `live/cam0` publishes `live/cam0/1`, `live/cam0/2`, ... (`event.hang` publishes
	/// `event/1.hang`, keeping the catalog suffix last).
	All,
}

/// Publishes an MPEG-TS source into the origin: one broadcast, or one per program.
///
/// Each chunk is handed straight to the TS importer, which consumes whole
/// transport packets and retains any partial trailing packet internally for the
/// next call (the same pattern `moq-cli import ... stdin ts` uses against stdin).
/// Each broadcast is announced once its catalog goes out.
/// [`Self::finish`] keeps the finished broadcasts up for a linger; dropping the
/// publisher ends them and unannounces their paths.
///
/// In semantic mode a change of source ([`ts::Republished`]), such as a changeover between two encoders whose
/// clocks were never locked, finishes the broadcast and republishes the rest of the input on
/// the same path under a new identity, on the same connection. [`Program::All`] still ends the
/// ingest there.
pub struct Publisher {
	importer: Importer,
	// The importer's per-stream counters, logged as `moq import ts` logs them, under a
	// span naming the path, since one server carries many ingests.
	log: ts::stats::Log,
	sampled: moq_net::clock::Instant,
	span: tracing::Span,
}

/// The whole multiplex or a semantic program selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImportMode {
	/// Demux the feed semantically, optionally selecting a program.
	Semantic(Option<Program>),
	/// Carry the complete multiplex verbatim.
	Passthrough,
}

impl Default for ImportMode {
	fn default() -> Self {
		Self::Semantic(None)
	}
}

struct Multiplex {
	route: origin::Route,
	catalog: moq_mux::catalog::Producer<ts::Ext>,
	pending: Option<moq_net::track::Consumer>,
}

impl Multiplex {
	// A reconnect must not replace the current feed until it has a track to serve.
	fn announce(&mut self) -> Result<bool> {
		if let Some(track) = &mut self.pending {
			if !matches!(
				track.poll_largest(&kio::Waiter::noop()),
				std::task::Poll::Ready(Some(_))
			) {
				return Ok(false);
			}
			self.route.announce()?;
			self.pending = None;
		}
		Ok(true)
	}
}

enum Importer {
	Passthrough(Box<ts::Passthrough>, Box<Multiplex>),
	One(Box<ts::Republish>),
	/// Each program's broadcast is created once the first PAT names it, and announced once its PMT
	/// declares its tracks.
	All(Box<ts::Programs>),
}

/// What a finished [`Publisher`] holds to keep serving its broadcasts.
pub(crate) struct Ended(#[expect(dead_code, reason = "held so finished tracks stay servable")] EndedKind);

enum EndedKind {
	Passthrough {
		_finished: Box<ts::PassthroughFinished>,
		_mux: Box<Multiplex>,
	},
	One {
		_finished: Box<ts::RepublishFinished>,
	},
	All {
		_finished: Box<ts::ProgramsFinished>,
	},
}

impl Publisher {
	/// Wire up the TS importer and catalog for `path` on `origin`, announcing the broadcast once
	/// its catalog goes out, or each program's for [`Program::All`].
	///
	/// `config` is the catalog the importer publishes into: max age
	/// (`with_max_age`) and the connection allocator passthrough tracks claim on
	/// (`with_bandwidth`).
	pub fn new(
		origin: &origin::Producer,
		path: &str,
		config: moq_mux::catalog::Config,
		selection: ImportMode,
	) -> Result<Self> {
		let name = moq_net::Path::new(path).map_err(moq_net::Error::from)?;
		let importer = match selection {
			ImportMode::Passthrough => {
				let route = origin.route(name.as_str(), origin::RouteOptions::hidden())?;
				let config = config.with_catalog(hang::Catalog::<ts::Ext>::default());
				let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), config)?;
				let import = ts::Passthrough::new(route.broadcast().clone(), catalog.reserve())?;
				let pending = Some(route.broadcast().consume().track(hang::Catalog::DEFAULT_NAME)?);
				tracing::info!(%path, identity = ?route.broadcast().info().identity, "publishing passthrough broadcast");
				Importer::Passthrough(
					Box::new(import),
					Box::new(Multiplex {
						route,
						catalog,
						pending,
					}),
				)
			}
			// `ts::Programs` mints an identity per program.
			ImportMode::Semantic(Some(Program::All)) => {
				tracing::info!(%path, "publishing ingest broadcasts");
				Importer::All(Box::new(ts::Programs::new(origin.clone(), name, config)))
			}
			ImportMode::Semantic(program) => {
				// Each identity is its own publisher, so an encoder reconnecting under the same
				// stream id, or a source whose clock stepped, replaces the stale broadcast instead
				// of resuming into it.
				let mut republish = ts::Republish::new(origin.clone(), name, moq_net::Identity::random(), config)
					.map_err(moq_mux::Error::from)?;
				if let Some(Program::One(program)) = program {
					republish = republish.with_program(program);
				}
				tracing::info!(%path, ?program, identity = %republish.identity(), "publishing ingest broadcast");
				Importer::One(Box::new(republish))
			}
		};

		Ok(Self {
			importer,
			log: ts::stats::Log::default(),
			sampled: moq_net::clock::Instant::now(),
			span: tracing::info_span!("srt", %path),
		})
	}

	/// Feed a chunk of MPEG-TS bytes (one SRT payload) into the importer, sent at `sent` when the
	/// transport says, so each semantic broadcast starts at the send time rather than after
	/// the receive latency.
	///
	/// `decode_at` drains `data` fully, buffering any partial trailing packet in
	/// its own internal scratch, so there's nothing to retain here. Once every
	/// [`ts::stats::Log::INTERVAL`] it also logs what moved in the importer's
	/// per-stream counters.
	pub fn feed(&mut self, data: Bytes, sent: Option<kio::clock::Wall>) -> Result<()> {
		match &mut self.importer {
			Importer::Passthrough(import, mux) => {
				import.decode(&data)?;
				mux.announce()?;
			}
			Importer::One(republish) => {
				let mut data = &data[..];
				while let Some(republished) = republish.decode_at(data, sent).map_err(moq_mux::Error::from)? {
					let identity = republish.identity();
					self.span.in_scope(|| {
						self.log.finish(&republished.stats);
						tracing::warn!(step = %republished.step, %identity, "the source changed; republishing");
					});
					self.log = ts::stats::Log::default();
					data = &[];
				}
			}
			Importer::All(programs) => programs.decode_at(&data, sent).map_err(moq_mux::Error::from)?,
		}
		if self.sampled.elapsed() >= ts::stats::Log::INTERVAL {
			self.sampled = moq_net::clock::Instant::now();
			let stats = match &self.importer {
				Importer::One(republish) => republish.stats(),
				Importer::All(programs) => programs.stats(),
				Importer::Passthrough(..) => return Ok(()),
			};
			let _span = self.span.enter();
			self.log.sample(stats);
		}
		Ok(())
	}

	/// Flush any buffered media and finish every track, the catalogs included, keeping each
	/// finished broadcast up for `linger`.
	pub fn finish(self, linger: Duration) -> Result<moq_mux::Linger<Ended>> {
		self.complete(linger, false)
	}

	/// Finish already-decoded media on cooperative stop without flushing cut trailing PES or
	/// failing if no track was declared yet.
	pub fn finish_partial(self, linger: Duration) -> Result<moq_mux::Linger<Ended>> {
		self.complete(linger, true)
	}

	fn complete(self, linger: Duration, partial: bool) -> Result<moq_mux::Linger<Ended>> {
		let Self {
			importer, log, span, ..
		} = self;
		let (ended, broadcasts, stats) = match importer {
			Importer::Passthrough(import, mut mux) => {
				let finished = if partial {
					import.finish_partial()?
				} else {
					import.finish()?
				};
				if !partial && !mux.announce()? {
					return Err(moq_mux::Error::from(ts::Error::Empty("the first passthrough group")).into());
				}
				mux.catalog.finish()?;
				let broadcasts = vec![mux.route.broadcast().clone()];
				let ended = Ended(EndedKind::Passthrough {
					_finished: Box::new(finished),
					_mux: mux,
				});
				return Ok(moq_mux::Linger::new(broadcasts, ended, linger));
			}
			Importer::One(republish) => {
				let finished = if partial {
					republish.finish_partial()
				} else {
					republish.finish()
				}
				.map_err(moq_mux::Error::from)?;
				let broadcasts = vec![finished.broadcast().clone()];
				let stats = finished.stats();
				(
					Ended(EndedKind::One {
						_finished: Box::new(finished),
					}),
					broadcasts,
					stats,
				)
			}
			Importer::All(programs) => {
				let finished = if partial {
					programs.finish_partial()
				} else {
					programs.finish()
				}
				.map_err(moq_mux::Error::from)?;
				let (broadcasts, stats) = (finished.broadcasts(), finished.stats());
				(
					Ended(EndedKind::All {
						_finished: Box::new(finished),
					}),
					broadcasts,
					stats,
				)
			}
		};
		// The drain at end of input can publish a frame nothing vouched for.
		span.in_scope(|| log.finish(&stats));
		Ok(moq_mux::Linger::new(broadcasts, ended, linger))
	}
}

/// The least delay an egress muxes at, `moq export ts`'s default: the send-ahead that fills a
/// receiver's buffers comes out of the delay, and a broadcast-sized CPB needs a second of it.
const MIN_DELAY: Duration = Duration::from_secs(1);

/// How an egress treats its broadcast ending or being replaced.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Options {
	/// Release the original packets instead of remuxing program tracks.
	pub passthrough: bool,
	/// The negotiated SRT send latency, floored at [`MIN_DELAY`] only when remuxing.
	pub latency: Duration,
	/// How long to wait for the broadcast to come back once it ends.
	pub follow: Duration,
	/// Follow another identity replacing the broadcast, as a full program switch.
	pub stitch: bool,
	/// Which broadcast to start on.
	pub join: Join,
	/// Initial remux padding ceiling from the negotiated rate.
	pub max_mux_rate: Option<u64>,
}

/// Which broadcast an egress starts on. One it already plays drains to its end either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Join {
	/// Whichever serves the path, one that already finished included.
	#[default]
	Any,
	/// One still producing media, waiting past any that finished.
	Live,
}

/// Follow the path across publisher changes in either output mode.
pub(crate) enum Subscriber {
	Semantic(Box<ts::Follower<ts::Export<moq_mux::catalog::Consumer<ts::Ext>>>>),
	Passthrough(Box<ts::Follower<ts::Release>>),
}

impl Options {
	fn follow<T: ts::Followed>(self, export: T) -> Result<Box<ts::Follower<T>>> {
		Ok(Box::new(
			ts::Follower::new(export)?
				.with_follow(self.follow)
				.with_stitch(self.stitch),
		))
	}
}

impl Subscriber {
	/// Returns `Ok(None)` if the broadcast can never be served (path outside the
	/// consumer's scope, or the origin closed). Otherwise waits for the broadcast
	/// to be announced, so a caller may connect before the publisher does, and with
	/// [`Join::Live`] for one still producing media.
	pub(crate) async fn new(origin: &origin::Consumer, path: &str, options: Options) -> Result<Option<Self>> {
		let Ok(mut following) = origin.follow(path, None) else {
			return Ok(None);
		};

		// Join the broadcast once announced. The export resolves any referenced sibling
		// broadcast (the catalog `broadcast` field) through the same origin. The first identity
		// followed may be a cold claim's, which the catalog follows onto its job; the follower
		// governs every change after that.
		let (source, _probe) = match options.join {
			Join::Any => match following.available().await {
				Ok(Some(broadcast)) => (moq_mux::Source::new(origin.clone(), broadcast), None),
				// The first change is always an identity.
				Ok(None) => return Ok(None),
				Err(moq_net::Error::Closed) => return Ok(None),
				Err(err) => return Err(err.into()),
			},
			Join::Live => match join::live(origin, &mut following, options.passthrough).await? {
				Some(live) => (live.source, Some(live.probe)),
				None => return Ok(None),
			},
		};
		let format = moq_mux::catalog::CatalogFormat::Hang;
		Ok(Some(if options.passthrough {
			let release = ts::Release::new(source, format, options.latency).await?;
			Self::Passthrough(options.follow(release)?)
		} else {
			let catalog = source.catalog::<ts::Ext>(format).await?;
			let export = ts::Export::new(source, catalog).with_delay(Delay::Fixed(options.latency.max(MIN_DELAY)))?;
			let export = match options.max_mux_rate {
				Some(rate) => export.with_max_mux_rate(rate),
				None => export,
			};
			Self::Semantic(options.follow(export)?)
		}))
	}

	/// Pull the next paced run, or `None` once the broadcast ends with nothing to follow. Its
	/// timestamp is the time it paces on: a remuxed run's program clock
	/// ([`ts::Export::clock`]), which keeps counting through the runs before the media's zero,
	/// and a passthrough run's media timestamp. Dropping the future before it resolves loses
	/// nothing.
	pub async fn next(&mut self) -> Result<Option<Frame>> {
		Ok(match self {
			Self::Semantic(follower) => follower.next().await?.map(|mut frame| {
				frame.timestamp = follower.export().clock().unwrap_or(frame.timestamp);
				frame
			}),
			Self::Passthrough(follower) => follower.next().await?,
		})
	}

	/// The source clock generation of the last run returned by [`next`](Self::next).
	pub fn discontinuity(&self) -> u64 {
		match self {
			Self::Semantic(follower) => follower.export().discontinuity(),
			Self::Passthrough(follower) => follower.export().discontinuity(),
		}
	}
}

#[cfg(test)]
mod test;
