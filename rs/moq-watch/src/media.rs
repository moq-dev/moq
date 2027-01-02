//! The media task: follow the path, pick renditions, and decode them into the picture
//! queue and the speaker.
#![cfg_attr(
	not(test),
	expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")
)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use anyhow::Context;
use hang::catalog::Orientation;
use moq_audio::playout::Tail;
use moq_mux::catalog::{self, Stream};
use moq_mux::estimate::{Mode, Target};
use moq_mux::sync::Producer as Presentation;

use crate::Config;
use crate::output::{Event, Output, Played, Playing, Sink};
use crate::playback::{Half, Join, Kind, Playback, Running, Switch, Track};
use crate::select::{Backoff, Bandwidth, Candidate as VideoCandidate, arrange, turned_away};
use crate::timeline::Playhead;
use crate::video::{Decoder, Video, VideoQueue};
use crate::window::{self, Windowed};

/// How much longer than the speaker holds to wait for it to drain. A device that
/// never opens reports its queue as full forever, and a truncated tail beats
/// hanging on the way out.
const AUDIO_DRAIN_GRACE: Duration = Duration::from_secs(1);

/// What the player's handles ask of playback, beside the viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Controls {
	/// Neither half plays.
	pub(crate) paused: bool,
	/// The audio half plays nothing.
	pub(crate) muted: bool,
}

impl Controls {
	fn video(self) -> bool {
		!self.paused
	}

	fn audio(self) -> bool {
		!self.paused && !self.muted
	}
}

#[derive(Default)]
pub(crate) struct Inputs {
	pub(crate) controls: Controls,
	pub(crate) viewport: Option<Orientation>,
	pub(crate) stopped: bool,
}

/// Exclusive access across an await without holding a lock. Cancelling the
/// owner releases the next decoder or speaker opener.
pub(crate) struct Lease<'a>(&'a kio::Shared<bool>);

impl<'a> Lease<'a> {
	pub(crate) async fn acquire(busy: &'a kio::Shared<bool>) -> Self {
		*busy
			.wait(|held| if **held { Poll::Pending } else { Poll::Ready(()) })
			.await = true;
		Self(busy)
	}
}

impl Drop for Lease<'_> {
	fn drop(&mut self) {
		*self.0.lock() = false;
	}
}

/// What one [`Media::play_broadcast`] run ended with.
struct BroadcastEnd {
	/// The publisher finished the catalog and every buffered tail played out.
	finished: bool,
	/// Furthest audio timestamp played on this identity, for resuming after buffer exhaustion.
	audio_resume: Option<(Track, Duration)>,
}

/// Type-erased [`Media::play_broadcast`] future so `Media::play`'s `Send` proof stops here
/// instead of recursing through `play_tracks` inside the outer `select!`.
type BroadcastFuture<'a> =
	std::pin::Pin<Box<dyn std::future::Future<Output = Result<BroadcastEnd, crate::Error>> + Send + 'a>>;

/// Type-erased reconnected catalog subscription future polled as its own `select!` arm so mute
/// and pause stay responsive while the relay answers.
type CatalogOpenFuture = std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<catalog::Consumer>> + Send>>;

/// Everything the media task needs to fill the picture queue and the speaker.
#[derive(Clone)]
pub(crate) struct Media<O: Output> {
	pub(crate) origin: moq_net::origin::Consumer,
	pub(crate) path: moq_net::Path,
	pub(crate) config: Config,
	pub(crate) video: kio::Shared<VideoQueue>,
	pub(crate) presentation: Presentation,
	/// What the speaker is sounding.
	pub(crate) playhead: Playhead,
	pub(crate) inputs: kio::Shared<Inputs>,
	pub(crate) output: O,
}

impl<O: Output> Media<O> {
	pub(crate) async fn run(self, following: moq_net::origin::Following) {
		let output = self.output.clone();
		let event = match self.play(following).await {
			Ok(()) => Event::Ended,
			Err(err) => Event::Failed(err),
		};
		output.send(event);
	}

	/// Follow the path until the player drops or the origin closes: each identity that comes
	/// online replaces what is playing, and going offline lets what is playing finish while
	/// waiting for the next one.
	async fn play(mut self, following: moq_net::origin::Following) -> Result<(), crate::Error> {
		let mut follow = Follow {
			following,
			refused: false,
		};
		// The device belongs to the player, so replacing a broadcast never waits
		// for it to close and reopen. Each sink adapts its own rate and layout.
		let device = kio::Shared::new(None);
		let mut playing: Option<BroadcastFuture<'_>> = None;
		let mut active_identity: Option<moq_net::Identity> = None;
		let mut reconnect: Option<kio::Shared<Option<moq_net::broadcast::Consumer>>> = None;
		let mut resumed_audio: Option<(Track, Duration)> = None;

		loop {
			tokio::select! {
				biased;
				_ = self.inputs.wait(|inputs| if inputs.stopped { Poll::Ready(()) } else { Poll::Pending }) => return Ok(()),
				change = kio::wait(|waiter| follow.poll_next(waiter, &self.path)) => {
					let Some(change) = change else {
						tracing::info!(path = %self.path, "the origin closed");
						return Ok(());
					};
					let Some(broadcast) = change else {
						tracing::info!(path = %self.path, "offline, waiting for it to return");
						continue;
					};
					let identity = broadcast.info().identity.clone();
					tracing::info!(
						path = %self.path,
						identity = ?identity,
						"online"
					);

					let same_identity = identity.is_some() && identity == active_identity;
					let (reconnected, resume) = if same_identity {
						if let Some(slot) = &reconnect {
							*slot.lock() = Some(broadcast);
							continue;
						}
						// Buffer exhausted during an outage longer than lookahead: resume the same
						// identity from the live playhead without resetting the clock or replaying.
						(true, resumed_audio.take())
					} else {
						// Another identity's timeline is its own, so nothing of the old one carries over.
						// On identity-less wires (`identity == None`), never assume the same generation.
						active_identity = identity;
						resumed_audio = None;
						drop(playing.take());
						self.presentation = self.presentation.reset(self.config.min_delay());
						self.playhead = self.playhead.clone().reset();
						{
							let mut video = self.video.lock();
							video.pictures.clear();
							video.wake();
						}
						self.output.send(Event::Wake);
						(false, None)
					};
					let slot = kio::Shared::new(None);
					reconnect = Some(slot.clone());
					let media = self.clone();
					let device = &device;
					playing = Some(Box::pin(async move {
						media.play_broadcast(broadcast, device, slot, reconnected, resume).await
					}));
				}
				result = async { playing.as_mut().expect("guarded").await }, if playing.is_some() => {
					playing = None;
					let leftover = reconnect.take().and_then(|slot| slot.lock().take());
					let end = result?;
					if end.finished {
						active_identity = None;
						resumed_audio = None;
					} else {
						resumed_audio = end.audio_resume;
					}
					if let Some(broadcast) = leftover {
						let identity = broadcast.info().identity.clone();
						let same_identity = identity.is_some() && identity == active_identity;
						let (reconnected, resume) = if same_identity {
							(true, resumed_audio.take())
						} else {
							active_identity = identity;
							resumed_audio = None;
							self.presentation = self.presentation.reset(self.config.min_delay());
							self.playhead = self.playhead.clone().reset();
							{
								let mut video = self.video.lock();
								video.pictures.clear();
								video.wake();
							}
							self.output.send(Event::Wake);
							(false, None)
						};
						let slot = kio::Shared::new(None);
						reconnect = Some(slot.clone());
						let media = self.clone();
						let device = &device;
						playing = Some(Box::pin(async move {
							media.play_broadcast(broadcast, device, slot, reconnected, resume).await
						}));
					}
				}
			}
		}
	}

	/// Play the identity handed out by the follower until its catalog and tracks end.
	async fn play_broadcast(
		&self,
		broadcast: moq_net::broadcast::Consumer,
		device: &kio::Shared<Option<O::Speaker>>,
		reconnect: kio::Shared<Option<moq_net::broadcast::Consumer>>,
		reconnected: bool,
		mut audio_resume: Option<(Track, Duration)>,
	) -> Result<BroadcastEnd, crate::Error> {
		match self
			.play_tracks(broadcast, device, reconnect, reconnected, &mut audio_resume)
			.await
		{
			Ok(finished) => {
				tracing::info!(path = %self.path, "broadcast ended");
				Ok(BroadcastEnd {
					finished,
					audio_resume: if finished { None } else { audio_resume },
				})
			}
			Err(err) if err.is::<Unplayable>() => {
				self.output.send(Event::Offline { finished: false });
				Err(crate::Error::Unplayable(format!("{err:#}")))
			}
			Err(err) => {
				tracing::warn!(path = %self.path, err = format!("{err:#}"), "broadcast ended");
				// Report the failure before going offline, so whoever sees that also sees why.
				self.output.send(Event::Failure(Some(format!("{err:#}"))));
				self.output.send(Event::Offline { finished: false });
				Ok(BroadcastEnd {
					finished: false,
					audio_resume,
				})
			}
		}
	}

	/// Follow this catalog across failures and recoveries of either half.
	async fn play_tracks(
		&self,
		broadcast: moq_net::broadcast::Consumer,
		device: &kio::Shared<Option<O::Speaker>>,
		reconnect: kio::Shared<Option<moq_net::broadcast::Consumer>>,
		reconnected: bool,
		audio_resume: &mut Option<(Track, Duration)>,
	) -> anyhow::Result<bool> {
		// The follower hands out each identity, so the source never moves off this one. The
		// siblings its catalog names follow a cold claim onto its job.
		let mut source = Arc::new(moq_mux::Source::pinned(self.origin.clone(), broadcast.clone()));
		self.output.send(Event::Online(source.clone()));
		let mut catalogs = Some(
			catalog::Consumer::new(&broadcast, self.config.catalog_format(&self.path))
				.await
				.context("failed to subscribe to the catalog")?,
		);
		// Reconnected catalog subscription in flight, polled beside tasks, tails, and controls.
		let mut opening_catalog: Option<CatalogOpenFuture> = None;
		// Set when the broadcast closes while buffered lookahead is still draining.
		let mut catalog_lost: Option<anyhow::Error> = None;
		// Counts same-identity session reconnects handled inside this run.
		let mut session = 0u64;
		// Scoped per-half so only the reconnect pick itself reaches back by lookahead, not later
		// ABR switches or viewport turns.
		let mut video_reconnecting = reconnected;
		let mut audio_reconnecting = reconnected;
		// Applied by hand rather than with `select`, which drops disabled renditions: a disabled
		// rendition stops now, while one that leaves the catalog plays out its tail.
		let selection = &self.config.select;
		// Each rendition's playout, polled beside the loop.
		let mut tasks = Children::new();
		let mut playback = Playback::default();
		// Each half's lifecycle: what plays, what replaces it, and what is opening. A rendition
		// being opened is raced against everything else here, so neither half waits on the
		// other's broadcast or subscription. A video replacement opens while the rendition it
		// replaces plays on, which stops only once the replacement's track answers, so one that
		// never does (a broadcast nothing announces, a subscription left unanswered) leaves the
		// picture playing rather than frozen.
		let mut video: Half<Showing, Opening<'_, VideoReady<O::Decoder>>> = Half::default();
		let mut audio: Half<Listening, Opening<'_, AudioReady>> = Half::default();
		if reconnected {
			video.set_continue();
			audio.set_continue();
		}
		let mut backoff = Backoff::default();
		// Whether the catalog dropped a cooldown since selection last could act on it.
		let mut reevaluate = false;
		// When selection last acted on `backoff`, so a cooldown ending while it cannot is not lost.
		let mut evaluated = kio::clock::now();
		// Numbers each task, so the end of one a replacement stopped re-arms nothing.
		let mut spawned = 0u64;
		// Held by the video task playing, and taken by its replacement only once the task it
		// replaced lets go. Only one decoder writes pictures and reports at a time.
		let video_clock = kio::Shared::new(false);
		// Keep only the last promoted rendition, even if it ends before its successor opens.
		let mut previous_video = None;
		// Shared by an audio rendition and the retired tails still playing beside
		// it, so their sinks mix on one stream: a second stream on an exclusive
		// device would fail to open. Released once none of them is left; the
		// player keeps the device.
		let mut speaker = None;
		// Retired audio sinks still playing out what they hold.
		let mut tails = Children::new();
		// The last audio rendition's track and where its media ended, which a replacement on the
		// same broadcast's timeline resumes at: a join
		// reaches back by the playout delay, or further with lookahead, which that rendition
		// already played.
		let mut resume: Option<(Track, Duration)> = audio_resume.clone();
		// How far each half played the windows that closed, which can run ahead of the clock.
		let (mut video_reached, mut audio_reached) = (None, None);
		let mut controls = self.inputs.read().controls;
		video.set_enabled(controls.video());
		audio.set_enabled(controls.audio());
		let mut viewport = None;
		// The claim on the connection's receive estimate, and the video budget it funds.
		let mut bandwidth = Bandwidth::new(self.config.viewers.clone());
		let mut budget = None;
		// The best rendition the budget funded when it last switched video, so a switch that found
		// nothing to open is not tried again until the budget funds another. Forgotten once a
		// rendition starts or the budget takes the switch back.
		let mut steered: Option<Track> = None;
		// The renditions last reported playing.
		let mut reported: (Option<Playing>, Option<Playing>) = (None, None);
		// Why nothing started, so a catalog this build can't play reports the
		// reason instead of leaving a blank window up forever. The decoders are
		// gated by platform and cargo feature (no AV1 without `nvidia`, say), so
		// this covers gaps the codec flags can't be validated against up front.
		let mut rejected = Vec::new();
		// How each half came to have nothing to play, started over once it plays.
		let (mut video_outcome, mut audio_outcome) = (Outcome::default(), Outcome::default());
		// The failure last reported, `None` until this identity plays: until then the player still
		// answers for the one before.
		let mut failure: Option<Option<String>> = None;
		let mut offline = false;
		// Re-report the published catalog on recovery, before selection filtered it.
		let mut published = None;
		let mut required_draft = None;

		loop {
			// Pausing or muting playable media doesn't exhaust our options. Once the
			// catalog ends, disabled halves never hold the broadcast open.
			let idle = !video.busy()
				&& !audio.busy()
				&& playback.pending(&video, &audio).is_none()
				&& !(playback.following()
					&& playback.latest().is_some_and(|snapshot| {
						(!video.enabled()
							&& snapshot
								.video
								.enabled()
								.any(|(name, config)| playback.available(&Track::of(&source, config, name))))
							|| (!audio.enabled()
								&& snapshot
									.audio
									.enabled()
									.any(|(name, config)| playback.available(&Track::of(&source, config, name))))
					}));
			if playback.played {
				let now = [
					video_outcome.report(video.running().is_some(), idle),
					audio_outcome.report(audio.running().is_some(), idle),
				]
				.into_iter()
				.flatten()
				.reduce(|video, audio| format!("{video}; {audio}"));
				if failure.as_ref() != Some(&now) {
					self.output.send(Event::Failure(now.clone()));
					failure = Some(now);
				}
			}

			// A rendition still opening can play yet, even after the catalog ended.
			if playback.done(&video, &audio) {
				// A broadcast paused, or muted with no video to show, plays nothing for want of
				// trying.
				if !playback.played && (!playback.offered || (video.enabled() && audio.enabled())) {
					let reason = match required_draft {
						Some(version) => format!(
							"all catalog entries were skipped (moq-hang draft {version} required to read them all)"
						),
						None => "the catalog contains no playable audio or video renditions".into(),
					};
					return Err(Unplayable(reason).into());
				}
				kio::wait(|waiter| tails.poll_all(waiter)).await;
				self.output.send(Event::Offline { finished: true });
				return Ok(true);
			}

			// Buffered lookahead finished draining while the session stayed down.
			if catalog_lost.is_some() && opening_catalog.is_none() && tasks.is_empty() && tails.is_empty() {
				if let Some(at) = self.playhead.at(kio::clock::now()).or_else(|| self.position())
					&& let Some((_, prev)) = audio_resume.as_mut()
				{
					*prev = (*prev).max(at);
				}
				return Err(catalog_lost.take().unwrap()).context("failed to read the catalog");
			}

			if !offline && catalog_lost.is_none() && idle && matches!(failure, Some(Some(_))) {
				offline = true;
				self.output.send(Event::Offline { finished: false });
			}

			// Kept while a rendition opens, so its rejections join those of the other half's.
			if video.opening().is_none() && audio.opening().is_none() {
				rejected.clear();
			}

			let granted = bandwidth.grant();
			// Only wait when there is nothing on hand to act on. The snapshot that
			// retires a rendition arrives while that rendition is still playing, so
			// the half it stops reads it after the fact, by which time the catalog
			// may have ended and the task set emptied: both branches disarmed, with
			// a replacement still on offer.
			let has_pending =
				catalog_lost.is_none() && opening_catalog.is_none() && playback.pending(&video, &audio).is_some();
			if !has_pending {
				let evaluate_at = match reevaluate {
					true => Some(evaluated),
					false => backoff.deadline(evaluated),
				}
				.filter(|_| video.enabled() && video.steerable() && playback.latest().is_some());
				// Watched apart from the halves, which the branches below borrow, and only while
				// nothing replaces what plays: a switch under way keeps the watch for once it settles.
				let video_outranked = video_outcome.watch(&video);
				let audio_outranked = audio_outcome.watch(&audio);
				// The children first, so each plays what reached it before the loop acts on what it
				// learned at the same time, as tasks of their own would: a fallback hears every
				// packet sent before its replacement answers.
				tokio::select! {
					biased;
					(kind, task, result) = kio::wait(|waiter| tasks.poll_next(waiter)), if !tasks.is_empty() => {
						let current = match kind {
							Kind::Video => video.is_current(task),
							Kind::Audio => audio.is_current(task),
						};
						// Whether it reached its window's end, once it finished rather than being stopped.
						let (window, tail, error) = match result {
							Ok((window, tail)) => (window, tail, None),
							Err(err) if current => (None, None, Some(err)),
							Err(err) => {
								tracing::debug!(err = format!("{err:#}"), "replaced rendition failed");
								(None, None, None)
							}
						};
						let finished = window.is_some();
						let audio_track = (kind == Kind::Audio && current)
							.then(|| audio.running().map(|running| running.track.clone()))
							.flatten();
						if current {
							if kind == Kind::Audio {
								// The old arrivals stop anchoring the reference even if
								// the sink still holds its delay while draining.
								resume = None;
								self.video.lock().wake();
								self.output.send(Event::Wake);
							}
							// The retired sink still holds a delay of audio, and a replacement
							// holds its own before its first sample sounds. Played one after
							// the other, a rendition switch costs that delay in silence, so the
							// tail plays out while the replacement fills.
							if let Some((tail @ Tail { end, .. }, track)) = tail {
								let track: Track = track;
								resume = end.map(|end| (track.clone(), end));
								if let Some(end) = end {
									*audio_resume = Some((track, end));
								}
								tails.spawn(drain(tail));
							} else if let Some(track) = audio_track
								&& let Some(at) = self.playhead.at(kio::clock::now()).or_else(|| self.position())
							{
								*audio_resume = Some((track, at));
							}
						}
						// A windowed rendition leaves the snapshot's others to play: its siblings when it
						// finished early, else the next window.
						let ends = finished
							.then(|| match kind {
								Kind::Video => video.running().filter(|_| current)?.data.control.end(),
								Kind::Audio => audio.running().filter(|_| current)?.data.control.end(),
							})
							.flatten();
						let stale_session = match kind {
							Kind::Video => video.running().is_some_and(|running| running.data.session < session),
							Kind::Audio => audio.running().is_some_and(|running| running.data.session < session),
						};
						let outcome_error = if stale_session || catalog_lost.is_some() {
							None
						} else {
							error
						};
						match kind {
							Kind::Video => video_outcome.ended(&mut playback, &mut video, task, finished, outcome_error, |data| {
								("video", &data.demand.name)
							}),
							Kind::Audio => audio_outcome.ended(&mut playback, &mut audio, task, finished, outcome_error, |data| {
								("audio", &data.demand.name)
							}),
						}
						if ends.is_some() {
							let closed = ends.filter(|_| window == Some(true));
							match kind {
								Kind::Video => {
									video_reached = video_reached.max(closed);
									if !video.busy() {
										video.repick();
									}
								}
								Kind::Audio => {
									audio_reached = audio_reached.max(closed);
									if !audio.busy() {
										audio.repick();
									}
								}
							}
						}
					}
					() = kio::wait(|waiter| tails.poll_next(waiter)), if !tails.is_empty() => {
						// Draining the last sample releases the old track's delay.
						self.video.lock().wake();
						self.output.send(Event::Wake);
					}
					opened = async { video.opening_mut().expect("guarded").future.as_mut().await }, if video.opening().is_some() => {
						let opened_session = video.opening().expect("guarded").session;
						let complete = opened.ready.is_none()
							&& (playback.latest()).is_some_and(|snapshot| played_out(snapshot.video.enabled(), &source, &playback));
						if !playback.played && !complete {
							rejected.extend(opened.rejected.iter().map(|(_, refusal)| refusal.to_string()));
						}
						let outranked = opened.outranked;
						match opened.ready {
							// Its track finished while it opened, leaving only its newest group, which
							// already played, so the half picks again without it.
							Some(ready) if !playback.available(&ready.reference) => {
								video.cancel_opening();
								video.repick();
							}
							Some(ready) => {
								let bandwidth_upgrade = video.switching() == Some(Switch::Bandwidth)
									&& playback.latest().and_then(|snapshot| {
										snapshot.video.renditions.get(&ready.name).and_then(|config| config.bitrate)
									})
									.zip(video.running().and_then(|running| {
										playback.latest().and_then(|snapshot| {
											snapshot
												.video
												.renditions
												.get(&running.data.demand.name)
												.and_then(|config| config.bitrate)
										})
									}))
									.is_some_and(|(target, running)| target > running);
								let promoted_name = ready.name.clone();
								let outgoing = video
									.running()
									.map(|running| running.data.demand.name.clone())
									.filter(|outgoing| *outgoing != promoted_name);
								let steered_away = video.switching() == Some(Switch::Bandwidth);
								spawned += 1;
								let task = spawned;
								let control = crate::video::Control::new(ready.end);
								// The end may have tightened while it opened.
								control.set_end(
									playback
										.latest()
										.and_then(|snapshot| snapshot.video.renditions.get(&ready.name))
										.and_then(Windowed::closes),
								);
								let decoder_name = ready.decoder.name().to_string();
								tracing::info!(track = ready.name, decoder = decoder_name, "playing video rendition");
								let demand = Demand { name: ready.name, delay: kio::Producer::new(None) };
								let stopped = demand.delay.consume();
								let player = Video {
									report: Some(source.received(&demand.name)),
									presentation: self.presentation.clone(),
									frames: self.video.clone(),
									output: self.output.clone(),
									max_delay: self.config.min_delay().saturating_add(self.config.lookahead),
									min_delay: self.config.min_delay(),
									max_held: crate::buffer::MAX_HELD,
									delay: stopped.clone(),
									start: ready.start,
									control: control.clone(),
								};
								demand.hold(&self.config, ready.delay);
								// A snapshot that arrived while it opened kept the opening but may have raised its delay.
								demand.hold(&self.config, playback.latest().and_then(|snapshot| snapshot.video.renditions.get(&demand.name)).and_then(|config| config.delay));
								let promoted_track = ready.reference.clone();
								let (first, track, decoder) = (ready.first, ready.track, ready.decoder);
								let clock = video_clock.clone();
								let target = kio::Lock::new(ready.target);
								previous_video = Some((ready.reference.clone(), target.clone()));
								let play = player.resume(Some(first), track, decoder, target);
								tasks.spawn(async move {
									// The task it replaces is stopped as this starts, so this waits only
									// for that task to let go of the video clock.
									let clock = tokio::select! {
										clock = Lease::acquire(&clock) => clock,
										() = stopped.closed() => return (Kind::Video, task, Ok((None, None))),
									};
									let result = until_stopped(play, stopped).await;
									// Its hold on the video clock went with `resume`.
									drop(clock);
									(Kind::Video, task, result.map(|closed| (closed, None)))
								});
								// Stops the rendition it replaces, which played until now.
								let showing = Showing {
									demand,
									decoder: decoder_name,
									shape: ready.shape,
									control,
									session: opened_session,
								};
								playback.started(&mut video, Running { task, track: ready.reference, data: showing });
								if opened_session == session {
									video_reconnecting = false;
								}
								if let Some(outgoing) = outgoing {
									match steered_away {
										true => backoff.leave(&outgoing),
										false => backoff.unmark(&outgoing),
									}
									backoff.unmark(&promoted_name);
								}
								if bandwidth_upgrade {
									backoff.promoted_track(promoted_name, promoted_track, kio::clock::now());
								}
								video_outcome = Outcome { outranked, ..Default::default() };
								steered = None;
							}
							// Nothing to switch to, so what plays keeps playing.
							None => {
								if !complete && video.starved() {
									let report_skips = video.played || (playback.played && !audio.busy());
									video_outcome.refused(&opened.rejected, report_skips);
								}
								video_outcome.give_up(&mut video);
							}
						}
					}
					opened = async { audio.opening_mut().expect("guarded").future.as_mut().await }, if audio.opening().is_some() => {
						let opened_session = audio.opening().expect("guarded").session;
						let complete = opened.ready.is_none()
							&& (playback.latest()).is_some_and(|snapshot| played_out(snapshot.audio.enabled(), &source, &playback));
						if !playback.played && !complete {
							rejected.extend(opened.rejected.iter().map(|(_, refusal)| refusal.to_string()));
						}
						let outranked = opened.outranked;
						match opened.ready {
							// Its track finished while it opened, as video's can.
							Some(ready) if !playback.available(&ready.reference) => {
								audio.cancel_opening();
								audio.repick();
							}
							// An upgrade's or reconnect's replacement plays once the rendition it
							// replaces has played out what its sink holds, which it fills behind, as
							// after a move. Played side by side, both would drive the speaker's playhead.
							Some(ready) if matches!(audio.switching(), Some(Switch::Upgrade | Switch::Reconnect)) => {
								// Only the rendition that opened, so a snapshot arriving while what
								// plays retires is checked against it alone.
								let candidates: Vec<AudioCandidate> = audio
									.opening()
									.map(|opening| {
										opening
											.candidates
											.lock()
											.unwrap()
											.iter()
											.filter(|(name, ..)| *name == ready.name)
											.cloned()
											.collect()
									})
									.unwrap_or_default();
								let next = Opened {
									ready: Some(ready),
									rejected: Vec::new(),
									outranked,
								};
								let next = Opening {
									candidates: Arc::new(Mutex::new(candidates)),
									future: Box::pin(std::future::ready(next)),
									session: opened_session,
								};
								if audio.hand_over(next)
									&& let Some(running) = audio.running()
								{
									running.data.control.retire();
								}
							}
							Some(ready) => {
								let decoder_name = ready.consumer.name().to_string();
								tracing::info!(track = ready.name, decoder = decoder_name, "playing audio rendition");
								if speaker.is_none() {
									// The device belongs to the player. Another broadcast
									// identity cannot fix a failed local speaker.
									// Opening a device can take a while, which the renditions playing play through.
									let open = std::pin::pin!(async {
										if let Some(opened) = device.read().as_ref() {
											return anyhow::Ok(opened.clone());
										}
										let opened = self.output.speaker().await?;
										*device.lock() = Some(opened.clone());
										Ok(opened)
									});
									let opened = beside(open, |waiter| {
										tasks.drive(waiter);
										tails.drive(waiter);
									})
									.await
										.with_context(|| Unplayable(match self.config.select.has_video() {
											true => "cannot open the speaker (leave audio out of the selection to play video alone)".into(),
											// Audio-only playback has no video to fall back on.
											false => "cannot open the speaker".into(),
										}))?;
									speaker = Some(opened);
								}
								spawned += 1;
								let task = spawned;
								let demand = Demand { name: ready.name, delay: kio::Producer::new(None) };
								let stopped = demand.delay.consume();
								let floor = self.position().filter(|_| audio_reconnecting);
								let player = AudioPlayback {
									report: Some(source.received(&demand.name)),
									delay: stopped.clone(),
									speaker: speaker.clone().expect("opened above"),
									presentation: self.presentation.clone(),
									playhead: self.playhead.clone(),
									latency: self.config.min_delay(),
									video: self.video.clone(),
									output: self.output.clone(),
									stretch: self.config.stretch,
									start: ready.start,
									resume: resume
										.take()
										.or_else(|| audio_resume.clone().filter(|_| audio_reconnecting))
										.filter(|(track, _)| track.same_broadcast(&ready.reference))
										.map(|(track, at)| {
											// An end tightened since cut what that rendition had already written.
											let end = playback.latest().and_then(|snapshot| {
												let mut renditions = snapshot.audio.renditions.iter();
												renditions
													.find(|(name, config)| Track::of(&source, *config, name) == track)
													.and_then(|(_, config)| config.closes())
											});
											let at = end.map_or(at, |end| at.min(end));
											floor.map_or(at, |floor| at.max(floor))
										})
										.or(floor),
								};
								demand.hold(&self.config, ready.delay);
								// A snapshot that arrived while it opened kept the opening but may have raised its delay.
								demand.hold(&self.config, playback.latest().and_then(|snapshot| snapshot.audio.renditions.get(&demand.name)).and_then(|config| config.delay));
								let playing = player.open(ready.consumer)?;
								let control = playing.control();
								control.set_end(
									playback
										.latest()
										.and_then(|snapshot| snapshot.audio.renditions.get(&demand.name))
										.and_then(Windowed::closes),
								);
								// The tail carries its own track, which the half may no longer hold
								// as running by the time it is collected.
								let track = ready.reference.clone();
								tasks.spawn(async move {
									let result = until_stopped(playing.run(), stopped).await;
									(Kind::Audio, task, result.map(|tail| (tail.as_ref().map(|tail| tail.closed), tail.map(|tail| (tail, track)))))
								});
								let listening = Listening {
									demand,
									decoder: decoder_name,
									control,
									session: opened_session,
								};
								playback.started(&mut audio, Running { task, track: ready.reference, data: listening });
								if opened_session == session {
									audio_reconnecting = false;
								}
								audio_outcome = Outcome { outranked, ..Default::default() };
							}
							None => {
								if !complete && audio.starved() {
									let report_skips = audio.played || (playback.played && !video.busy());
									audio_outcome.refused(&opened.rejected, report_skips);
								}
								audio_outcome.give_up(&mut audio);
							}
						}
					}
					// A better video rendition's broadcast landed, so it replaces the one playing
					// once it is ready.
					() = async { video_outranked.clone().expect("guarded").landed().await }, if video_outranked.is_some() => {
						video_outcome.landed(&mut video);
					}
					// A better audio rendition's broadcast landed, so it opens while the one
					// playing plays on.
					() = async { audio_outranked.clone().expect("guarded").landed().await }, if audio_outranked.is_some() => {
						audio_outcome.landed(&mut audio);
					}
					next = async {
						self.inputs.wait(|inputs| if inputs.controls != controls { Poll::Ready(()) } else { Poll::Pending }).await.controls
					} => {
						controls = next;
						// A half disabled stops at once, with no tail to play out.
						if video.set_enabled(controls.video()) && !controls.video() {
							video_outcome.outranked = None;
							playback.stop(&mut video);
							video.cancel_opening();
						}
						if audio.set_enabled(controls.audio()) && !controls.audio() {
							audio_outcome.outranked = None;
							playback.stop(&mut audio);
							audio.cancel_opening();
							audio.drop_next();
						}
					}
					() = kio::wait(|waiter| bandwidth.poll_changed(waiter)), if bandwidth.watching() => {}
					() = async {
						kio::clock::sleep_until(evaluate_at.expect("evaluation timer guard")).await
					}, if evaluate_at.is_some() => {}
					next = async {
						self.inputs.wait(|inputs| if inputs.viewport != viewport { Poll::Ready(()) } else { Poll::Pending }).await.viewport
					} => {
						viewport = next;
						let orientation = viewport;
						let switching = video.switching();
						let turned = video.running().zip(playback.latest()).is_some_and(|(running, snapshot)| {
							turned_away(&snapshot.video, &running.data.demand.name, running.data.shape, orientation, |name, config| {
								playback.available(&Track::of(&source, config, name))
							})
						});
						if video.opening().is_some()
							&& (video.running().is_none() || matches!(switching, Some(Switch::Move | Switch::Upgrade)))
						{
							// Picked again shaped like the window. A pick that tries the same
							// renditions in the same order keeps the opening it has. An upgrade
							// ranks against the new shape too, so it covers a turn.
							video.repick();
						} else if turned {
							// The playing rendition is the wrong way round.
							video.turn();
						} else if switching == Some(Switch::Turn) {
							// Turned back before the replacement was ready.
							video.give_up();
						}
					}
					// Same broadcast identity returned on a new session: swap in the fresh source
					// while already-buffered audio and video keep draining seamlessly, and poll the
					// catalog subscription as its own arm so mute/pause stay immediate.
					next_broadcast = async {
						reconnect
							.wait(|slot| if slot.is_some() { Poll::Ready(()) } else { Poll::Pending })
							.await
							.take()
							.expect("guarded")
					} => {
						session += 1;
						video.cancel_opening();
						audio.cancel_opening();
						audio.drop_next();
						source = Arc::new(moq_mux::Source::pinned(self.origin.clone(), next_broadcast.clone()));
						self.output.send(Event::Online(source.clone()));
						reported = (None, None);
						offline = false;
						catalogs = None;
						let format = self.config.catalog_format(&self.path);
						opening_catalog = Some(Box::pin(async move {
							catalog::Consumer::new(&next_broadcast, format)
								.await
								.map_err(Into::into)
						}));
					}
					opened = async { opening_catalog.as_mut().expect("guarded").await }, if opening_catalog.is_some() => {
						opening_catalog = None;
						match opened {
							Ok(next_catalogs) => {
								catalogs = Some(next_catalogs);
								catalog_lost = None;
								video_reconnecting = true;
								audio_reconnecting = true;
								playback.reconnected();
								video_outcome.failure = None;
								audio_outcome.failure = None;
								if video.running().is_some_and(|running| running.data.session < session) {
									video.reconnect();
								} else {
									video.cancel_opening();
									video.set_continue();
									video.repick();
								}
								if audio.running().is_some_and(|running| running.data.session < session) {
									audio.reconnect();
								} else {
									audio.cancel_opening();
									audio.set_continue();
									audio.repick();
								}
								audio.drop_next();
							}
							Err(err) => {
								catalogs = None;
								catalog_lost = Some(err);
							}
						}
					}
					// Followed for as long as it lasts, not just until something is
					// playing: a publisher retires renditions (a transcode ladder
					// resizing under a source that changed resolution) by naming the
					// replacement in a snapshot and only then finishing the track it
					// replaces, so the snapshot that matters lands while both halves
					// are still running.
					snapshot = async { catalogs.as_mut().expect("guarded").next().await }, if playback.following() && catalogs.is_some() => {
						let snapshot = match snapshot {
							Ok(snapshot) => snapshot,
							Err(err) if offline && matches!(failure, Some(Some(_))) => {
								// A disconnect cannot replace the reason playback stopped or finish it.
								tracing::debug!(%err, "catalog failed after playback stopped");
								return Ok(false);
							}
							Err(err) if source.broadcast().is_closed() && playback.played && (!tasks.is_empty() || !tails.is_empty()) => {
								// Keep draining buffered lookahead while waiting for the same identity to return.
								tracing::debug!(%err, "catalog lost on closed broadcast; draining buffered media");
								catalogs = None;
								catalog_lost = Some(err.into());
								continue;
							}
							Err(err) => return Err(err).context("failed to read the catalog"),
						};
						match snapshot.map(|timed| timed.value) {
							Some(mut snapshot) => {
								// Warn while waiting for a readable update, before selection can hide entries.
								if !playback.played {
									let draft = skipped_draft(&snapshot);
									if draft != required_draft && let Some(version) = draft {
										tracing::warn!(path = %self.path, version, "all catalog entries need a newer moq-hang draft");
									}
									required_draft = draft;
								}
								let pruned = backoff.retain_tracks(snapshot.video.renditions.iter().map(|(name, config)| {
									(name.clone(), Track::of(&source, config, name))
								}));
								reevaluate |= pruned;
								let catalog = published.insert(Arc::new(snapshot.clone()));
								if !offline {
									self.output.send(Event::Catalog(catalog.clone()));
								}
								// A disabled rendition stops now.
								if video.running().is_some_and(|running| {
									snapshot.video.renditions.get(&running.data.demand.name).is_some_and(|config| !config.enabled)
								}) {
									playback.stop(&mut video);
								}
								if let Some(running) = video.running()
									&& let Some(config) = snapshot.video.renditions.get(&running.data.demand.name)
								{
									running.data.control.set_end(config.closes());
									self.video.lock().wake();
									self.output.send(Event::Wake);
								}
								if audio.running().is_some_and(|running| {
									snapshot.audio.renditions.get(&running.data.demand.name).is_some_and(|config| !config.enabled)
								}) {
									playback.stop(&mut audio);
								}
								if let Some(running) = audio.running()
									&& let Some(config) = snapshot.audio.renditions.get(&running.data.demand.name)
								{
									running.data.control.set_end(config.closes());
								}
								// An opening that would try a disabled rendition is picked again, even
								// while the half waits for a stopped rendition to end.
								if video.opening().is_some_and(|opening| {
									opening.candidates.lock().unwrap().iter().any(|(name, _, _)| {
										snapshot.video.renditions.get(name).is_some_and(|config| !config.enabled)
									})
								}) {
									video.cancel_opening();
								}
								if audio.opening().is_some_and(|opening| {
									opening.candidates.lock().unwrap().iter().any(|(name, _, _)| {
										snapshot.audio.renditions.get(name).is_some_and(|config| !config.enabled)
									})
								}) {
									audio.cancel_opening();
								}
								// The replacement an upgrade handed over to plays once what plays
								// retires, unless this snapshot disabled, moved, or removed it: unlike a
								// rendition playing, it has no tail to play out.
								if audio.next().is_some_and(|next| {
									next.candidates.lock().unwrap().iter().any(|(name, _, track)| {
										snapshot
											.audio
											.renditions
											.get(name)
											.is_none_or(|config| !config.enabled || Track::of(&source, config, name) != *track)
									})
								}) {
									audio.drop_next();
								}
								selection.retain(&mut snapshot);
								video_outcome.received(&snapshot.video.renditions, &video);
								audio_outcome.received(&snapshot.audio.renditions, &audio);
								// Video holds no tail beyond the frames queued for the window, so the
								// rendition it left plays on until its replacement is ready. Only a move
								// switches here: a snapshot never turns the picture, even when it adds a
								// rendition shaped like the window, which only a viewport change does. A
								// rendition that failed to open would otherwise be tried again on every
								// catalog update, and publishers update their hints often (a recorded
								// decision on #9287).
								if let Some(running) = video.running() {
									let name = &running.data.demand.name;
									let moved = snapshot
										.video
										.renditions
										.get(name)
										.map(|config| Track::of(&source, config, name) != running.track);
									let moving = video.switching() == Some(Switch::Move);
									match moved {
										Some(true) if !moving => video.move_off(),
										// Moved back onto the track it plays, so nothing replaces it.
										Some(false) if moving => {
											video.stay();
											video_outcome.failure = None;
											video_outcome.skipped = None;
										}
										_ => {}
									}
								}
								// Audio plays out the tail of the track it left, then picks again.
								let moved = audio.running().is_some_and(|running| {
									let name = &running.data.demand.name;
									snapshot
										.audio
										.renditions
										.get(name)
										.is_some_and(|config| Track::of(&source, config, name) != running.track)
								});
								if moved
									&& audio.retire()
									&& let Some(running) = audio.running()
								{
									running.data.control.retire();
								}
								if let Some(running) = video.running() {
									let demand = &running.data.demand;
									demand.hold(&self.config, snapshot.video.renditions.get(&demand.name).and_then(|config| config.delay));
								}
								if let Some(running) = audio.running() {
									let demand = &running.data.demand;
									demand.hold(&self.config, snapshot.audio.renditions.get(&demand.name).and_then(|config| config.delay));
								}
								playback.received(snapshot);
							},
							// A rendition still opening may yet play, so whether anything did is
							// decided once nothing more can start.
							None => playback.catalog_ended = true,
						}
					}
				}
			}

			let playing = (
				video.running().map(|running| Playing {
					rendition: running.data.demand.name.clone(),
					decoder: running.data.decoder.clone(),
				}),
				audio.running().map(|running| Playing {
					rendition: running.data.demand.name.clone(),
					decoder: running.data.decoder.clone(),
				}),
			);
			if offline && (playing.0.is_some() || playing.1.is_some()) {
				offline = false;
				self.output.send(Event::Online(source.clone()));
				self.output.send(Event::Grant(bandwidth.grant()));
				if let Some(catalog) = &published {
					self.output.send(Event::Catalog(catalog.clone()));
				}
			}
			if playing.0 != reported.0 {
				self.output.send(Event::Rendition {
					kind: Kind::Video,
					playing: playing.0.clone(),
				});
			}
			if playing.1 != reported.1 {
				self.output.send(Event::Rendition {
					kind: Kind::Audio,
					playing: playing.1.clone(),
				});
			}
			reported = playing;

			// Claim only for the media downloading: the best rendition video would switch to, and
			// the audio it covers.
			if let Some(snapshot) = playback.latest() {
				let audio_rate = audio_bitrate(snapshot, &audio, &source, &playback);
				let claiming_video = playback.claiming(&video);
				let ceiling = (claiming_video || audio_rate > 0).then(|| {
					let arranged = match claiming_video {
						true => arrange(
							&snapshot.video,
							available(&snapshot.video, &source, &playback, self.position(), video_reached),
							self.inputs.read().viewport,
							false,
							None,
							None,
						),
						false => Vec::new(),
					};
					crate::select::ceiling(&arranged, claiming_video, audio_rate)
				});
				bandwidth.claim(ceiling);
				if !offline && bandwidth.grant() != granted {
					self.output.send(Event::Grant(bandwidth.grant()));
				}
				// A resized claim or a change in audio cost can move the video budget
				// without another notification from the connection.
				let previous = budget;
				budget = bandwidth.budget(audio_rate);
				let steerable = video.steerable();
				let evaluate = video.enabled()
					&& (budget != previous
						|| reevaluate || backoff.deadline(evaluated).is_some_and(|at| at <= kio::clock::now()));
				if evaluate {
					// A dip counts even while a turn keeps selection from acting on it.
					let now = kio::clock::now();
					for (name, config) in &snapshot.video.renditions {
						backoff.observe_headroom(
							name,
							now,
							budget.is_some_and(|budget| {
								config.bitrate.is_some_and(|bitrate| budget.fits(bitrate, false))
							}),
						);
					}
				}
				if evaluate && steerable {
					let available = available(&snapshot.video, &source, &playback, self.position(), video_reached);
					let running = video.running().map(|running| running.track.clone());
					let now = kio::clock::now();
					reevaluate = false;
					evaluated = now;
					let running_bitrate = video.running().and_then(|running| {
						snapshot
							.video
							.renditions
							.get(&running.data.demand.name)
							.and_then(|config| config.bitrate)
					});
					let mut ranked = arrange(
						&snapshot.video,
						available,
						self.inputs.read().viewport,
						false,
						budget,
						running.as_ref(),
					);
					if let Some(running) = running_bitrate {
						ranked.retain(|(name, config, _)| {
							config.bitrate.is_none_or(|bitrate| {
								bitrate <= running
									|| budget
										.is_none_or(|budget| backoff.permits(name, now, budget.fits(bitrate, false)))
							})
						});
					}
					let best = ranked.into_iter().next();
					let best_track = best.as_ref().map(|(.., track)| track);
					let best_bitrate = best.as_ref().and_then(|(_, config, _)| config.bitrate);
					let running_name = video.running().map(|running| running.data.demand.name.as_str());
					if let Some(name) = running_name {
						// A switch for the budget that a turn or the catalog replaced left the rendition
						// playing, so its mark is void.
						if video.switching() != Some(Switch::Bandwidth) {
							backoff.hold(name);
						}
						backoff.observe_stable(name, now);
						match best_bitrate
							.zip(running_bitrate)
							.is_some_and(|(best, running)| best < running)
						{
							true => backoff.descend(name, now),
							false => backoff.hold(name),
						}
					}
					match video.switching() {
						// Back within what the rendition playing needs before its replacement was ready.
						Some(Switch::Bandwidth) if best_track == running.as_ref() => {
							let target = video.opening().and_then(|opening| {
								opening
									.candidates
									.lock()
									.unwrap()
									.first()
									.and_then(|(name, config, _)| {
										(config
											.bitrate
											.zip(running_bitrate)
											.is_some_and(|(target, running)| target > running))
										.then(|| (name.clone(), config.bitrate))
									})
							});
							if let Some((name, Some(_))) = target
								&& let Some(config) = snapshot.video.renditions.get(&name)
							{
								backoff.fail_track(name.clone(), Track::of(&source, config, &name));
							}
							video.give_up();
							steered = None;
						}
						// Picked again under the new budget: a pick that tries the same renditions in
						// the same order keeps the opening it has.
						Some(Switch::Bandwidth) => {
							let target = video
								.opening()
								.and_then(|opening| opening.candidates.lock().unwrap().first().cloned());
							if let Some((name, config, track)) = target
								&& config.bitrate.is_some_and(|bitrate| {
									running_bitrate.is_some_and(|running| bitrate > running)
										&& best_bitrate.is_some_and(|best| bitrate > best)
								}) {
								backoff.fail_track(name, track);
							}
							video.repick();
						}
						Some(Switch::Move | Switch::Upgrade) => video.repick(),
						// The first pick ranks by the budget too.
						None if running.is_none() && video.opening().is_some() => video.repick(),
						None if video.settled()
							&& best_track.is_some()
							&& best_track != running.as_ref()
							&& best_track != steered.as_ref() =>
						{
							steered.clone_from(&best_track.cloned());
							video.outbid();
						}
						_ => {}
					}
				}
			}

			// The last sink went quiet.
			if !audio.playing() && tails.is_empty() && speaker.take().is_some() {
				self.playhead.clear();
				self.video.lock().wake();
			}

			// Start whatever isn't playing from the newest snapshot, which is not
			// necessarily the one that just arrived: the half that a retirement
			// stopped reads the snapshot naming its replacement afterwards.
			let Some(snapshot) = (catalog_lost.is_none() && opening_catalog.is_none())
				.then(|| playback.pending(&video, &audio).cloned())
				.flatten()
			else {
				unplayable(
					catalog_lost.is_none()
						&& opening_catalog.is_none()
						&& !playback.played
						&& tasks.is_empty()
						&& video.opening().is_none()
						&& audio.opening().is_none(),
					&rejected,
				)?;
				continue;
			};

			if playback.wants(&video) {
				viewport = self.inputs.read().viewport;
				let orientation = viewport;
				// A turn switches only to a rendition shaped like the window: the rest are no
				// better than the one playing.
				let turning = video.switching() == Some(Switch::Turn);
				// An upgrade, or a switch for the budget, switches only to a rendition ranked above the
				// one playing.
				let upgrading = matches!(video.switching(), Some(Switch::Upgrade | Switch::Bandwidth));
				// This read may have taken a viewport change before its branch saw it, such as
				// the window turning back or going square under the turn, so the turn is checked
				// against the viewport read here.
				let turned_back = turning
					&& !video.running().is_some_and(|running| {
						turned_away(
							&snapshot.video,
							&running.data.demand.name,
							running.data.shape,
							orientation,
							|name, config| playback.available(&Track::of(&source, config, name)),
						)
					});
				if turned_back {
					// Nothing in the snapshot was tried, so it stays unread: once the rendition
					// playing ends, the half reads it.
					video.give_up();
				} else {
					playback.read(&mut video, turning || upgrading);
					let available = available(&snapshot.video, &source, &playback, self.position(), video_reached);
					let playing = video.running().map(|running| &running.track);
					let mut candidates = arrange(&snapshot.video, available, orientation, turning, budget, playing);
					if video.switching() == Some(Switch::Bandwidth)
						&& let Some(running) = video.running()
						&& let Some(running_bitrate) = snapshot
							.video
							.renditions
							.get(&running.data.demand.name)
							.and_then(|config| config.bitrate)
					{
						let now = kio::clock::now();
						candidates.retain(|(name, config, _)| {
							config.bitrate.is_none_or(|bitrate| {
								bitrate <= running_bitrate
									|| budget
										.is_none_or(|budget| backoff.permits(name, now, budget.fits(bitrate, false)))
							})
						});
					}
					if playing.is_none() {
						video_outcome.restrict(&mut candidates);
					}
					if upgrading && let Some(running) = video.running() {
						// One the catalog dropped has no rank left to beat, so nothing is an upgrade.
						let rank = candidates.iter().position(|(_, _, track)| *track == running.track);
						candidates.truncate(rank.unwrap_or(0));
					}
					if candidates.is_empty() {
						video_outcome.give_up(&mut video);
					} else if video
						.opening()
						.is_none_or(|opening| !same_renditions(&opening.candidates.lock().unwrap(), &candidates))
					{
						// Replaces one still opening, which the newer snapshot or viewport overrides.
						let future = self.open_video(
							source.clone(),
							snapshot.video.clone(),
							candidates.clone(),
							previous_video.clone(),
							video.join(),
							video_reconnecting,
						);
						video.open(Opening {
							candidates: Arc::new(Mutex::new(candidates)),
							future: Box::pin(future),
							session,
						});
					}
				}
			}

			if playback.wants(&audio) {
				// An upgrade switches only to a rendition ranked above the one playing.
				let upgrading = audio.switching() == Some(Switch::Upgrade);
				playback.read(&mut audio, upgrading);
				let mut candidates: Vec<AudioCandidate> = snapshot
					.audio
					.enabled()
					.map(|(name, config)| (name.clone(), config.clone(), Track::of(&source, config, name)))
					// A finished track has only its newest group left, which already played.
					.filter(|(_, _, reference)| playback.available(reference))
					.collect();
				window::select(&mut candidates, self.position(), audio_reached);
				if audio.running().is_none() {
					audio_outcome.restrict(&mut candidates);
				}
				if upgrading && let Some(running) = audio.running() {
					// One the catalog dropped has no rank left to beat, so nothing is an upgrade.
					let rank = candidates.iter().position(|(_, _, track)| *track == running.track);
					candidates.truncate(rank.unwrap_or(0));
				}
				if candidates.is_empty() {
					audio_outcome.give_up(&mut audio);
				} else if audio
					.opening()
					.is_none_or(|opening| !same_renditions(&opening.candidates.lock().unwrap(), &candidates))
				{
					let future = self.open_audio(source.clone(), candidates.clone(), audio.join());
					audio.open(Opening {
						candidates: Arc::new(Mutex::new(candidates)),
						future: Box::pin(future),
						session,
					});
				}
			}

			unplayable(
				!playback.played && tasks.is_empty() && video.opening().is_none() && audio.opening().is_none(),
				&rejected,
			)?;
		}
	}

	/// Where the clock both halves share is, which keeps counting through the silence between turns.
	fn position(&self) -> Option<Duration> {
		self.presentation.consume().position(kio::clock::now())
	}

	/// Open the first of `arranged` that resolves, subscribes, decodes, and answers.
	async fn open_video(
		&self,
		source: Arc<moq_mux::Source>,
		video: hang::catalog::Video,
		mut arranged: Vec<VideoCandidate>,
		previous: Option<(Track, kio::Lock<Target>)>,
		join: Join,
		reconnecting: bool,
	) -> Opened<VideoReady<O::Decoder>> {
		let source = &*source;
		let video = &video;
		let previous = previous.as_ref();
		let resume_at = self.position().filter(|_| reconnecting);
		if self.position().is_none() {
			window::join(source, &mut arranged).await;
		}
		open_first(
			source,
			"video",
			arranged,
			|binding, name, config, reference| async move {
				let decoder = self.output.decoder(&config).await.map_err(Refusal::Skipped)?;
				let format = catalog::hang::Wire::try_from(&config).map_err(|err| Refusal::Skipped(err.into()))?;
				// Retain future groups without increasing the startup delay.
				let fixed = self.config.fixed_delay();
				let mut target = Target::video(fixed.map_or(Mode::Auto(Duration::ZERO), Mode::Fixed), &config);
				if let Some((path, outgoing)) = previous
					&& path.same_broadcast(&reference)
				{
					target.continue_from(&outgoing.lock());
				}
				let initial = target
					.playout(config.delay)
					.max(self.config.min_delay())
					.min(self.config.max_bound().unwrap_or(Duration::MAX));
				let reach = initial.saturating_add(self.config.lookahead);
				let delay = moq_mux::container::Delay {
					// Where the join starts, not the playout target: a cold one (or a same-identity
					// buffered reconnect) reaches back by the lookahead, as audio's does, so it
					// covers the playhead without a gap.
					min: Some(match join {
						Join::Cold => reach,
						Join::Continue if reconnecting && !self.config.lookahead.is_zero() => reach,
						Join::Continue | Join::Live => initial,
					}),
					max: Some(reach),
				};
				let playout = moq_mux::container::Playout::new(delay, Duration::ZERO);
				// The whole delay from the first request, so a cold join never states a
				// zero minimum before the container's update. A live join: the default
				// range has no start, so the stated minimum places it behind each hop's
				// live edge, never at a warm copy's backlog, so it names no cached group
				// for the shared publisher subscription to rewind to. Through the binding,
				// which follows a cold claim onto its job.
				let mut range = moq_net::track::Range::ALL.with_priority(hang::catalog::PRIORITY.video);
				if !self.config.lookahead.is_zero() {
					range.order = moq_net::track::Order::Ascending;
				}
				let (_, subscriber) = binding
					.subscribe(
						hang::catalog::Reference::track(&config, &name),
						playout.subscription(moq_net::track::Subscription::default().with_ranges([range])),
					)
					.await
					.map_err(|err| Refusal::Failed(err.into()))?;
				// The playout delay is the target latency, and the max how late a group may be.
				let mut track = playout.consumer(subscriber, format);
				// Ready only once the track answers with media, so a replacement swaps in with
				// its picture on the way rather than freezing what plays while it waits. A stop
				// marker or gap before any frame is no picture: nothing was read for it to end or
				// skip, and the frames that drain a stopped group are padding.
				let mut stopped = None;
				let first = loop {
					let read = track.read().await.map_err(|err| Refusal::Failed(err.into()))?;
					// It finished, so there was nothing to play rather than something cut short.
					let read = read
						.ok_or_else(|| Refusal::Skipped(anyhow::anyhow!("the track ended before its first frame")))?;
					target.read(&track, &read);
					match &read {
						moq_mux::container::Read::Frame { group, .. } if stopped != Some(*group) => break read,
						moq_mux::container::Read::End { group, .. } => stopped = Some(*group),
						_ => {}
					}
				};
				Ok(VideoReady {
					target,
					shape: video.orientation(&config),
					name,
					reference,
					delay: config.delay,
					start: config.start.map(|_| config.opens()).max(resume_at),
					end: config.closes(),
					first,
					track,
					decoder,
				})
			},
		)
		.await
	}

	/// Open the first of `candidates` that resolves and decodes.
	async fn open_audio(
		&self,
		source: Arc<moq_mux::Source>,
		mut candidates: Vec<AudioCandidate>,
		join: Join,
	) -> Opened<AudioReady> {
		let source = &*source;
		if self.position().is_none() {
			window::join(source, &mut candidates).await;
		}
		open_first(
			source,
			"audio",
			candidates,
			|binding, name, config, reference| async move {
				let mut decode = moq_audio::decode::Options::new();
				// A buffered join reaches back by `delay.max`, which counts the lookahead, so a burst
				// already arriving plays from its opening. Raising `delay.min` instead would hold
				// that much before playback starts.
				decode.start = match join {
					Join::Cold | Join::Continue if !self.config.lookahead.is_zero() => moq_audio::decode::Start::Oldest,
					_ => moq_audio::decode::Start::Latest,
				};
				// Floored for a speaker, which holds at least `MIN_LATENCY` whatever was
				// asked for, so a smaller budget would skip a group the playhead could
				// still have reached, and would size the hole fill below to a playhead
				// that does not exist. The pulled mix has no such floor.
				let floor = match &self.config.audio {
					crate::audio::Output::Pcm(_) => Duration::ZERO,
					#[cfg(feature = "speaker")]
					crate::audio::Output::Speaker(_) => moq_audio::playout::MIN_LATENCY,
				};
				decode.delay = moq_audio::decode::Delay {
					min: Some(self.config.min_delay()),
					max: Some(self.config.max_delay().max(floor)),
				};
				decode.estimate = self.config.fixed_delay().is_none();
				// The sink and the frame-duration math below both assume f32,
				// so ask for it rather than inheriting the decoder default.
				decode.output.format = moq_audio::Format::F32;
				// The pulled mix positions audio at its own rate, so decode to it. A speaker
				// resamples to its device itself.
				match &self.config.audio {
					crate::audio::Output::Pcm(format) => decode.output.sample_rate = Some(format.sample_rate),
					#[cfg(feature = "speaker")]
					crate::audio::Output::Speaker(_) => {}
				}
				let prepared = moq_audio::decode::Consumer::prepare(&config, decode)
					.map_err(|err| Refusal::Skipped(err.into()))?;
				// Subscribing reads the container too, but can't tell a bad one from a failed track.
				catalog::hang::Wire::try_from(&config).map_err(|err| Refusal::Skipped(err.into()))?;
				// Through the binding, which follows a cold claim onto its job.
				let consumer =
					(prepared.subscribe(&binding, &name).await).map_err(|err| Refusal::Failed(err.into()))?;
				Ok(AudioReady {
					name,
					reference,
					delay: config.delay,
					start: config.start.map(|_| config.opens()),
					consumer,
				})
			},
		)
		.await
	}
}

/// Open the first of `candidates`, in rank order, that `open` takes, trying each once its
/// broadcast resolves. A rendition on a broadcast nothing has answered for yet holds back none
/// ranked below it whose broadcast already resolved, so a pending sibling never blanks a half
/// that has something to play: the lower one is tried, and a better one resolving meanwhile is
/// tried beside it rather than in its place, so a better broadcast that announces before its
/// track answers leaves the lower one free to play. The first attempt to open wins, reporting
/// any better rendition still opening or pending as outranking it. Only with every broadcast
/// left pending does it wait. A rendition pointing at a broadcast we can't reach is that
/// rendition's problem, not the catalog's: it falls through to the next like an unsupported
/// codec does.
async fn open_first<C, T, F>(
	source: &moq_mux::Source,
	kind: &str,
	candidates: Vec<(String, C, Track)>,
	mut open: impl FnMut(moq_mux::Binding, String, C, Track) -> F,
) -> Opened<T>
where
	C: hang::catalog::Reference + Clone,
	F: Future<Output = Result<T, Refusal>>,
{
	/// Where a candidate is in being tried.
	#[derive(Clone, Copy, PartialEq, Eq)]
	enum Attempt {
		/// Not tried yet, as its broadcast may still be pending.
		Waiting,
		Opening,
		Rejected,
	}

	let mut rejected = Vec::new();
	let mut reject = |name: &str, refusal: Refusal| {
		let refusal = refusal.context(|err| {
			tracing::warn!(track = name, err, "cannot play {kind} rendition");
			format!("{kind} `{name}`: {err}")
		});
		rejected.push((name.to_string(), refusal));
	};
	// Each candidate's broadcast request, issued up front so every one is asked at once.
	let mut bound = Vec::new();
	for (name, config, reference) in candidates {
		match source.bind(config.broadcast()) {
			Ok(binding) => bound.push((name, config, reference, binding, Attempt::Waiting)),
			Err(err) => reject(&name, Refusal::Failed(err.into())),
		}
	}
	// The rank of the best attempt opening: only a candidate ranked above it is worth starting.
	let best = |bound: &[(String, C, Track, moq_mux::Binding, Attempt)]| {
		bound
			.iter()
			.position(|(.., attempt)| *attempt == Attempt::Opening)
			.unwrap_or(bound.len())
	};
	let mut attempts = futures_util::stream::FuturesUnordered::new();
	loop {
		// Start the best candidate whose broadcast answered, if it ranks above every attempt
		// opening; any ranked above it are still pending.
		let above = best(&bound);
		for (index, (name, config, reference, binding, attempt)) in bound[..above].iter_mut().enumerate() {
			if *attempt != Attempt::Waiting {
				continue;
			}
			match binding.poll_broadcast(&kio::Waiter::noop()) {
				Poll::Pending => {}
				Poll::Ready(Err(err)) => {
					*attempt = Attempt::Rejected;
					reject(name, Refusal::Failed(err.into()));
				}
				Poll::Ready(Ok(_)) => {
					*attempt = Attempt::Opening;
					let opening = open(binding.clone(), name.clone(), config.clone(), reference.clone());
					attempts.push(Box::pin(async move { (index, opening.await) }));
					break;
				}
			}
		}
		let above = best(&bound);
		let watching = bound[..above].iter().any(|(.., attempt)| *attempt == Attempt::Waiting);
		if attempts.is_empty() && !watching {
			return Opened {
				ready: None,
				rejected,
				outranked: None,
			};
		}
		let finished = tokio::select! {
			Some(finished) = futures_util::StreamExt::next(&mut attempts), if !attempts.is_empty() => Some(finished),
			// A better rendition's broadcast landed, so it opens beside any attempt under way.
			() = kio::wait(|waiter| poll_any(
				bound[..above]
					.iter()
					.filter(|(.., attempt)| *attempt == Attempt::Waiting)
					.map(|(.., binding, _)| binding),
				waiter,
			)), if watching => None,
		};
		match finished {
			None => {}
			Some((index, Ok(ready))) => {
				// Dropping the attempts still opening cancels them. A better one among them has
				// landed, so it outranks what opened, and its upgrade tries it again at once.
				let pending: HashMap<_, _> = bound
					.drain(..index)
					.filter(|(.., attempt)| *attempt != Attempt::Rejected)
					.map(|(name, _, _, binding, _)| (name, binding))
					.collect();
				return Opened {
					ready: Some(ready),
					rejected,
					outranked: (!pending.is_empty()).then(|| Outranked(Arc::new(pending))),
				};
			}
			Some((index, Err(refusal))) => {
				let (name, .., attempt) = &mut bound[index];
				*attempt = Attempt::Rejected;
				reject(name, refusal);
			}
		}
	}
}

/// Ready once any of `bindings` resolves, whether or not to a broadcast it can play.
fn poll_any<'a>(bindings: impl IntoIterator<Item = &'a moq_mux::Binding>, waiter: &kio::Waiter) -> Poll<()> {
	for binding in bindings {
		if binding.poll_broadcast(waiter).is_ready() {
			return Poll::Ready(());
		}
	}
	Poll::Pending
}

/// The broadcast requests of renditions ranked above the one a half plays, still pending when
/// it was picked. Held so the requests stay open, and so the half picks again once one lands.
#[derive(Clone)]
struct Outranked(Arc<HashMap<String, moq_mux::Binding>>);

impl Outranked {
	/// Resolves once a better-ranked rendition's broadcast lands.
	async fn landed(self) {
		kio::wait(|waiter| poll_any(self.0.values(), waiter)).await
	}
}

/// An audio rendition to try: its name, its config, and the track it plays from.
type AudioCandidate = (String, hang::catalog::AudioConfig, Track);

/// Whether two picks try the same renditions in the same order. A rendition is its name and
/// track, which always carry the same content, so a newer snapshot that only updates metadata
/// (such as a label or display size) keeps the opening rather than starting it over.
fn same_renditions<C>(left: &[(String, C, Track)], right: &[(String, C, Track)]) -> bool {
	left.len() == right.len()
		&& left
			.iter()
			.zip(right)
			.all(|((left, _, left_track), (right, _, right_track))| left == right && left_track == right_track)
}

/// The renditions an opening tries, in order: each one's name, config, and track.
type Order<C> = Arc<Mutex<Vec<(String, C, Track)>>>;

/// A rendition being opened, and the candidates it tries in order, so a pick that would try the
/// same keeps it rather than starting over.
struct Opening<'a, T: Ready> {
	candidates: Order<T::Config>,
	future: std::pin::Pin<Box<dyn Future<Output = Opened<T>> + Send + 'a>>,
	session: u64,
}

/// A rendition opened and ready to play.
trait Ready {
	/// The catalog config it is opened from.
	type Config;
}

impl<D> Ready for VideoReady<D> {
	type Config = hang::catalog::VideoConfig;
}

impl Ready for AudioReady {
	type Config = hang::catalog::AudioConfig;
}

/// What opening a rendition came to.
struct Opened<T> {
	/// The first candidate that opened, if any did.
	ready: Option<T>,
	/// The name of each candidate before it that didn't, and why.
	rejected: Vec<(String, Refusal)>,
	/// The candidates ranked above `ready` whose broadcasts are still pending.
	outranked: Option<Outranked>,
}

/// Why a rendition didn't open.
#[derive(Debug)]
enum Refusal {
	/// Nothing was cut short: this build can't play it, or it finished without media.
	Skipped(anyhow::Error),
	/// Its broadcast or track failed before its first frame.
	Failed(anyhow::Error),
}

impl Refusal {
	/// Replace the reason with what `describe` makes of it, causes included.
	fn context(self, describe: impl FnOnce(String) -> String) -> Self {
		let describe = |err: anyhow::Error| anyhow::Error::msg(describe(format!("{err:#}")));
		match self {
			Self::Skipped(err) => Self::Skipped(describe(err)),
			Self::Failed(err) => Self::Failed(describe(err)),
		}
	}
}

impl std::fmt::Display for Refusal {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Skipped(err) | Self::Failed(err) => write!(f, "{err}"),
		}
	}
}

/// How a half came to have nothing to play.
#[derive(Default)]
struct Outcome {
	/// The rendition it last played reached the end of its track.
	finished: bool,
	/// Why playback failed on this half.
	failure: Option<Failure>,
	/// An unsupported replacement matters only if it leaves the whole player idle.
	skipped: Option<Failure>,
	/// A better broadcast can still land after the fallback was cut short.
	outranked: Option<Outranked>,
}

impl Outcome {
	fn watch<D, O>(&self, half: &Half<D, O>) -> Option<Outranked> {
		self.outranked.clone().filter(|_| half.settled() || !half.busy())
	}

	fn landed<D, O>(&mut self, half: &mut Half<D, O>) {
		if half.settled() {
			self.outranked = None;
			half.upgrade();
		} else {
			half.repick();
		}
	}

	/// On the same snapshot only try the pending upgrades, never a lower-ranked fallback.
	fn restrict<C>(&self, candidates: &mut Vec<(String, C, Track)>) {
		if let Some(pending) = &self.outranked {
			candidates.retain(|(name, ..)| pending.0.contains_key(name));
		}
	}

	/// Keep the restriction through budget and viewport changes while the upgrade opens.
	/// Once it fails, stop watching the broadcast that has already answered.
	fn give_up<D, O>(&mut self, half: &mut Half<D, O>) {
		half.give_up();
		if half.running().is_none() {
			self.outranked = None;
		}
	}

	fn refused(&mut self, rejected: &[(String, Refusal)], report_skips: bool) {
		if rejected.is_empty() {
			return;
		}
		let skipped = rejected
			.iter()
			.all(|(_, refusal)| matches!(refusal, Refusal::Skipped(_)));
		if !skipped {
			self.failure = Some(Failure::of(rejected, false));
		} else if report_skips {
			self.skipped = Some(Failure::of(rejected, true));
		}
	}

	fn report(&mut self, playing: bool, idle: bool) -> Option<String> {
		if idle && let Some(skipped) = self.skipped.take() {
			self.failure = Some(skipped);
		}
		// A half still playing what a move left counts only once that ends.
		self.failure.as_ref().filter(|_| !playing).map(|f| f.reason.clone())
	}

	fn ended<D, O>(
		&mut self,
		playback: &mut Playback,
		half: &mut Half<D, O>,
		task: u64,
		finished: bool,
		error: Option<anyhow::Error>,
		describe: impl FnOnce(&D) -> (&'static str, &str),
	) {
		let Some(running) = half.running().filter(|running| running.task == task) else {
			playback.ended(half, task, finished);
			return;
		};
		let (kind, name) = describe(&running.data);
		let track = running.track.clone();
		if let Some(err) = error {
			self.failure = Some(Failure {
				reason: format!("{kind} `{name}`: {err:#}"),
				renditions: vec![name.to_owned()],
			});
			playback.failed_task(half, task, track);
			if half.busy() || playback.wants(half) {
				self.outranked = None;
			}
			return;
		}
		playback.ended(half, task, finished);
		self.finished = playback.finished(&track);
		// A better pending rendition was never tried. Wait for it if nothing remains.
		if self.outranked.take().is_some() && !half.busy() {
			half.repick();
		}
	}

	/// The catalog now lists `renditions`. A publisher ending a ladder retracts it rung by rung, so
	/// after one played to its end, a rung that failed and then left was ending too.
	fn received<C, D, O>(&mut self, renditions: &std::collections::BTreeMap<String, C>, half: &Half<D, O>) {
		// A new pick takes over from the previous snapshot's pending broadcasts and skips.
		if half.running().is_none() {
			self.outranked = None;
		}
		self.skipped = None;
		let finished = self.finished;
		self.failure
			.take_if(|failure| finished && !failure.renditions.iter().any(|name| renditions.contains_key(name)));
	}
}

/// Renditions that failed to open or were cut short.
struct Failure {
	renditions: Vec<String>,
	/// Why each did.
	reason: String,
}

impl Failure {
	fn of(rejected: &[(String, Refusal)], include_skipped: bool) -> Self {
		let (renditions, reasons): (Vec<_>, Vec<_>) = rejected
			.iter()
			.filter(|(_, refusal)| include_skipped || matches!(refusal, Refusal::Failed(_)))
			.map(|(name, refusal)| (name.clone(), refusal.to_string()))
			.unzip();
		Self {
			renditions,
			reason: reasons.join("; "),
		}
	}
}

/// Whether a rendition still in the catalog already played to its end, which leaves the others
/// nothing it didn't carry. One the catalog replaced ended only for its replacement to play on.
fn played_out<'a, C: hang::catalog::Reference + 'a>(
	mut enabled: impl Iterator<Item = (&'a String, &'a C)>,
	source: &moq_mux::Source,
	playback: &Playback,
) -> bool {
	enabled.any(|(name, config)| playback.finished(&Track::of(source, config, name)))
}

/// A video rendition subscribed, answering, and with its decoder open, ready to play.
struct VideoReady<D> {
	target: Target,
	name: String,
	/// How it is shown.
	shape: Option<Orientation>,
	reference: Track,
	/// The catalog `delay` it asks for.
	delay: Option<Duration>,
	start: Option<Duration>,
	end: Option<Duration>,
	/// What the track answered with, which the rendition plays first.
	first: moq_mux::container::Read,
	track: moq_mux::container::Consumer<catalog::hang::Wire>,
	decoder: D,
}

/// An audio rendition with its decoder open, ready to play.
struct AudioReady {
	name: String,
	reference: Track,
	/// The catalog `delay` it asks for.
	delay: Option<Duration>,
	start: Option<Duration>,
	consumer: moq_audio::decode::Consumer,
}

/// Fail with why nothing plays once renditions were on offer and not one of them
/// opened, with nothing already running or opening to fall back on.
fn unplayable(idle: bool, rejected: &[String]) -> anyhow::Result<()> {
	if idle && !rejected.is_empty() {
		return Err(Unplayable(format!("no playable rendition in the catalog: {}", rejected.join("; "))).into());
	}
	Ok(())
}

/// Drive `play` until it ends or `stopped` fires, returning what it left if it ended on
/// its own. Decided by whichever branch won, not by who holds the stop handle: a
/// rendition can be disabled after its track ended but before the end is joined.
async fn until_stopped<T>(
	play: impl Future<Output = anyhow::Result<T>>,
	stopped: kio::Consumer<Option<Duration>>,
) -> anyhow::Result<Option<T>> {
	tokio::select! {
		result = play => result.map(Some),
		() = stopped.closed() => Ok(None),
	}
}

/// The rendition a half is playing, and what ends it. Dropping it stops the rendition.
struct Demand {
	name: String,
	/// The only writer. Dropping it stops the rendition, including while
	/// waiting for the previous decoder to release the clock.
	delay: kio::Producer<Option<Duration>>,
}

impl Demand {
	/// Hold the rendition's newest catalog `delay`, unless the delay is fixed.
	/// It only grows, so a stale snapshot never lowers it.
	fn hold(&self, config: &Config, delay: Option<Duration>) {
		// Capped at the deepest delay a sink holds, so a hostile catalog cannot make
		// playback retain media without bound.
		let delay = delay
			.filter(|_| config.is_auto())
			.map(|delay| delay.min(moq_mux::container::DELAY_MAX));
		let mut held = self.delay.write().ok().expect("demand owns the producer");
		if delay > *held {
			*held = delay;
		}
	}
}

/// The audio rendition a half is playing: what ends it, and what ends it as though its track
/// finished, playing out what its sink holds, once the catalog moves it.
struct Listening {
	demand: Demand,
	/// The backend decoding it.
	decoder: String,
	/// Retires it once the catalog moves it.
	control: moq_audio::playout::Control,
	/// Which same-identity session this rendition subscribed on.
	session: u64,
}

/// The video rendition a half is playing: what ends it, and how it is shown, kept for when a
/// snapshot drops its entry.
struct Showing {
	demand: Demand,
	/// The backend decoding it.
	decoder: String,
	shape: Option<Orientation>,
	control: crate::video::Control,
	/// Which same-identity session this rendition subscribed on.
	session: u64,
}

/// The enabled video renditions in rank order, with their tracks. A finished track has only
/// its newest group left, which already played. Only those of the window playing at `position`
/// count, past what `reached` already closed.
fn available(
	video: &hang::catalog::Video,
	source: &moq_mux::Source,
	playback: &Playback,
	position: Option<Duration>,
	reached: Option<Duration>,
) -> Vec<VideoCandidate> {
	let mut candidates = video
		.enabled()
		.map(|(name, config)| (name.clone(), config.clone(), Track::of(source, config, name)))
		.filter(|(_, _, reference)| playback.available(reference))
		.collect();
	window::select(&mut candidates, position, reached);
	candidates
}

/// Claim the bitrate of the rendition playing or, while picking, the best available candidate.
fn audio_bitrate<O>(
	snapshot: &catalog::hang::Catalog,
	audio: &Half<Listening, O>,
	source: &moq_mux::Source,
	playback: &Playback,
) -> u64 {
	if !playback.claiming(audio) {
		return 0;
	}
	audio
		.running()
		.and_then(|running| snapshot.audio.renditions.get(&running.data.demand.name))
		.or_else(|| {
			snapshot
				.audio
				.enabled()
				.find_map(|(name, config)| playback.available(&Track::of(source, config, name)).then_some(config))
		})
		.and_then(|config| config.bitrate)
		.unwrap_or(0)
}

/// Each identity serving the path, until the origin closes.
struct Follow {
	following: moq_net::origin::Following,
	/// The last call ended in a refusal, after which the next one waits for a route change.
	refused: bool,
}

impl Follow {
	/// The next identity to serve the path, `Some(None)` once it goes offline, or `None` once the
	/// origin closed. A refusal, such as a relay's route refusing a path without a publisher, is
	/// logged and waited out.
	fn poll_next(
		&mut self,
		waiter: &kio::Waiter,
		path: &moq_net::Path,
	) -> Poll<Option<Option<moq_net::broadcast::Consumer>>> {
		loop {
			match self.following.poll_available(waiter) {
				Poll::Pending => {
					self.refused = false;
					return Poll::Pending;
				}
				Poll::Ready(Ok(change)) => {
					self.refused = false;
					return Poll::Ready(Some(change));
				}
				// After a refusal the next call waits for a route change, so only a closed origin
				// fails twice running.
				Poll::Ready(Err(_)) if self.refused => return Poll::Ready(None),
				Poll::Ready(Err(err)) => {
					tracing::info!(%err, %path, "not served yet, waiting for a route change");
					self.refused = true;
				}
			}
		}
	}
}

/// The draft needed to read the whole catalog, only when every entry was skipped.
fn skipped_draft(catalog: &catalog::hang::Catalog) -> Option<u64> {
	if catalog.video.is_empty()
		&& catalog.audio.is_empty()
		&& catalog.text.is_empty()
		&& catalog.thumbnail.is_empty()
		&& catalog.json.is_empty()
		&& catalog.binary.is_empty()
		&& catalog.include.is_empty()
	{
		return catalog.skipped.version();
	}
	None
}

/// A broadcast this build cannot play, which ends the player. A broadcast that
/// ends or fails on the wire does not: the next announcement plays again.
#[derive(Debug)]
struct Unplayable(String);

impl std::fmt::Display for Unplayable {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.0)
	}
}

impl std::error::Error for Unplayable {}

pub(crate) async fn delay_changed(
	delay: &kio::Consumer<Option<Duration>>,
	seen: Option<Duration>,
) -> Result<Option<Duration>, kio::Closed> {
	delay
		.wait(|current| {
			if **current != seen {
				Poll::Ready(**current)
			} else {
				Poll::Pending
			}
		})
		.await
}

struct AudioPlayback<O: Output> {
	video: kio::Shared<VideoQueue>,
	speaker: O::Speaker,
	presentation: Presentation,
	playhead: Playhead,
	/// The depth the sink opens on, which also sizes its ring.
	latency: Duration,
	output: O,
	/// The rendition's catalog `delay`, added to the jitter target this track holds.
	delay: kio::Consumer<Option<Duration>>,
	/// How far audio may trail the clock before it skips ahead; zero turns the time stretch off.
	stretch: Duration,
	/// The rendition's feedback counters, when feedback is solicited.
	report: Option<Arc<moq_mux::report::Received>>,
	/// The rendition's inclusive presentation start.
	start: Option<Duration>,
	/// Where the media of the rendition this one replaces ended, so a join reaching back past
	/// it resumes there rather than replay what that rendition already played.
	resume: Option<Duration>,
}

impl<O: Output> AudioPlayback<O> {
	/// Place `consumer` on the shared clock through the speaker, ready to play.
	fn open(self, consumer: moq_audio::decode::Consumer) -> anyhow::Result<AudioPlay<O>> {
		let mut config = moq_audio::playout::Config::default();
		config.latency = self.latency;
		config.stretch = self.stretch;
		config.start = self.start;
		config.resume = self.resume;
		config.report = self.report;
		let playout = moq_audio::playout::Playout::new(consumer, self.presentation.clone(), self.speaker, config)?;
		Ok(AudioPlay {
			playout,
			video: self.video,
			presentation: self.presentation,
			playhead: self.playhead,
			output: self.output,
			delay: self.delay,
		})
	}
}

/// An audio track placed on the shared clock, ready to play.
///
/// The placement is `moq_audio::playout`'s; this follows the rendition's catalog
/// delay into it, and what it played out to the window and the playhead.
struct AudioPlay<O: Output> {
	playout: moq_audio::playout::Playout<O::Speaker>,
	video: kio::Shared<VideoQueue>,
	presentation: Presentation,
	playhead: Playhead,
	output: O,
	/// The rendition's catalog `delay`, added to the jitter target this track holds.
	delay: kio::Consumer<Option<Duration>>,
}

impl<O: Output> AudioPlay<O> {
	/// What retires it, playing out what its sink holds as its track ending would.
	fn control(&self) -> moq_audio::playout::Control {
		self.playout.control()
	}

	/// Play until the track ends or it retires, handing back the sink with the
	/// delay it still holds.
	async fn run(self) -> anyhow::Result<Tail<Sink<O>>> {
		let Self {
			playout,
			video,
			presentation,
			playhead,
			output,
			delay: stated,
		} = self;
		let control = playout.control();
		let mut delay = *stated.read();
		control.set_delay(delay);
		let observer = playout.observe();
		let clock = presentation.consume();
		// Ends once the playout does, and its observer with it.
		let follow = async {
			let mut seen = moq_audio::playout::Observation::default();
			let mut schedule = clock.video();
			let mut utterances = true;
			loop {
				tokio::select! {
					observed = observer.changed(seen) => {
						let Some(observed) = observed else { break };
						if let Some(at) = observed.playhead {
							playhead.set(at);
						}
						let played = Played {
							trimmed: observed.trimmed.saturating_sub(seen.trimmed),
							skips: observed.skips - seen.skips,
							underruns: observed.underruns - seen.underruns,
							accelerated: observed.accelerated.saturating_sub(seen.accelerated),
						};
						if played != Played::default() {
							output.send(Event::Played(played));
						}
						seen = observed;
					}
					utterance = observer.utterance(), if utterances => match utterance {
						Some(utterance) => output.send(Event::Utterance(utterance)),
						None => utterances = false,
					},
					// Whatever sleeps on a deadline computed from the old schedule wakes,
					// since every queued frame may be due earlier now.
					moved = clock.video_changed(schedule) => {
						schedule = moved;
						video.lock().wake();
						output.send(Event::Wake);
					}
					Ok(next) = delay_changed(&stated, delay) => {
						delay = next;
						control.set_delay(delay);
					}
				}
			}
			// The utterances it queued before it ended.
			while let Some(utterance) = observer.utterance().await {
				output.send(Event::Utterance(utterance));
			}
		};
		let (tail, ()) = tokio::join!(playout.run(), follow);
		Ok(tail?)
	}
}

/// The media loop's children, each rendition's playout or a retired sink draining, polled by
/// the loop beside its own work. Dropping them stops them.
struct Children<T> {
	tasks: kio::Tasks<Child<T>>,
	/// What the children that finished returned, not yet taken.
	finished: VecDeque<T>,
}

type Child<T> = Box<dyn FnMut(&kio::Waiter) -> Poll<T> + Send>;

impl<T> Children<T> {
	fn new() -> Self {
		Self {
			tasks: kio::Tasks::new(),
			finished: VecDeque::new(),
		}
	}

	fn spawn(&mut self, child: impl Future<Output = T> + Send + 'static) {
		let mut child = Box::pin(child);
		self.tasks
			.push(Box::new(move |waiter: &kio::Waiter| waiter.poll_future(child.as_mut())));
	}

	/// Whether none is left, counting those that finished but were not taken.
	fn is_empty(&self) -> bool {
		self.tasks.is_empty() && self.finished.is_empty()
	}

	/// Poll the children, keeping what those that finish return.
	fn drive(&mut self, waiter: &kio::Waiter) {
		let finished = &mut self.finished;
		let _ = self.tasks.poll_each(waiter, |_, output| finished.push_back(output));
	}

	/// What the next child to finish returned.
	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<T> {
		if self.finished.is_empty() {
			self.drive(waiter);
		}
		self.finished.pop_front().map_or(Poll::Pending, Poll::Ready)
	}

	/// Resolves once every child finished, discarding what they returned.
	fn poll_all(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.drive(waiter);
		self.finished.clear();
		if self.tasks.is_empty() {
			Poll::Ready(())
		} else {
			Poll::Pending
		}
	}
}

/// `future`, with `drive` polled beside it until it resolves.
async fn beside<F: Future + Unpin>(mut future: F, mut drive: impl FnMut(&kio::Waiter)) -> F::Output {
	kio::wait(|waiter| {
		drive(waiter);
		waiter.poll_future(std::pin::Pin::new(&mut future))
	})
	.await
}

/// Keep the retired track's clock hold until its sink has drained.
async fn drain<S: moq_audio::playout::Sink>(tail: Tail<S>) {
	let sink = tail.sink;
	// The estimated target moves, so the depth the sink was opened with says
	// nothing about what it holds now: read it at retirement instead.
	let _ = kio::clock::timeout(sink.buffered() + AUDIO_DRAIN_GRACE, sink.finish()).await;
}

#[cfg(test)]
impl Media<crate::fake::Recorder> {
	/// A player of `room` on `origin` holding a fixed `delay` with no stretch, recording what it
	/// plays.
	pub(crate) fn test(origin: &moq_net::origin::Producer, delay: Duration, output: crate::fake::Recorder) -> Self {
		let config = Config {
			delay: crate::Delay::Fixed(delay),
			stretch: Duration::ZERO,
			..Config::new(crate::audio::Output::Pcm(Default::default()))
		};
		Media {
			origin: origin.consume(),
			path: moq_net::Path::new("room").unwrap(),
			config,
			video: Default::default(),
			presentation: Presentation::new(delay),
			playhead: Default::default(),
			inputs: Default::default(),
			output,
		}
	}

	/// Follow the path on its origin, as the player does.
	pub(crate) async fn follow(self) {
		let following = self.origin.follow(&self.path, None).unwrap();
		self.run(following).await
	}
}

#[cfg(test)]
mod tests;
