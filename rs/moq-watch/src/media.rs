//! The media task: follow the path, pick renditions, and decode them into the picture
//! queue and the speaker.

use std::collections::VecDeque;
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
use crate::output::{Event, Output, Playing, Sink};
use crate::playback::{Half, Join, Kind, Playback, Running, Switch, Track};
use crate::select::{Bandwidth, Candidate as VideoCandidate, arrange, turned_away};
use crate::timeline::Playhead;
use crate::video::{Decoder, Picture, Video};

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

/// Everything the media task needs to fill the picture queue and the speaker.
#[derive(Clone)]
pub(crate) struct Media<O: Output> {
	pub(crate) origin: moq_net::origin::Consumer,
	pub(crate) path: moq_net::Path,
	pub(crate) config: Config,
	pub(crate) video: Arc<Mutex<VecDeque<Picture>>>,
	pub(crate) presentation: Presentation,
	/// What the speaker is sounding.
	pub(crate) playhead: Playhead,
	pub(crate) drained: Arc<tokio::sync::Notify>,
	pub(crate) output: O,
	/// The viewport's orientation, `None` while square or without one.
	pub(crate) viewport: tokio::sync::watch::Receiver<Option<Orientation>>,
	pub(crate) controls: tokio::sync::watch::Receiver<Controls>,
	/// Cancelled once the player is dropped, ending the wait for the broadcast.
	pub(crate) stop: tokio_util::sync::CancellationToken,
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

	/// Follow the path until `stop` is cancelled or the origin closes: each identity that comes
	/// online replaces what is playing, and going offline lets what is playing finish while
	/// waiting for the next one.
	async fn play(mut self, following: moq_net::origin::Following) -> Result<(), crate::Error> {
		let mut follow = Follow {
			following,
			refused: false,
		};
		// The device belongs to the player, so replacing a broadcast never waits
		// for it to close and reopen. Each sink adapts its own rate and layout.
		let device = tokio::sync::OnceCell::new();
		let mut playing = None;

		loop {
			tokio::select! {
				biased;
				() = self.stop.cancelled() => return Ok(()),
				change = kio::wait(|waiter| follow.poll_next(waiter, &self.path)) => {
					let Some(change) = change else {
						tracing::info!(path = %self.path, "the origin closed");
						return Ok(());
					};
					let Some(broadcast) = change else {
						tracing::info!(path = %self.path, "offline, waiting for it to return");
						continue;
					};
					tracing::info!(
						path = %self.path,
						identity = ?broadcast.info().identity,
						"online"
					);

					// Another identity's timeline is its own, so nothing of the old one carries over.
					drop(playing.take());
					self.presentation = self.presentation.reset(self.config.fixed_delay().unwrap_or_default());
					self.playhead = self.playhead.clone().reset();
					self.video.lock().unwrap().clear();
					self.drained.notify_one();
					self.output.send(Event::Wake);
					let media = self.clone();
					let device = &device;
					playing = Some(Box::pin(async move { media.play_broadcast(broadcast, device).await }));
				}
				result = async { playing.as_mut().expect("guarded").await }, if playing.is_some() => {
					playing = None;
					// Before going offline, so whoever sees that also sees why.
					if let Err(err) = &result
						&& !err.is::<Unplayable>()
					{
						self.output.send(Event::Failure(Some(format!("{err:#}"))));
					}
					self.output.send(Event::Offline);
					match result {
						Ok(()) => tracing::info!(path = %self.path, "broadcast ended"),
						Err(err) if err.is::<Unplayable>() => return Err(crate::Error::Unplayable(format!("{err:#}"))),
						Err(err) => tracing::warn!(path = %self.path, err = format!("{err:#}"), "broadcast ended"),
					}
				}
			}
		}
	}

	/// Play the identity handed out by the follower until its catalog and tracks end.
	async fn play_broadcast(
		&self,
		broadcast: moq_net::broadcast::Consumer,
		device: &tokio::sync::OnceCell<O::Speaker>,
	) -> anyhow::Result<()> {
		// The follower hands out each identity, so the source never moves off this one. The
		// siblings its catalog names follow a cold claim onto its job.
		let source = moq_mux::Source::pinned(self.origin.clone(), broadcast.clone());
		self.output.send(Event::Online(Arc::new(source.clone())));
		let mut catalogs = catalog::Consumer::<()>::new(&broadcast, self.config.catalog_format(&self.path))
			.await
			.context("failed to subscribe to the catalog")?;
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
		// Numbers each task, so the end of one a replacement stopped re-arms nothing.
		let mut spawned = 0u64;
		// Held by the video task playing, and taken by its replacement only once the task it
		// replaced lets go. Only one decoder writes pictures and reports at a time.
		let video_clock = Arc::new(tokio::sync::Mutex::new(()));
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
		let mut resume: Option<(Track, Duration)> = None;
		let mut viewport = self.viewport.clone();
		// Cleared once the player is gone, which leaves the viewport as is.
		let mut viewing = true;
		let mut controls = self.controls.clone();
		let mut controlled = true;
		{
			let held = *controls.borrow_and_update();
			video.set_enabled(held.video());
			audio.set_enabled(held.audio());
		}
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

		loop {
			// A rendition still opening can play yet, even after the catalog ended.
			if playback.done(&video, &audio) {
				// A broadcast paused, or muted with no video to show, plays nothing for want of
				// trying.
				if !playback.played && (!playback.offered || (video.enabled() && audio.enabled())) {
					return Err(Unplayable("the catalog contains no playable audio or video renditions".into()).into());
				}
				kio::wait(|waiter| tails.poll_all(waiter)).await;
				return Ok(());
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
			if playback.pending(&video, &audio).is_none() {
				// Watched apart from the halves, which the branches below borrow, and only while
				// nothing replaces what plays: a switch under way keeps the watch for once it settles.
				let video_outranked = video
					.running()
					.filter(|_| video.settled())
					.and_then(|running| running.data.outranked.clone());
				let audio_outranked = audio
					.running()
					.filter(|_| audio.settled())
					.and_then(|running| running.data.outranked.clone());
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
						let finished = if current {
							let (finished, tail) = result?;
							if kind == Kind::Audio {
								// The old arrivals stop anchoring the reference even if
								// the sink still holds its delay while draining.
								resume = None;
								self.drained.notify_one();
								self.output.send(Event::Wake);
							}
							// The retired sink still holds a delay of audio, and a replacement
							// holds its own before its first sample sounds. Played one after
							// the other, a rendition switch costs that delay in silence, so the
							// tail plays out while the replacement fills.
							if let Some((tail @ Tail { end, .. }, track)) = tail {
								resume = end.map(|end| (track, end));
								tails.spawn(drain(tail));
							}
							finished
						} else {
							// Its replacement already holds the half, so how it ended changes
							// nothing but whether its own track finished first.
							match result {
								Ok((finished, _)) => finished,
								Err(err) => {
									tracing::debug!(err = format!("{err:#}"), "replaced rendition failed");
									false
								}
							}
						};
						// A better rendition still pending was never tried, so a half left with
						// nothing reads its snapshot again and waits on it rather than staying blank.
						match kind {
							Kind::Video => {
								let outranked = video.running().is_some_and(|running| running.task == task && running.data.outranked.is_some());
								let track = video.running().filter(|running| running.task == task).map(|running| running.track.clone());
								playback.ended(&mut video, task, finished);
								if let Some(track) = track {
									video_outcome.finished = playback.finished(&track);
								}
								if outranked && !video.busy() {
									video.repick();
								}
							}
							Kind::Audio => {
								let outranked = audio.running().is_some_and(|running| running.task == task && running.data.outranked.is_some());
								let track = audio.running().filter(|running| running.task == task).map(|running| running.track.clone());
								playback.ended(&mut audio, task, finished);
								if let Some(track) = track {
									audio_outcome.finished = playback.finished(&track);
								}
								if outranked && !audio.busy() {
									audio.repick();
								}
							}
						}
					}
					() = kio::wait(|waiter| tails.poll_next(waiter)), if !tails.is_empty() => {
						// Draining the last sample releases the old track's delay.
						self.drained.notify_one();
						self.output.send(Event::Wake);
					}
					opened = async { video.opening_mut().expect("guarded").future.as_mut().await }, if video.opening().is_some() => {
						let complete = opened.ready.is_none()
							&& (playback.latest()).is_some_and(|snapshot| played_out(snapshot.video.enabled(), &source, &playback));
						let failure = Failure::of(&opened.rejected);
						// Media that played and then failed is cut short, not unplayable.
						if !complete && !(video_outcome.finished && failure.is_some()) {
							rejected.extend(opened.rejected.iter().map(|(_, refusal)| refusal.to_string()));
						}
						let outranked = opened.outranked;
						match opened.ready {
							// Its track finished while it opened, leaving only its newest group, which
							// already played, so the half picks again without it.
							Some(ready) if playback.finished(&ready.reference) => {
								video.cancel_opening();
								video.repick();
							}
							Some(ready) => {
								spawned += 1;
								let task = spawned;
								let decoder_name = ready.decoder.name().to_string();
								tracing::info!(track = ready.name, decoder = decoder_name, "playing video rendition");
								let (delay, held) = tokio::sync::watch::channel(None);
								let player = Video {
									report: Some(source.received(&ready.name)),
									presentation: self.presentation.clone(),
									frames: self.video.clone(),
									changed: self.drained.clone(),
									output: self.output.clone(),
									max_delay: self.config.fixed_delay().unwrap_or_default().saturating_add(self.config.lookahead),
									min_delay: self.config.fixed_delay().unwrap_or_default(),
									delay: held,
								};
								let (stop, mut stopped) = tokio::sync::oneshot::channel();
								// Video plays on once moved, until its replacement is ready, so it has
								// nothing to retire.
								let demand = Demand {
									name: ready.name,
									_stop: stop,
									delay,
								};
								demand.hold(&self.config, ready.delay);
								// A snapshot that arrived while it opened kept the opening but may have raised its delay.
								demand.hold(&self.config, playback.latest().and_then(|snapshot| snapshot.video.renditions.get(&demand.name)).and_then(|config| config.delay));
								let (first, track, decoder) = (ready.first, ready.track, ready.decoder);
								let clock = video_clock.clone();
								let target = kio::Lock::new(ready.target);
								previous_video = Some((ready.reference.clone(), target.clone()));
								let play = player.resume(Some(first), track, decoder, target);
								tasks.spawn(async move {
									// The task it replaces is stopped as this starts, so this waits only
									// for that task to let go of the video clock.
									let clock = tokio::select! {
										clock = clock.lock_owned() => clock,
										_ = &mut stopped => return (Kind::Video, task, Ok((false, None))),
									};
									let result = until_stopped(play, stopped).await;
									// Its hold on the video clock went with `resume`.
									drop(clock);
									(Kind::Video, task, result.map(|(finished, _)| (finished, None)))
								});
								// Stops the rendition it replaces, which played until now.
								let showing = Showing { demand, decoder: decoder_name, shape: ready.shape, outranked };
								playback.started(&mut video, Running { task, track: ready.reference, data: showing });
								video_outcome = Outcome::default();
								steered = None;
							}
							// Nothing to switch to, so what plays keeps playing.
							None => {
								if !complete && video.starved() {
									video_outcome.failure = failure;
								}
								video.give_up();
							}
						}
					}
					opened = async { audio.opening_mut().expect("guarded").future.as_mut().await }, if audio.opening().is_some() => {
						let complete = opened.ready.is_none()
							&& (playback.latest()).is_some_and(|snapshot| played_out(snapshot.audio.enabled(), &source, &playback));
						let failure = Failure::of(&opened.rejected);
						// Media that played and then failed is cut short, not unplayable.
						if !complete && !(audio_outcome.finished && failure.is_some()) {
							rejected.extend(opened.rejected.iter().map(|(_, refusal)| refusal.to_string()));
						}
						let outranked = opened.outranked;
						match opened.ready {
							// Its track finished while it opened, as video's can.
							Some(ready) if playback.finished(&ready.reference) => {
								audio.cancel_opening();
								audio.repick();
							}
							// An upgrade's replacement plays once the rendition it replaces has played
							// out what its sink holds, which it fills behind, as after a move. Played
							// side by side, both would drive the speaker's playhead.
							Some(ready) if audio.switching() == Some(Switch::Upgrade) => {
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
									let open = std::pin::pin!(device.get_or_try_init(|| self.output.speaker()));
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
									speaker = Some(opened.clone());
								}
								spawned += 1;
								let task = spawned;
								let (delay, held) = tokio::sync::watch::channel(None);
								let player = AudioPlayback {
									report: Some(source.received(&ready.name)),
									delay: held,
									speaker: speaker.clone().expect("opened above"),
									presentation: self.presentation.clone(),
									playhead: self.playhead.clone(),
									latency: self.config.fixed_delay().unwrap_or_default(),
									changed: self.drained.clone(),
									output: self.output.clone(),
									stretch: self.config.stretch,
									resume: resume
										.take()
										.filter(|(track, _)| track.same_broadcast(&ready.reference))
										.map(|(_, at)| at),
								};
								let (stop, stopped) = tokio::sync::oneshot::channel();
								let demand = Demand {
									name: ready.name,
									_stop: stop,
									delay,
								};
								demand.hold(&self.config, ready.delay);
								// A snapshot that arrived while it opened kept the opening but may have raised its delay.
								demand.hold(&self.config, playback.latest().and_then(|snapshot| snapshot.audio.renditions.get(&demand.name)).and_then(|config| config.delay));
								let playing = player.open(ready.consumer)?;
								let control = playing.control();
								// The tail carries its own track, which the half may no longer hold
								// as running by the time it is collected.
								let track = ready.reference.clone();
								tasks.spawn(async move {
									let result = until_stopped(playing.run(), stopped).await;
									(Kind::Audio, task, result.map(|(finished, tail)| (finished, tail.map(|tail| (tail, track)))))
								});
								let listening = Listening { demand, decoder: decoder_name, control, outranked };
								playback.started(&mut audio, Running { task, track: ready.reference, data: listening });
								audio_outcome = Outcome::default();
							}
							None => {
								if !complete && audio.starved() {
									audio_outcome.failure = failure;
								}
								audio.give_up();
							}
						}
					}
					// A better video rendition's broadcast landed, so it replaces the one playing
					// once it is ready.
					() = async { video_outranked.clone().expect("guarded").landed().await }, if video_outranked.is_some() => {
						if let Some(running) = video.running_mut() {
							running.data.outranked = None;
						}
						video.upgrade();
					}
					// A better audio rendition's broadcast landed, so it opens while the one
					// playing plays on.
					() = async { audio_outranked.clone().expect("guarded").landed().await }, if audio_outranked.is_some() => {
						if let Some(running) = audio.running_mut() {
							running.data.outranked = None;
						}
						audio.upgrade();
					}
					changed = controls.changed(), if controlled => {
						if changed.is_err() {
							controlled = false;
							continue;
						}
						let held = *controls.borrow_and_update();
						// A half disabled stops at once, with no tail to play out.
						if video.set_enabled(held.video()) && !held.video() {
							playback.stop(&mut video);
							video.cancel_opening();
						}
						if audio.set_enabled(held.audio()) && !held.audio() {
							playback.stop(&mut audio);
							audio.cancel_opening();
							audio.drop_next();
						}
					}
					() = kio::wait(|waiter| bandwidth.poll_changed(waiter)), if bandwidth.watching() => {}
					changed = viewport.changed(), if viewing => {
						if changed.is_err() {
							viewing = false;
							continue;
						}
						let orientation = *viewport.borrow();
						let switching = video.switching();
						let turned = video.running().zip(playback.latest()).is_some_and(|(running, snapshot)| {
							turned_away(&snapshot.video, &running.data.demand.name, running.data.shape, orientation, |name, config| {
								!playback.finished(&Track::of(&source, config, name))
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
					// Followed for as long as it lasts, not just until something is
					// playing: a publisher retires renditions (a transcode ladder
					// resizing under a source that changed resolution) by naming the
					// replacement in a snapshot and only then finishing the track it
					// replaces, so the snapshot that matters lands while both halves
					// are still running.
					snapshot = catalogs.next(), if playback.following() => {
						match snapshot.context("failed to read the catalog")?.map(|timed| timed.value) {
							Some(mut snapshot) => {
								self.output.send(Event::Catalog(Box::new(snapshot.clone())));
								// A disabled rendition stops now.
								if video.running().is_some_and(|running| {
									snapshot.video.renditions.get(&running.data.demand.name).is_some_and(|config| !config.enabled)
								}) {
									playback.stop(&mut video);
								}
								if audio.running().is_some_and(|running| {
									snapshot.audio.renditions.get(&running.data.demand.name).is_some_and(|config| !config.enabled)
								}) {
									playback.stop(&mut audio);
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
								video_outcome.received(&snapshot.video.renditions);
								audio_outcome.received(&snapshot.audio.renditions);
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
			if playback.played {
				// A half still playing what a move left counts only once that ends.
				let now = [
					video_outcome.failure.as_ref().filter(|_| video.running().is_none()),
					audio_outcome.failure.as_ref().filter(|_| audio.running().is_none()),
				]
				.into_iter()
				.flatten()
				.map(|failure| failure.reason.clone())
				.reduce(|video, audio| format!("{video}; {audio}"));
				if failure.as_ref() != Some(&now) {
					self.output.send(Event::Failure(now.clone()));
					failure = Some(now);
				}
			}

			// Claim only for the media downloading: the best rendition video would switch to, and
			// the audio it covers.
			if let Some(snapshot) = playback.latest() {
				let audio_rate = audio_bitrate(snapshot, &audio);
				let ceiling = (video.enabled() || audio.enabled()).then(|| {
					let arranged = match video.enabled() {
						true => arrange(
							&snapshot.video,
							available(&snapshot.video, &source, &playback),
							*viewport.borrow(),
							false,
							None,
							None,
						),
						false => Vec::new(),
					};
					crate::select::ceiling(&arranged, video.enabled(), audio_rate)
				});
				bandwidth.claim(ceiling);
				if bandwidth.grant() != granted {
					self.output.send(Event::Grant(bandwidth.grant()));
				}
				// A resized claim or a change in audio cost can move the video budget
				// without another notification from the connection.
				let previous = budget;
				budget = bandwidth.budget(audio_rate);
				if budget != previous && video.enabled() {
					let available = available(&snapshot.video, &source, &playback);
					let running = video.running().map(|running| running.track.clone());
					let best = arrange(
						&snapshot.video,
						available,
						*viewport.borrow(),
						false,
						budget,
						running.as_ref(),
					)
					.into_iter()
					.next()
					.map(|(.., track)| track);
					match video.switching() {
						// Back within what the rendition playing needs before its replacement was ready.
						Some(Switch::Bandwidth) if best == running => {
							video.give_up();
							steered = None;
						}
						// Picked again under the new budget: a pick that tries the same renditions in
						// the same order keeps the opening it has.
						Some(Switch::Bandwidth | Switch::Move | Switch::Upgrade) => video.repick(),
						// The first pick ranks by the budget too.
						None if running.is_none() && video.opening().is_some() => video.repick(),
						None if video.settled() && best.is_some() && best != running && best != steered => {
							steered.clone_from(&best);
							video.outbid();
						}
						_ => {}
					}
				}
			}

			// The last sink went quiet.
			if !audio.playing() && tails.is_empty() && speaker.take().is_some() {
				self.playhead.clear();
				self.drained.notify_one();
			}

			// Start whatever isn't playing from the newest snapshot, which is not
			// necessarily the one that just arrived: the half that a retirement
			// stopped reads the snapshot naming its replacement afterwards.
			let Some(snapshot) = playback.pending(&video, &audio).cloned() else {
				unplayable(
					tasks.is_empty() && video.opening().is_none() && audio.opening().is_none(),
					&rejected,
				)?;
				continue;
			};

			if playback.wants(&video) {
				let orientation = *viewport.borrow_and_update();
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
							|name, config| !playback.finished(&Track::of(&source, config, name)),
						)
					});
				if turned_back {
					// Nothing in the snapshot was tried, so it stays unread: once the rendition
					// playing ends, the half reads it.
					video.give_up();
				} else {
					playback.read(&mut video, turning || upgrading);
					let available = available(&snapshot.video, &source, &playback);
					let playing = video.running().map(|running| &running.track);
					let mut candidates = arrange(&snapshot.video, available, orientation, turning, budget, playing);
					if upgrading && let Some(running) = video.running() {
						// One the catalog dropped has no rank left to beat, so nothing is an upgrade.
						let rank = candidates.iter().position(|(_, _, track)| *track == running.track);
						candidates.truncate(rank.unwrap_or(0));
					}
					if candidates.is_empty() {
						video.give_up();
					} else if video
						.opening()
						.is_none_or(|opening| !same_renditions(&opening.candidates.lock().unwrap(), &candidates))
					{
						// Replaces one still opening, which the newer snapshot or viewport overrides.
						let future = self.open_video(
							&source,
							snapshot.video.clone(),
							candidates.clone(),
							previous_video.clone(),
							video.join(),
						);
						video.open(Opening {
							candidates: Arc::new(Mutex::new(candidates)),
							future: Box::pin(future),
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
					.filter(|(_, _, reference)| !playback.finished(reference))
					.collect();
				if upgrading && let Some(running) = audio.running() {
					// One the catalog dropped has no rank left to beat, so nothing is an upgrade.
					let rank = candidates.iter().position(|(_, _, track)| *track == running.track);
					candidates.truncate(rank.unwrap_or(0));
				}
				if candidates.is_empty() {
					audio.give_up();
				} else if audio
					.opening()
					.is_none_or(|opening| !same_renditions(&opening.candidates.lock().unwrap(), &candidates))
				{
					let future = self.open_audio(&source, candidates.clone(), audio.join());
					audio.open(Opening {
						candidates: Arc::new(Mutex::new(candidates)),
						future: Box::pin(future),
					});
				}
			}

			unplayable(
				tasks.is_empty() && video.opening().is_none() && audio.opening().is_none(),
				&rejected,
			)?;
		}
	}

	/// Open the first of `arranged` that resolves, subscribes, decodes, and answers.
	async fn open_video(
		&self,
		source: &moq_mux::Source,
		video: hang::catalog::Video,
		arranged: Vec<VideoCandidate>,
		previous: Option<(Track, kio::Lock<Target>)>,
		join: Join,
	) -> Opened<VideoReady<O::Decoder>> {
		let video = &video;
		let previous = previous.as_ref();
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
				let initial = target.playout(config.delay);
				let reach = initial.saturating_add(self.config.lookahead);
				let delay = moq_mux::container::Delay {
					// Where the join starts, not the playout target: a cold one reaches back by the
					// lookahead, as audio's does, so both start a burst at its opening.
					min: Some(match join {
						Join::Cold => reach,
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
		source: &moq_mux::Source,
		candidates: Vec<AudioCandidate>,
		join: Join,
	) -> Opened<AudioReady> {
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
				// Floored: the speaker holds at least `MIN_LATENCY` whatever was
				// asked for, so a smaller budget would skip a group the playhead could
				// still have reached, and would size the hole fill below to a playhead
				// that does not exist.
				decode.delay = moq_audio::decode::Delay {
					min: Some(self.config.fixed_delay().unwrap_or_default()),
					max: Some(self.config.max_delay().max(moq_audio::playout::MIN_LATENCY)),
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
	let mut attempts = futures::stream::FuturesUnordered::new();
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
			Some(finished) = futures::StreamExt::next(&mut attempts), if !attempts.is_empty() => Some(finished),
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
				let pending: Vec<_> = bound
					.drain(..index)
					.filter(|(.., attempt)| *attempt != Attempt::Rejected)
					.map(|(.., binding, _)| binding)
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
struct Outranked(Arc<Vec<moq_mux::Binding>>);

impl Outranked {
	/// Resolves once a better-ranked rendition's broadcast lands.
	async fn landed(self) {
		kio::wait(|waiter| poll_any(self.0.iter(), waiter)).await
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
	/// Its renditions then failed to open.
	failure: Option<Failure>,
}

impl Outcome {
	/// The catalog now lists `renditions`. A publisher ending a ladder retracts it rung by rung, so
	/// after one played to its end, a rung that failed and then left was ending too.
	fn received<C>(&mut self, renditions: &std::collections::BTreeMap<String, C>) {
		let finished = self.finished;
		self.failure
			.take_if(|failure| finished && !failure.renditions.iter().any(|name| renditions.contains_key(name)));
	}
}

/// Renditions that failed before their first frame.
struct Failure {
	renditions: Vec<String>,
	/// Why each did.
	reason: String,
}

impl Failure {
	/// What failed in `rejected`, if any of it did rather than was skipped.
	fn of(rejected: &[(String, Refusal)]) -> Option<Self> {
		let (renditions, reasons): (Vec<_>, Vec<_>) = rejected
			.iter()
			.filter(|(_, refusal)| matches!(refusal, Refusal::Failed(_)))
			.map(|(name, refusal)| (name.clone(), refusal.to_string()))
			.unzip();
		(!renditions.is_empty()).then(|| Self {
			renditions,
			reason: reasons.join("; "),
		})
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

/// Drive `play` until it ends or `stopped` fires, reporting whether it ended on its
/// own. Decided by whichever branch won, not by who holds the stop handle: a
/// rendition can be disabled after its track ended but before the end is joined.
async fn until_stopped<T>(
	play: impl Future<Output = anyhow::Result<T>>,
	stopped: impl Future,
) -> anyhow::Result<(bool, Option<T>)> {
	tokio::select! {
		result = play => result.map(|left| (true, Some(left))),
		_ = stopped => Ok((false, None)),
	}
}

/// The rendition a half is playing, and what ends it. Dropping it stops the rendition.
struct Demand {
	name: String,
	/// Dropped with the demand, which stops the rendition.
	_stop: tokio::sync::oneshot::Sender<()>,
	/// The catalog `delay` the rendition holds, `None` under a fixed `--delay`.
	delay: tokio::sync::watch::Sender<Option<Duration>>,
}

impl Demand {
	/// Hold the rendition's newest catalog `delay`, unless the delay is fixed.
	/// It only grows, so a stale snapshot never lowers it.
	fn hold(&self, config: &Config, delay: Option<Duration>) {
		// Capped at the deepest delay a sink holds, so a hostile catalog cannot make
		// playback retain media without bound.
		let delay = delay
			.filter(|_| config.fixed_delay().is_none())
			.map(|delay| delay.min(moq_mux::container::DELAY_MAX));
		self.delay.send_if_modified(|held| {
			let raised = delay > *held;
			if raised {
				*held = delay;
			}
			raised
		});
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
	/// Better-ranked renditions whose broadcasts were still pending when this one was picked.
	outranked: Option<Outranked>,
}

/// The video rendition a half is playing: what ends it, and how it is shown, kept for when a
/// snapshot drops its entry.
struct Showing {
	demand: Demand,
	/// The backend decoding it.
	decoder: String,
	shape: Option<Orientation>,
	/// Better-ranked renditions whose broadcasts were still pending when this one was picked.
	outranked: Option<Outranked>,
}

/// The enabled video renditions in rank order, with their tracks. A finished track has only
/// its newest group left, which already played.
fn available(video: &hang::catalog::Video, source: &moq_mux::Source, playback: &Playback) -> Vec<VideoCandidate> {
	video
		.enabled()
		.map(|(name, config)| (name.clone(), config.clone(), Track::of(source, config, name)))
		.filter(|(_, _, reference)| !playback.finished(reference))
		.collect()
}

/// The audio bitrate a claim covers: the rendition playing's, else the best enabled one's, or
/// none while the half is disabled.
fn audio_bitrate<O>(snapshot: &catalog::hang::Catalog, audio: &Half<Listening, O>) -> u64 {
	if !audio.enabled() {
		return 0;
	}
	audio
		.running()
		.and_then(|running| snapshot.audio.renditions.get(&running.data.demand.name))
		.or_else(|| snapshot.audio.enabled().next().map(|(_, config)| config))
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

struct AudioPlayback<O: Output> {
	changed: Arc<tokio::sync::Notify>,
	speaker: O::Speaker,
	presentation: Presentation,
	playhead: Playhead,
	/// The depth the sink opens on, which also sizes its ring.
	latency: Duration,
	output: O,
	/// The rendition's catalog `delay`, added to the jitter target this track holds.
	delay: tokio::sync::watch::Receiver<Option<Duration>>,
	/// How far audio may trail the clock before it skips ahead; zero turns the time stretch off.
	stretch: Duration,
	/// The rendition's feedback counters, when feedback is solicited.
	report: Option<Arc<moq_mux::report::Received>>,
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
		config.resume = self.resume;
		config.report = self.report;
		let playout = moq_audio::playout::Playout::new(consumer, self.presentation.clone(), self.speaker, config)?;
		Ok(AudioPlay {
			playout,
			changed: self.changed,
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
	changed: Arc<tokio::sync::Notify>,
	presentation: Presentation,
	playhead: Playhead,
	output: O,
	/// The rendition's catalog `delay`, added to the jitter target this track holds.
	delay: tokio::sync::watch::Receiver<Option<Duration>>,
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
			changed,
			presentation,
			playhead,
			output,
			delay: mut stated,
		} = self;
		let control = playout.control();
		control.set_delay(*stated.borrow_and_update());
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
						let audio = observed.trimmed.saturating_sub(seen.trimmed);
						if !audio.is_zero() {
							output.send(Event::Trimmed { audio, skips: observed.skips - seen.skips });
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
						changed.notify_one();
						output.send(Event::Wake);
					}
					Ok(()) = stated.changed() => control.set_delay(*stated.borrow_and_update()),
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
			drained: Default::default(),
			output,
			viewport: tokio::sync::watch::channel(None).1,
			controls: tokio::sync::watch::channel(Controls::default()).1,
			stop: Default::default(),
		}
	}

	/// Follow the path on its origin, as the player does.
	pub(crate) async fn follow(self) {
		let following = self.origin.follow(&self.path, None).unwrap();
		self.run(following).await
	}
}

#[cfg(test)]
mod tests {
	use bytes::Bytes;
	use hang::catalog::{AudioCodec, AudioConfig};
	use moq_audio::playout::Sink as _;
	use moq_mux::catalog::hang::Wire;

	use super::*;
	// The ambient clock, which follows tokio's paused clock when a test drives the
	// playout clock itself.
	use kio::clock::Instant;

	use crate::fake::Recorder;

	const SAMPLE_RATE: u32 = 48_000;
	/// Samples per packet.
	const PACKET: u64 = 960;
	const PACKET_DURATION: Duration = Duration::from_millis(20);

	#[tokio::test]
	async fn paired_quick_resumes_keep_audio_and_reordered_video_together() {
		quick_resumes(true, true, Duration::from_millis(200)).await;
	}

	#[tokio::test]
	async fn an_audio_resume_aligns_with_continuous_video() {
		quick_resumes(true, false, Duration::from_millis(200)).await;
	}

	#[tokio::test]
	async fn a_video_resume_aligns_with_continuous_audio() {
		quick_resumes(false, true, Duration::from_millis(200)).await;
	}

	#[tokio::test]
	async fn paired_resumes_follow_the_speaker_when_delays_differ() {
		quick_resumes(true, true, Duration::from_millis(80)).await;
	}

	/// With no stretch the late burst ages out. The gap exceeds the sink's
	/// capacity to fill it, so audio resumes on a fresh sink while video plays on.
	#[tokio::test]
	async fn stalled_audio_no_longer_holds_video() {
		assert_eq!(stalled_audio(Duration::ZERO).await, 2);
	}

	/// An explicit longer budget lets the burst continue on the original sink.
	#[tokio::test]
	async fn a_wider_audio_budget_keeps_the_late_burst() {
		assert_eq!(stalled_audio(Duration::from_secs(2)).await, 1);
	}

	async fn stalled_audio(extra: Duration) -> usize {
		struct Passthrough(Option<moq_video::Frame>);
		impl crate::video::Decoder for Passthrough {
			async fn decode(&mut self, frame: moq_mux::container::Frame) -> anyhow::Result<()> {
				self.0 = Some(moq_video::Frame::new(
					frame.timestamp,
					moq_video::Surface::rgba(&[128; 16 * 16 * 4], moq_video::Size::new(16, 16))?,
				));
				Ok(())
			}
			async fn flush(&mut self) -> anyhow::Result<()> {
				Ok(())
			}
			fn receive(&mut self) -> anyhow::Result<Option<moq_video::Frame>> {
				Ok(self.0.take())
			}
		}
		tokio::time::pause();
		let start = Instant::now();
		let delay = Duration::from_millis(200);
		let recorder = Recorder::default();
		let origin = moq_tokio::origin::spawn();
		let media = media(&origin, delay, recorder.clone());
		let broadcast = moq_net::broadcast::Info::new().produce();
		let audio = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let video = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let subscriber = video
			.consume()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(delay),
						max: Some(delay),
					},
				)]),
			)
			.await
			.unwrap();
		let mut audio = moq_mux::container::Producer::new(audio, Wire::legacy(moq_mux::container::Kind::Audio));
		let mut video = moq_mux::container::Producer::new(video, Wire::legacy(moq_mux::container::Kind::Video));
		let mut options = moq_audio::decode::Options::new();
		options.delay = moq_audio::decode::Delay {
			min: Some(delay),
			max: Some(delay + extra),
		};
		options.estimate = false;
		options.output.format = moq_audio::Format::F32;
		let consumer = moq_audio::decode::Consumer::new(
			&broadcast.consume(),
			&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
			"audio",
			options,
		)
		.await
		.unwrap();
		let audio_play = AudioPlayback {
			report: None,
			delay: tokio::sync::watch::channel(None).1,
			changed: media.drained.clone(),
			speaker: recorder.clone(),
			presentation: media.presentation.clone(),
			playhead: Default::default(),
			latency: delay,
			output: recorder.clone(),
			stretch: Duration::ZERO,
			resume: None,
		};
		let video_play = Video {
			report: None,
			presentation: media.presentation.clone(),
			frames: media.video.clone(),
			changed: media.drained.clone(),
			output: recorder.clone(),
			max_delay: delay,
			min_delay: delay,
			delay: tokio::sync::watch::channel(None).1,
		};
		let audio_task = tokio::spawn(async move {
			audio_play.open(consumer).unwrap().run().await.unwrap();
		});
		let video_task = tokio::spawn(video_play.run(
			moq_mux::container::Consumer::new(subscriber, Wire::legacy(moq_mux::container::Kind::Video)),
			Passthrough(None),
		));
		let mut shown = Vec::new();
		for at in 0..1_400u64 {
			if at % 20 == 0 && at < 1_200 {
				let index = at / 20;
				video
					.write(
						moq_mux::container::Frame::new(
							moq_net::Timestamp::from_millis(at).unwrap(),
							Bytes::from_static(b"picture"),
						)
						.with_keyframe(index == 0)
						.with_duration(Some(moq_net::Timestamp::from_millis(20).unwrap())),
					)
					.unwrap();
				// Audio stops after 200 ms; its backlog lands in one late burst at 800 ms.
				if !(10..=40).contains(&index) {
					audio.write(packet(index, if index < 10 { 0.25 } else { 0.5 })).unwrap();
				} else if index == 40 {
					for late in 10..=40 {
						audio.write(packet(late, 0.5)).unwrap();
					}
				}
			}
			tokio::task::yield_now().await;
			if let Some(timestamp) = recorder.present(&media) {
				shown.push((timestamp, Instant::now()));
			}
			tokio::time::advance(Duration::from_millis(1)).await;
		}
		let _finished = audio.finish().unwrap();
		let _finished = video.finish().unwrap();
		video_task.await.unwrap().unwrap();
		audio_task.abort();
		assert!(
			recorder.played().iter().any(|part| part.sample == 0.5),
			"audio never resumed"
		);
		assert!(shown.len() > 50, "video stalled: {} pictures", shown.len());
		for (timestamp, at) in shown {
			let due = start
				.saturating_add(delay)
				.saturating_add(Duration::try_from(timestamp).unwrap());
			assert!(
				at.saturating_duration_since(due) <= Duration::from_millis(1)
					&& due.saturating_duration_since(at) <= Duration::from_millis(1),
				"picture {timestamp:?} shown at {at:?}, due {due:?}"
			);
		}
		recorder.latencies().len()
	}

	async fn quick_resumes(audio_end: bool, video_end: bool, audio_latency: Duration) {
		struct Buffered(Vec<moq_video::Frame>, std::collections::VecDeque<moq_video::Frame>);
		impl crate::video::Decoder for Buffered {
			async fn decode(&mut self, frame: moq_mux::container::Frame) -> anyhow::Result<()> {
				self.0.push(moq_video::Frame::new(
					frame.timestamp,
					moq_video::Surface::rgba(&[128; 16 * 16 * 4], moq_video::Size::new(16, 16))?,
				));
				self.0.sort_by(|a, b| a.timestamp.partial_cmp(&b.timestamp).unwrap());
				let ready = self.0.len().saturating_sub(2);
				self.1.extend(self.0.drain(..ready));
				Ok(())
			}
			async fn flush(&mut self) -> anyhow::Result<()> {
				self.1.extend(self.0.drain(..));
				Ok(())
			}
			fn receive(&mut self) -> anyhow::Result<Option<moq_video::Frame>> {
				Ok(self.1.pop_front())
			}
		}
		tokio::time::pause();
		let playback_start = Instant::now();
		let delay = Duration::from_millis(200);
		let recorder = Recorder::default();
		let origin = moq_tokio::origin::spawn();
		let media = media(&origin, delay, recorder.clone());
		let broadcast = moq_net::broadcast::Info::new().produce();
		let audio = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let video = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let subscriber = video
			.consume()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(delay),
						max: Some(delay),
					},
				)]),
			)
			.await
			.unwrap();
		let mut audio = moq_mux::container::Producer::new(audio, Wire::legacy(moq_mux::container::Kind::Audio));
		let mut video = moq_mux::container::Producer::new(video, Wire::legacy(moq_mux::container::Kind::Video));
		let mut options = moq_audio::decode::Options::new();
		options.delay = moq_audio::decode::Delay {
			min: Some(delay),
			max: Some(delay),
		};
		options.estimate = false;
		options.output.format = moq_audio::Format::F32;
		let consumer = moq_audio::decode::Consumer::new(
			&broadcast.consume(),
			&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
			"audio",
			options,
		)
		.await
		.unwrap();
		let audio_play = AudioPlayback {
			report: None,
			delay: tokio::sync::watch::channel(None).1,
			changed: media.drained.clone(),
			speaker: recorder.clone(),
			presentation: media.presentation.clone(),
			playhead: Default::default(),
			latency: audio_latency,
			output: recorder.clone(),
			stretch: Duration::ZERO,
			resume: None,
		};
		let video_play = Video {
			report: None,
			presentation: media.presentation.clone(),
			frames: media.video.clone(),
			changed: media.drained.clone(),
			output: recorder.clone(),
			max_delay: delay,
			min_delay: delay,
			delay: tokio::sync::watch::channel(None).1,
		};
		let audio_task = tokio::spawn(async move {
			audio_play
				.open(consumer)
				.unwrap()
				.run()
				.await
				.unwrap()
				.sink
				.finish()
				.await;
		});
		let video_task = tokio::spawn(video_play.run(
			moq_mux::container::Consumer::new(subscriber, Wire::legacy(moq_mux::container::Kind::Video)),
			Buffered(Vec::new(), Default::default()),
		));
		let picture = |index: u64, keyframe: bool| {
			moq_mux::container::Frame::new(
				moq_net::Timestamp::from_millis(index * 20).unwrap(),
				Bytes::from_static(b"picture"),
			)
			.with_duration(moq_net::Timestamp::from_millis(20).unwrap())
			.with_keyframe(keyframe)
		};
		for index in 0..3 {
			let mut pcm = packet(index, 0.25);
			pcm.keyframe = index == 0;
			audio.write(pcm).unwrap();
			video.write(picture(index, index == 0)).unwrap();
			kio::clock::sleep(PACKET_DURATION).await;
		}
		if audio_end {
			audio.discontinuity().unwrap();
		}
		if video_end {
			video.discontinuity().unwrap();
		}
		for index in 0..3 {
			let mut pcm = packet(index + 3, 0.5);
			pcm.keyframe = index == 0;
			audio.write(pcm).unwrap();
			video.write(picture(index + 3, video_end && index == 0)).unwrap();
			// Timestamps run on through the end, so the replacement arrives live.
			kio::clock::sleep(PACKET_DURATION).await;
		}
		let (mut audio, mut video) = (Some(audio), Some(video));
		let mut _audio_finished = audio.take_if(|_| audio_end).map(|audio| audio.finish().unwrap());
		let mut _video_finished = video.take_if(|_| video_end).map(|video| video.finish().unwrap());
		let mut shown = Vec::new();
		for step in 0..800 {
			if step % 20 == 0 {
				let index = 6 + step / 20;
				if let Some(audio) = &mut audio {
					audio.write(packet(index, 0.5)).unwrap();
				}
				if let Some(video) = &mut video {
					video.write(picture(index, false)).unwrap();
				}
			}
			tokio::task::yield_now().await;
			if let Some(timestamp) = recorder.present(&media) {
				shown.push((timestamp, Instant::now()));
			}
			tokio::time::advance(Duration::from_millis(1)).await;
		}
		_audio_finished = _audio_finished.or_else(|| audio.map(|audio| audio.finish().unwrap()));
		_video_finished = _video_finished.or_else(|| video.map(|video| video.finish().unwrap()));
		audio_task.await.unwrap();
		video_task.await.unwrap().unwrap();
		if video_end {
			assert_eq!(shown.len(), 6, "both decoder tails must be shown");
		}
		assert_eq!(
			shown[..3]
				.iter()
				.map(|(timestamp, _)| timestamp.as_millis().unwrap())
				.collect::<Vec<_>>(),
			[0, 20, 40]
		);
		let played = recorder.played();
		let old: Vec<_> = played.iter().filter(|part| part.sample == 0.25).collect();
		let new: Vec<_> = played.iter().filter(|part| part.sample == 0.5).collect();
		assert_eq!(
			old.iter().map(|part| part.to - part.from).sum::<Duration>(),
			PACKET_DURATION * 3
		);
		if audio_end {
			assert_eq!(
				new.iter().map(|part| part.to - part.from).sum::<Duration>(),
				PACKET_DURATION * 3
			);
		}
		assert!(old.last().unwrap().to <= new[0].from);
		let (picture, sample) = if audio_end && video_end {
			(shown[3].1, new[0].from)
		} else if audio_end {
			let timestamp = new[0].from.duration_since(playback_start.saturating_add(delay));
			let shown = shown
				.iter()
				.find(|(shown, _)| {
					let start = Duration::try_from(*shown).unwrap();
					start <= timestamp && timestamp < start + PACKET_DURATION
				})
				.expect("continuous video reaches resumed audio");
			(
				shown.1.saturating_add(timestamp - Duration::try_from(shown.0).unwrap()),
				new[0].from,
			)
		} else {
			let timestamp = Duration::try_from(shown[3].0).unwrap();
			let index = (shown[3].0.as_millis().unwrap() / 20) as usize;
			let offset = timestamp - PACKET_DURATION * index as u32;
			(shown[3].1, new[index - 3].from.saturating_add(offset))
		};
		assert!(
			picture.saturating_duration_since(sample) <= Duration::from_millis(1)
				&& sample.saturating_duration_since(picture) <= Duration::from_millis(1),
			"new A/V clocks diverged: picture={picture:?} sample={sample:?}"
		);
	}

	/// A replacement encoder's only group lands later than the age budget allows. No later keyframe
	/// follows for the player to skip to, so it catches up through the group and shows its tail.
	#[tokio::test]
	async fn a_replacement_gop_past_the_budget_plays_its_tail() {
		struct Passthrough(Option<moq_video::Frame>);
		impl crate::video::Decoder for Passthrough {
			async fn decode(&mut self, frame: moq_mux::container::Frame) -> anyhow::Result<()> {
				self.0 = Some(moq_video::Frame::new(
					frame.timestamp,
					moq_video::Surface::rgba(&[128; 16 * 16 * 4], moq_video::Size::new(16, 16))?,
				));
				Ok(())
			}
			async fn flush(&mut self) -> anyhow::Result<()> {
				Ok(())
			}
			fn receive(&mut self) -> anyhow::Result<Option<moq_video::Frame>> {
				Ok(self.0.take())
			}
		}
		tokio::time::pause();
		let delay = Duration::from_millis(200);
		let recorder = Recorder::default();
		let origin = moq_tokio::origin::spawn();
		let media = media(&origin, delay, recorder.clone());
		let broadcast = moq_net::broadcast::Info::new().produce();
		let video = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		// The network keeps every group; only the player's age budget evicts.
		let subscriber = video
			.consume()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(10)),
						max: Some(Duration::from_secs(10)),
					},
				)]),
			)
			.await
			.unwrap();
		let video = moq_mux::container::Producer::new(video, Wire::legacy(moq_mux::container::Kind::Video));
		let video_play = Video {
			report: None,
			presentation: media.presentation.clone(),
			frames: media.video.clone(),
			changed: media.drained.clone(),
			output: recorder.clone(),
			max_delay: delay,
			min_delay: delay,
			delay: tokio::sync::watch::channel(None).1,
		};
		let video_task = tokio::spawn(video_play.run(
			moq_mux::container::Consumer::new(subscriber, Wire::legacy(moq_mux::container::Kind::Video)),
			Passthrough(None),
		));
		let picture = |millis: u64, keyframe: bool| {
			moq_mux::container::Frame::new(
				moq_net::Timestamp::from_millis(millis).unwrap(),
				Bytes::from_static(b"picture"),
			)
			.with_keyframe(keyframe)
			.with_duration(Some(moq_net::Timestamp::from_millis(20).unwrap()))
		};
		let mut video = Some(video);
		let mut _finished = None;
		let mut shown = Vec::new();
		for at in 0..6_000 {
			let producer = video.as_mut();
			match at {
				0 | 20 | 40 => producer.unwrap().write(picture(at, at == 0)).unwrap(),
				// A burst longer than the age budget, behind this replacement's only keyframe.
				1_000 => {
					let producer = producer.unwrap();
					producer.discontinuity().unwrap();
					for index in 0..15 {
						producer.write(picture(at + index * 20, index == 0)).unwrap();
					}
				}
				5_000 => {
					let producer = producer.unwrap();
					producer.discontinuity().unwrap();
					producer.write(picture(at, true)).unwrap();
				}
				5_020 | 5_040 => producer.unwrap().write(picture(at, false)).unwrap(),
				5_060 => _finished = video.take().map(|video| video.finish().unwrap()),
				_ => {}
			}
			tokio::task::yield_now().await;
			if let Some(timestamp) = recorder.present(&media) {
				shown.push(timestamp.as_millis().unwrap());
			}
			tokio::time::advance(Duration::from_millis(1)).await;
		}
		video_task.await.unwrap().unwrap();
		assert_eq!(shown[..3], [0, 20, 40], "{shown:?}");
		assert!(shown.contains(&1_280), "the late group's tail was cut: {shown:?}");
		assert!(
			shown.ends_with(&[5_000, 5_020, 5_040]),
			"the next replacement plays: {shown:?}"
		);
	}

	/// A mono PCM rendition, published and named in the catalog until dropped.
	fn rendition(
		broadcast: &moq_net::broadcast::Producer,
		catalog: &catalog::Producer,
		name: &str,
	) -> moq_mux::container::Producer<Wire, AudioConfig> {
		let track = broadcast
			.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		catalog
			.audio(
				track,
				Wire::legacy(moq_mux::container::Kind::Audio),
				AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
			)
			.unwrap()
	}

	/// The `index`th packet of the broadcast, every sample set to `sample` so the
	/// recorder can tell which rendition played it.
	fn packet(index: u64, sample: f32) -> moq_mux::container::Frame {
		let payload: Vec<u8> = std::iter::repeat_n(sample.to_le_bytes(), PACKET as usize)
			.flatten()
			.collect();
		moq_mux::container::Frame::new(
			moq_net::Timestamp::from_scale(index * PACKET, SAMPLE_RATE as u64).unwrap(),
			Bytes::from(payload),
		)
		.with_keyframe(true)
	}

	fn media(origin: &moq_net::origin::Producer, delay: Duration, output: Recorder) -> Media<Recorder> {
		Media::test(origin, delay, output)
	}

	#[tokio::test]
	async fn disabling_a_live_high_rendition_plays_the_lower_one() {
		tokio::time::pause();
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
		let mut high = rendition(broadcast.broadcast(), &catalog, "high");
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		write(&mut high, 10, 0.25).await;
		let mut low = rendition(broadcast.broadcast(), &catalog, "low");
		catalog
			.mutate(
				|catalog| {
					let high = catalog.audio.renditions.get_mut("high").unwrap();
					high.bitrate = Some(u64::from(SAMPLE_RATE) * 32);
					high.enabled = false;
					// An unknown bitrate ranks below a known one without falsifying PCM metadata.
					catalog.audio.renditions.get_mut("low").unwrap().bitrate = None;
				},
				None,
			)
			.unwrap();
		for index in 10..40 {
			high.write(packet(index, 0.25)).unwrap();
			low.write(packet(index, 0.5)).unwrap();
			kio::clock::sleep(PACKET_DURATION).await;
		}
		let _finished = low.finish().unwrap();
		catalog.finish().unwrap();
		// The high rendition remains open: only the disabled catalog can stop it.
		settle(player, &recorder).await;
		assert!(recorder.played().iter().any(|part| part.sample == 0.25));
		assert!(
			recorder.played().iter().any(|part| part.sample == 0.5),
			"the live disabled track prevented fallback"
		);
	}

	/// A video rendition on a broadcast nothing announces opens beside the rest of playback,
	/// rather than holding everything up while it waits.
	#[tokio::test]
	async fn an_unannounced_video_rendition_holds_nothing_up() {
		tokio::time::pause();
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
		catalog
			.mutate(
				|catalog| {
					let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
					config.broadcast = Some(moq_net::path::Relative::new("./portrait").unwrap());
					catalog.video.renditions.insert("tall".to_string(), config);
				},
				None,
			)
			.unwrap();
		let mut audio = rendition(broadcast.broadcast(), &catalog, "audio");
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		write(&mut audio, 40, 0.25).await;
		settle(player, &recorder).await;
		assert!(
			recorder.played().iter().any(|part| part.sample == 0.25),
			"the unannounced video rendition held audio up"
		);
	}

	/// A better-ranked rendition on a sibling broadcast nothing announces yet holds back no
	/// fallback the catalog's own broadcast can play now, and wins once its broadcast lands.
	#[tokio::test]
	async fn a_pending_sibling_rendition_plays_the_fallback_until_it_lands() {
		tokio::time::pause();
		const LOW: f32 = 0.25;
		const HIGH: f32 = 0.5;
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
		let mut low = rendition(broadcast.broadcast(), &catalog, "low");
		// Published at the sibling only later, but named in the catalog from the start.
		let sibling = origin.route("other", moq_net::origin::RouteOptions::hidden()).unwrap();
		let sibling_catalog = catalog::Producer::new(&mut sibling.broadcast().clone(), Default::default()).unwrap();
		let mut high = rendition(sibling.broadcast(), &sibling_catalog, "high");
		let mut config = sibling_catalog.snapshot().audio.renditions["high"].clone();
		config.broadcast = Some(moq_net::path::Relative::new("./other").unwrap());
		config.bitrate = Some(u64::from(SAMPLE_RATE) * 32);
		catalog
			.mutate(
				|catalog| {
					catalog.audio.renditions.insert("high".to_string(), config);
				},
				None,
			)
			.unwrap();

		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(500), recorder.clone()).follow());
		for index in 0..40 {
			low.write(packet(index, LOW)).unwrap();
			kio::clock::sleep(PACKET_DURATION).await;
		}
		assert!(
			played(&recorder, LOW).0 > Duration::ZERO,
			"the pending sibling held the fallback back"
		);

		// The preferred rendition sends nothing for longer than the delay the fallback holds, so
		// retiring the fallback as its broadcast lands would go silent.
		sibling.announce().unwrap();
		for index in 40..120 {
			low.write(packet(index, LOW)).unwrap();
			if index >= 80 {
				high.write(packet(index, HIGH)).unwrap();
			}
			kio::clock::sleep(PACKET_DURATION).await;
		}
		settle(player, &recorder).await;
		assert!(
			played(&recorder, HIGH).0 > Duration::ZERO,
			"the preferred rendition never took over once its broadcast landed"
		);
		assert_eq!(
			recorder.played().last().map(|part| part.sample),
			Some(HIGH),
			"the fallback outlived the switch"
		);
		// The preferred rendition opens while the fallback plays on, which retires only once
		// the preferred one answers, so every fallback packet sent before then is heard.
		assert_eq!(
			played(&recorder, LOW).0,
			PACKET_DURATION * 81,
			"the fallback retired before its replacement was ready"
		);
	}

	/// An audio rendition named `name` on `broadcast`, a sibling of the catalog's when given.
	fn candidate(name: &str, broadcast: Option<&str>) -> AudioCandidate {
		let mut config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
		config.broadcast = broadcast.map(|broadcast| moq_net::path::Relative::new(broadcast).unwrap());
		(name.to_string(), config, Track::named(name))
	}

	/// A rendition on a pending broadcast holds back none ranked below it that resolves, and
	/// reports itself outranking what opened. If it lands while a lower one is still opening, it
	/// opens beside that attempt and wins once it opens first.
	#[tokio::test(start_paused = true)]
	async fn a_pending_broadcast_holds_back_no_lower_rendition() {
		let origin = moq_tokio::origin::spawn();
		let room = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let source = moq_mux::Source::new(origin.consume(), room.broadcast().consume());
		let candidates = || vec![candidate("high", Some("./other")), candidate("low", None)];

		let opened = open_first(&source, "audio", candidates(), |_, name, _, _| async move { Ok(name) }).await;
		assert_eq!(opened.ready.as_deref(), Some("low"));
		let outranked = opened.outranked.expect("the pending rendition outranks the fallback");

		// The fallback never answers, so only the better rendition landing ends the attempt.
		let other = origin.route("other", moq_net::origin::RouteOptions::hidden()).unwrap();
		let opening = tokio::spawn({
			let source = source.clone();
			async move {
				open_first(&source, "audio", candidates(), |_, name, _, _| async move {
					if name == "low" {
						std::future::pending::<()>().await;
					}
					Ok(name)
				})
				.await
			}
		});
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!opening.is_finished(), "nothing landed yet");
		other.announce().unwrap();
		outranked.landed().await;
		let opened = kio::clock::timeout(Duration::from_secs(1), opening)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(opened.ready.as_deref(), Some("high"));
		assert!(opened.outranked.is_none(), "nothing ranks above the best");
	}

	/// A better broadcast that lands before its track answers leaves the lower attempt opening,
	/// so the lower one plays once it opens, and the better one outranks it at once.
	#[tokio::test(start_paused = true)]
	async fn a_landed_broadcast_still_opening_holds_back_no_lower_rendition() {
		let origin = moq_tokio::origin::spawn();
		let room = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let source = moq_mux::Source::new(origin.consume(), room.broadcast().consume());
		let candidates = vec![candidate("high", Some("./other")), candidate("low", None)];

		let release = Arc::new(tokio::sync::Notify::new());
		let opening = tokio::spawn({
			let source = source.clone();
			let release = release.clone();
			async move {
				open_first(&source, "audio", candidates, |_, name, _, _| {
					let release = release.clone();
					async move {
						match name.as_str() {
							"high" => std::future::pending::<()>().await,
							_ => release.notified().await,
						}
						Ok(name)
					}
				})
				.await
			}
		});
		kio::clock::sleep(Duration::from_secs(1)).await;
		let other = origin.route("other", moq_net::origin::RouteOptions::hidden()).unwrap();
		other.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!opening.is_finished(), "neither attempt opened yet");

		release.notify_one();
		let opened = kio::clock::timeout(Duration::from_secs(1), opening)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(opened.ready.as_deref(), Some("low"), "the lower attempt was cut short");
		let outranked = opened.outranked.expect("the better rendition outranks the fallback");
		kio::clock::timeout(Duration::from_secs(1), outranked.landed())
			.await
			.expect("the better broadcast already landed");
	}

	/// A publisher retires an audio rendition by naming its replacement and then
	/// finishing the old track. The retired sink still holds a delay of audio, and
	/// the replacement's sink holds its own before its first sample sounds, so
	/// played one after the other the switch costs a delay of silence (#3966).
	#[tokio::test]
	async fn an_audio_rendition_switch_leaves_no_gap() {
		tokio::time::pause();

		const OLD: f32 = 0.25;
		const NEW: f32 = 0.5;
		let delay = Duration::from_millis(500);

		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();

		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, delay, recorder.clone()).follow());

		// A second of the old rendition, published in real time.
		// Paced against absolute deadlines: tokio rounds each sleep up to the next
		// millisecond, which relative sleeps would accumulate into a publisher
		// falling behind the speaker.
		let mut old = rendition(broadcast.broadcast(), &catalog, "old");
		let start = Instant::now();
		let mut index = 0;
		while index < 50 {
			old.write(packet(index, OLD)).unwrap();
			index += 1;
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
		}

		// The replacement joins the catalog, then the old track finishes.
		let mut new = rendition(broadcast.broadcast(), &catalog, "new");
		new.write(packet(index, NEW)).unwrap();
		index += 1;
		drop(old.finish().unwrap());

		while index < 100 {
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
			new.write(packet(index, NEW)).unwrap();
			index += 1;
		}
		drop(new.finish().unwrap());
		catalog.finish().unwrap();

		settle(player, &recorder).await;

		let played = recorder.played();
		let old_end = played.iter().filter(|p| p.sample == OLD).map(|p| p.to).max().unwrap();
		let new_start = played.iter().filter(|p| p.sample == NEW).map(|p| p.from).min().unwrap();
		// Tokio rounds the replacement's pacing sleep to the next millisecond.
		// The exact sample count below rules out any truncation within that tick.
		let gap = new_start.saturating_duration_since(old_end);
		assert!(gap <= Duration::from_millis(1), "the switch went silent for {gap:?}");
		let old_duration: Duration = played.iter().filter(|p| p.sample == OLD).map(|p| p.to - p.from).sum();
		assert_eq!(old_duration, Duration::from_secs(1));
	}

	/// A catalog moves the rendition to another track while the old one still
	/// sends, then back. Each move plays out the retired sink's tail while the new
	/// track fills, as a finished track's does, and nothing the track it left sent
	/// after the move plays. A track left this way did not finish, so moving back
	/// plays it again.
	#[tokio::test]
	async fn a_moved_audio_rendition_plays_its_new_track() {
		tokio::time::pause();

		const OLD: f32 = 0.25;
		const LEFT: f32 = 0.125;
		const NEW: f32 = 0.5;
		const BACK: f32 = 0.75;
		let delay = Duration::from_millis(500);

		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
		let track = |name: &str| {
			let track = broadcast
				.broadcast()
				.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio))
		};
		let (mut a, mut b) = (track("a"), track("b"));
		let point = |catalog: &mut catalog::Producer, track: &str| {
			let mut config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
			config.container = hang::catalog::Container::Legacy;
			config.track = Some(track.to_string());
			catalog
				.mutate(
					|catalog| {
						catalog.audio.renditions.insert("main".to_string(), config);
					},
					None,
				)
				.unwrap();
		};
		point(&mut catalog, "a");

		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, delay, recorder.clone()).follow());

		// Paced against absolute deadlines, as in the switch test above. Each move
		// lands with only the new track's packet out, so the player takes it before
		// the track it left sends again.
		let start = Instant::now();
		let mut index = 0;
		while index < 150 {
			match index {
				0..50 => a.write(packet(index, OLD)).unwrap(),
				50 => {
					b.write(packet(index, NEW)).unwrap();
					point(&mut catalog, "b");
				}
				51..100 => {
					a.write(packet(index, LEFT)).unwrap();
					b.write(packet(index, NEW)).unwrap();
				}
				100 => {
					a.write(packet(index, BACK)).unwrap();
					point(&mut catalog, "a");
				}
				_ => a.write(packet(index, BACK)).unwrap(),
			}
			index += 1;
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
		}

		settle(player, &recorder).await;

		let played = recorder.played();
		assert!(
			!played.iter().any(|p| p.sample == LEFT),
			"the track it left kept playing"
		);
		let span = |sample: f32| {
			let parts = played.iter().filter(|p| p.sample == sample);
			let from = parts.clone().map(|p| p.from).min().unwrap();
			let to = parts.clone().map(|p| p.to).max().unwrap();
			let duration: Duration = parts.map(|p| p.to - p.from).sum();
			(from, to, duration)
		};
		let (_, old_end, old) = span(OLD);
		let (new_start, new_end, new) = span(NEW);
		let (back_start, _, back) = span(BACK);
		assert_eq!(old, Duration::from_secs(1), "the retired tail was cut");
		assert_eq!(new, Duration::from_secs(1), "the retired tail was cut");
		assert_eq!(
			back,
			Duration::from_secs(1),
			"the track moved back to did not play in full"
		);
		// Tokio rounds the pacing sleep to the next millisecond.
		for (end, start) in [(old_end, new_start), (new_end, back_start)] {
			let gap = start.saturating_duration_since(end);
			assert!(gap <= Duration::from_millis(1), "the move went silent for {gap:?}");
		}
	}

	/// Publish an audio-only broadcast at `room` under a fresh identity, returning what keeps
	/// it up and its one rendition.
	fn publish(
		origin: &moq_net::origin::Producer,
	) -> (
		moq_net::origin::Route,
		catalog::Producer,
		moq_mux::container::Producer<Wire, AudioConfig>,
	) {
		let route = origin.route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
		let catalog = catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		let audio = rendition(route.broadcast(), &catalog, "audio");
		route.announce().unwrap();
		(route, catalog, audio)
	}

	/// Answer the next request through `claim` with one `audio` rendition, under a fresh identity.
	async fn answer(
		claim: &moq_net::origin::Claim,
	) -> (
		moq_net::origin::Route,
		catalog::Producer,
		moq_mux::container::Producer<Wire, AudioConfig>,
	) {
		let request = kio::clock::timeout(Duration::from_secs(5), claim.requested())
			.await
			.expect("the claim is asked")
			.unwrap();
		let route = request.route(moq_net::origin::RouteOptions::hidden()).unwrap();
		let mut broadcast = route.broadcast().clone();
		let catalog = catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let audio = rendition(&broadcast, &catalog, "audio");
		route.announce().unwrap();
		(route, catalog, audio)
	}

	/// Write `count` packets of `sample` in real time, its timeline starting at 0.
	async fn write(audio: &mut moq_mux::container::Producer<Wire, AudioConfig>, count: u64, sample: f32) {
		for index in 0..count {
			audio.write(packet(index, sample)).unwrap();
			kio::clock::sleep(PACKET_DURATION).await;
		}
	}

	/// How long `sample` played for, and through how many sinks.
	fn played(recorder: &Recorder, sample: f32) -> (Duration, usize) {
		let played: Vec<_> = recorder.played().into_iter().filter(|p| p.sample == sample).collect();
		let mut sinks: Vec<_> = played.iter().map(|p| p.sink).collect();
		sinks.dedup();
		(played.iter().map(|p| p.to - p.from).sum(), sinks.len())
	}

	/// The player follows the path for as long as the origin lasts, so it never
	/// ends on its own: give it long enough to play out what it was handed, then
	/// stop it.
	async fn settle(player: tokio::task::JoinHandle<()>, recorder: &Recorder) {
		kio::clock::sleep(Duration::from_secs(5)).await;
		for event in recorder.events() {
			match event {
				Event::Failed(err) => panic!("playback failed: {err}"),
				Event::Ended => panic!("the player stopped following the path"),
				Event::Wake
				| Event::VideoReport(_)
				| Event::Utterance(_)
				| Event::Trimmed { .. }
				| Event::Online(_)
				| Event::Offline
				| Event::Failure(_)
				| Event::Catalog(_)
				| Event::Rendition { .. }
				| Event::Grant(_) => {}
			}
		}
		assert!(!player.is_finished(), "the player stopped following the path");
		player.abort();
	}

	/// A handler refusing the path before its publisher starts, as a dynamic claim does, is
	/// waited out: the publisher starting afterwards plays.
	#[tokio::test(start_paused = true)]
	async fn a_refused_broadcast_plays_once_published() {
		const SAMPLE: f32 = 0.25;
		let origin = moq_tokio::origin::spawn();
		let handler = origin.claim("", moq_net::origin::RouteOptions::default()).unwrap();
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		let request = handler.requested().await.unwrap();
		request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		// Idle until the player took the refusal and waits for a route change.
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!player.is_finished(), "a refusal ended the player");

		let (_broadcast, _catalog, mut audio) = publish(&origin);
		write(&mut audio, 10, SAMPLE).await;
		settle(player, &recorder).await;
		assert!(
			played(&recorder, SAMPLE).0 > Duration::ZERO,
			"the publisher never played"
		);
	}

	/// A restart that overlaps the old route still replaces it: it is a new identity, and
	/// the newest announcement at the exact path wins it.
	#[tokio::test]
	async fn an_overlapping_republish_plays_the_new_broadcast() {
		tokio::time::pause();

		const OLD: f32 = 0.25;
		const NEW: f32 = 0.5;
		let origin = moq_tokio::origin::spawn();

		let (_old_broadcast, _old_catalog, mut old) = publish(&origin);
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		write(&mut old, 10, OLD).await;

		let (_new_broadcast, _new_catalog, mut new) = publish(&origin);
		write(&mut new, 10, NEW).await;

		settle(player, &recorder).await;
		assert_eq!(recorder.speakers(), 1, "the replacement reopened the speaker");
		assert!(
			played(&recorder, OLD).0 > Duration::ZERO,
			"the old broadcast never played"
		);
		assert_eq!(
			played(&recorder, NEW).0,
			PACKET_DURATION * 10,
			"the new broadcast did not play in full"
		);
	}

	/// A publisher that stops cleanly ends the path, and its restart starts it
	/// afresh. The player waits through the gap and plays the restarted broadcast.
	#[tokio::test]
	async fn a_broadcast_that_returns_plays_again() {
		tokio::time::pause();

		const OLD: f32 = 0.25;
		const NEW: f32 = 0.5;
		let origin = moq_tokio::origin::spawn();

		let (old_broadcast, mut old_catalog, mut old) = publish(&origin);
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		write(&mut old, 10, OLD).await;
		let old = old.finish().unwrap();
		old_catalog.finish().unwrap();
		drop((old_broadcast, old_catalog, old));

		// Offline for longer than any timeout the player might give up on.
		kio::clock::sleep(Duration::from_secs(60)).await;
		assert!(!player.is_finished(), "the player stopped following the path");

		let (_new_broadcast, _new_catalog, mut new) = publish(&origin);
		write(&mut new, 10, NEW).await;

		settle(player, &recorder).await;
		assert_eq!(recorder.speakers(), 1, "the returning broadcast reopened the speaker");
		assert_eq!(
			played(&recorder, OLD).0,
			PACKET_DURATION * 10,
			"the old broadcast lost its tail"
		);
		assert_eq!(
			played(&recorder, NEW).0,
			PACKET_DURATION * 10,
			"the new broadcast did not play in full"
		);
	}

	/// A catalog update lands while a track plays, then the track ends. The
	/// player reads the newer snapshot, which still names the finished track, and
	/// must not resubscribe to it and replay its newest group.
	#[tokio::test]
	async fn a_finished_track_is_not_replayed_after_a_catalog_update() {
		tokio::time::pause();

		let origin = moq_tokio::origin::spawn();
		let (_broadcast, mut catalog, mut audio) = publish(&origin);
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		write(&mut audio, 10, 0.25).await;
		catalog
			.mutate(
				|catalog| {
					catalog.audio.renditions.get_mut("audio").unwrap().bitrate = Some(u64::from(SAMPLE_RATE) * 32);
				},
				None,
			)
			.unwrap();
		let _finished = audio.finish().unwrap();

		// The catalog stays open, so the player keeps following it.
		settle(player, &recorder).await;
		assert_eq!(
			played(&recorder, 0.25).0,
			PACKET_DURATION * 10,
			"the finished track replayed"
		);
	}

	/// A catalog can disable a rendition after its track ended but before the
	/// player joins that end. The stop then lands on nothing, and the end still
	/// counts as finished, so re-enabling the rendition does not replay it.
	#[tokio::test]
	async fn a_stop_after_the_track_ended_still_reports_it_finished() {
		let (stop, stopped) = tokio::sync::oneshot::channel();
		let task = tokio::spawn(until_stopped(async { anyhow::Ok(()) }, stopped));
		while !task.is_finished() {
			tokio::task::yield_now().await;
		}
		assert!(stop.send(()).is_err(), "the stop raced a running task");
		let (finished, _) = task.await.unwrap().unwrap();
		assert!(finished, "a track that ended was reported as stopped");
	}

	mod reference;

	/// A covering route that arrives as the exact route goes, both before the player
	/// looks, is the path served again after a gap. A player with
	/// nothing playing plays it.
	#[tokio::test]
	async fn a_covering_route_after_a_gap_plays_while_idle() {
		tokio::time::pause();

		const OLD: f32 = 0.25;
		const NEW: f32 = 0.5;
		let origin = moq_tokio::origin::spawn();
		let (exact, mut exact_catalog, mut old) = publish(&origin);
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		write(&mut old, 10, OLD).await;
		let old = old.finish().unwrap();
		exact_catalog.finish().unwrap();
		drop((exact_catalog, old));
		// The broadcast ends while its route stands, so the player goes idle.
		kio::clock::sleep(Duration::from_secs(60)).await;

		let pool = origin.claim("", moq_net::origin::RouteOptions::default()).unwrap();
		drop(exact);
		let (served, served_catalog, mut new) = answer(&pool).await;
		write(&mut new, 10, NEW).await;

		settle(player, &recorder).await;
		assert_eq!(
			played(&recorder, NEW).0,
			PACKET_DURATION * 10,
			"the idle player never played the covering route"
		);
		drop((served, served_catalog, pool));
	}

	/// The exact route goes while the old run still holds its delay, and a covering
	/// route takes over under another identity. Playback reaches the covering route as
	/// a restart.
	#[tokio::test]
	async fn a_handoff_to_a_covering_route_plays_on_while_draining() {
		tokio::time::pause();

		const OLD: f32 = 0.25;
		const NEW: f32 = 0.5;
		let origin = moq_tokio::origin::spawn();
		// One identity, served by the exact route and then answered again behind a covering one.
		let (exact, exact_catalog, mut old) = publish(&origin);
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(500), recorder.clone()).follow());
		for index in 0..50 {
			old.write(packet(index, OLD)).unwrap();
			kio::clock::sleep(PACKET_DURATION).await;
		}

		exact.withdraw();
		let pool = origin.claim("", moq_net::origin::RouteOptions::default()).unwrap();
		let (mirror, mirror_catalog, mut copy) = answer(&pool).await;
		for index in 50..60 {
			copy.write(packet(index, NEW)).unwrap();
			kio::clock::sleep(PACKET_DURATION).await;
		}

		settle(player, &recorder).await;
		assert!(
			played(&recorder, NEW).0 > Duration::ZERO,
			"the player never reached the covering route"
		);
		drop((mirror, mirror_catalog, copy, pool, exact, exact_catalog, old));
	}

	/// Re-pricing the same identity is an update, which playback rides through on
	/// one sink rather than starting over.
	#[tokio::test]
	async fn a_reprice_keeps_playing() {
		tokio::time::pause();

		const SAMPLE: f32 = 0.25;
		let origin = moq_tokio::origin::spawn();
		let (broadcast, _catalog, mut audio) = publish(&origin);
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		for index in 0..20 {
			if index == 10 {
				broadcast.set_cost(5).unwrap();
			}
			audio.write(packet(index, SAMPLE)).unwrap();
			kio::clock::sleep(PACKET_DURATION).await;
		}

		settle(player, &recorder).await;
		assert_eq!(
			played(&recorder, SAMPLE),
			(PACKET_DURATION * 20, 1),
			"the update restarted playback"
		);
	}

	#[tokio::test]
	async fn a_finite_audio_track_plays_its_final_samples() {
		tokio::time::pause();
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		let mut audio = rendition(broadcast.broadcast(), &catalog, "audio");
		audio.write(packet(0, 0.25)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
		drop(audio.finish().unwrap());
		catalog.finish().unwrap();
		settle(player, &recorder).await;
		let played: Duration = recorder.played().iter().map(|p| p.to - p.from).sum();
		assert_eq!(played, PACKET_DURATION, "the finished track lost its tail");
	}

	/// An encoder fed 1024-sample blocks emits each 960-sample packet once the
	/// block holding its end arrives: a little later each time, then two at once,
	/// so arrivals swing by a packet. That is cadence, and a fixed delay plays
	/// every sample through it.
	#[tokio::test]
	async fn arrivals_swinging_by_a_packet_play_every_sample() {
		tokio::time::pause();
		const BLOCK: u64 = 1024;
		const COUNT: u64 = 100;
		let origin = moq_tokio::origin::spawn();
		let (_broadcast, _catalog, mut audio) = publish(&origin);
		let recorder = Recorder::default();
		let player = tokio::spawn(media(&origin, Duration::from_millis(50), recorder.clone()).follow());
		let start = Instant::now();
		for index in 0..COUNT {
			let ready = ((index + 1) * PACKET).div_ceil(BLOCK) * BLOCK;
			kio::clock::sleep_until(start.saturating_add(Duration::from_secs_f64(ready as f64 / SAMPLE_RATE as f64)))
				.await;
			audio.write(packet(index, 0.25)).unwrap();
		}
		settle(player, &recorder).await;
		assert_eq!(
			played(&recorder, 0.25).0,
			PACKET_DURATION * COUNT as u32,
			"a packet was skipped"
		);
	}

	/// The 61-frame tune-in burst from #3946 must reach the clock before the
	/// window drains its first picture, regardless of the raw queue's capacity.
	// OpenH264 is the only software H.264 codec, and this test pins both ends to software.
	#[cfg(feature = "openh264")]
	#[tokio::test]
	async fn a_wide_delay_observes_the_whole_tune_in_burst() {
		tokio::time::pause();
		let delay = Duration::from_secs(2);
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Data));
		let mut config = moq_video::encode::Config::new(64, 64, moq_video::FrameRate::new(30, 1).unwrap());
		config.backend = moq_video::encode::Backend::Software;
		config.join = Duration::from_secs(4);
		let mut encoder = moq_video::encode::Encoder::new(&config).unwrap();
		// All pictures land together. Opening the decoder can advance paused
		// time, but the schedule is anchored to the cache arrival.
		let landed = Instant::now();
		for index in 0..=60 {
			let surface = moq_video::Surface::rgba(&vec![128; 64 * 64 * 4], moq_video::Size::new(64, 64)).unwrap();
			let frame = moq_video::Frame::new(moq_net::Timestamp::from_millis(index * 33).unwrap(), surface);
			encoder.encode(&frame).unwrap();
			while let Some(encoded) = encoder.receive().unwrap() {
				producer
					.write(moq_mux::container::Frame::new(encoded.timestamp, encoded.payload).with_keyframe(index == 0))
					.unwrap();
			}
		}
		let _finished = producer.finish().unwrap();
		let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0,
			level: 30,
		});
		let mut options = moq_video::decode::Options::new();
		options.decoder.backend = moq_video::decode::Backend::Software;
		options.delay.max = Some(delay);
		let decoder = moq_video::decode::Sink::open(&catalog, &options.decoder).await.unwrap();
		let subscriber = broadcast
			.broadcast()
			.consume()
			.track("video")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(delay),
						max: Some(delay),
					},
				)]),
			)
			.await
			.unwrap();
		let track = moq_mux::container::Consumer::new(subscriber, Wire::try_from(&catalog).unwrap());
		let recorder = Recorder::default();
		let media = media(&origin, delay, recorder.clone());
		let clock = media.presentation.consume();
		let last = moq_net::Timestamp::from_millis(60 * 33).unwrap();
		let mut task = tokio::spawn(
			Video {
				report: None,
				presentation: media.presentation.clone(),
				frames: media.video.clone(),
				changed: media.drained.clone(),
				output: recorder.clone(),
				max_delay: delay,
				min_delay: delay,
				delay: tokio::sync::watch::channel(None).1,
			}
			.run(track, decoder),
		);
		let mut schedule = clock.schedule();
		while schedule.due(last) != Some(landed.saturating_add(delay)) {
			schedule = clock.changed(schedule).await;
		}
		let due = schedule.due(last);
		assert_eq!(
			due,
			Some(landed.saturating_add(delay)),
			"the decoder did not observe the live edge"
		);
		// The decoder runs off the paused clock, so waiting for a picture can
		// auto-advance time past its deadline. Present at fixed instants instead.
		while media.video.lock().unwrap().is_empty() {
			tokio::select! {
				() = recorder.woken() => {}
				ended = &mut task => panic!("playback ended before a picture: {ended:?}"),
			}
		}
		task.abort();
		let _ = task.await;
		let front = media.video.lock().unwrap().front().unwrap().timestamp();
		// Frame 0, the earliest, is due 20 ms after the burst landed.
		assert!(
			recorder.present_at(&media, landed).is_none(),
			"nothing is due before its delay"
		);
		let deadline = media
			.presentation
			.consume()
			.due(front)
			.expect("a queued picture is scheduled");
		assert!(
			recorder
				.present_at(&media, deadline.checked_sub(Duration::from_millis(1)).unwrap())
				.is_none(),
			"a picture is shown early"
		);
		assert_eq!(
			recorder.present_at(&media, deadline),
			Some(front),
			"a picture is due at its delay"
		);
	}
}
