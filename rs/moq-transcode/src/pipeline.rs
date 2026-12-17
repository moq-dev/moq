//! The ladder a transcoder publishes for one source, and the rungs serving it.
//!
//! The ladder is sized against the source picture, so it has to follow it.
//! An on-demand `moq_video::encode::publish_capture` opens its source twice
//! (once to probe the mode, once when the first subscriber arrives), and a window
//! capture derives its geometry from the window on every open, so the picture a
//! ladder was resolved against is routinely not the one the source ends up
//! carrying. A reconnecting publisher and a renegotiated screen share do the
//! same thing later in the stream.
//!
//! So every source catalog snapshot re-resolves the ladder and diffs it: rungs
//! the new picture has no room for retire, rungs it makes room for are added,
//! and the rest carry on untouched. A rung whose picture changed retires and its
//! replacement is published under a fresh name, because a name always means the
//! same content (see [`catalog::Names`]).

use std::collections::{HashMap, VecDeque};

use hang::catalog::{Reference, Video, VideoConfig};

/// Picture identity for ladder follow: enabling, disabling, or re-ranking a rendition is not a
/// source change.
fn same_picture(a: &VideoConfig, b: &VideoConfig) -> bool {
	let mut a = a.clone();
	let mut b = b.clone();
	a.enabled = true;
	b.enabled = true;
	a.preference = 0;
	b.preference = 0;
	a == b
}

use crate::catalog::{self, Names, Published};
use crate::feed::{self, Feed};
use crate::measure::Measured;
use crate::{Config, Error, active, decoded, rung};

/// How many source pictures' worth of probed rung entries a ladder remembers.
///
/// A source flapping between a few sizes (a window capture being dragged, a
/// publisher renegotiating back and forth) resolves the same rung shapes over
/// and over, and each probe opens a real encoder serially on the transcoder's
/// one loop. Bounded so a source cycling through endless sizes cannot grow it.
const PROBED_PICTURES: usize = 4;

/// The first picture and later source moves both wait for a track timescale.
/// An audio ladder can already be serving during either wait.
pub(crate) enum VideoState {
	Waiting(catalog::Decoders),
	Serving(Box<Pipeline>),
}

impl VideoState {
	pub(crate) async fn follow(&mut self, video: &Video) -> Result<Option<Move>, Error> {
		match self {
			Self::Serving(ladder) => Ok(ladder.follow(video).await),
			Self::Waiting(decoders) => match catalog::choose_source(video, decoders).await {
				Ok((name, rendition)) => Ok(Some(Move { name, rendition })),
				Err(Error::NoSource) => Ok(None),
				Err(err) => Err(err),
			},
		}
	}

	pub(crate) async fn adopt(
		&mut self,
		next: Move,
		scale: moq_net::Timescale,
		source: &moq_net::broadcast::Consumer,
		config: &Config,
		outputs: &Outputs,
	) -> Result<(), Error> {
		match self {
			Self::Serving(ladder) => ladder.adopt(next, scale).await,
			Self::Waiting(decoders) => {
				let ladder = Pipeline::new(
					source.clone(),
					config.clone(),
					outputs.clone(),
					decoders.clone(),
					next.name,
					next.rendition,
					scale,
				)
				.await?;
				*self = Self::Serving(Box::new(ladder));
			}
		}
		Ok(())
	}

	pub(crate) fn rungs(&self) -> &[Published] {
		match self {
			Self::Waiting(_) => &[],
			Self::Serving(ladder) => ladder.rungs(),
		}
	}

	/// The serving source's rate, once measured. See [`Pipeline::measured`].
	pub(crate) async fn measured(&mut self) {
		match self {
			Self::Waiting(_) => std::future::pending().await,
			Self::Serving(ladder) => ladder.measured().await,
		}
	}

	/// Fill in the serving source's measured rate. See [`Pipeline::fill`].
	pub(crate) fn fill(&self, video: &mut Video) -> bool {
		match self {
			Self::Waiting(_) => false,
			Self::Serving(ladder) => ladder.fill(video),
		}
	}

	pub(crate) fn rung(&mut self, name: &str) -> Option<rung::Rung> {
		match self {
			Self::Waiting(_) => None,
			Self::Serving(ladder) => ladder.rung(name),
		}
	}

	pub(crate) fn end(&self) {
		if let Self::Serving(ladder) = self {
			ladder.end();
		}
	}
}

/// What a transcoder reports beside its output broadcast, shared by every ladder it serves.
#[derive(Clone, Default)]
pub(crate) struct Outputs {
	/// Which renditions are encoding.
	pub(crate) active: active::Producer,
	/// The newest decoded source picture, once a pull handle was asked for.
	pub(crate) decoded: Option<decoded::Producer>,
}

/// Everything a transcoder publishes for one source rendition.
pub(crate) struct Pipeline {
	source: moq_net::broadcast::Consumer,
	config: Config,
	active: active::Producer,
	decoded: Option<decoded::Producer>,
	/// Which codecs this host decodes, so a catalog edit never probes again.
	decoders: catalog::Decoders,

	/// The catalog ID of the source rendition the rungs are sized against.
	name: String,
	rendition: VideoConfig,
	/// Its track's timescale, which every rung's output takes.
	scale: moq_net::Timescale,
	/// The shared live decode of that rendition: one subscription and one
	/// decoder for every rung serving off it.
	feed: Feed,

	/// The rungs published for it, each with its catalog entry.
	rungs: Vec<Published>,
	/// The track names handed out so far, so a re-resolved rung never reuses one.
	names: Names,
	/// The catalog entries probed so far, most recent last, so a rung shape seen
	/// before takes its entry without opening an encoder again. Only the probe is
	/// reused: the rung still takes a fresh name.
	probed: VecDeque<Published>,
	/// The retirement signal for each rung name being served. Keyed by name
	/// rather than reaped when a task exits, since the entry a name maps to is
	/// always the newest task for it and a signal sent to one that already ended
	/// goes nowhere.
	serving: HashMap<String, tokio::sync::watch::Sender<bool>>,
	/// Whether the ladder left out a rung whose probe failed, so a later snapshot of the
	/// same picture tries it again: an encoder out of sessions refuses a size it takes later.
	incomplete: bool,
	/// Fires once the source catalog has finished, for every rung served off this ladder.
	ending: (tokio::sync::watch::Sender<bool>, rung::Retire),
	/// The source's frame rate where its catalog declares none.
	rate: Rate,
}

/// What the ladder knows of its source's frame rate beyond what the source catalog declares.
enum Rate {
	/// The feed measures it from the whole groups it reads next.
	Measuring(tokio::sync::oneshot::Receiver<Measured>),
	/// Measured on a source picture of `size`, which a resize measures again.
	Measured {
		size: (Option<u32>, Option<u32>),
		measured: Measured,
	},
}

/// A ladder that stops serving, the transcoder cancelled included, leaves no
/// rendition reported as published.
impl Drop for Pipeline {
	fn drop(&mut self) {
		self.retire_all();
	}
}

impl Pipeline {
	/// Resolve the ladder against the chosen source rendition, probing a catalog
	/// entry per rung.
	pub(crate) async fn new(
		source: moq_net::broadcast::Consumer,
		config: Config,
		outputs: Outputs,
		decoders: catalog::Decoders,
		name: String,
		rendition: VideoConfig,
		scale: moq_net::Timescale,
	) -> Result<Self, Error> {
		// One shared live decode for every rung of this source: N active rungs
		// share one subscription and one decoder instead of N.
		let (feed, latest) = video_feed(&source, &config, outputs.decoded.as_ref(), &name, &rendition);
		let rate = Rate::Measuring(feed.measure());

		let mut ladder = Self {
			source,
			config,
			active: outputs.active,
			decoded: outputs.decoded,
			decoders,
			name,
			rendition,
			scale,
			feed,
			rungs: Vec::new(),
			names: Names::default(),
			probed: VecDeque::new(),
			serving: HashMap::new(),
			incomplete: false,
			ending: rung::Retire::channel(),
			rate,
		};

		// `resolve` takes the source it resolves against, since `follow` calls it
		// with one the ladder has not adopted yet. Here it is the ladder's own.
		let (name, rendition) = (ladder.name.clone(), ladder.rendition.clone());
		let (rungs, complete) = ladder.resolve(&name, &rendition, &[]).await?;
		ladder.incomplete = !complete;
		tracing::info!(source = %ladder.name, rungs = rungs.len(), "transcoding");
		// Publish the ladder before any rung can be asked for, so a cursor holds
		// every handle and can bill a pipeline too short to show up as an edge.
		ladder.active.publish(rungs.iter().map(|published| &published.rung), []);
		ladder.rungs = rungs;
		// Only now that the ladder serves: a failed resolve leaves the slot unbound.
		if let Some(latest) = latest {
			latest.bind(&ladder.feed);
		}
		Ok(ladder)
	}

	/// Resolve the configured rungs against a source rendition.
	///
	/// `carry` is the published ladder a rung may carry forward from: one that
	/// comes out identical to a rung in it keeps that rung's name and catalog
	/// entry, so it serves on untouched and pays for no second probe. Anything
	/// else is a fresh incarnation and takes a name the ladder has never handed
	/// out. Pass an empty slice when every rung is retiring regardless of shape,
	/// since a name one of them was serving can never come back.
	///
	/// A rung whose probe fails is left out: the encoder refusing one geometry, such
	/// as a sliver below a hardware encoder's minimum, says nothing about the rest.
	/// Only a ladder whose every fresh probe failed is an error, since that is an
	/// encoder that opens at no size, unless a pull reader needs the decode and the
	/// ladder has no rung to keep: the ladder is then empty and incomplete, for a later
	/// snapshot to probe again, and the feed still binds.
	///
	/// Nothing is committed here: an error leaves the ladder exactly as it was. The
	/// probes that succeeded are remembered regardless, since they describe the
	/// encoder rather than the ladder. Returns the rungs, and whether none was left out.
	async fn resolve(
		&mut self,
		source_name: &str,
		source: &VideoConfig,
		carry: &[Published],
	) -> Result<(Vec<Published>, bool), Error> {
		let refusable = self.rungs.is_empty() && self.decoded.as_ref().is_some_and(decoded::Producer::wanted);
		let resolved = catalog::resolve_rungs(&self.config.ladder, self.config.deinterlace, source_name, source)?;

		let mut published = Vec::new();
		let mut refused = None;
		for mut rung in resolved {
			let reused = carry.iter().find(|other| other.rung.same_shape(&rung)).cloned();
			let entry = match reused {
				Some(reused) => {
					rung.name = reused.rung.name;
					let mut entry = reused.entry;
					// Belongs to the source rather than the ladder, so it tracks the
					// source even on a rung that skipped the probe.
					entry.optimize_for_latency = source.optimize_for_latency;
					rung.advertise(&mut entry);
					entry
				}
				None => match self.probe(&rung, source).await {
					// Named only once it serves, so a skipped rung burns no revision.
					Ok(entry) => {
						rung.name = self.names.mint(rung.short_side);
						entry
					}
					Err(err) => {
						tracing::warn!(%err, size = ?rung.size, short_side = rung.short_side, "skipping a rung the encoder refused");
						refused = Some(err);
						continue;
					}
				},
			};
			published.push(Published { rung, entry });
		}
		let complete = match refused {
			Some(err) if published.is_empty() && !refusable => return Err(err),
			refused => refused.is_none(),
		};
		catalog::inherit(&mut published, source);
		Ok((published, complete))
	}

	/// The catalog entry for a fresh rung, probing an encoder only for a shape
	/// this ladder has not probed recently.
	async fn probe(&mut self, rung: &catalog::Resolved, source: &VideoConfig) -> Result<VideoConfig, Error> {
		let mut entry = match self.probed.iter().find(|probed| probed.rung.same_shape(rung)) {
			Some(probed) => probed.entry.clone(),
			None => {
				let entry = catalog::rung_entry(rung, source, &self.config).await?;
				let capacity = (self.config.ladder.rungs().len() * PROBED_PICTURES).max(1);
				while self.probed.len() >= capacity {
					self.probed.pop_front();
				}
				self.probed.push_back(Published {
					rung: rung.clone(),
					entry: entry.clone(),
				});
				entry
			}
		};
		// Belongs to the source rather than the probe, like on a carried rung.
		entry.optimize_for_latency = source.optimize_for_latency;
		rung.advertise(&mut entry);
		Ok(entry)
	}

	/// The rungs currently published, to fill the derivative catalog with.
	pub(crate) fn rungs(&self) -> &[Published] {
		&self.rungs
	}

	/// Resolves once the feed has measured the source's frame rate, for the caller to [`fill`](Self::fill)
	/// into the latest source snapshot and follow it again. Pending while measured, so it resolves once
	/// per source picture. The feed measures only while a rung is live, so an idle ladder never asks.
	pub(crate) async fn measured(&mut self) {
		let Rate::Measuring(receiver) = &mut self.rate else {
			return std::future::pending().await;
		};
		// Dropped only with a feed being replaced, which asks again.
		let Ok(measured) = receiver.await else {
			return std::future::pending().await;
		};
		tracing::debug!(source = %self.name, ?measured, "measured the source rate");
		self.rate = Rate::Measured {
			size: (self.rendition.coded_width, self.rendition.coded_height),
			measured,
		};
	}

	/// Fill in the frame rate the source rendition in `video` leaves undeclared from the measured one,
	/// returning whether it was. Applied to every snapshot before it is followed, so the ladder
	/// resolves against, and the derivative lists, the same rate the snapshot after it does.
	pub(crate) fn fill(&self, video: &mut Video) -> bool {
		let Rate::Measured { size, measured } = &self.rate else {
			return false;
		};
		let Some(config) = video.renditions.get_mut(&self.name) else {
			return false;
		};
		if config.track(&self.name) != self.rendition.track(&self.name)
			|| !catalog::same_stream(&self.rendition, config)
			|| (config.coded_width, config.coded_height) != *size
		{
			return false;
		}
		let before = config.framerate;
		measured.fill(config);
		before != config.framerate
	}

	/// The rung to serve a requested track with, or `None` if the ladder has no
	/// such rung right now.
	pub(crate) fn rung(&mut self, name: &str) -> Option<rung::Rung> {
		let published = self.rungs.iter().find(|published| published.rung.name == name)?;
		let (retired, retire) = rung::Retire::channel();
		self.serving.insert(published.rung.name.clone(), retired);

		Some(rung::Rung {
			linger: self.config.effective_linger(),
			source: self.rendition.track(&self.name).to_string(),
			feed: self.feed.clone(),
			broadcast: self.source.clone(),
			scale: self.scale,
			media: rung::Video {
				config: self.rendition.clone(),
				transcode: self.config.clone(),
				active: self.active.clone(),
				rendition: self.active.rendition(&published.rung),
				info: published.rung.clone(),
			},
			retire,
			ending: self.ending.1.clone(),
		})
	}

	/// Tell every rung served off this ladder that the source catalog has finished,
	/// and retire them all from the published ladder.
	pub(crate) fn end(&self) {
		self.ending.0.send_replace(true);
		self.retire_all();
	}

	fn retire_all(&self) {
		self.active
			.publish([], self.rungs.iter().map(|published| published.rung.name.as_str()));
	}

	/// Resolve the ladder again against a new source catalog snapshot.
	///
	/// A move onto another track, or another stream on it, waits on that track's timescale, which
	/// may take a round trip or never come. So it is returned rather than awaited, for the caller
	/// to resolve with [`timescale`] while it keeps serving and to finish with [`Self::adopt`].
	pub(crate) async fn follow(&mut self, video: &Video) -> Option<Move> {
		let next = self.reresolve(video).await;
		// The feed stays, so a session that failed while a pull handle held it starts again
		// here rather than in a loop of its own. A move replaces it instead, and a rung that
		// lost its session listens again on its own.
		if next.is_none() && self.decoded.as_ref().is_some_and(decoded::Producer::wanted) {
			self.feed.revive();
		}
		next
	}

	async fn reresolve(&mut self, video: &Video) -> Option<Move> {
		let (name, rendition) = match catalog::follow_source(video, &self.name, &mut self.decoders).await {
			Ok(chosen) => chosen,
			// Nothing transcodable in this snapshot: keep serving the ladder we
			// have rather than tearing it down over an edit the source may undo.
			Err(err) => {
				tracing::debug!(%err, "no transcodable rendition in the catalog update");
				return None;
			}
		};
		if name == self.name && same_picture(&rendition, &self.rendition) {
			// The picture the ladder already serves, so only a rung left out before is new.
			if self.incomplete {
				self.apply(name, rendition, false, self.scale).await;
				return None;
			}
			catalog::inherit(&mut self.rungs, &rendition);
			self.rendition = rendition;
			return None;
		}

		// A different track, or a different codec on the same one: every rung is
		// decoding the wrong thing, so all of them retire whatever they resolve to
		// and none of their names carries forward.
		let rebuilt = rendition.track(&name) != self.rendition.track(&self.name)
			|| !catalog::same_stream(&self.rendition, &rendition);
		if rebuilt {
			// It may key its groups in another timescale.
			return Some(Move { name, rendition });
		}
		self.apply(name, rendition, false, self.scale).await;
		None
	}

	/// Finish a move [`Self::follow`] returned, in the timescale its track turned out to have.
	pub(crate) async fn adopt(&mut self, next: Move, scale: moq_net::Timescale) {
		self.apply(next.name, next.rendition, true, scale).await;
	}

	/// Move the ladder onto a source rendition, rebuilding the shared decode when `rebuilt`.
	async fn apply(&mut self, name: String, rendition: VideoConfig, rebuilt: bool, scale: moq_net::Timescale) {
		let carry = match rebuilt {
			true => Vec::new(),
			false => self.rungs.clone(),
		};

		// Resolve against the new source before committing to it, so a failure
		// leaves the ladder exactly as it was and the next snapshot tries again.
		// Probing opens a real encoder, and a picture this machine cannot encode at
		// is a reason to keep serving the ladder that works, not to end the
		// broadcast.
		let (rungs, complete) = match self.resolve(&name, &rendition, &carry).await {
			Ok(resolved) => resolved,
			Err(err) => {
				tracing::warn!(%err, source = %name, "could not resolve a ladder for the new source");
				return;
			}
		};

		if rebuilt {
			for retired in self.serving.values() {
				let _ = retired.send(true);
			}
			self.serving.clear();
			let (feed, latest) = video_feed(&self.source, &self.config, self.decoded.as_ref(), &name, &rendition);
			self.feed = feed;
			// The old feed may keep decoding for a retiring rung's last group, but the
			// pull handles take only this one's pictures from here on.
			if let Some(latest) = latest {
				latest.bind(&self.feed);
			}
		}
		// A new stream, or the same at a new size, may run at another rate.
		let size = (rendition.coded_width, rendition.coded_height);
		if rebuilt || matches!(&self.rate, Rate::Measured { size: measured, .. } if *measured != size) {
			self.rate = Rate::Measuring(self.feed.measure());
		}
		self.name = name;
		self.rendition = rendition;
		self.scale = scale;
		self.incomplete = !complete;

		// Retire whatever the new ladder does not carry forward: a height it has no
		// room for, and a height it kept at a picture it is no longer serving,
		// whose replacement is a fresh name. Either way the track ends, so a
		// subscriber reselects the way it would on any other rendition change.
		// A carried rung keeps its name, and only a carried rung has it, even when
		// its advertised frame rate moved.
		let mut retired = Vec::new();
		for published in &self.rungs {
			if rungs.iter().any(|other| other.rung.name == published.rung.name) {
				continue;
			}
			if let Some(retired) = self.serving.remove(&published.rung.name) {
				let _ = retired.send(true);
			}
			retired.push(published.rung.name.as_str());
		}

		tracing::info!(source = %self.name, rungs = rungs.len(), "source changed; ladder resolved again");
		self.active
			.publish(rungs.iter().map(|published| &published.rung), retired);
		self.rungs = rungs;
	}
}

/// The shared live decode of source rendition `name`, with its writer into the pull slot
/// for the caller to bind once the feed is the ladder's.
fn video_feed(
	source: &moq_net::broadcast::Consumer,
	config: &Config,
	decoded: Option<&decoded::Producer>,
	name: &str,
	rendition: &VideoConfig,
) -> (Feed, Option<decoded::Writer>) {
	let latest = decoded.map(decoded::Producer::writer);
	let options = feed::VideoOptions {
		decoder: config.decoder(),
		latest: latest.clone(),
	};
	let feed = Feed::new(
		source.clone(),
		rendition.track(name).to_string(),
		rendition.clone(),
		options,
	);
	(feed, latest)
}

/// A source rendition the ladder moves onto once its track's timescale is known.
pub(crate) struct Move {
	name: String,
	rendition: VideoConfig,
}

impl Move {
	/// The source track whose timescale the move waits on.
	pub(crate) fn track(&self) -> &str {
		self.rendition.track(&self.name)
	}
}

/// The timescale of the source track `track`, for its rungs to key their groups in, so each output
/// group has its source group's key. Resolved once per source rendition rather than per request,
/// so a rung request is answered at once and an idle rung holds nothing of its source.
///
/// A scale-less source's keys aren't times, but the frames decoded from it are, so its rungs are
/// in the container's microseconds, and its keys pass through as they are.
pub(crate) fn timescale(
	source: &moq_net::broadcast::Consumer,
	track: &str,
) -> impl Future<Output = Result<moq_net::Timescale, Error>> + Send + 'static {
	let track = source.track(track);
	async move {
		let info = track?.info().await?;
		Ok(info.timescale.unwrap_or(hang::container::TIMESCALE))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Ladder, Rung};

	fn video(width: u32, height: u32) -> VideoConfig {
		let mut video = VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0,
			level: 30,
		});
		video.coded_width = Some(width);
		video.coded_height = Some(height);
		video.bitrate = Some(1_000_000);
		video.framerate = Some(30.0);
		video
	}

	/// A source flapping between two sizes resolves the same two rung shapes
	/// over and over. Each shape is probed once, and every name retired before
	/// it encoded leaves the meters, so neither grows with the flapping.
	#[tokio::test]
	async fn a_flapping_source_probes_each_shape_once() {
		let source = moq_net::broadcast::Info::default().produce();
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
		let active = active::Producer::default();
		let decoders = catalog::Decoders::new(config.decoder());
		let mut pipeline = Pipeline::new(
			source.consume(),
			config,
			Outputs {
				active: active.clone(),
				..Default::default()
			},
			decoders,
			"video".into(),
			video(640, 360),
			hang::container::TIMESCALE,
		)
		.await
		.unwrap();

		// Watching across the resizes, without subscribing to the output.
		let mut watching = active.consume();
		let mut published = std::collections::BTreeMap::new();
		for (width, height) in [(480, 360), (640, 360), (480, 360), (640, 360)] {
			let mut snapshot = Video::default();
			snapshot.insert("video", video(width, height)).unwrap();
			assert!(pipeline.follow(&snapshot).await.is_none(), "a resize keeps the stream");
			while let Some(update) = watching.try_next() {
				published.insert(update.rendition.name().to_string(), update.published);
			}
		}
		// Every retired incarnation was reported retired, so the watcher's view is the live ladder.
		let live: Vec<_> = published
			.iter()
			.filter(|(_, published)| **published)
			.map(|(name, _)| name.as_str())
			.collect();
		assert_eq!(live, ["video/120p.5"]);
		assert!(published.len() > 1, "the watcher saw retirements");

		// A fresh name per incarnation, but only one probe per picture.
		assert_eq!(pipeline.rungs()[0].rung.name, "video/120p.5");
		assert_eq!(pipeline.probed.len(), 2);

		// Only the rung still published is reported; the retired ones never encoded.
		let mut cursor = active.consume();
		assert_eq!(cursor.try_next().unwrap().rendition.name(), "video/120p.5");
		assert!(cursor.try_next().is_none());
	}

	/// A source catalog declaring no frame rate leaves its rungs encoding at 30 fps. A measured 30 fps
	/// confirms that, so every rung keeps its name, track, and meter, and only advertises the rate. A
	/// rate the encoders don't run at is a new encode under fresh names, and a declared value wins
	/// over the measure. Only a declared bitrate drops rungs, never an unknown one.
	#[tokio::test]
	async fn a_measured_frame_rate_renames_only_a_new_encode() {
		let source = moq_net::broadcast::Info::default().produce();
		let config = Config {
			ladder: Ladder::new([
				Rung::new(120, moq_net::bandwidth::Rate::from_bps(300_000)),
				Rung::new(240, moq_net::bandwidth::Rate::from_bps(3_000_000)),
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
		let snapshot = |bitrate: Option<u64>, framerate: Option<f64>| {
			let mut snapshot = Video::default();
			let mut rendition = video(640, 360);
			rendition.bitrate = bitrate;
			rendition.framerate = framerate;
			snapshot.insert("video", rendition).unwrap();
			snapshot
		};
		let active = active::Producer::default();
		let decoders = catalog::Decoders::new(config.decoder());
		let mut pipeline = Pipeline::new(
			source.consume(),
			config,
			Outputs {
				active: active.clone(),
				..Default::default()
			},
			decoders,
			"video".into(),
			snapshot(None, None).renditions["video"].clone(),
			hang::container::TIMESCALE,
		)
		.await
		.unwrap();
		let ladder = |pipeline: &Pipeline| {
			pipeline
				.rungs()
				.iter()
				.map(|published| (published.rung.name.clone(), published.entry.framerate))
				.collect::<Vec<_>>()
		};
		let named = |names: [&str; 2], framerate| names.map(|name| (name.to_string(), framerate));
		assert_eq!(ladder(&pipeline), named(["video/120p", "video/240p"], None));
		// A viewer is playing the 120p rung, which has encoded on its meter.
		let playing = pipeline.rung("video/120p").unwrap();
		let (serving, handle) = (playing.retire, playing.media.rendition);
		let encoding = active.attach(&handle);
		encoding.produced(3, 3_000, None);
		assert_eq!(handle.framerate(), None);
		let mut cursor = active.consume();
		while cursor.try_next().is_some() {}

		// Nothing to fill in before the feed has measured.
		let mut unhinted = snapshot(None, None);
		assert!(!pipeline.fill(&mut unhinted));

		// Stand in for the feed, measuring the 30 fps the rungs already encode at.
		let (measure, receiver) = tokio::sync::oneshot::channel();
		pipeline.rate = Rate::Measuring(receiver);
		measure.send(Measured { framerate: Some(30.0) }).unwrap();
		pipeline.measured().await;
		assert!(pipeline.fill(&mut unhinted));
		assert_eq!(unhinted.renditions["video"].bitrate, None);
		assert!(pipeline.follow(&unhinted).await.is_none());
		assert_eq!(ladder(&pipeline), named(["video/120p", "video/240p"], Some(30.0)));
		assert!(!serving.is_fired(), "the playing rung was retired");
		assert!(cursor.try_next().is_none(), "a meter was retired or minted");
		// Its meter is the same one, counters intact, now advertising the rate.
		assert_eq!(handle.framerate(), Some(moq_video::FrameRate::new(30, 1).unwrap()));
		assert!(handle.published());
		assert_eq!((handle.frames(), handle.bytes()), (3, 3_000));
		let current = active.rendition(&pipeline.rungs()[0].rung);
		assert_eq!((current.name(), current.frames()), ("video/120p", 3));
		assert_eq!(current.framerate(), handle.framerate());

		// The next unhinted snapshot fills in the same rate, so nothing moves.
		let mut unhinted = snapshot(None, None);
		assert!(pipeline.fill(&mut unhinted));
		assert!(pipeline.follow(&unhinted).await.is_none());
		assert_eq!(ladder(&pipeline), named(["video/120p", "video/240p"], Some(30.0)));

		// A declared rate wins over the measure, and one the encoders don't run at is a new encode.
		let mut declared = snapshot(None, Some(60.0));
		assert!(!pipeline.fill(&mut declared));
		assert!(pipeline.follow(&declared).await.is_none());
		assert_eq!(ladder(&pipeline), named(["video/120p.2", "video/240p.2"], Some(60.0)));
		assert!(serving.is_fired());

		// A declared bitrate still drops the rung that would only cost more.
		assert!(pipeline.follow(&snapshot(Some(1_500_000), Some(60.0))).await.is_none());
		assert_eq!(ladder(&pipeline), [("video/120p.2".to_string(), Some(60.0))]);
	}

	/// A ladder that stops serving, because the source ended or the transcoder was cancelled,
	/// leaves no rendition published, so a caller pricing the ladder stops counting it.
	#[tokio::test]
	async fn an_ended_or_dropped_ladder_publishes_nothing() {
		let source = moq_net::broadcast::Info::default().produce();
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
		for end in [true, false] {
			let active = active::Producer::default();
			let pipeline = Pipeline::new(
				source.consume(),
				config.clone(),
				Outputs {
					active: active.clone(),
					..Default::default()
				},
				catalog::Decoders::new(config.decoder()),
				"video".into(),
				video(640, 360),
				hang::container::TIMESCALE,
			)
			.await
			.unwrap();
			let mut cursor = active.consume();
			let handle = cursor.try_next().unwrap().rendition;
			assert!(handle.published());

			match end {
				true => pipeline.end(),
				false => drop(pipeline),
			}
			assert!(!handle.published(), "end: {end}");
			let update = cursor.try_next().unwrap();
			assert_eq!(update.rendition.name(), handle.name());
			assert!(!update.published);
		}
	}

	/// A rung the encoder refuses, here one past openh264's largest picture, is left out rather
	/// than failing the rung beside it. Only a ladder the encoder refuses whole is an error.
	#[tokio::test]
	async fn an_unprobeable_rung_leaves_the_rest_of_the_ladder() {
		let source = moq_net::broadcast::Info::default().produce();
		let ladder = |rungs: &[u32]| Config {
			ladder: Ladder::new(
				rungs
					.iter()
					.map(|side| Rung::new(*side, moq_net::bandwidth::Rate::from_bps(u64::from(*side) * 500))),
			)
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
		let pipeline = |config: Config| {
			let decoders = catalog::Decoders::new(config.decoder());
			// 16:1, so the 1024p rung is 16384x1024, wider than openh264's 3840.
			Pipeline::new(
				source.consume(),
				config,
				Outputs::default(),
				decoders,
				"video".into(),
				video(32768, 2048),
				hang::container::TIMESCALE,
			)
		};

		let both = pipeline(ladder(&[1024, 128])).await.unwrap();
		let names: Vec<_> = both
			.rungs()
			.iter()
			.map(|published| published.rung.name.as_str())
			.collect();
		assert_eq!(names, ["video/128p"]);
		assert!(pipeline(ladder(&[1024])).await.is_err(), "no rung encodes");

		// A pull reader still needs the decode: the refused ladder is empty and probed again later.
		let slot = decoded::Producer::default();
		let _reader = slot.consume();
		let config = ladder(&[1024]);
		let decoders = catalog::Decoders::new(config.decoder());
		let mut pulled = Pipeline::new(
			source.consume(),
			config,
			Outputs {
				decoded: Some(slot),
				..Default::default()
			},
			decoders,
			"video".into(),
			video(32768, 2048),
			hang::container::TIMESCALE,
		)
		.await
		.expect("a pull reader keeps a ladder the encoder refuses");
		assert!(pulled.rungs().is_empty());
		assert!(pulled.incomplete, "a refused ladder is probed again");

		// Still refused on the source's next track, which the reader follows all the same.
		let mut snapshot = Video::default();
		snapshot.insert("next", video(32768, 2048)).unwrap();
		let next = pulled.follow(&snapshot).await.expect("another track is a move");
		pulled.adopt(next, hang::container::TIMESCALE).await;
		assert_eq!(
			pulled.name, "next",
			"a refused ladder stranded the reader on the old track"
		);
	}

	/// Each rung keys its groups in its source track's timescale, so a ladder following the source
	/// onto another track takes that track's.
	#[tokio::test]
	async fn a_rung_takes_its_source_tracks_timescale() {
		let source = moq_net::broadcast::Info::default().produce();
		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		let _micro = source.create_track("video", info.clone()).unwrap();
		let _nano = source
			.create_track("nano", info.with_timescale(moq_net::Timescale::NANO))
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
		let decoders = catalog::Decoders::new(config.decoder());
		let mut pipeline = Pipeline::new(
			source.consume(),
			config,
			Outputs::default(),
			decoders,
			"video".into(),
			video(640, 360),
			hang::container::TIMESCALE,
		)
		.await
		.unwrap();
		let scale = |pipeline: &mut Pipeline| {
			let name = pipeline.rungs()[0].rung.name.clone();
			pipeline.rung(&name).unwrap().scale
		};
		assert_eq!(scale(&mut pipeline), hang::container::TIMESCALE);

		let mut snapshot = Video::default();
		snapshot.insert("nano", video(640, 360)).unwrap();
		let next = pipeline
			.follow(&snapshot)
			.await
			.expect("another track waits on its timescale");
		assert_eq!(scale(&mut pipeline), hang::container::TIMESCALE, "nothing moved yet");
		let resolved = timescale(&source.consume(), next.track()).await.unwrap();
		pipeline.adopt(next, resolved).await;
		assert_eq!(pipeline.name, "nano");
		assert_eq!(scale(&mut pipeline), moq_net::Timescale::NANO);
	}
}
