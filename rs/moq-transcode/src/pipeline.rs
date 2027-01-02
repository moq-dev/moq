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

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use hang::catalog::{Reference, Video, VideoConfig};

use crate::catalog::{self, Names, Published, Withheld};
use crate::feed::{self, Feed};
use crate::{Config, Error, active, decoded, rung, warm};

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
	pub(crate) async fn follow(&mut self, source: &moq_mux::catalog::hang::Catalog) -> Result<Option<Move>, Error> {
		let context = catalog::Context::new(source);
		match self {
			Self::Serving(ladder) => {
				ladder.observe(context);
				Ok(ladder.follow(&source.video).await)
			}
			Self::Waiting(decoders) => {
				let chosen = catalog::choose_source(&source.video, decoders).await?;
				Ok(chosen.map(|(name, rendition)| Move {
					name,
					rendition,
					context,
				}))
			}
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
					next.context,
				)
				.await?;
				*self = Self::Serving(Box::new(ladder));
			}
		}
		Ok(())
	}

	pub(crate) fn size(&self) -> Option<moq_video::Size> {
		let Self::Serving(ladder) = self else { return None };
		Some(moq_video::Size::new(
			ladder.rendition.coded_width?,
			ladder.rendition.coded_height?,
		))
	}

	/// A first pull handle arriving after the ladder started must acquire the feed too.
	pub(crate) fn pictures(&self) -> Option<decoded::Consumer> {
		let Self::Serving(ladder) = self else { return None };
		let decoded = ladder.decoded.as_ref()?;
		let reader = decoded.consume();
		ladder.latest.as_ref()?.bind(&ladder.feed);
		Some(reader)
	}

	pub(crate) fn rungs(&self) -> &[Published] {
		match self {
			Self::Waiting(_) => &[],
			Self::Serving(ladder) => ladder.rungs(),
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
	latest: Option<decoded::Writer>,

	/// The rungs published for it, each with its catalog entry.
	rungs: Vec<Published>,
	/// The track names handed out so far, so a re-resolved rung never reuses one.
	names: Names,
	/// The source catalog around the rendition: the IDs the derivative passes it through under,
	/// which no rung takes (none when it passes nothing through), and its group cadence.
	context: catalog::Context,
	/// The catalog entries probed so far, most recent last, so a rung shape seen
	/// before takes its entry without opening an encoder again. Only the probe is
	/// reused: the rung still takes a fresh name.
	probed: VecDeque<Published>,
	/// The rungs the last resolve withheld for their frame rate cap, by unrevised name, so each
	/// is warned about once until it is offered or withheld for another reason.
	withheld: BTreeMap<String, Withheld>,
	/// What the ladder holds for each rung name, from when it is published warm or first
	/// asked for until it retires. Keyed by name rather than reaped when a task exits, since
	/// the entry a name maps to is always the newest task for it and a signal sent to one
	/// that already ended goes nowhere.
	serving: HashMap<String, Serving>,
	/// Fires once the source catalog has finished, for every rung served off this ladder.
	ending: (tokio::sync::watch::Sender<bool>, rung::Retire),
	/// Opens encoders and decoders ahead of demand, when the config asks for either.
	warmer: Option<warm::Warmer>,
}

/// What a ladder holds for one published rung.
#[derive(Default)]
struct Serving {
	/// The retirement signal of the task serving it, once it has been asked for.
	retired: Option<tokio::sync::watch::Sender<bool>>,
	/// Its encoder between demand sessions, when the transcoder keeps them warm.
	warm: Option<warm::Slot>,
}

/// A ladder that stops serving, the transcoder cancelled included, leaves no
/// rendition reported as published and no encoder warm.
impl Drop for Pipeline {
	fn drop(&mut self) {
		self.retire_all();
	}
}

impl Pipeline {
	/// Resolve the ladder against the chosen source rendition, probing a catalog
	/// entry per rung.
	#[expect(
		clippy::too_many_arguments,
		reason = "crate-private; bundling the source's name, rendition, and context would rewrite every test call site"
	)]
	pub(crate) async fn new(
		source: moq_net::broadcast::Consumer,
		config: Config,
		outputs: Outputs,
		decoders: catalog::Decoders,
		name: String,
		rendition: VideoConfig,
		scale: moq_net::Timescale,
		context: catalog::Context,
	) -> Result<Self, Error> {
		// One shared live decode for every rung of this source: N active rungs
		// share one subscription and one decoder instead of N.
		let (feed, latest) = video_feed(
			&source,
			&config,
			&outputs.active,
			outputs.decoded.as_ref(),
			&name,
			&rendition,
		);

		let warmer = (config.lifecycle.is_warm() || config.decoder.pool.is_some()).then(warm::Warmer::new);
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
			latest,
			rungs: Vec::new(),
			names: Names::default(),
			context: catalog::Context::default(),
			probed: VecDeque::new(),
			withheld: BTreeMap::new(),
			serving: HashMap::new(),
			ending: rung::Retire::channel(),
			warmer,
		};

		ladder.observe(context);

		// `resolve` takes the source it resolves against, since `follow` calls it
		// with one the ladder has not adopted yet. Here it is the ladder's own.
		let (name, rendition) = (ladder.name.clone(), ladder.rendition.clone());
		let rungs = ladder.resolve(&name, &rendition, &[]).await?;
		tracing::info!(source = %ladder.name, rungs = rungs.len(), "transcoding");
		// Publish the ladder before any rung can be asked for, so a cursor holds
		// every handle and can bill a pipeline too short to show up as an edge.
		ladder.active.publish(rungs.iter().map(|published| &published.rung), []);
		ladder.rungs = rungs;
		ladder.warm_decoder();
		ladder.warm_encoders();
		// Only now that the ladder serves: a failed resolve leaves the slot unbound.
		if let Some(latest) = &ladder.latest {
			latest.bind(&ladder.feed);
		}
		Ok(ladder)
	}

	/// Open an idle decoder for the source ahead of demand, when the transcoder pools them.
	fn warm_decoder(&self) {
		if let Some(pool) = self.config.decoder.pool.clone()
			&& let Some(warmer) = &self.warmer
			&& let Some(codec) = catalog::codec(&self.rendition)
		{
			let config = self.config.decoder();
			warmer.decoder(warm::Decoder { pool, config, codec });
		}
	}

	/// Keep an encoder open for every published rung, when the transcoder keeps them warm:
	/// a fresh rung gets a slot to open one in, and a carried one keeps its own.
	fn warm_encoders(&mut self) {
		if !self.config.lifecycle.is_warm() {
			return;
		}
		let (Some(warmer), Some(width), Some(height)) =
			(&self.warmer, self.rendition.coded_width, self.rendition.coded_height)
		else {
			return;
		};
		// The space the source's frames should arrive in: one that differs costs the first
		// viewer another open.
		let color = moq_video::Color::from_catalog(&self.rendition)
			.unwrap_or_else(|| moq_video::Color::infer(moq_video::Size::new(width, height)));
		let mut encoders = Vec::new();
		for Published { rung, .. } in &self.rungs {
			let serving = self.serving.entry(rung.name.clone()).or_default();
			let slot = serving.warm.get_or_insert_with(warm::Slot::new).clone();
			let config = rung::encoder_config(&self.config, rung, color);
			encoders.push((slot, warm::Encoder { config, color }));
		}
		warmer.encoders(encoders);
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
	/// A rung whose probe fails is left out, and probed again on the next snapshot: the
	/// encoder refusing one geometry, such as a sliver below a hardware encoder's minimum,
	/// says nothing about the rest, and one out of sessions takes it later. Only a ladder
	/// whose every fresh probe failed is an error, since that is an encoder that opens at no
	/// size, unless a pull reader needs the decode and the ladder has no rung to keep: the
	/// ladder is then empty, and the feed still binds.
	///
	/// Nothing is committed here: an error leaves the ladder exactly as it was. The
	/// probes that succeeded are remembered regardless, since they describe the
	/// encoder rather than the ladder, and so are the rungs warned about as withheld.
	async fn resolve(
		&mut self,
		source_name: &str,
		source: &VideoConfig,
		carry: &[Published],
	) -> Result<Vec<Published>, Error> {
		let refusable = self.rungs.is_empty() && self.decoded.as_ref().is_some_and(decoded::Producer::wanted);
		let mut resolved = Vec::new();
		let mut withheld = BTreeMap::new();
		let held = catalog::held(carry.iter().map(|published| &published.rung));
		for (configured, rung) in catalog::resolve_configured(
			&self.config.ladder,
			self.config.deinterlace,
			self.config.codec_fallback,
			source_name,
			source,
			&held,
		)? {
			let reason = match rung {
				Ok(rung) if catalog::paces(&rung, self.context.interval) => {
					resolved.push(rung);
					continue;
				}
				Ok(_) => Withheld::ShortGroups,
				Err(reason) => reason,
			};
			let name = catalog::name(configured.output_codec(), configured.short_side, 1);
			if self.withheld.get(&name) != Some(&reason) {
				match reason {
					Withheld::UnknownRate => tracing::warn!(
						rung = %name,
						source = %source_name,
						"withholding a rung with a frame rate cap: the source declares no frame rate"
					),
					Withheld::ShortGroups => tracing::warn!(
						rung = %name,
						source = %source_name,
						interval = ?self.context.interval,
						"withholding a rung with a frame rate cap: the source's groups are too short to meet it"
					),
				}
			}
			withheld.insert(name, reason);
		}
		self.withheld = withheld;

		let mut published = Vec::new();
		let mut refused = None;
		for mut rung in resolved {
			let reused = carry.iter().find(|other| other.rung.same_shape(&rung)).cloned();
			// A carried rung keeps its frame grid, under a new name too: it is the same rung.
			let (entry, anchor) = match reused {
				Some(reused) => {
					// A source rendition that took the name since keeps it, and the rung moves on
					// to a fresh one with the entry it already probed.
					rung.name = match self.context.reserved.contains(&reused.rung.name) {
						false => reused.rung.name,
						true => self.names.mint(&rung, &self.context.reserved),
					};
					let mut entry = reused.entry;
					// Belongs to the source rather than the ladder, so it tracks the
					// source even on a rung that skipped the probe.
					entry.optimize_for_latency = source.optimize_for_latency;
					(entry, reused.anchor)
				}
				None => match self.probe(&rung, source).await {
					// Named only once it serves, so a skipped rung burns no revision.
					Ok(entry) => {
						rung.name = self.names.mint(&rung, &self.context.reserved);
						(entry, rung::Anchor::default())
					}
					Err(err) => {
						tracing::warn!(%err, size = ?rung.size, short_side = rung.short_side, "skipping a rung the encoder refused");
						refused = Some(err);
						continue;
					}
				},
			};
			published.push(Published { rung, entry, anchor });
		}
		if let Some(err) = refused
			&& published.is_empty()
			&& !refusable
		{
			return Err(err);
		}
		catalog::inherit(&mut published, source);
		Ok(published)
	}

	/// The catalog entry for a fresh rung, probing an encoder only for a shape
	/// this ladder has not probed recently.
	///
	/// An encoder kept warm for no viewer may hold the session the probe needs, and the ladder
	/// would then never leave the source it is on. So a refused probe closes one and tries again.
	async fn probe(&mut self, rung: &catalog::Resolved, source: &VideoConfig) -> Result<VideoConfig, Error> {
		let mut entry = match self.probed.iter().find(|probed| probed.rung.same_shape(rung)) {
			Some(probed) => probed.entry.clone(),
			None => {
				let entry = match catalog::rung_entry(rung, source, &self.config).await {
					Err(_) if self.free_session().await => catalog::rung_entry(rung, source, &self.config).await?,
					entry => entry?,
				};
				let capacity = (self.config.ladder.rungs().len() * PROBED_PICTURES).max(1);
				while self.probed.len() >= capacity {
					self.probed.pop_front();
				}
				self.probed.push_back(Published {
					rung: rung.clone(),
					entry: entry.clone(),
					anchor: Default::default(),
				});
				entry
			}
		};
		// Belongs to the source rather than the probe, like on a carried rung.
		entry.optimize_for_latency = source.optimize_for_latency;
		Ok(entry)
	}

	/// Close one idle warm encoder of this ladder for a probe to take its session, and hold off
	/// the ones still to open. Returns whether there was one. [`Self::warm_encoders`] undoes both.
	async fn free_session(&self) -> bool {
		let Some(warmer) = &self.warmer else { return false };
		warmer.encoders([]);
		for slot in self.serving.values().filter_map(|serving| serving.warm.as_ref()) {
			if slot.release().await {
				return true;
			}
		}
		false
	}

	/// The rungs currently published, to fill the derivative catalog with.
	pub(crate) fn rungs(&self) -> &[Published] {
		&self.rungs
	}

	/// The rung to serve a requested track with, or `None` if the ladder has no
	/// such rung right now.
	pub(crate) fn rung(&mut self, name: &str) -> Option<rung::Rung> {
		let published = self.rungs.iter().find(|published| published.rung.name == name)?;
		let (retired, retire) = rung::Retire::channel();
		let serving = self.serving.entry(published.rung.name.clone()).or_default();
		serving.retired = Some(retired);

		Some(rung::Rung {
			linger: self.config.lifecycle.linger(),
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
				anchor: published.anchor.clone(),
				warm: serving.warm.clone(),
			},
			retire,
			ending: self.ending.1.clone(),
		})
	}

	/// Resolve against the source catalog's `context` from the next snapshot on. Its reserved IDs
	/// count only when the derivative passes the source through.
	pub(crate) fn observe(&mut self, mut context: catalog::Context) {
		if self.config.source.is_none() {
			context.reserved = BTreeSet::new();
		}
		if let Some(interval) = context.interval {
			self.active.declare(interval);
		}
		self.context = context;
	}

	/// Stop every rung that no longer encodes the rate it advertises from the source in `video`:
	/// one whose groups the context rules out, or a capped one whose cadence the source's current
	/// rate changed. Done before any source choice or probe that could fail and keep the ladder as
	/// it was. A source on another track or gone is left to the move that follows.
	///
	/// The rungs stay in the ladder, and so retire with it if it is dropped, until the snapshot
	/// commits: returns their names, for [`Self::apply`] to retire along with whatever else the
	/// snapshot changes, or [`Self::retire`] when there is nothing else.
	fn withdraw(&mut self, video: &Video) -> Vec<String> {
		let source = self.serving_source(video);
		let broken: Vec<_> = self
			.rungs
			.iter()
			.filter(|published| match source {
				Some(source) => !catalog::holds(
					&self.config.ladder,
					self.config.deinterlace,
					&published.rung,
					source,
					&self.context,
				),
				None => !catalog::paces(&published.rung, self.context.interval),
			})
			.map(|published| published.rung.name.clone())
			.collect();
		for name in &broken {
			self.stop(name);
		}
		broken
	}

	/// The local rendition in `video` on the track this ladder decodes: the one under its ID while
	/// that still names the track, else any other, since a source may rename a rendition in place.
	fn serving_source<'a>(&self, video: &'a Video) -> Option<&'a VideoConfig> {
		let track = self.rendition.track(&self.name);
		let on_track = |(id, config): &(&String, &VideoConfig)| config.broadcast.is_none() && config.track(id) == track;
		video
			.renditions
			.get_key_value(&self.name)
			.filter(on_track)
			.or_else(|| video.renditions.iter().find(on_track))
			.map(|(_, config)| config)
	}

	/// Retire the `withdrawn` rungs from the ladder, alone.
	fn retire(&mut self, withdrawn: &[String]) {
		self.rungs.retain(|published| !withdrawn.contains(&published.rung.name));
		self.active.publish([], withdrawn.iter().map(String::as_str));
	}

	/// Tell the task serving `name`, if any, that its rung retired, and close the encoder
	/// kept warm for it.
	fn stop(&mut self, name: &str) {
		let Some(serving) = self.serving.remove(name) else {
			return;
		};
		if let Some(retired) = serving.retired {
			let _ = retired.send(true);
		}
		self.cool(serving.warm.as_ref());
	}

	/// Close the encoder in a rung's slot and keep none there again.
	fn cool(&self, slot: Option<&warm::Slot>) {
		if let (Some(warmer), Some(slot)) = (&self.warmer, slot) {
			warmer.retire(slot);
		}
	}

	/// Tell every rung served off this ladder that the source catalog has finished,
	/// and retire them all from the published ladder.
	pub(crate) fn end(&self) {
		self.ending.0.send_replace(true);
		self.retire_all();
	}

	fn retire_all(&self) {
		for serving in self.serving.values() {
			self.cool(serving.warm.as_ref());
		}
		self.active
			.publish([], self.rungs.iter().map(|published| published.rung.name.as_str()));
	}

	/// Resolve the ladder again against a new source catalog snapshot.
	///
	/// Every usable snapshot of the same stream resolves again: a rung that comes out as it was
	/// carries on without a probe, and one withdrawn or refused before returns under a fresh name.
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
		let withdrawn = self.withdraw(video);
		let (name, rendition) = match catalog::follow_source(video, &self.name, &mut self.decoders).await {
			Ok(Some(chosen)) => chosen,
			// Nothing transcodable in this snapshot: keep serving the ladder we
			// have rather than tearing it down over an edit the source may undo.
			other => {
				let err = other.err().map(tracing::field::display);
				tracing::debug!(err, "no transcodable rendition in the catalog update");
				self.retire(&withdrawn);
				return None;
			}
		};
		// A different track, or a different codec on the same one: every rung is
		// decoding the wrong thing, so all of them retire whatever they resolve to
		// and none of their names carries forward.
		let rebuilt = rendition.track(&name) != self.rendition.track(&self.name)
			|| !catalog::same_stream(&self.rendition, &rendition);
		if rebuilt {
			self.retire(&withdrawn);
			// It may key its groups in another timescale.
			return Some(Move {
				name,
				rendition,
				context: self.context.clone(),
			});
		}
		self.apply(name, rendition, false, self.scale, &withdrawn).await;
		None
	}

	/// Finish a move [`Self::follow`] returned, in the timescale its track turned out to have.
	pub(crate) async fn adopt(&mut self, next: Move, scale: moq_net::Timescale) {
		self.apply(next.name, next.rendition, true, scale, &[]).await;
	}

	/// Move the ladder onto a source rendition, rebuilding the shared decode when `rebuilt`.
	/// The `withdrawn` rungs retire in the same change, whether or not the rest resolves.
	async fn apply(
		&mut self,
		name: String,
		rendition: VideoConfig,
		rebuilt: bool,
		scale: moq_net::Timescale,
		withdrawn: &[String],
	) {
		let carry = match rebuilt {
			true => Vec::new(),
			false => self
				.rungs
				.iter()
				.filter(|published| !withdrawn.contains(&published.rung.name))
				.cloned()
				.collect(),
		};

		// Resolve against the new source before committing to it, so a failure
		// leaves the ladder exactly as it was and the next snapshot tries again.
		// Probing opens a real encoder, and a picture this machine cannot encode at
		// is a reason to keep serving the ladder that works, not to end the
		// broadcast.
		let rungs = match self.resolve(&name, &rendition, &carry).await {
			Ok(resolved) => resolved,
			Err(err) => {
				tracing::warn!(%err, source = %name, "could not resolve a ladder for the new source");
				self.retire(withdrawn);
				self.warm_encoders();
				return;
			}
		};

		if rebuilt {
			let names: Vec<_> = self.serving.keys().cloned().collect();
			for name in &names {
				self.stop(name);
			}
			let (feed, latest) = video_feed(
				&self.source,
				&self.config,
				&self.active,
				self.decoded.as_ref(),
				&name,
				&rendition,
			);
			self.feed = feed;
			self.latest = latest;
			// The old feed may keep decoding for a retiring rung's last group, but the
			// pull handles take only this one's pictures from here on.
			if let Some(latest) = &self.latest {
				latest.bind(&self.feed);
			}
		}
		self.name = name;
		self.rendition = rendition;
		self.scale = scale;

		// Retire whatever the new ladder does not carry forward: a height it has no
		// room for, and a height it kept at a picture it is no longer serving,
		// whose replacement is a fresh name. Either way the track ends, so a
		// subscriber reselects the way it would on any other rendition change.
		let retired: Vec<_> = self
			.rungs
			.iter()
			.filter(|published| !rungs.iter().any(|other| other.rung == published.rung))
			.map(|published| published.rung.name.clone())
			.collect();
		for name in &retired {
			self.stop(name);
		}

		match retired.is_empty() && rungs.len() == self.rungs.len() {
			true => tracing::debug!(source = %self.name, rungs = rungs.len(), "ladder unchanged"),
			false => tracing::info!(source = %self.name, rungs = rungs.len(), "source changed; ladder resolved again"),
		}
		self.active.publish(
			rungs.iter().map(|published| &published.rung),
			retired.iter().map(String::as_str),
		);
		self.rungs = rungs;
		if rebuilt {
			self.warm_decoder();
		}
		self.warm_encoders();
	}
}

/// The shared live decode of source rendition `name`, with its writer into the pull slot
/// for the caller to bind once the feed is the ladder's.
fn video_feed(
	source: &moq_net::broadcast::Consumer,
	config: &Config,
	active: &active::Producer,
	decoded: Option<&decoded::Producer>,
	name: &str,
	rendition: &VideoConfig,
) -> (Feed, Option<decoded::Writer>) {
	let latest = decoded.map(decoded::Producer::writer);
	let options = feed::VideoOptions {
		decoder: config.decoder(),
		latest: latest.clone(),
		decoded: active.decoded(),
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
	/// The source catalog around the rendition in the snapshot that asked for the move.
	context: catalog::Context,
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
mod withheld_test;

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
			Default::default(),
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
				Default::default(),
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

	/// A source drifting across a bitrate step keeps its rungs under the names they serve, and one
	/// falling under them replaces them with cheaper ones under fresh names.
	#[tokio::test]
	async fn a_drifting_source_keeps_its_capped_rungs() {
		let source = moq_net::broadcast::Info::default().produce();
		let config = crate::testing::software(&[120, 180]);
		let decoders = catalog::Decoders::new(config.decoder());
		let at = |bitrate| {
			let mut video = video(640, 360);
			video.bitrate = Some(bitrate);
			video
		};
		let mut pipeline = Pipeline::new(
			source.consume(),
			config,
			Outputs::default(),
			decoders,
			"video".into(),
			at(132_000),
			hang::container::TIMESCALE,
			Default::default(),
		)
		.await
		.unwrap();
		for (bitrate, expected) in [
			(132_000, [("video/120p", 65_536), ("video/180p", 131_072)]),
			(135_000, [("video/120p", 65_536), ("video/180p", 131_072)]),
			// Under the step, which the rungs must stay below.
			(130_000, [("video/120p.2", 49_152), ("video/180p.2", 98_304)]),
			// Back over it, and the cheaper rungs hold.
			(132_000, [("video/120p.2", 49_152), ("video/180p.2", 98_304)]),
			(130_000, [("video/120p.2", 49_152), ("video/180p.2", 98_304)]),
		] {
			let mut snapshot = Video::default();
			snapshot.insert("video", at(bitrate)).unwrap();
			assert!(pipeline.follow(&snapshot).await.is_none());
			let rungs: Vec<_> = pipeline
				.rungs()
				.iter()
				.map(|published| (published.rung.name.as_str(), published.entry.bitrate.unwrap()))
				.collect();
			assert_eq!(rungs, expected, "{bitrate}");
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
				Default::default(),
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
			Default::default(),
		)
		.await
		.expect("a pull reader keeps a ladder the encoder refuses");
		assert!(pulled.rungs().is_empty());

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

	/// A source that shrinks under a rung retires it at once, even when every rung that would replace
	/// it is refused: a failed resolve keeps the ladder, but never a rung that would upscale.
	#[tokio::test]
	async fn a_shrinking_source_retires_a_larger_rung_when_its_replacements_are_refused() {
		let source = moq_net::broadcast::Info::default().produce();
		let mut h265 = Rung::new(360, moq_net::bandwidth::Rate::from_bps(300_000));
		// openh264 encodes H.264 alone, so the software encoder refuses this rung.
		h265.codec = Some(moq_video::encode::Codec::H265);
		let config = Config {
			ladder: Ladder::new([Rung::new(720, moq_net::bandwidth::Rate::from_bps(500_000)), h265]).unwrap(),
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
			video(1280, 720),
			hang::container::TIMESCALE,
			Default::default(),
		)
		.await
		.unwrap();
		let names = |pipeline: &Pipeline| -> Vec<String> {
			pipeline
				.rungs()
				.iter()
				.map(|published| published.rung.name.clone())
				.collect()
		};
		assert_eq!(names(&pipeline), ["video/720p"]);
		let handle = active.consume().try_next().unwrap().rendition;

		let mut snapshot = Video::default();
		snapshot.insert("video", video(854, 480)).unwrap();
		assert!(pipeline.follow(&snapshot).await.is_none(), "a resize keeps the stream");
		assert!(names(&pipeline).is_empty(), "the 720p rung upscales a 480p source");
		assert!(!handle.published());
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
			Default::default(),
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
