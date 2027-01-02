//! The [`Player`] handle and what it reports.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use moq_mux::catalog::CatalogFormat;

use crate::media::{Inputs, Media};
use crate::output::{Event, Output, Playing};
use crate::playback::Kind;
use crate::timeline::Playhead;
use crate::{Error, audio, video};

/// How far past the shared delay auto playback observes late audio: the arrival
/// estimate's 2 s ceiling, so every frame late enough to move the target is measured.
const REACH: Duration = Duration::from_secs(2);

/// How many [`Utterance`](audio::Utterance)s wait for a reader before newer ones are dropped.
const UTTERANCES: usize = 256;

/// How far playback trails the live edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Delay {
	/// Follow the larger of the audio and video arrival estimates, so bursty media gets a
	/// buffer deep enough to play through its bursts.
	Auto {
		/// The final shared delay never falls below this value.
		min: Option<Duration>,
		/// The final shared delay never exceeds this value. Late media can be skipped.
		max: Option<Duration>,
	},
	/// Held at exactly this, which is also video's staleness budget.
	Fixed(Duration),
}

impl Default for Delay {
	fn default() -> Self {
		Self::Auto { min: None, max: None }
	}
}

/// How a [`Player`] plays.
///
/// `#[non_exhaustive]`: construct via [`Config::new`] and set fields.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// How far playback trails the live edge. A speaker (`Output::Speaker`) holds at least
	/// [`MIN_LATENCY`](moq_audio::playout::MIN_LATENCY) until its device reports a latency,
	/// whatever this says; pulled PCM is held at exactly this.
	pub delay: Delay,
	/// How far audio may trail the clock before it skips onto it, or zero to turn the
	/// time stretch off. After a stall audio slows down rather than dropping what
	/// arrives late, then speeds up until it is back on the clock.
	pub stretch: Duration,
	/// How far future media may arrive ahead of playback without advancing the clock.
	/// Defaults to zero for live playback. This adds no startup delay.
	pub lookahead: Duration,
	/// The catalog format, or `None` to detect it from the path's suffix.
	pub catalog: Option<CatalogFormat>,
	/// Which renditions may play, by name and codec. A medium it leaves out never
	/// plays; within one, the player picks among those it keeps. Both by default.
	pub select: moq_mux::select::Broadcast,
	/// How video decodes: the backend, the device, and what each picture is. A
	/// renderer asks for what it imports (`moq_video::render::output`).
	pub video: moq_video::decode::Config,
	/// Where audio goes.
	pub audio: audio::Output,
	/// The connection's receivers, to claim a slice of its receive estimate from
	/// (`moq_tokio::Connection::viewers`): video plays the best rendition the slice
	/// funds, after the audio it covers, and switches as it moves. `None` claims
	/// nothing, so video plays the best rendition the catalog ranks.
	pub viewers: Option<moq_net::bandwidth::Viewers>,
}

impl Config {
	/// Play video and audio, sending audio to `audio`, which has no default: pulled PCM
	/// and a speaker are read differently, so the caller says which it reads.
	pub fn new(audio: audio::Output) -> Self {
		Self {
			delay: Delay::Auto { min: None, max: None },
			stretch: moq_audio::playout::DEFAULT_STRETCH,
			lookahead: Duration::ZERO,
			catalog: None,
			select: moq_mux::select::Broadcast::default()
				.video(Default::default())
				.audio(Default::default()),
			video: Default::default(),
			audio,
			viewers: None,
		}
	}

	/// Whether audio is mixed into PCM the caller pulls.
	fn pulls_pcm(&self) -> bool {
		matches!(self.audio, audio::Output::Pcm(_)) && self.select.has_audio()
	}

	/// The fixed playout delay, or `None` to estimate it.
	pub(crate) fn fixed_delay(&self) -> Option<Duration> {
		match self.delay {
			Delay::Auto { .. } => None,
			Delay::Fixed(delay) => Some(delay),
		}
	}

	pub(crate) fn is_auto(&self) -> bool {
		matches!(self.delay, Delay::Auto { .. })
	}

	pub(crate) fn min_delay(&self) -> Duration {
		match self.delay {
			Delay::Auto { min, .. } => min.unwrap_or_default(),
			Delay::Fixed(delay) => delay,
		}
	}

	pub(crate) fn max_bound(&self) -> Option<Duration> {
		match self.delay {
			Delay::Auto { max, .. } => max,
			Delay::Fixed(delay) => Some(delay),
		}
	}

	/// How long a stalled audio group is waited on before it is skipped. An
	/// automatic maximum uses that cap plus stretch or lookahead, while an
	/// unbounded automatic delay uses [`REACH`] and its configured minimum.
	pub(crate) fn max_delay(&self) -> Duration {
		match self.delay {
			Delay::Auto { min, max: None } => REACH
				.max(self.lookahead)
				.max(min.unwrap_or_default().saturating_add(self.stretch.max(self.lookahead))),
			Delay::Auto { max: Some(max), .. } => max.saturating_add(self.stretch.max(self.lookahead)),
			Delay::Fixed(delay) => delay.saturating_add(self.stretch.max(self.lookahead)),
		}
	}

	/// The catalog format to read `path` in.
	pub(crate) fn catalog_format(&self, path: &moq_net::Path) -> CatalogFormat {
		self.catalog
			.or_else(|| CatalogFormat::detect(path.as_str()))
			.unwrap_or_default()
	}

	fn validate(&self) -> Result<(), Error> {
		// The delay is the speaker's ring depth, so a value it cannot hold is refused
		// before anything opens.
		let max = moq_mux::container::DELAY_MAX;
		if self.fixed_delay().is_some_and(|delay| delay > max) {
			return Err(Error::Config(format!(
				"the delay must be at most {max:?}; it is the depth the speaker buffers"
			)));
		}
		if let Delay::Auto { min, max: bound } = self.delay {
			if min.is_some_and(|min| min > max) || bound.is_some_and(|bound| bound > max) {
				return Err(Error::Config(format!("automatic delay bounds must be at most {max:?}")));
			}
			if min.zip(bound).is_some_and(|(min, bound)| min > bound) {
				return Err(Error::Config("automatic delay minimum must not exceed maximum".into()));
			}
		}
		if !self.select.has_video() && !self.select.has_audio() {
			return Err(Error::Config("the selection leaves out both video and audio".into()));
		}
		let stretch = moq_audio::bus::MAX_STRETCH;
		if self.pulls_pcm() && self.stretch > stretch {
			return Err(Error::Config(format!(
				"the stretch must be at most {stretch:?} when pulling PCM; it is how far the mix glides"
			)));
		}
		Ok(())
	}
}

/// Where a [`Player`] is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
	/// Waiting for a publisher or for a playable replacement after a failure.
	#[default]
	Offline,
	/// A publisher serves the path, and its renditions play as they open.
	Online(Online),
	/// Stopped for good, as when the player was dropped. Pictures queued before it are
	/// still handed out.
	Ended,
	/// Gave up: see the error.
	Failed(Error),
}

impl Status {
	/// Whether nothing more will play.
	pub fn is_over(&self) -> bool {
		matches!(self, Self::Ended | Self::Failed(_))
	}
}

/// The publisher identity a [`Player`] plays.
///
/// Two are equal when they report the same identity coming online: one that goes and
/// returns, or another taking over, is a new one.
#[derive(Clone)]
pub struct Online {
	/// Shared across rendition recoveries on this identity.
	source: Arc<moq_mux::Source>,
}

impl PartialEq for Online {
	fn eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.source, &other.source)
	}
}

impl Eq for Online {}

impl Online {
	/// The source its renditions are read through, which counts what each one received
	/// ([`moq_mux::Source::stats`]) for feedback.
	pub fn source(&self) -> &moq_mux::Source {
		&self.source
	}
}

impl std::fmt::Debug for Online {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Online").finish_non_exhaustive()
	}
}

/// What a [`Player`] is playing, and what it gave up to stay live.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
	/// The video rendition playing.
	pub video: Option<Playing>,
	/// The audio rendition playing.
	pub audio: Option<Playing>,
	/// This player's slice of the connection's receive estimate, with
	/// [`Config::viewers`] and while the connection has an estimate.
	pub grant: Option<moq_net::bandwidth::Rate>,
	/// Received audio discarded rather than played, to bound the delay: refused by a
	/// full sink or, with [`audio::Output::Pcm`], skipped onto the clock. A speaker's
	/// own skips are counted by its engine's `moq_audio::playback::Observer`. Silence that
	/// filled a hole in the media counts too.
	pub trimmed: Duration,
	/// The spells of skipping that discarded it, each one jump however much it spans.
	pub skips: u64,
	/// Times the audio ran dry while its track still played, other than for a declared
	/// silence. Counted once audio is next written, or its track ends.
	pub underruns: u64,
	/// Audio the time stretch removed by playing faster to catch up with the clock, including
	/// silence that filled a hole in the media.
	pub accelerated: Duration,
}

/// What the player's handles read.
#[derive(Default)]
pub(crate) struct State {
	pub(crate) status: Status,
	/// The last publisher finished its catalog and playback has stopped for it.
	finished: bool,
	/// Why the identity that last played was cut short.
	pub(crate) failure: Option<String>,
	pub(crate) catalog: Option<Arc<moq_mux::catalog::hang::Catalog>>,
	pub(crate) stats: Stats,
	/// Bumped on every change to the above.
	pub(crate) revision: u64,
	/// Bumped each time media is queued for a presenter or the clock moves.
	pub(crate) woken: u64,
	/// Increments for each new broadcast identity, while transient reconnects keep it stable.
	pub(crate) identity_generation: u64,
	/// The route identity currently being played, if it has one.
	pub(crate) broadcast_identity: Option<moq_net::Identity>,
}

impl State {
	/// Forget what the identity that played reported, as another takes over or none does.
	fn forget(&mut self) {
		self.catalog = None;
		self.stats.video = None;
		self.stats.audio = None;
		self.stats.grant = None;
	}
}

/// What the media task shares with the player's handles.
pub(crate) struct Shared {
	pub(crate) state: kio::Producer<State>,
	/// The feedback counters of the video rendition reaching the screen.
	pub(crate) report: Mutex<Option<Arc<moq_mux::report::Received>>>,
	pub(crate) utterances: kio::Queue<audio::Utterance>,
}

impl Shared {
	pub(crate) fn new() -> Self {
		Self {
			state: kio::Producer::new(State::default()),
			report: Mutex::new(None),
			utterances: kio::Queue::bounded(UTTERANCES),
		}
	}

	/// Change what the handles read, waking them.
	fn update(&self, change: impl FnOnce(&mut State)) {
		if let Ok(mut state) = self.state.write() {
			change(&mut state);
			state.revision += 1;
		}
	}

	/// Playback is over: report it ended, unless it failed, and end the utterances.
	fn finish(&self) {
		self.apply(Event::Ended);
		self.utterances.close();
	}

	pub(crate) fn apply(&self, event: Event) {
		match event {
			Event::Wake => {
				if let Ok(mut state) = self.state.write() {
					state.woken += 1;
				}
			}
			Event::VideoReport(report) => {
				*self.report.lock().unwrap() = report;
				self.apply(Event::Wake);
			}
			Event::Online(source) => self.update(|state| {
				let identity = source.broadcast().info().identity.clone();
				if identity.is_none() || identity != state.broadcast_identity {
					state.identity_generation += 1;
					state.broadcast_identity = identity;
				}
				state.status = Status::Online(Online { source });
				state.finished = false;
				state.forget();
			}),
			Event::Offline { finished } => self.update(|state| {
				if !state.status.is_over() {
					state.status = Status::Offline;
					state.finished = finished;
				}
				state.forget();
			}),
			Event::Failure(failure) => self.update(|state| state.failure = failure),
			Event::Catalog(catalog) => self.update(|state| state.catalog = Some(catalog)),
			Event::Rendition { kind, playing } => self.update(|state| match kind {
				Kind::Video => state.stats.video = playing,
				Kind::Audio => state.stats.audio = playing,
			}),
			Event::Grant(grant) => self.update(|state| state.stats.grant = grant),
			Event::Ended => self.update(|state| {
				if !state.status.is_over() {
					state.status = Status::Ended;
				}
			}),
			Event::Failed(err) => self.update(|state| state.status = Status::Failed(err)),
			Event::Utterance(utterance) => {
				// Nobody reading leaves the oldest ones, which is all a late reader wants anyway.
				let _ = self.utterances.try_push(utterance);
			}
			Event::Played(played) => self.update(|state| {
				state.stats.trimmed += played.trimmed;
				state.stats.skips += played.skips;
				state.stats.underruns += played.underruns;
				state.stats.accelerated += played.accelerated;
			}),
		}
	}
}

/// Opens the video decoders a player decodes with.
pub(crate) trait Decoders: Clone + Send + Sync + 'static {
	type Decoder: video::Decoder + 'static;

	/// Open a decoder for `config` as `decode` asks.
	fn open(
		&self,
		config: &hang::catalog::VideoConfig,
		decode: &moq_video::decode::Config,
	) -> impl Future<Output = anyhow::Result<Self::Decoder>> + Send;
}

/// The decoders `moq_video` opens.
#[derive(Clone, Copy)]
pub(crate) struct Sinks;

impl Decoders for Sinks {
	type Decoder = moq_video::decode::Sink;

	async fn open(
		&self,
		config: &hang::catalog::VideoConfig,
		decode: &moq_video::decode::Config,
	) -> anyhow::Result<moq_video::decode::Sink> {
		Ok(moq_video::decode::Sink::open(config, decode).await?)
	}
}

/// The handles' output: what the media task decodes video with, where it plays audio, and
/// where it reports.
#[derive(Clone)]
pub(crate) struct Native<D> {
	shared: Arc<Shared>,
	decoders: D,
	video: moq_video::decode::Config,
	audio: audio::Output,
	mixed: Option<Arc<audio::Mixed>>,
	volume: audio::Volume,
}

impl<D: Decoders> Output for Native<D> {
	type Speaker = audio::Mixer;
	type Decoder = D::Decoder;

	async fn speaker(&self) -> anyhow::Result<audio::Mixer> {
		audio::Mixer::open(&self.audio, self.mixed.as_deref(), &self.volume).await
	}

	fn send(&self, event: Event) {
		self.shared.apply(event);
	}

	async fn decoder(&self, config: &hang::catalog::VideoConfig) -> anyhow::Result<D::Decoder> {
		self.decoders.open(config, &self.video).await
	}
}

/// Plays one broadcast path: follows the publishers that serve it, picks and plays its
/// renditions, and hands out what it decodes. Its [`Driver`] does the work.
///
/// Dropping it stops playback and releases what it holds, its speaker included.
pub struct Player {
	shared: Arc<Shared>,
	/// The revision [`poll_changed`](Self::poll_changed) last reported.
	seen: u64,
	inputs: kio::Shared<Inputs>,
	video: kio::Shared<video::VideoQueue>,
	presentation: moq_mux::sync::Producer,
	playhead: Playhead,
	mixed: Option<Arc<audio::Mixed>>,
	volume: audio::Volume,
}

impl Player {
	/// Play `path` on `origin` once the returned [`Driver`] runs.
	///
	/// Fails only on a config it cannot play with; everything else, such as a catalog
	/// with nothing playable, shows in [`status`](Self::status).
	pub fn new(
		origin: moq_net::origin::Consumer,
		path: moq_net::Path,
		config: Config,
	) -> Result<(Self, Driver), Error> {
		Self::start(origin, path, config, Sinks)
	}

	/// Play test streams with an immediate decoder accepting arbitrary video payloads.
	#[cfg(feature = "_test")]
	pub fn test(
		origin: moq_net::origin::Consumer,
		path: moq_net::Path,
		config: Config,
	) -> Result<(Self, Driver), Error> {
		Self::start(origin, path, config, fakes::Fakes)
	}

	/// [`new`](Self::new), decoding video with `decoders`.
	pub(crate) fn start<D: Decoders>(
		origin: moq_net::origin::Consumer,
		path: moq_net::Path,
		config: Config,
		decoders: D,
	) -> Result<(Self, Driver), Error> {
		config.validate()?;
		let following = origin
			.follow(&path, None)
			.map_err(|err| Error::Follow(err.to_string()))?;
		let shared = Arc::new(Shared::new());
		let (mixed, mixer) = match &config.audio {
			// A selection without audio mixes nothing.
			audio::Output::Pcm(_) if !config.pulls_pcm() => (None, None),
			audio::Output::Pcm(format) => {
				let (mixed, drive) =
					audio::Mixed::new(*format).map_err(|err| Error::Config(format!("cannot mix the PCM: {err}")))?;
				(
					Some(Arc::new(mixed)),
					Some(Box::pin(drive) as Pin<Box<dyn Future<Output = ()> + Send>>),
				)
			}
			#[cfg(feature = "speaker")]
			audio::Output::Speaker(_) => (None, None),
		};
		let volume = audio::Volume::new(1.0);
		let output = Native {
			shared: shared.clone(),
			decoders,
			video: config.video.clone(),
			audio: config.audio.clone(),
			mixed: mixed.clone(),
			volume: volume.clone(),
		};
		let (min, max) = match config.delay {
			Delay::Auto { min, max } => (min, max),
			Delay::Fixed(_) => (None, None),
		};
		let initial = config.fixed_delay().or(min).unwrap_or_default();
		let presentation = moq_mux::sync::Producer::new(initial)
			.with_lookahead(config.lookahead)
			.with_bounds(min, max);
		let playhead = Playhead::default();
		let video = kio::Shared::default();
		let inputs = kio::Shared::default();
		let media = Media {
			origin,
			path,
			config,
			video: video.clone(),
			presentation: presentation.clone(),
			playhead: playhead.clone(),
			inputs: inputs.clone(),
			output,
		};
		let driver = Driver {
			media: Some(Box::pin(media.run(following))),
			mixer,
			shared: shared.clone(),
		};
		let player = Self {
			shared,
			seen: 0,
			inputs,
			video,
			presentation,
			playhead,
			mixed,
			volume,
		};
		Ok((player, driver))
	}

	/// Where playback is.
	pub fn status(&self) -> Status {
		self.shared.state.read().status.clone()
	}

	/// Whether the last publisher finished its catalog and playback of its tracks has
	/// stopped. Queued pictures and PCM may still be read. Check [`failure`](Self::failure)
	/// for a track cut short. A disconnect alone leaves this false, and another publisher
	/// coming online clears it.
	pub fn broadcast_finished(&self) -> bool {
		self.shared.state.read().finished
	}

	/// Unrecovered failures of the last publisher to play. A rendition can be cut short
	/// or fail to open while the other half keeps playing [`Online`](Status::Online).
	/// If nothing can play, the player waits [`Offline`](Status::Offline) for a replacement.
	/// Each half clears its failure when it resumes, even on the same publisher.
	/// Another publisher starting playback clears the previous publisher's failures.
	pub fn failure(&self) -> Option<String> {
		self.shared.state.read().failure.clone()
	}

	/// The newest catalog of the publisher playing, as published, before [`Config::select`].
	pub fn catalog(&self) -> Option<Arc<moq_mux::catalog::hang::Catalog>> {
		self.shared.state.read().catalog.clone()
	}

	/// What plays, and what playback gave up to stay live.
	pub fn stats(&self) -> Stats {
		self.shared.state.read().stats.clone()
	}

	/// Resolves once the [`status`](Self::status), [`broadcast_finished`](Self::broadcast_finished),
	/// [`failure`](Self::failure),
	/// [`catalog`](Self::catalog), or
	/// [`stats`](Self::stats) changed since the last time it did.
	#[kio::wrapper]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let seen = self.seen;
		match self.shared.state.poll_ref(waiter, |state| {
			if state.revision != seen {
				Poll::Ready(state.revision)
			} else {
				Poll::Pending
			}
		}) {
			Poll::Ready(Ok(revision)) => {
				self.seen = revision;
				Poll::Ready(())
			}
			// Held by the player itself, so it never closes under it.
			Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
		}
	}

	/// The decoded pictures, each handed out once it is due. The player keeps one
	/// queue, so take this once.
	pub fn frames(&self) -> video::Frames {
		video::Frames::new(self.video.clone(), self.presentation.consume(), self.shared.clone())
	}

	/// The audio as PCM, with [`audio::Output::Pcm`] and audio selected: each call is a
	/// reader of its own.
	pub fn pcm(&self) -> Option<audio::Pcm> {
		self.mixed.as_ref().map(|mixed| mixed.reader())
	}

	/// Each utterance audio resumes on after a declared silence, as it plays.
	pub fn utterances(&self) -> audio::Utterances {
		audio::Utterances(self.shared.utterances.clone())
	}

	/// The clock every rendition presents against: where playback stands on the media
	/// timeline, and the delay it trails the live edge by.
	pub fn clock(&self) -> moq_mux::sync::Consumer {
		self.presentation.consume()
	}

	/// Where audio is sounding. Audio converges on the [`clock`](Self::clock) rather than
	/// owning it, so it can trail it after a stall.
	pub fn playhead(&self) -> audio::Playhead {
		audio::Playhead(self.playhead.clone())
	}

	/// Pause: stop both renditions and their downloads, holding the last picture, and
	/// resume at the live edge.
	pub fn set_paused(&self, paused: bool) {
		let mut inputs = self.inputs.lock();
		if inputs.controls.paused != paused {
			inputs.controls.paused = paused;
		}
	}

	/// Mute: stop the audio rendition and its download. Video plays on.
	pub fn set_muted(&self, muted: bool) {
		let mut inputs = self.inputs.lock();
		if inputs.controls.muted != muted {
			inputs.controls.muted = muted;
		}
	}

	/// Play audio at `volume`, from `0.0` (silent) to `1.0` (as received), clamped. A
	/// non-finite volume is ignored.
	pub fn set_volume(&self, volume: f32) {
		self.volume.set(volume);
		if let Some(mixed) = &self.mixed {
			mixed.set_volume(self.volume.get());
		}
	}

	/// Prefer renditions shaped like the target, switching when the viewport turns.
	pub fn set_video_target(&self, target: video::Target) {
		let mut inputs = self.inputs.lock();
		if inputs.viewport != target.orientation {
			inputs.viewport = target.orientation;
		}
	}
}

impl Drop for Player {
	fn drop(&mut self) {
		self.inputs.lock().stopped = true;
		self.shared.finish();
	}
}

/// What plays a [`Player`]: follows its path, opens and plays its renditions, and mixes its
/// PCM. Nothing plays until this runs, as a task or polled by its owner, and it ends once
/// playback is over or the player is dropped.
///
/// It waits on the ambient [`kio::clock`]: run it on a tokio runtime, or on a thread that
/// entered a [`kio::clock::LiveDeadlines`] it drives.
///
/// Dropping it ends playback too, ending the player's handles.
#[must_use = "a player plays nothing until its driver runs"]
pub struct Driver {
	/// Taken once playback is over.
	media: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
	/// Advances the PCM mix in real time, with [`audio::Output::Pcm`].
	mixer: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
	shared: Arc<Shared>,
}

impl Driver {
	/// Play until playback is over.
	pub fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let Some(media) = &mut self.media else {
			return Poll::Ready(());
		};
		if let Some(mixer) = &mut self.mixer {
			// Advances forever, so only the media ends the run.
			let _ = waiter.poll_future(mixer.as_mut());
		}
		if waiter.poll_future(media.as_mut()).is_pending() {
			return Poll::Pending;
		}
		self.finish();
		Poll::Ready(())
	}

	/// Play until playback is over.
	pub async fn run(mut self) {
		kio::wait(|waiter| self.poll_run(waiter)).await
	}

	/// Release everything playback holds, so the mix's readers drain and the handles end.
	fn finish(&mut self) {
		self.media = None;
		self.mixer = None;
		self.shared.finish();
	}
}

impl Drop for Driver {
	fn drop(&mut self) {
		self.finish();
	}
}

#[cfg(any(test, feature = "_test"))]
pub(crate) mod fakes;

#[cfg(test)]
mod test;
