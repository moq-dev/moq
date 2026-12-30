//! Per-broadcast egress source for the RTP-out paths.
//!
//! Counterpart to [`crate::ingest::IngestSink`]. Holds a
//! [`moq_net::broadcast::Consumer`] and follows its catalog; on each
//! `MediaAdded` event the session loop calls [`EgressSource::on_track`]
//! which spawns a pump task that serves the best reachable rendition in any of the
//! line's negotiated codecs, re-picks as the catalog and the broadcasts it references
//! change, and feeds RTP-ready frames back to the session loop via separate audio and video channels.
//!
//! Used by `server subscribe` (WHEP server) and `client publish` (WHIP
//! client). SDP negotiation lives in the matching modules; this file is
//! transport-agnostic.

use std::collections::{HashMap, HashSet, VecDeque};
use std::task::{Poll, ready};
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
	state: EgressState,
	/// Why the catalog stopped. A failure, such as the source's route dying, ends the session.
	catalog_end: crate::task::Task<Result<()>>,
	/// The write-request receivers used by the session loop.
	writes: Writes,
}

/// The export source state used by an egress session after its one-time setup is consumed.
pub(crate) struct EgressState {
	timelines: Timelines,
	/// The catalog broadcast plus optional origin context, so a rendition referencing a
	/// sibling broadcast (its catalog `broadcast` field) resolves against the origin.
	source: moq_mux::Source,
	/// The latest catalog snapshot, followed for the session's life so each pump serves the
	/// best reachable rendition. Its sender drops when the catalog ends.
	catalog: watch::Receiver<Catalog>,
	/// Cloned into each pump until [`Self::end`], so the channels close once the
	/// catalog ended and every pump has written what it holds.
	writes_tx: Option<Senders>,
}

impl EgressSource {
	/// Subscribe to the broadcast's catalog and wait for the first snapshot.
	///
	/// The [`moq_mux::Source`] carries the origin and catalog-broadcast path, so a
	/// rendition whose catalog `broadcast` field references a sibling broadcast is
	/// resolved against the same origin.
	///
	/// The session loop drives the pumps via the returned channels; the
	/// caller hands `EgressSource` to [`Session::egress`](crate::session::Session::egress),
	/// which consumes it with [`Self::into_parts`].
	pub async fn new(source: moq_mux::Source) -> Result<Self> {
		let mut consumer = source.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang).await?;
		let catalog = consumer.next().await?.ok_or(Error::CatalogClosed)?.value;
		let (catalog_tx, catalog) = watch::channel(catalog);
		let catalog_end = crate::task::Task::spawn(follow_catalog(consumer, catalog_tx));

		let (audio, audio_rx) = mpsc::channel(64);
		let (video, video_rx) = mpsc::channel(64);
		Ok(Self {
			state: EgressState {
				timelines: watch::Sender::new(HashMap::new()),
				source,
				catalog,
				writes_tx: Some(Senders { audio, video }),
			},
			catalog_end,
			writes: Writes { audio_rx, video_rx },
		})
	}

	/// Consume the source into the state, write receivers, and catalog completion task used by a
	/// session. A second transfer is impossible because this method consumes the source.
	pub(crate) fn into_parts(self) -> (EgressState, Writes, crate::task::Task<Result<()>>) {
		let Self {
			state,
			catalog_end,
			writes,
		} = self;
		(state, writes, catalog_end)
	}

	/// Codecs present in the initial catalog snapshot.
	pub fn catalog_codecs(&self) -> Vec<Codec> {
		self.state.catalog_codecs()
	}
}

impl EgressState {
	/// Open no more lines, as the catalog ended cleanly: both channels close once every
	/// pump has served its rendition to the end.
	pub(crate) fn end(&mut self) {
		self.writes_tx = None;
	}

	/// Spawn a pump task for a newly added (sendonly) media line.
	///
	/// `mid` and `formats` come from str0m's negotiated state, `formats` in the peer's order.
	/// The pump serves the best reachable catalog rendition in any of them and forwards every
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
			history: HashMap::new(),
			interval: None,
			mid,
			formats,
			source: self.source.clone(),
			catalog: self.catalog.clone(),
			tx: tx.clone(),
			playhead: None,
			ladder: Ladder::default(),
			serving: None,
			switch: None,
			held: Held::default(),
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

/// Every rendition a line negotiating `formats` can serve, best first, each with the format to
/// send it in.
///
/// Video takes the [enabled](hang::catalog::Video::enabled) renditions in any negotiated codec,
/// so the catalog's preference decides rather than the peer's codec order: a peer that offers a
/// fallback's codec first still gets the source when it also negotiated the source's.
fn candidates(source: &moq_mux::Source, catalog: &Catalog, formats: &[Format]) -> Vec<Candidate> {
	let format = |codec: Codec| formats.iter().find(|format| format.codec == codec).copied();
	let candidate = |rendition: Rendition, format: Format| {
		let target = rendition.target(source)?;
		Some(Candidate {
			target,
			rendition,
			format,
		})
	};
	if let Some(format) = format(Codec::Opus) {
		let opus = (catalog.audio.autoselected()).filter(|(_, config)| matches!(config.codec, AudioCodec::Opus));
		return opus
			.filter_map(|(name, config)| candidate(Rendition::Audio(name.clone(), config.clone()), format))
			.collect();
	}
	(catalog.video.enabled())
		.filter_map(|(name, config)| {
			let format = format(rtp_codec(config.codec.kind())?)?;
			candidate(Rendition::Video(name.clone(), config.clone()), format)
		})
		.collect()
}

/// A rendition a line could serve, and how.
#[derive(Clone)]
struct Candidate {
	target: Target,
	rendition: Rendition,
	format: Format,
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

	/// The track the rendition reads through `source`, unless its reference escapes the root.
	fn target(&self, source: &moq_mux::Source) -> Option<Target> {
		use hang::catalog::Reference;

		let (name, config): (_, &dyn Reference) = match self {
			Self::Audio(name, config) => (name, config),
			Self::Video(name, config) => (name, config),
		};
		Some(Target {
			path: source.resolve_reference(config.broadcast())?,
			track: config.track(name).to_string(),
		})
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

/// Join the live edge, reaching back over the groups superseded within [`MAX_DELAY`].
fn live() -> moq_net::track::Subscription {
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(moq_net::track::Start::Live {
		min: None,
		max: Some(MAX_DELAY),
	})])
}

/// The track a rendition reads: its broadcast's path and the track's name there. A catalog
/// update that changes it moves the rendition.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
	path: moq_net::Path,
	track: String,
}

/// A line's candidates and the broadcasts they read, each followed once however many share it.
///
/// Following a broadcast subscribes to none of its tracks. A catalog lists at most 256
/// renditions, which bounds both collections.
#[derive(Default)]
struct Ladder {
	/// Best first.
	candidates: Vec<Candidate>,
	followers: HashMap<moq_net::Path, Follower>,
}

/// Follows one referenced broadcast.
struct Follower {
	/// `None` once nothing more can be learned, as the reference was refused outright or the
	/// origin closed.
	identities: Option<moq_mux::follow::Identities>,
	reach: Reach,
}

/// Whether a candidate's broadcast can serve it.
enum Reach {
	/// Discovery has yet to answer.
	Discovering,
	Online {
		broadcast: moq_net::broadcast::Consumer,
		/// The tracks that failed or ended on this broadcast, not worth asking it for again.
		failed: HashSet<String>,
	},
	/// Whatever serves it now would not answer, though what already plays may go on.
	Refused,
	/// Unannounced or offline.
	Gone,
}

impl Follower {
	fn new(source: &moq_mux::Source, candidate: &Candidate) -> Self {
		match source.follow(candidate.rendition.reference()) {
			Ok(identities) => Self {
				identities: Some(identities),
				reach: Reach::Discovering,
			},
			Err(err) => {
				tracing::warn!(%err, path = %candidate.target.path, "cannot follow rendition");
				Self {
					identities: None,
					reach: Reach::Refused,
				}
			}
		}
	}

	/// Apply the next change to what serves `path`.
	fn poll(&mut self, path: &moq_net::Path, waiter: &kio::Waiter) -> Poll<()> {
		use moq_mux::follow::Event;

		let Some(identities) = &mut self.identities else {
			return Poll::Pending;
		};
		let event = match ready!(identities.poll_event(waiter)) {
			Ok(event) => event,
			Err(err) => {
				tracing::warn!(%err, %path, "egress follow failed");
				self.reach = Reach::Refused;
				// A refusal waits for another route to answer, so only a closed origin fails
				// again at once.
				match identities.poll_event(waiter) {
					Poll::Ready(Ok(event)) => event,
					Poll::Ready(Err(_)) => {
						self.identities = None;
						return Poll::Ready(());
					}
					Poll::Pending => return Poll::Ready(()),
				}
			}
		};
		match event {
			Event::Online(new) => match &self.reach {
				Reach::Online { broadcast, .. } if broadcast.is_clone(&new) => {}
				_ => {
					self.reach = Reach::Online {
						broadcast: new,
						failed: HashSet::new(),
					}
				}
			},
			_ => self.reach = Reach::Gone,
		}
		Poll::Ready(())
	}
}

impl Ladder {
	/// Replace the candidates, keeping what is known of each broadcast and track that remains.
	fn update(&mut self, source: &moq_mux::Source, candidates: Vec<Candidate>) {
		self.candidates = candidates;
		let mut known = std::mem::take(&mut self.followers);
		let mut tracks: HashMap<&moq_net::Path, HashSet<&str>> = HashMap::new();
		for candidate in &self.candidates {
			let target = &candidate.target;
			tracks.entry(&target.path).or_default().insert(&target.track);
			if !self.followers.contains_key(&target.path) {
				let follower = (known.remove(&target.path)).unwrap_or_else(|| Follower::new(source, candidate));
				self.followers.insert(target.path.clone(), follower);
			}
		}
		for (path, follower) in &mut self.followers {
			if let Reach::Online { failed, .. } = &mut follower.reach {
				failed.retain(|track| tracks[path].contains(track.as_str()));
			}
		}
	}

	/// Wait for what serves any candidate to change.
	async fn changed(&mut self) {
		kio::wait(|waiter| {
			// Take everything already known at once, so a rendition isn't started just before a
			// better one that is just as ready.
			let mut changed = false;
			for (path, follower) in &mut self.followers {
				changed |= follower.poll(path, waiter).is_ready();
			}
			match changed {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		})
		.await
	}

	/// The best candidate that can be served, or `None` without one. With `settle`, a better
	/// one still being discovered holds the answer back.
	fn best(&self, settle: bool) -> Option<(Candidate, Pick)> {
		for candidate in &self.candidates {
			match &self.followers[&candidate.target.path].reach {
				Reach::Discovering if settle => return None,
				Reach::Online { broadcast, failed } if !failed.contains(&candidate.target.track) => {
					let pick = Pick {
						target: candidate.target.clone(),
						broadcast: broadcast.clone(),
					};
					return Some((candidate.clone(), pick));
				}
				_ => {}
			}
		}
		None
	}

	/// Whether `pick` is still a candidate that can be served.
	fn offers(&self, pick: &Pick) -> bool {
		self.candidates.iter().any(|candidate| candidate.target == pick.target)
			&& matches!(
				&self.followers[&pick.target.path].reach,
				Reach::Online { broadcast, failed }
					if broadcast.is_clone(&pick.broadcast) && !failed.contains(&pick.target.track)
			)
	}

	/// Stop offering a track that failed or ended until its broadcast is replaced.
	fn fail(&mut self, pick: &Pick) {
		if let Some(follower) = self.followers.get_mut(&pick.target.path)
			&& let Reach::Online { broadcast, failed } = &mut follower.reach
			&& broadcast.is_clone(&pick.broadcast)
		{
			failed.insert(pick.target.track.clone());
		}
	}

	fn gone(&self, path: &moq_net::Path) -> bool {
		(self.followers.get(path)).is_some_and(|follower| matches!(follower.reach, Reach::Gone))
	}

	fn discovering(&self) -> bool {
		(self.followers.values()).any(|follower| matches!(follower.reach, Reach::Discovering))
	}

	/// Whether a line that played `line` takes part in the next cutover at its path: the
	/// publisher it played is current, or its replacement is yet to come.
	fn follows(&self, line: &Timeline) -> bool {
		self.followers.get(&line.path).is_some_and(|follower| {
			follower.identities.is_some()
				&& match &follower.reach {
					Reach::Online { broadcast, .. } => broadcast.info().identity == line.identity,
					_ => true,
				}
		})
	}
}

/// A track on the broadcast that serves it.
struct Pick {
	target: Target,
	broadcast: moq_net::broadcast::Consumer,
}

impl PartialEq for Pick {
	fn eq(&self, other: &Self) -> bool {
		self.target == other.target && self.broadcast.is_clone(&other.broadcast)
	}
}

/// A subscribed rendition, sent in `format`.
struct Reader {
	name: String,
	format: Format,
	track: Box<codec::Track>,
	offset: i128,
	/// A frame read ahead to find `offset`.
	first: Option<codec::PacketizedFrame>,
	/// The group the subscription joined was read, so the next one starts live.
	joined: bool,
}

/// The rendition a line plays.
struct Serving {
	pick: Pick,
	reader: Reader,
}

/// The rendition a line is moving to.
struct Switch {
	pick: Pick,
	stage: Stage,
}

enum Stage {
	Opening(BoxFuture<Result<Option<Reader>>>),
	/// Holding the reader's first frame until every line on its path agrees on an offset.
	Aligning {
		reader: Reader,
		offset: BoxFuture<i128>,
	},
	/// Reading until a frame the line can switch at.
	Ready(Reader),
}

impl Switch {
	/// Whether the switch has a frame in hand, so the current rendition waits for it.
	fn paces(&self) -> bool {
		!matches!(self.stage, Stage::Opening(_))
	}
}

/// What a [`Switch`] did.
enum Progress {
	Opened(Result<Option<Reader>>),
	Aligned(i128),
	Read(Option<(Format, codec::PacketizedFrame)>),
}

type BoxFuture<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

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
	/// Unshifted, as renditions share a clock, until a line plays it or finds otherwise.
	Assumed,
	Playing(i128),
	Waiting,
	Offered(i128),
}

impl Timeline {
	/// Put `mid` on `broadcast`, taking it off any other path. `previous` is what the line last
	/// played at this one.
	fn select(
		lines: &mut HashMap<Mid, Self>,
		mid: Mid,
		broadcast: &moq_net::broadcast::Consumer,
		previous: Option<&Self>,
	) -> Mapping {
		let path = broadcast.info().path.clone();
		let identity = broadcast.info().identity.clone();
		if lines.get(&mid).is_some_and(|line| line.path != path) {
			Self::replace(lines, mid, None);
		}
		let same = |line: &&Self| line.path == path && line.identity == identity;
		let state = if let Some(state) = (lines.values().filter(same).map(|line| line.state))
			.find(|state| matches!(state, Mapping::Playing(_) | Mapping::Assumed))
		{
			state
		} else if lines.values().any(|line| line.path == path) {
			Mapping::Waiting
		} else {
			(previous.filter(same)).map_or(Mapping::Assumed, |previous| previous.state)
		};
		lines.insert(mid, Self { path, identity, state });
		state
	}

	/// Replace the entry of `mid`, which may have been all its path waited for.
	fn replace(lines: &mut HashMap<Mid, Self>, mid: Mid, line: Option<Self>) {
		let old = match line {
			Some(line) => lines.insert(mid, line),
			None => lines.remove(&mid),
		};
		if let Some(old) = old {
			Self::settle(lines, &old.path);
		}
	}

	/// `mid` plays, which proves an assumed mapping for every line on the same publisher.
	fn play(lines: &mut HashMap<Mid, Self>, mid: Mid) -> Option<Self> {
		let mut line = lines.get(&mid)?.clone();
		if matches!(line.state, Mapping::Assumed) {
			line.state = Mapping::Playing(0);
			for other in lines.values_mut() {
				if other.path == line.path && other.identity == line.identity {
					other.state = line.state;
				}
			}
		}
		Some(line)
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

/// Serves one negotiated media line from the best reachable rendition in its codecs.
///
/// The pump re-picks whenever the catalog or a broadcast it references changes. A rendition is
/// reachable while its broadcast is announced and its track neither failed nor ended there. The
/// first pick waits for every better rendition's discovery to settle, never for a timer.
///
/// A better or newly reachable rendition, or the current one moved to another track or
/// publisher, is subscribed beside the current one, which keeps flowing until the new one
/// reaches a keyframe past the line's playhead, so a switch leaves no gap and never steps back
/// in time: a new subscription starts at the rendition's latest group, which for one re-enabled
/// is the stale group it stopped on. Only those two are ever subscribed. A switch across codecs
/// changes the payload type at that keyframe. With nothing enabled it serves nothing until a
/// rendition re-enables. There is no ABR on the peer, so a returning top rendition wins the
/// line back.
///
/// While a switch is pending, the current rendition is paced to the new one: each of its
/// frames is held until the new rendition reaches the same time. Simulcast rungs share
/// timestamps, so otherwise a current rung that delivers first would claim every shared
/// keyframe and the switch would never happen. See [`Held`] for how far the pacing goes.
struct Pump {
	timelines: Timelines,
	/// What the line last played at each path, so a publisher it returns to keeps its shift.
	history: HashMap<moq_net::Path, Timeline>,
	interval: Option<u64>,
	mid: Mid,
	/// The negotiated formats, in the peer's order.
	formats: Vec<Format>,
	source: moq_mux::Source,
	catalog: watch::Receiver<Catalog>,
	tx: mpsc::Sender<WriteRequest>,
	/// The latest presentation time written, in microseconds.
	playhead: Option<u64>,
	ladder: Ladder,
	serving: Option<Serving>,
	switch: Option<Switch>,
	held: Held,
}

impl Pump {
	async fn run(mut self) {
		let mut following = true;
		self.repick();

		loop {
			// Without a pending switch, nothing paces the held frames.
			while let Some(frame) = self.held.pop(!self.switch.as_ref().is_some_and(Switch::paces)) {
				if !self.write(frame).await {
					return;
				}
			}

			// The catalog ended, so nothing new will be picked: serve what is left.
			if !following && self.serving.is_none() && self.switch.is_none() && !self.ladder.discovering() {
				tracing::debug!(mid = ?self.mid, "egress track ended");
				return;
			}

			tokio::select! {
				_ = self.tx.closed() => return,
				() = self.ladder.changed() => self.steer(),
				changed = self.catalog.changed(), if following => match changed {
					Ok(()) => self.repick(),
					Err(_) => following = false,
				},
				progress = advance(self.mid, &mut self.switch) => {
					if !self.progress(progress).await {
						return;
					}
				},
				frame = play(self.mid, &mut self.serving) => match frame {
					Some(frame) if self.switch.as_ref().is_some_and(Switch::paces) => self.held.frames.push_back(frame),
					Some(frame) => {
						if !self.write(frame).await {
							return;
						}
					}
					None => {
						let ended = self.serving.take().expect("a serving rendition");
						self.ladder.fail(&ended.pick);
						self.steer();
					}
				},
			}
		}
	}

	/// Follow the latest catalog.
	fn repick(&mut self) {
		let mut catalog = self.catalog.borrow_and_update().clone();
		catalog.retain_current();
		let candidates = candidates(&self.source, &catalog, &self.formats);
		self.ladder.update(&self.source, candidates);
		self.steer();
	}

	/// Move toward the best rendition that can be served now.
	fn steer(&mut self) {
		if self.ladder.candidates.is_empty()
			|| (self.serving.as_ref()).is_some_and(|serving| self.ladder.gone(&serving.pick.target.path))
		{
			self.serving = None;
			self.held = Held::default();
		}

		// A line that lost what it played takes what it can get.
		let settle = self.serving.is_some() || self.playhead.is_none();
		match self.ladder.best(settle) {
			Some((_, pick)) if self.serving.as_ref().is_some_and(|serving| serving.pick == pick) => self.switch = None,
			Some((_, pick)) if self.switch.as_ref().is_some_and(|switch| switch.pick == pick) => {}
			Some((candidate, pick)) => self.start(candidate, pick),
			None if self
				.switch
				.as_ref()
				.is_some_and(|switch| self.ladder.offers(&switch.pick)) => {}
			None => self.switch = None,
		}

		if self.switch.is_none() {
			self.rest();
		}
	}

	/// Subscribe to `pick` beside what is serving.
	fn start(&mut self, candidate: Candidate, pick: Pick) {
		// An abandoned cutover must not outlive its timeline entry.
		self.switch = None;
		self.held.reached = None;
		let mut mapping = Mapping::Waiting;
		self.timelines.send_modify(|lines| {
			mapping = Timeline::select(lines, self.mid, &pick.broadcast, self.history.get(&pick.target.path));
		});
		let opening = open(candidate, pick.broadcast.clone(), mapping);
		self.switch = Some(Switch {
			pick,
			stage: Stage::Opening(Box::pin(opening)),
		});
	}

	/// With no switch pending, keep the line's place in its path's next cutover only if it
	/// will take part, as the others wait for it.
	fn rest(&self) {
		self.timelines.send_modify(|lines| {
			let path = match &self.serving {
				Some(serving) => Some(&serving.pick.target.path),
				None => lines.get(&self.mid).map(|line| &line.path),
			};
			let line = path.and_then(|path| self.history.get(path));
			let line = line.filter(|line| self.ladder.follows(line)).cloned();
			Timeline::replace(lines, self.mid, line);
		});
	}

	/// Apply what the pending switch did, or return false once the session is gone.
	async fn progress(&mut self, progress: Progress) -> bool {
		let switch = self.switch.take().expect("a pending switch");
		let pick = switch.pick;
		let stage = match (progress, switch.stage) {
			(Progress::Opened(Ok(Some(mut reader))), _) => match reader.first.take() {
				Some(first) => self.align(reader, first),
				None => Stage::Ready(reader),
			},
			(Progress::Aligned(offset), Stage::Aligning { mut reader, .. }) => {
				reader.offset = offset;
				Stage::Ready(reader)
			}
			(Progress::Read(Some(frame)), Stage::Ready(reader)) if self.joins(&frame) => {
				return self.join(Serving { pick, reader }, frame).await;
			}
			(Progress::Read(Some((_, frame))), Stage::Ready(mut reader)) => {
				let live = std::mem::replace(&mut reader.joined, true) && frame.group_start;
				if live && self.misaligned(&frame) {
					self.align(reader, frame)
				} else {
					self.held.reached = self.held.reached.max(Some(frame.timestamp_us));
					Stage::Ready(reader)
				}
			}
			(progress, _) => {
				if let Progress::Opened(Err(err)) = progress {
					tracing::warn!(mid = ?self.mid, %err, "egress track subscribe failed");
				}
				self.ladder.fail(&pick);
				self.steer();
				return true;
			}
		};
		self.switch = Some(Switch { pick, stage });
		true
	}

	/// Offer to play `first` right after the playhead.
	fn align(&self, mut reader: Reader, first: codec::PacketizedFrame) -> Stage {
		// Use the observed frame spacing, or nominal Opus / 30 fps spacing
		// if the old publisher sent only one frame.
		let nominal = if reader.format.codec.is_audio() { 20_000 } else { 33_333 };
		let interval = self.interval.unwrap_or(nominal);
		let required = self.playhead.map_or(0, |playhead| {
			i128::from(playhead) + i128::from(interval) - i128::from(first.timestamp_us)
		});
		reader.first = Some(first);
		Stage::Aligning {
			reader,
			offset: Box::pin(Timeline::cutover(self.timelines.clone(), self.mid, required)),
		}
	}

	/// Whether a live `frame` proves the assumed clock wrong: pacing the line cannot bring it
	/// past the playhead, so it would never join.
	fn misaligned(&self, frame: &codec::PacketizedFrame) -> bool {
		matches!(self.timelines.borrow()[&self.mid].state, Mapping::Assumed)
			&& (self.playhead).is_some_and(|playhead| frame.timestamp_us.saturating_add(MAX_SWITCH_LAG_US) < playhead)
	}

	/// Switch to `next` at `frame`, or return false once the session is gone.
	async fn join(&mut self, next: Serving, mut frame: (Format, codec::PacketizedFrame)) -> bool {
		// The join keyframe starts this rendition for the viewer even mid-group.
		frame.1.group_start = true;
		// Held frames play out first unless the new rendition covers their time.
		for prev in std::mem::take(&mut self.held).frames {
			if prev.1.timestamp_us >= frame.1.timestamp_us {
				break;
			}
			if !self.write(prev).await {
				return false;
			}
		}
		self.history.retain(|path, _| self.ladder.followers.contains_key(path));
		let mut line = None;
		(self.timelines).send_modify(|lines| line = Timeline::play(lines, self.mid));
		if let Some(line) = line {
			self.history.insert(line.path.clone(), line);
		}
		self.serving = Some(next);
		self.write(frame).await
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
		// An abandoned cutover must not outlive its timeline entry.
		self.switch = None;
		(self.timelines).send_modify(|lines| Timeline::replace(lines, self.mid, None));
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

/// Subscribe to `candidate`, reading its first decodable frame when `mapping` waits for one.
/// `None` if the track ended first.
async fn open(
	candidate: Candidate,
	broadcast: moq_net::broadcast::Consumer,
	mapping: Mapping,
) -> Result<Option<Reader>> {
	let Candidate {
		target,
		rendition,
		format,
	} = candidate;
	let name = rendition.name().to_owned();
	let mut track = Box::new(rendition.subscribe(broadcast, target.track).await?);
	let (offset, first) = match mapping {
		Mapping::Playing(offset) => (offset, None),
		Mapping::Assumed => (0, None),
		Mapping::Waiting | Mapping::Offered(_) => loop {
			let Some(frame) = track.next().await? else {
				return Ok(None);
			};
			if frame.keyframe || format.codec.is_audio() {
				break (0, Some(frame));
			}
		},
	};
	Ok(Some(Reader {
		name,
		format,
		track,
		offset,
		first,
		joined: false,
	}))
}

/// The next step of `switch`. Pending forever without one.
async fn advance(mid: Mid, switch: &mut Option<Switch>) -> Progress {
	let Some(switch) = switch else {
		return std::future::pending().await;
	};
	match &mut switch.stage {
		Stage::Opening(opening) => Progress::Opened(opening.as_mut().await),
		Stage::Aligning { offset, .. } => Progress::Aligned(offset.as_mut().await),
		Stage::Ready(reader) => Progress::Read(reader.read(mid).await),
	}
}

/// The next frame of `serving`, or `None` once it ends or fails. Pending forever without one.
async fn play(mid: Mid, serving: &mut Option<Serving>) -> Option<(Format, codec::PacketizedFrame)> {
	match serving {
		Some(serving) => serving.reader.read(mid).await,
		None => std::future::pending().await,
	}
}

impl Reader {
	/// The next frame in the line's time, or `None` once the track ends or fails.
	async fn read(&mut self, mid: Mid) -> Option<(Format, codec::PacketizedFrame)> {
		let result = match self.first.take() {
			Some(first) => Ok(Some(first)),
			None => self.track.next().await,
		};
		match result {
			Ok(frame) => {
				let mut frame = frame?;
				frame.timestamp_us = shift(frame.timestamp_us, self.offset);
				Some((self.format, frame))
			}
			Err(err) => {
				tracing::warn!(?mid, rendition = self.name, %err, "egress track error");
				None
			}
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
