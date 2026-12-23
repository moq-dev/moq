//! Per-broadcast egress source for the RTP-out paths.
//!
//! Counterpart to [`crate::ingest::IngestSink`]. Holds a
//! [`moq_net::broadcast::Consumer`] and follows its catalog; on each
//! `MediaAdded` event the session loop calls [`EgressSource::on_track`]
//! which spawns a pump task that serves the best enabled rendition in any of the
//! line's negotiated codecs, re-picks as the catalog changes, and feeds RTP-ready
//! frames back to the session loop via separate audio and video channels.
//!
//! Used by `server subscribe` (WHEP server) and `client publish` (WHIP
//! client). SDP negotiation lives in the matching modules; this file is
//! transport-agnostic.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use kio::clock::Instant;

use bytes::Bytes;
use hang::catalog::{AudioCodec, VideoCodecKind};
use moq_mux::catalog::Stream;
use moq_mux::catalog::hang::Catalog;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaTime, Mid, Pt};
use tokio::sync::{mpsc, watch};

use crate::{Error, Result, codec};

/// One frame waiting to be written into str0m's [`Writer`](str0m::media::Writer).
///
/// Pump tasks build these and send them down the channel; the session loop
/// receives them and calls `rtc.writer(mid).write(pt, wallclock, time, payload)`.
pub struct WriteRequest {
	/// Where the frame sits in the video dependency chain, if any.
	pub group: Group,
	/// Negotiated media line to write to.
	pub mid: Mid,
	/// Negotiated RTP payload type.
	pub pt: Pt,
	/// Presentation timestamp in the negotiated RTP clock domain.
	pub time: MediaTime,
	/// Complete encoded media frame.
	pub payload: Bytes,
	/// Counts the original payload on delivery ([`codec::PacketizedFrame::charge`]).
	pub charge: (moq_net::stats::Bill, u64),
}

#[derive(Clone, Copy)]
pub(crate) enum Group {
	Audio { expires: Instant },
	Video { start: bool },
}

/// Maps the shared MoQ presentation timeline to str0m's wallclock.
///
/// The first observed frame supplies an initial epoch. Later frames can prove
/// that epoch too recent when buffered media arrives faster than real time. In
/// that case the anchor moves earlier so no observed frame maps into the future.
/// Arrival delays never move it later, so dequeue jitter cannot become a
/// permanent difference between audio and video sender reports.
#[derive(Default)]
pub(crate) struct EgressClock {
	anchor: Option<(Duration, Instant)>,
}

impl EgressClock {
	/// Return the production wallclock corresponding to a presentation timestamp.
	pub(crate) fn wallclock(&mut self, time: MediaTime, now: Instant) -> Instant {
		let presentation = Duration::from(time);
		let Some((anchor_presentation, anchor_wallclock)) = self.anchor else {
			self.anchor = Some((presentation, now));
			return now;
		};

		if presentation >= anchor_presentation {
			let delta = presentation - anchor_presentation;
			let Some(mapped) = anchor_wallclock.checked_add(delta) else {
				self.anchor = Some((presentation, now));
				return now;
			};
			if mapped > now {
				// A catch-up burst revealed that the previous anchor was too recent.
				// Tighten it to the newest constraint. This anchor is shared by every
				// track, so equal presentation times map to equal wallclocks.
				self.anchor = Some((presentation, now));
				now
			} else {
				mapped
			}
		} else {
			anchor_wallclock
				.checked_sub(anchor_presentation - presentation)
				.unwrap_or(now)
		}
	}
}

/// Keep live audio readable even while an admitted video frame drains.
pub(crate) struct Writes {
	audio_rx: mpsc::Receiver<WriteRequest>,
	video_rx: mpsc::Receiver<WriteRequest>,
}

impl Writes {
	/// Close only once all pumps have finished and both queues are empty.
	pub async fn recv(&mut self, allow_video: bool) -> Option<WriteRequest> {
		tokio::select! {
			biased;
			Some(req) = self.audio_rx.recv() => Some(req),
			Some(req) = self.video_rx.recv(), if allow_video => Some(req),
			else => if allow_video { None } else { std::future::pending().await },
		}
	}
}

struct Senders {
	audio: mpsc::Sender<WriteRequest>,
	video: mpsc::Sender<WriteRequest>,
}

/// Holds the export source and catalog, and spawns per-rendition pump tasks.
pub struct EgressSource {
	timelines: Timelines,
	/// The catalog broadcast plus optional origin context, so a rendition referencing a
	/// sibling broadcast (its catalog `broadcast` field) resolves against the origin.
	source: moq_mux::Source,
	/// The latest catalog snapshot, followed for the session's life so each pump serves the
	/// best enabled rendition. Its sender drops when the catalog ends.
	catalog: watch::Receiver<Catalog>,
	/// Why the catalog stopped, until the session takes it.
	catalog_end: Option<crate::task::Task<Result<()>>>,
	/// Cloned into each pump until [`Self::end`], so the channels close once the
	/// catalog ended and every pump has written what it holds.
	writes_tx: Option<Senders>,
	writes: Option<Writes>,
}

impl EgressSource {
	/// Subscribe to the broadcast's catalog and wait for the first snapshot.
	///
	/// The [`moq_mux::Source`] carries the origin and catalog-broadcast path, so a
	/// rendition whose catalog `broadcast` field references a sibling broadcast is
	/// resolved against the same origin.
	///
	/// The session loop drives the pumps via the returned channels; the
	/// caller hands `EgressSource` to [`Session::egress`](crate::session::Session::egress)
	/// which takes the receivers via [`Self::take_writes`].
	pub async fn new(source: moq_mux::Source) -> Result<Self> {
		let mut consumer = source.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang).await?;
		let catalog = consumer.next().await?.ok_or(Error::CatalogClosed)?.value;
		let (catalog_tx, catalog) = watch::channel(catalog);
		let catalog_end = crate::task::Task::spawn(follow_catalog(consumer, catalog_tx));

		let (audio, audio_rx) = mpsc::channel(64);
		let (video, video_rx) = mpsc::channel(64);
		Ok(Self {
			timelines: watch::Sender::new(HashMap::new()),
			source,
			catalog,
			catalog_end: Some(catalog_end),
			writes_tx: Some(Senders { audio, video }),
			writes: Some(Writes { audio_rx, video_rx }),
		})
	}

	/// One-shot extractor for both write-request receivers. The session loop
	/// awaits on this to forward frames into str0m.
	pub fn take_writes(&mut self) -> Writes {
		self.writes.take().expect("EgressSource writes already taken")
	}

	/// One-shot extractor for why the catalog stopped. A failure, such as the source's route
	/// dying, ends the session, since nothing more will flow.
	pub(crate) fn take_catalog_end(&mut self) -> crate::task::Task<Result<()>> {
		self.catalog_end.take().expect("EgressSource catalog_end already taken")
	}

	/// Open no more lines, as the catalog ended cleanly: both channels close once every
	/// pump has served its rendition to the end.
	pub(crate) fn end(&mut self) {
		self.writes_tx = None;
	}

	/// Spawn a pump task for a newly added (sendonly) media line.
	///
	/// `mid` and `formats` come from str0m's negotiated state, `formats` in the peer's order.
	/// The pump serves the best enabled catalog rendition in any of them and forwards every
	/// frame as a [`WriteRequest`] in that rendition's format. A line added after
	/// [`Self::end`] serves nothing.
	pub fn on_track(&mut self, mid: Mid, formats: Vec<Format>) -> Result<()> {
		let Some(tx) = &self.writes_tx else {
			tracing::debug!(?mid, "egress track added after the catalog ended; ignored");
			return Ok(());
		};
		let Some(format) = formats
			.iter()
			.find(|format| format.codec == Codec::Opus || video_kind(format.codec).is_some())
		else {
			tracing::warn!(?formats, "unsupported egress codecs; egress track ignored");
			return Ok(());
		};
		let tx = if format.codec.is_audio() { &tx.audio } else { &tx.video };
		let pump = Pump {
			timelines: self.timelines.clone(),
			interval: None,
			mid,
			formats,
			source: self.source.clone(),
			catalog: self.catalog.clone(),
			tx: tx.clone(),
			playhead: None,
		};
		// Subscribing blocks on SUBSCRIBE_OK, so keep it inside the pump task to keep this
		// str0m callback non-blocking.
		crate::task::detach(pump.run());
		Ok(())
	}

	/// Codecs present in the catalog, used by the SDP-offer side
	/// (`client publish`) to declare what we have: the union of audio and video
	/// codecs across all renditions, disabled ones included since they may re-enable.
	/// The SDP codec list stays fixed for the session.
	pub fn catalog_codecs(&self) -> Vec<Codec> {
		let catalog = self.catalog.borrow();
		let mut out = Vec::new();
		if catalog
			.audio
			.renditions
			.values()
			.any(|r| matches!(r.codec, AudioCodec::Opus) && valid_reference(&self.source, r.broadcast.as_ref()))
		{
			out.push(Codec::Opus);
		}
		for rendition in catalog.video.renditions.values() {
			if !valid_reference(&self.source, rendition.broadcast.as_ref()) {
				continue;
			}
			if let Some(c) = rtp_codec(rendition.codec.kind())
				&& !out.contains(&c)
			{
				out.push(c);
			}
		}
		out
	}
}

/// Publish each catalog snapshot until the catalog ends or every pump is gone, failing with the
/// catalog's failure.
async fn follow_catalog(mut consumer: moq_mux::catalog::Consumer<()>, tx: watch::Sender<Catalog>) -> Result<()> {
	loop {
		tokio::select! {
			next = consumer.next() => match next {
				Ok(Some(catalog)) => {
					tx.send_replace(catalog.value);
				}
				Ok(None) => return Ok(()),
				Err(err) => {
					tracing::warn!(%err, "egress catalog failed");
					return Err(err.into());
				}
			},
			_ = tx.closed() => return Ok(()),
		}
	}
}

fn valid_reference(source: &moq_mux::Source, broadcast: Option<&moq_net::path::Relative>) -> bool {
	source.resolve_reference(broadcast).is_some()
}

/// A payload format negotiated on a media line.
#[derive(Clone, Copy, Debug)]
pub struct Format {
	/// The negotiated codec.
	pub codec: Codec,
	/// Its RTP payload type.
	pub pt: Pt,
	/// Its RTP clock.
	pub clock_rate: Frequency,
}

/// The RTP codec carrying a catalog video codec, if egress supports it.
fn rtp_codec(kind: VideoCodecKind) -> Option<Codec> {
	Some(match kind {
		VideoCodecKind::H264 => Codec::H264,
		VideoCodecKind::H265 => Codec::H265,
		VideoCodecKind::VP8 => Codec::Vp8,
		VideoCodecKind::VP9 => Codec::Vp9,
		VideoCodecKind::AV1 => Codec::Av1,
		_ => return None,
	})
}

/// The catalog video codec an RTP codec carries, if egress supports it.
fn video_kind(codec: Codec) -> Option<VideoCodecKind> {
	Some(match codec {
		Codec::H264 => VideoCodecKind::H264,
		Codec::H265 => VideoCodecKind::H265,
		Codec::Vp8 => VideoCodecKind::VP8,
		Codec::Vp9 => VideoCodecKind::VP9,
		Codec::Av1 => VideoCodecKind::AV1,
		_ => return None,
	})
}

/// The best rendition a line negotiating `formats` can serve, with the format to send it in.
///
/// Video takes the first [enabled](hang::catalog::Video::enabled) rendition in any negotiated
/// codec, so the catalog's preference decides rather than the peer's codec order: a peer that
/// offers a fallback's codec first still gets the source when it also negotiated the source's.
fn pick(source: &moq_mux::Source, catalog: &Catalog, formats: &[Format]) -> Option<(Rendition, Format)> {
	let format = |codec: Codec| formats.iter().find(|format| format.codec == codec).copied();
	if let Some(format) = format(Codec::Opus) {
		let (name, config) = pick_audio(source, catalog)?;
		return Some((Rendition::Audio(name.clone(), config.clone()), format));
	}
	catalog.video.enabled().find_map(|(name, config)| {
		let format = format(rtp_codec(config.codec.kind())?)?;
		valid_reference(source, config.broadcast.as_ref())
			.then(|| (Rendition::Video(name.clone(), config.clone()), format))
	})
}

/// A catalog rendition a media line can serve.
#[derive(Clone)]
enum Rendition {
	Audio(String, hang::catalog::AudioConfig),
	Video(String, hang::catalog::VideoConfig),
}

impl Rendition {
	fn name(&self) -> &str {
		match self {
			Self::Audio(name, _) | Self::Video(name, _) => name,
		}
	}

	/// The track the rendition reads through `source`.
	fn target(&self, source: &moq_mux::Source) -> Target {
		use hang::catalog::Reference;

		let (name, config): (_, &dyn Reference) = match self {
			Self::Audio(name, config) => (name, config),
			Self::Video(name, config) => (name, config),
		};
		Target {
			path: source.resolve_reference(config.broadcast()),
			track: config.track(name).to_string(),
		}
	}

	fn reference(&self) -> Option<&moq_net::path::Relative> {
		match self {
			Self::Audio(_, config) => config.broadcast.as_ref(),
			Self::Video(_, config) => config.broadcast.as_ref(),
		}
	}

	async fn subscribe(self, broadcast: moq_net::broadcast::Consumer, name: String) -> Result<codec::Track> {
		let track = broadcast.track(&name)?.subscribe(live()).await?;
		match self {
			Self::Audio(_, config) => codec::Track::opus(track, &config),
			Self::Video(_, config) => codec::Track::video(track, &config),
		}
	}
}

/// How long a group may trail its successor before the publisher gives up on it. A live group
/// finishes the instant the next starts, so a zero budget would reset each one just after its
/// last frame went out and the transport would drop that unread tail.
const MAX_DELAY: Duration = Duration::from_millis(100);

/// Join the latest group and allow [`MAX_DELAY`] for superseded groups.
fn live() -> moq_net::track::Subscription {
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(moq_net::track::Start::Live {
		min: Some(Duration::ZERO),
		max: Some(MAX_DELAY),
	})])
}

/// The best [enabled](hang::catalog::Audio::enabled) Opus rendition that `source` can reach.
fn pick_audio<'a>(
	source: &moq_mux::Source,
	catalog: &'a Catalog,
) -> Option<(&'a String, &'a hang::catalog::AudioConfig)> {
	catalog.audio.enabled().find(|(_, config)| {
		matches!(config.codec, AudioCodec::Opus) && valid_reference(source, config.broadcast.as_ref())
	})
}

/// The track a rendition reads: its broadcast's path and the track's name there. A catalog
/// update that changes it moves the rendition.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
	path: Option<moq_net::Path>,
	track: String,
}

/// A subscribed rendition, sent in `format`.
struct Serving {
	broadcast: moq_net::broadcast::Consumer,
	name: String,
	target: Target,
	format: Format,
	track: codec::Track,
	offset: i128,
	first: Option<codec::PacketizedFrame>,
}

/// A catalog pick outlives any one publisher or subscription.
struct Selection {
	/// Discovery has yet to answer, so the line stays open for it past the catalog's end.
	initial: bool,
	target: Target,
	rendition: Rendition,
	format: Format,
	identities: moq_mux::follow::Identities,
}

type Subscribing = std::pin::Pin<Box<dyn Future<Output = Result<Option<Serving>>> + Send>>;

/// One entry per selected line. A replacement must advance even the line with the
/// furthest playhead, without changing the separation between its first frames.
type Timelines = watch::Sender<HashMap<Mid, Timeline>>;

#[derive(Clone)]
struct Timeline {
	path: moq_net::Path,
	identity: Option<moq_net::Identity>,
	state: Mapping,
}

#[derive(Clone, Copy)]
enum Mapping {
	Playing(i128),
	Waiting,
	Offered(i128),
}

impl Timeline {
	fn select(
		lines: &mut HashMap<Mid, Self>,
		mid: Mid,
		broadcast: &moq_net::broadcast::Consumer,
		previous: Option<&Self>,
	) -> Mapping {
		let path = broadcast.info().path.clone();
		let identity = broadcast.info().identity.clone();
		let state = if let Some(offset) = lines.values().find_map(|line| match line.state {
			Mapping::Playing(offset) if line.path == path && line.identity == identity => Some(offset),
			_ => None,
		}) {
			Mapping::Playing(offset)
		} else if lines.values().any(|line| line.path == path) {
			Mapping::Waiting
		} else if let Some(last) = previous.filter(|last| last.path == path) {
			if last.identity == identity {
				last.state
			} else {
				Mapping::Waiting
			}
		} else {
			Mapping::Playing(0)
		};
		lines.insert(mid, Self { path, identity, state });
		state
	}

	/// Hold only the first decodable frame. The pump can still cancel this wait
	/// on another takeover, a catalog edit, or session teardown.
	async fn cutover(lines: Timelines, mid: Mid, required: i128) -> i128 {
		let mut changes = lines.subscribe();
		lines.send_modify(|lines| {
			let line = lines.get_mut(&mid).expect("registered line");
			line.state = Mapping::Offered(required);
			let path = line.path.clone();
			Self::settle(lines, &path);
		});
		let ready = changes
			.wait_for(|lines| matches!(lines[&mid].state, Mapping::Playing(_)))
			.await
			.expect("sender held");
		let Mapping::Playing(offset) = ready[&mid].state else {
			unreachable!()
		};
		offset
	}

	/// Publish the same signed shift to all participants in one watch update.
	fn settle(lines: &mut HashMap<Mid, Self>, path: &moq_net::Path) {
		let mut group = lines.values().filter(|l| &l.path == path);
		let Some(first) = group.next() else { return };
		let Mapping::Offered(mut offset) = first.state else {
			return;
		};
		for line in group {
			let Mapping::Offered(required) = line.state else { return };
			if line.identity != first.identity {
				return;
			}
			offset = offset.max(required);
		}
		for line in lines.values_mut().filter(|l| &l.path == path) {
			line.state = Mapping::Playing(offset);
		}
	}
}

/// Serves one negotiated media line from the best enabled rendition in its codecs.
///
/// The pump re-picks on every catalog change. A better or newly enabled rendition, or the
/// current one moved to another track, is subscribed beside the current one, which keeps
/// flowing until the new one reaches a keyframe past the line's playhead, so a switch leaves
/// no gap and never steps back in time: a new subscription starts at the rendition's latest
/// group, which for one re-enabled is the stale group it stopped on. A switch across codecs
/// changes the payload type at that keyframe. With nothing enabled it serves nothing until a
/// rendition re-enables. There is no ABR on the peer, so a re-enabled top rendition wins
/// the line back.
///
/// While a switch is pending, the current rendition is paced to the new one: each of its
/// frames is held until the new rendition reaches the same time. Simulcast rungs share
/// timestamps, so otherwise a current rung that delivers first would claim every shared
/// keyframe and the switch would never happen. See [`Held`] for how far the pacing goes.
struct Pump {
	timelines: Timelines,
	interval: Option<u64>,
	mid: Mid,
	/// The negotiated formats, in the peer's order.
	formats: Vec<Format>,
	source: moq_mux::Source,
	catalog: watch::Receiver<Catalog>,
	tx: mpsc::Sender<WriteRequest>,
	/// The latest presentation time written, in microseconds.
	playhead: Option<u64>,
}

impl Pump {
	fn leave(&self) {
		self.timelines.send_modify(|lines| {
			if let Some(old) = lines.remove(&self.mid) {
				Timeline::settle(lines, &old.path);
			}
		});
	}

	fn withdraw_unserved(&self, serving: Option<&Serving>) {
		let active = serving.as_ref().is_some_and(|track| {
			self.timelines
				.borrow()
				.get(&self.mid)
				.is_some_and(|line| line.path == track.broadcast.info().path)
		});
		if !active {
			self.leave();
		}
	}

	async fn run(mut self) {
		// An idle line no longer participates in cutover, but its last publisher
		// still needs the same shift if the catalog re-enables the line.
		let mut previous = None;
		let mut serving: Option<Serving> = None;
		let mut selection: Option<Selection> = None;
		let mut subscribing: Option<Subscribing> = None;
		let mut next: Option<Serving> = None;
		let mut held = Held::default();
		let mut following = true;
		let mut repick = true;

		loop {
			if repick {
				repick = false;
				let pick = pick(&self.source, &self.catalog.borrow_and_update(), &self.formats)
					.map(|(r, f)| (r.target(&self.source), r, f));
				if pick.as_ref().map(|p| &p.0) != selection.as_ref().map(|s| &s.target) {
					if pick.as_ref().and_then(|p| p.0.path.as_ref())
						!= selection.as_ref().and_then(|s| s.target.path.as_ref())
					{
						self.leave();
					}
					subscribing = None;
					next = None;

					selection =
						pick.and_then(
							|(target, rendition, format)| match self.source.follow(rendition.reference()) {
								Ok(identities) => Some(Selection {
									initial: true,
									target,
									rendition,
									format,
									identities,
								}),
								Err(err) => {
									let path = target.path.as_ref().map(tracing::field::display);
									tracing::warn!(%err, path, "cannot follow rendition");
									None
								}
							},
						);
					if selection.is_none() {
						serving = None;
						held = Held::default();
					}
				}
			}

			// Without a pending switch, nothing paces the held frames.
			while let Some(frame) = held.pop(next.is_none()) {
				if !self.write(frame).await {
					return;
				}
			}

			// The catalog ended, so nothing new will be picked: serve what is left.
			if !following
				&& !selection.as_ref().is_some_and(|s| s.initial)
				&& serving.is_none()
				&& next.is_none()
				&& subscribing.is_none()
			{
				tracing::debug!(mid = ?self.mid, "egress track ended");
				return;
			}

			tokio::select! {
				_ = self.tx.closed() => return,
				event = selected_event(&mut selection) => {
					use moq_mux::follow::Event;
					selection.as_mut().expect("a selected identity").initial = false;
					if matches!(event, Ok(Event::Unannounced)) {
						// What plays now keeps playing until the pick is announced.
						continue;
					}
					subscribing = None;
					next = None;
					let broadcast = match event {
						Ok(Event::Online(broadcast)) => broadcast,
						Ok(_) => {
							serving = None;
							held = Held::default();
							continue;
						}
						Err(err) => {
							let path = selection.as_ref().and_then(|s| s.target.path.as_ref());
							tracing::warn!(%err, path = path.map(tracing::field::display), "egress follow failed");
							self.leave();
							selection = None;
							continue;
						}
					};
					let selected = selection.as_ref().expect("a selected identity");
					let mut mapping = Mapping::Waiting;
					self.timelines.send_modify(|lines| {
						mapping = Timeline::select(lines, self.mid, &broadcast, previous.as_ref());
					});
					if matches!(mapping, Mapping::Waiting) {
						// Freeze this playhead before offering its cutover constraint.
						serving = None;
						held = Held::default();
					} else if serving.as_ref().is_some_and(|s| s.target == selected.target && s.broadcast.is_clone(&broadcast)) {
						continue;
					}
					subscribing = Some(self.subscribe(selected, broadcast, mapping));
				},
				subscribed = subscribe(&mut subscribing) => {
					subscribing = None;
					match subscribed {
						Ok(Some(track)) => {
							next = Some(track);
							held.reached = None;
						}
						Ok(None) => {},
						Err(err) => {
							tracing::warn!(mid = ?self.mid, %err, "egress track subscribe failed");
						}
					}
					if next.is_none() {
						self.withdraw_unserved(serving.as_ref());
					}
				},
				changed = self.catalog.changed(), if following => match changed {
					Ok(()) => repick = true,
					Err(_) => following = false,
				},
				frame = read(self.mid, &mut serving) => match frame {
					Some(frame) if next.is_some() => held.frames.push_back(frame),
					Some(frame) => {
						if !self.write(frame).await {
							return;
						}
					}
					None => serving = None,
				},
				frame = read(self.mid, &mut next) => match frame {
					Some(mut frame) if self.joins(&frame) => {
						// The join keyframe starts this rendition for the viewer even mid-group.
						frame.1.group_start = true;
						// Held frames play out first unless the new rendition covers their time.
						while let Some((_, prev)) = held.frames.front()
							&& prev.timestamp_us < frame.1.timestamp_us
						{
							let prev = held.frames.pop_front().expect("a held frame");
							if !self.write(prev).await {
								return;
							}
						}
						held = Held::default();
						previous = self.timelines.borrow().get(&self.mid).cloned();
						serving = next.take();
						if !self.write(frame).await {
							return;
						}
					}
					Some((_, frame)) => held.reached = held.reached.max(Some(frame.timestamp_us)),
					None => {
						next = None;
						self.withdraw_unserved(serving.as_ref());
					}
				},
			}
		}
	}

	fn subscribe(
		&self,
		selected: &Selection,
		broadcast: moq_net::broadcast::Consumer,
		mapping: Mapping,
	) -> Subscribing {
		let rendition = selected.rendition.clone();
		let target = selected.target.clone();
		let format = selected.format;
		let lines = self.timelines.clone();
		let mid = self.mid;
		// Use the observed frame spacing, or nominal Opus / 30 fps spacing
		// if the old publisher sent only one frame.
		let interval = self
			.interval
			.unwrap_or(if format.codec.is_audio() { 20_000 } else { 33_333 });
		let after = self.playhead.map(|t| i128::from(t) + i128::from(interval));
		Box::pin(async move {
			let name = rendition.name().to_owned();
			let mut track = rendition.subscribe(broadcast.clone(), target.track.clone()).await?;
			let (offset, first) = if let Mapping::Playing(offset) = mapping {
				(offset, None)
			} else {
				loop {
					let Some(frame) = track.next().await? else {
						return Ok(None);
					};
					if frame.keyframe || format.codec.is_audio() {
						let required = after.map_or(0, |t| t - i128::from(frame.timestamp_us));
						break (Timeline::cutover(lines, mid, required).await, Some(frame));
					}
				}
			};
			Ok(Some(Serving {
				broadcast,
				name,
				target,
				format,
				track,
				offset,
				first,
			}))
		})
	}

	/// Whether the line can switch to a new rendition at `frame`: one the peer can start
	/// decoding at, past what was already written.
	fn joins(&self, (format, frame): &(Format, codec::PacketizedFrame)) -> bool {
		(frame.keyframe || format.codec.is_audio())
			&& self.playhead.is_none_or(|playhead| frame.timestamp_us > playhead)
	}

	/// Forward one frame to the session loop, or return false once the session is gone.
	async fn write(&mut self, (format, frame): (Format, codec::PacketizedFrame)) -> bool {
		if let Some(prev) = self.playhead
			&& frame.timestamp_us > prev
		{
			self.interval = Some(frame.timestamp_us - prev);
		}
		self.playhead = self.playhead.max(Some(frame.timestamp_us));
		let ticks = us_to_ticks(frame.timestamp_us, format.clock_rate);
		let request = WriteRequest {
			group: if format.codec.is_audio() {
				Group::Audio {
					expires: Instant::now().saturating_add(MAX_DELAY),
				}
			} else {
				Group::Video {
					start: frame.group_start,
				}
			},
			mid: self.mid,
			pt: format.pt,
			time: MediaTime::new(ticks, format.clock_rate),
			payload: frame.payload,
			charge: frame.charge,
		};
		self.tx.send(request).await.is_ok()
	}
}

impl Drop for Pump {
	fn drop(&mut self) {
		self.leave();
	}
}

fn shift(timestamp: u64, offset: i128) -> u64 {
	(i128::from(timestamp) + offset).clamp(0, u64::MAX.into()) as u64
}

/// How long a pending switch may hold a frame of the current rendition, in microseconds:
/// the frame plays once the current rendition delivers one more than this past it.
///
/// Frames are only released as frames arrive, so this bounds the latency the line takes on,
/// and how long it freezes if the new rendition stalls, to within one frame interval. A new
/// rendition lagging further than this can still be starved of a keyframe past the playhead.
const MAX_SWITCH_LAG_US: u64 = 500_000;

/// The current rendition's frames, withheld while a switch is pending.
#[derive(Default)]
struct Held {
	frames: VecDeque<(Format, codec::PacketizedFrame)>,
	/// The latest time the new rendition reached.
	reached: Option<u64>,
}

impl Held {
	/// The oldest held frame if it may play: every frame once `released`, otherwise one the
	/// new rendition has reached or that is more than [`MAX_SWITCH_LAG_US`] behind.
	fn pop(&mut self, released: bool) -> Option<(Format, codec::PacketizedFrame)> {
		let oldest = self.frames.front()?.1.timestamp_us;
		let latest = self.frames.back()?.1.timestamp_us;
		let ready = released
			|| self.reached.is_some_and(|reached| oldest <= reached)
			|| latest.saturating_sub(oldest) > MAX_SWITCH_LAG_US;
		ready.then(|| self.frames.pop_front()).flatten()
	}
}

/// The next change to what serves the selection. Pending forever without one.
async fn selected_event(selection: &mut Option<Selection>) -> moq_mux::Result<moq_mux::follow::Event> {
	match selection {
		Some(selected) => selected.identities.event().await,
		None => std::future::pending().await,
	}
}

/// The resolved subscription of `subscribing`. Pending forever without one.
async fn subscribe(subscribing: &mut Option<Subscribing>) -> Result<Option<Serving>> {
	match subscribing {
		Some(subscribing) => subscribing.as_mut().await,
		None => std::future::pending().await,
	}
}

/// The next frame of `serving` in its format, or `None` once it ends or fails. Pending forever
/// without one.
async fn read(mid: Mid, serving: &mut Option<Serving>) -> Option<(Format, codec::PacketizedFrame)> {
	let Some(serving) = serving else {
		return std::future::pending().await;
	};
	let result = match serving.first.take() {
		Some(first) => Ok(Some(first)),
		None => serving.track.next().await,
	};
	match result {
		Ok(frame) => {
			let mut frame = frame?;
			frame.timestamp_us = shift(frame.timestamp_us, serving.offset);
			Some((serving.format, frame))
		}
		Err(err) => {
			tracing::warn!(?mid, rendition = serving.name, %err, "egress track error");
			None
		}
	}
}

/// Convert a microsecond timestamp to a tick count at the given clock rate.
/// Uses u128 internally to avoid overflow at high tick rates.
fn us_to_ticks(timestamp_us: u64, clock_rate: Frequency) -> u64 {
	let rate = clock_rate.get() as u128;
	((timestamp_us as u128 * rate) / 1_000_000) as u64
}

/// Return whether str0m accepted the frame while connected.
///
/// Lives here (not in session.rs) so the egress data shape is colocated
/// with the channel definition. Logs and swallows non-fatal errors; an
/// `UnknownPt` error after renegotiation isn't worth tearing down the
/// session over.
pub fn dispatch(rtc: &mut str0m::Rtc, request: &WriteRequest, wallclock: Instant) -> bool {
	// str0m holds what it takes before the peer connects, sending it only once SRTP is up and
	// then only what its buffers kept, so only a write once connected counts. The few frames
	// held across the handshake go uncounted rather than charge a peer that never connects.
	let connected = rtc.is_connected();
	let Some(writer) = rtc.writer(request.mid) else {
		tracing::debug!(?request.mid, "egress write before media available");
		return false;
	};
	match writer.write(request.pt, wallclock.into_std(), request.time, request.payload.to_vec()) {
		Ok(()) => connected,
		Err(err) => {
			tracing::warn!(%err, "egress write rejected by str0m");
			false
		}
	}
}

#[cfg(test)]
mod tests;
