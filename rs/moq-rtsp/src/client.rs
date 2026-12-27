//! Pull an RTSP camera into a broadcast.

use std::sync::Arc;
use std::task::Poll;

use futures_util::StreamExt;
use futures_util::future::{Either, select};
use moq_mux::codec::{aac, h264, h265};
use moq_tokio::RedactedUrl;
use retina::client::{
	Credentials, Demuxed, Described, PlayOptions, Session, SessionGroup, SessionOptions, SetupOptions, TeardownPolicy,
	Transport,
};
use retina::codec::{
	CodecItem, FrameFormat, ParameterSetInsertion, ParametersRef, VideoParameters, VideoParametersCodec,
};
use url::Url;

use crate::{Error, Result};

/// Annex-B video and raw AAC with its AudioSpecificConfig out of band.
///
/// retina strips in-band parameter sets and would re-insert them only ahead of an IDR, missing
/// an H.265 CRA and an H.264 recovery point, so the ingest hands them to the splitter instead.
const FRAME_FORMAT: FrameFormat = FrameFormat {
	h26x_framing: retina::codec::h26x::Framing::AnnexB,
	parameter_set_insertion: ParameterSetInsertion::Never,
	aac_framing: retina::codec::aac::Framing::Raw,
};

/// How far a frame may land behind its stream's previous one before the session counts as
/// restarted. Generous enough for B-frame reordering.
const MAX_BACKWARD: std::time::Duration = std::time::Duration::from_secs(1);

/// How far a frame may land ahead of its stream's previous one, beyond the time between their
/// arrivals, before the session counts as restarted. A stream that pauses (motion-triggered
/// video beside continuous audio) returns that far ahead, while a camera resetting its RTP clock
/// lands anywhere in a 32-bit range, hours away.
const MAX_FORWARD: std::time::Duration = std::time::Duration::from_secs(10);

/// The default [`Config::timeout`].
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The default [`Config::keyframe_timeout`].
const KEYFRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long after its first frame a session waits for every stream's RTCP sender report: RFC 3550's
/// minimum report interval, which a sender keeping it reports within.
const REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Observe sustained progress across multiple frames before releasing a possible replay.
const SETTLE_WINDOW: std::time::Duration = std::time::Duration::from_millis(250);
/// Allow arrival jitter in either direction during live playback.
const SETTLE_JITTER: std::time::Duration = std::time::Duration::from_millis(50);

/// The most frames a session holds while it waits for its sender reports: past it, the session is
/// placed at once, so a camera's frame rate never sizes what the wait keeps.
const MAX_HELD: usize = 1024;

/// The most payload and parameter set bytes a session holds while it waits for its sender
/// reports, as many as one group's live tail keeps: past it, the session is placed at once, so a camera's bitrate never
/// sizes what the wait keeps either.
const MAX_HELD_BYTES: usize = 32 * 1024 * 1024;

/// How far after the timebase's zero a session's earliest stream starts, as a fresh catalog clock
/// leads its own: room for a session sharing the catalog that started a little earlier, and for
/// frames a server replays from before retina's first timestamp.
const LEAD: std::time::Duration = std::time::Duration::from_secs(10);

/// How long before its arrival a sender report may say a frame was captured: longer than any
/// encoder and network take. Further back is a camera clock set wrong, or never set.
const MAX_CAPTURE_LATENCY: std::time::Duration = std::time::Duration::from_secs(5);

/// How far after its arrival a sender report may say a frame was captured, a camera clock
/// slightly ahead of this host's: timed at its arrival instead. Further ahead is a clock set wrong.
const MAX_CAPTURE_LEAD: std::time::Duration = std::time::Duration::from_secs(1);

/// Why [`Client::pull`] returned without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum End {
	/// The server ended the session, or the broadcast closed while idle.
	Closed,
	/// The RTP timeline jumped or an on-demand camera changed its streams or parameters.
	///
	/// The new media cannot continue the same tracks, so the caller finishes the
	/// broadcast and restarts every session sharing it under a fresh identity.
	Jumped,
}

type FinishedVideo = moq_mux::container::Finished<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>;
type FinishedAudio = moq_mux::container::Finished<moq_mux::catalog::hang::Wire, hang::catalog::AudioConfig>;

#[expect(dead_code, reason = "the opaque finished handle retains each codec's catalog owner")]
enum FinishedTrack {
	H264(FinishedVideo),
	H265(FinishedVideo),
	Aac(FinishedAudio),
}

/// Finished RTSP renditions kept alive until the caller finishes the catalog.
#[must_use = "dropping it releases the finished RTSP renditions"]
pub struct Finished {
	#[expect(dead_code, reason = "the opaque handle exists to retain finished renditions")]
	tracks: Vec<FinishedTrack>,
}

/// When a [`Client`] pulls media and how it detects a stalled camera.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Probe once for the catalog, then pull only while a media track has demand.
	/// Defaults to false. Catalog subscriptions alone never keep the camera running.
	pub on_demand: bool,

	/// How long a request may go unanswered, or the session without a frame, before it
	/// counts as stuck. retina's keepalives only prove the server answers, not that the
	/// camera sends media. 10 s by default.
	pub timeout: std::time::Duration,

	/// How long every video stream may go without a keyframe: from PLAY while no frame has
	/// arrived, from the end of the up to 5 s wait for sender reports once one has, and from a
	/// lost packet that left a started stream waiting for its next. One that never sends any
	/// would withhold the catalog while the session's other streams keep
	/// [`timeout`](Self::timeout) from firing. 30 s by default: generous, since a camera's
	/// "smart" codec can stretch the keyframe interval well past 10 s.
	pub keyframe_timeout: std::time::Duration,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			on_demand: false,
			timeout: TIMEOUT,
			keyframe_timeout: KEYFRAME_TIMEOUT,
		}
	}
}

/// An RTSP source to pull, such as an IP camera's stream URL.
///
/// Credentials ride the URL's userinfo, as every RTSP tool takes them
/// (`rtsp://user:pass@camera/stream`).
#[derive(Clone)]
pub struct Client {
	/// The URL without its userinfo.
	url: Url,
	creds: Option<Credentials>,
	on_demand: bool,
	/// [`Config::timeout`].
	timeout: std::time::Duration,
	/// [`Config::keyframe_timeout`].
	keyframe_timeout: std::time::Duration,
	/// [`REPORT_INTERVAL`], shortened by tests.
	report_wait: std::time::Duration,
}

impl Client {
	/// Pull from `url`, taking any credentials out of its userinfo, as `config` says.
	pub fn new(mut url: Url, config: Config) -> Result<Self> {
		let Config {
			on_demand,
			timeout,
			keyframe_timeout,
		} = config;
		if url.scheme() != "rtsp" {
			return Err(Error::InvalidUrl(format!(
				"expected the rtsp scheme, got {}",
				url.scheme()
			)));
		}
		if url.host_str().is_none() {
			return Err(Error::InvalidUrl("missing host".to_string()));
		}

		let creds = if url.username().is_empty() && url.password().is_none() {
			None
		} else {
			let decode = |part: &str| {
				percent_encoding::percent_decode_str(part)
					.decode_utf8()
					.map(|part| part.into_owned())
					.map_err(|_| Error::InvalidUrl("credentials are not UTF-8".to_string()))
			};
			let creds = Credentials {
				username: decode(url.username())?,
				password: decode(url.password().unwrap_or_default())?,
			};
			// retina refuses a URL that still carries userinfo.
			let _ = url.set_username("");
			let _ = url.set_password(None);
			Some(creds)
		};

		Ok(Self {
			url,
			creds,
			on_demand,
			timeout,
			keyframe_timeout,
			report_wait: REPORT_INTERVAL,
		})
	}

	/// Ingest the camera into `broadcast`, publishing its renditions on `catalog`.
	///
	/// Publishes the session's H.264 and H.265 video and AAC audio, starting on a keyframe.
	/// Audio the stack cannot play is skipped with a warning.
	///
	/// Compatible RTCP sender reports preserve relative capture times even with a common
	/// camera clock error. Other streams are placed independently. RTP-Info is ignored
	/// until [Retina exposes PLAY origins](https://github.com/scottlamb/retina/issues/175).
	///
	/// The session holds the catalog and frames for up to 5 s after the first frame to
	/// let live arrivals bound a replay. It releases early when every stream has a usable
	/// report and its arrival bound settles over 250 ms of playback, at 1024 frames or
	/// 32 MiB, on session end, or on a timestamp jump. Frames before a fixed catalog
	/// clock's zero are dropped and video starts at the next keyframe.
	///
	/// By default pulls one session. With [`Config::on_demand`], waits for the initial catalog
	/// renditions, then tears down the session whenever no media track is wanted. Demand for
	/// any rendition resumes the camera on the same tracks and clock, at fresh keyframes.
	///
	/// The broadcast's route fixes what the camera may hold in cache: open it on an origin handle
	/// from [`with_live_edges`](moq_net::origin::Producer::with_live_edges) to bound the newest
	/// groups of all its tracks.
	///
	/// Never retries a failure or server close. The caller owns the broadcast and decides
	/// whether to retry, using a fresh broadcast and catalog after [`End::Jumped`].
	/// Dropping the future stops the session and finishes its tracks; a failure aborts them.
	pub async fn pull(
		&self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> Result<End> {
		self.pull_finished(broadcast, catalog).await.map(|(end, _)| end)
	}

	/// Pull from `url`, returning finished rendition handles with the session end.
	///
	/// Keep the returned [`Finished`] alive until after `catalog.finish()` so the finished
	/// renditions remain listed for late subscribers. Dropping this future still finishes its
	/// tracks when the stop is clean, and aborts them on a failure.
	pub async fn pull_finished(
		&self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> Result<(End, Finished)> {
		let group = Arc::new(SessionGroup::default());
		let (session, tracks) = self.describe(&group, true).await?;
		let mut ingest = Ingest::new(self, &tracks, broadcast, catalog)?;
		// A failure aborts the tracks, since it is not the content's end. Only a stop the
		// caller chose (an `Ok`, or dropping the future) finishes them.
		let pulled = async {
			let mut session = self.play(session, &tracks).await?;

			let mut mode = if self.on_demand {
				Mode::Probing
			} else {
				Mode::Continuous
			};
			let end = 'pull: loop {
				let mut demand = match self.receive(&mut session, &mut ingest, mode).await? {
					Outcome::End(end) => break end,
					Outcome::Idle(demand) => demand,
				};
				drop(session);
				ingest.pause()?;
				// Retina sends TEARDOWN on drop. Don't race the next SETUP against it on cameras
				// with a single session slot, even when another viewer joins right away.
				session = loop {
					self.within(group.await_teardown()).await??;
					// A closed broadcast can never acquire another reader.
					let closed = kio::wait(|waiter| broadcast.consume().poll_closed(waiter));
					match select(closed, std::pin::pin!(demand.until(true))).await {
						Either::Left(_) => break 'pull End::Closed,
						Either::Right((ready, _)) => ready?,
					}
					let reconnect = async {
						let (session, offered) = self.describe(&group, false).await?;
						if offered != tracks {
							return Ok(None);
						}
						self.play(session, &tracks).await.map(Some)
					};
					let Some(resumed) = demand.while_wanted(reconnect).await? else {
						continue;
					};
					let Some(playing) = resumed? else {
						break 'pull End::Jumped;
					};
					break playing;
				};
				mode = Mode::Watching(demand);
				ingest.timebase = catalog.timebase();
				ingest.timing = Timing::waiting(catalog, self.report_wait);
			};
			if end == End::Jumped {
				tracing::warn!(url = %RedactedUrl::new(&self.url), "RTSP timeline or stream configuration changed");
			}
			Ok(end)
		};
		let end = match pulled.await {
			Ok(end) => end,
			Err(err) => {
				ingest.abort();
				return Err(err);
			}
		};
		let finished = ingest.finish()?;
		Ok((end, finished))
	}

	async fn describe(&self, group: &Arc<SessionGroup>, initial: bool) -> Result<(Session<Described>, Vec<Source>)> {
		// retina retries a TEARDOWN on fresh connections to whatever host the camera's Content-Base
		// names. Only on-demand needs one, to free a single-session camera before the next SETUP:
		// otherwise closing the connection ends the session.
		let teardown = match self.on_demand {
			true => TeardownPolicy::default(),
			false => TeardownPolicy::Never,
		};
		let options = SessionOptions::default()
			.session_group(group.clone())
			.teardown(teardown)
			.creds(self.creds.clone())
			.user_agent(concat!("moq-rtsp/", env!("CARGO_PKG_VERSION")).to_string());
		let session = self.within(Session::describe(self.url.clone(), options)).await??;
		let mut tracks = Vec::new();
		let mut skipped = Vec::new();
		for (index, stream) in session.streams().iter().enumerate() {
			let kind = match (stream.media(), stream.encoding_name()) {
				("video", "h264") => Kind::H264,
				("video", "h265") => Kind::H265,
				("audio", "mpeg4-generic") => Kind::Aac(match stream.parameters() {
					Some(ParametersRef::Audio(params)) => Some(Box::new(params.clone())),
					_ => None,
				}),
				(media, encoding) => {
					if initial {
						skipped.push(format!("{media}/{encoding}"));
					}
					continue;
				}
			};
			tracks.push(Source {
				index,
				kind,
				rate: stream.clock_rate_hz(),
			});
		}
		if initial && tracks.is_empty() {
			return Err(Error::NoSupportedStream(skipped.join(", ")));
		}
		if !skipped.is_empty() {
			tracing::warn!(url = %RedactedUrl::new(&self.url), skipped = %skipped.join(", "), "skipping unsupported RTSP streams");
		}
		Ok((session, tracks))
	}

	async fn play(&self, mut session: Session<Described>, tracks: &[Source]) -> Result<Demuxed> {
		for track in tracks {
			let setup = SetupOptions::default()
				.transport(Transport::Tcp(Default::default()))
				.frame_format(FRAME_FORMAT);
			self.within(session.setup(track.index, setup)).await??;
		}
		// Each stream counts from its own first packet: rtptime may be missing, or after
		// the frames a server replays from before PLAY.
		let play = PlayOptions::default().initial_timestamp(retina::client::InitialTimestampPolicy::Ignore);
		let session = self.within(session.play(play)).await??.demuxed()?;
		tracing::info!(url = %RedactedUrl::new(&self.url), streams = tracks.len(), "RTSP session playing");
		Ok(session)
	}

	/// A server close or jump ends the pull. Losing the last reader ends only this session.
	async fn receive(&self, session: &mut Demuxed, ingest: &mut Ingest, mut mode: Mode) -> Result<Outcome> {
		let playing = kio::clock::now();
		// Measured from the last frame, so RTCP reports alone cannot keep a dead camera alive.
		let mut deadline = playing.saturating_add(self.timeout);
		loop {
			if matches!(mode, Mode::Probing) && ingest.probed() {
				mode = Mode::Watching(Demand(
					ingest.streams.iter().flatten().map(|s| s.track.demand()).collect(),
				));
			}
			// A video stream still owed its first keyframe fails the session on its own clock,
			// which may come before the inactivity deadline.
			let keyframe = ingest.keyframe_deadline(playing, self.keyframe_timeout);
			// A report wait that ends first releases the frames it held, with or without another.
			let due = ingest.timing.due().filter(|due| *due < deadline);
			let wake = [due, keyframe].into_iter().flatten().fold(deadline, std::cmp::min);
			let read = kio::clock::timeout_at(wake, session.next());
			let result = match mode {
				Mode::Watching(mut demand) => {
					let Some(result) = demand.while_wanted(read).await? else {
						return Ok(Outcome::Idle(demand));
					};
					mode = Mode::Watching(demand);
					result
				}
				_ => read.await,
			};
			let item = match result {
				Ok(item) => item,
				Err(_) if keyframe.is_some_and(|at| at <= wake) => {
					return Err(Error::Stalled(self.keyframe_timeout));
				}
				Err(_) if due.is_some() => {
					if ingest.expire(false)?.is_some() {
						return Ok(Outcome::End(End::Jumped));
					}
					continue;
				}
				Err(_) => return Err(Error::Stalled(self.timeout)),
			};
			let Some(item) = item else {
				// A session ending during a report wait still publishes what it held.
				if ingest.expire(true)?.is_some() {
					return Ok(Outcome::End(End::Jumped));
				}
				return Ok(Outcome::End(End::Closed));
			};
			let item = item?;
			if matches!(item, CodecItem::VideoFrame(_) | CodecItem::AudioFrame(_)) {
				deadline = kio::clock::now().saturating_add(self.timeout);
			}
			if ingest.push(item, session.streams())?.is_some() {
				return Ok(Outcome::End(End::Jumped));
			}
			// Checked here too, since frames that keep arriving win every timed read.
			if ingest
				.keyframe_deadline(playing, self.keyframe_timeout)
				.is_some_and(|at| at <= kio::clock::now())
			{
				return Err(Error::Stalled(self.keyframe_timeout));
			}
		}
	}

	/// Fail `step` once it takes longer than the timeout.
	async fn within<T>(&self, step: impl Future<Output = T>) -> Result<T> {
		kio::clock::timeout(self.timeout, step)
			.await
			.map_err(|_| Error::Stalled(self.timeout))
	}
}

impl std::fmt::Debug for Client {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// Never the credentials.
		f.debug_struct("Client")
			.field("url", &RedactedUrl::new(&self.url))
			.finish_non_exhaustive()
	}
}

#[derive(PartialEq, Eq)]
enum Kind {
	H264,
	H265,
	Aac(Option<Box<retina::codec::AudioParameters>>),
}

/// Match streams by SDP index since control URLs can change per connection.
/// Video parameter sets may arrive only in-band.
#[derive(PartialEq, Eq)]
struct Source {
	index: usize,
	kind: Kind,
	rate: u32,
}

enum Mode {
	Continuous,
	Probing,
	Watching(Demand),
}

enum Outcome {
	End(End),
	Idle(Demand),
}

struct Demand(Vec<moq_net::track::Demand>);

impl Demand {
	async fn until(&mut self, wanted: bool) -> Result<()> {
		kio::wait(|waiter| {
			let mut any = false;
			for track in &mut self.0 {
				// Drain the initial value and arm every track before testing the aggregate.
				while let Poll::Ready(change) = track.poll_wanted_changed(waiter) {
					change?;
				}
				any |= track.wanted();
			}
			if any == wanted {
				Poll::Ready(Ok(()))
			} else {
				Poll::Pending
			}
		})
		.await
	}

	async fn while_wanted<T>(&mut self, step: impl Future<Output = T>) -> Result<Option<T>> {
		match select(std::pin::pin!(self.until(false)), std::pin::pin!(step)).await {
			Either::Left((result, _)) => result.map(|()| None),
			Either::Right((value, _)) => Ok(Some(value)),
		}
	}
}

enum Track {
	Video(Box<Video>),
	Aac {
		import: Box<aac::Import>,
		/// Where the open group closes.
		join: moq_mux::container::Join,
	},
}

impl Track {
	fn demand(&self) -> moq_net::track::Demand {
		match self {
			Self::Video(video) => match video.as_ref() {
				Video::H264 { import, .. } => import.demand(),
				Video::H265 { import, .. } => import.demand(),
			},
			Self::Aac { import, .. } => import.demand(),
		}
	}

	fn pause(&mut self, started: bool) -> moq_mux::Result<()> {
		match self {
			Self::Video(video) => match video.as_mut() {
				Video::H264 { split, import } => {
					*split = h264::Split::new();
					if started {
						import.discontinuity()?;
					}
				}
				Video::H265 { split, import } => {
					*split = h265::Split::new();
					if started {
						import.discontinuity()?;
					}
				}
			},
			Self::Aac { import, join } => {
				join.reset();
				if started {
					import.discontinuity()?;
				}
			}
		}
		Ok(())
	}

	/// End the track cleanly. It leaves the broadcast with this handle.
	fn finish(self) -> moq_mux::Result<FinishedTrack> {
		match self {
			Self::Video(video) => match *video {
				Video::H264 { import, .. } => import.finish().map(FinishedTrack::H264),
				Video::H265 { import, .. } => import.finish().map(FinishedTrack::H265),
			},
			Self::Aac { import, .. } => import.finish().map(FinishedTrack::Aac),
		}
	}
}

enum Video {
	H264 { split: h264::Split, import: h264::Import },
	H265 { split: h265::Split, import: h265::Import },
}

impl Video {
	/// Split one whole access unit into frames, inserting `params` ahead of it.
	///
	/// Flushes, since retina hands over no partial access units.
	fn split(
		&mut self,
		data: &[u8],
		params: Option<&VideoParameters>,
		pts: moq_net::Timestamp,
	) -> moq_mux::Result<Vec<moq_mux::container::Frame>> {
		let mut prefix = Vec::new();
		if let Some(params) = params {
			let sets: &[&[u8]] = match params.codec_params() {
				VideoParametersCodec::H264 { sps, pps } => &[sps, pps],
				VideoParametersCodec::H265 { vps, sps, pps } => &[vps, sps, pps],
				_ => &[],
			};
			for set in sets {
				prefix.extend_from_slice(&[0, 0, 0, 1]);
				prefix.extend_from_slice(set);
			}
		}

		// The splitter parses a stream, so the parameter sets and the access unit can arrive apart.
		let (mut frames, more, flushed) = match self {
			Self::H264 { split, .. } => (split.decode(&prefix, pts)?, split.decode(data, pts)?, split.flush(pts)?),
			Self::H265 { split, .. } => (split.decode(&prefix, pts)?, split.decode(data, pts)?, split.flush(pts)?),
		};
		frames.extend(more);
		frames.extend(flushed);
		Ok(frames)
	}

	/// Drop any access unit the splitter holds, keeping its parameter sets.
	fn reset(&mut self) {
		match self {
			Self::H264 { split, .. } => split.reset(),
			Self::H265 { split, .. } => split.reset(),
		}
	}

	fn decode(&mut self, frames: Vec<moq_mux::container::Frame>) -> moq_mux::Result<()> {
		match self {
			Self::H264 { import, .. } => import.decode(frames),
			Self::H265 { import, .. } => import.decode(frames),
		}
	}
}

/// What survives a pause alongside the codec importer.
struct Resume {
	/// Passive, so it sees markers even after broadcast close without creating demand.
	reader: moq_net::track::Consumer,
	/// The probe keyframe's decoder parameters, including sets supplied in-band.
	parameters: Option<VideoParametersCodec>,
	/// A camera can replay its last GOP at PLAY. Wait for media past the idle marker.
	after: Option<u64>,
}

struct Stream {
	track: Track,
	resume: Option<Resume>,
	/// The previous frame received's timestamp, in the stream's clock units since the session
	/// start, and when it arrived.
	last: Option<(i64, kio::clock::Instant)>,
	/// Whether a keyframe has been published (video) or the session started (audio).
	started: bool,
	/// When a lost packet broke the video's reference chain, so it waits for a keyframe.
	held: Option<kio::clock::Instant>,
	/// Packet losses that forced a wait for a keyframe, across pauses.
	losses: Losses,
	/// The timestamp of the keyframe the video last started on. A picture displayed before it, such
	/// as an open-GOP CRA's leading picture, references what came before, so it never publishes.
	opened: Option<i64>,
	/// Whether retina's parameter sets still need inserting: until the splitter emits a keyframe
	/// carrying them, after which it re-inserts them ahead of every keyframe itself.
	fresh: bool,
	/// Where the stream's RTP time zero is on the wall clock.
	clock: StreamClock,
}

#[derive(Default)]
struct Losses {
	events: u64,
	packets: u64,
	warnings: WarnLimit,
}

impl Losses {
	fn record(&mut self, stream_id: usize, loss: u16, now: kio::clock::Instant) {
		self.events = self.events.saturating_add(1);
		self.packets = self.packets.saturating_add(u64::from(loss));
		if let Some(suppressed) = self.warnings.record(now) {
			tracing::warn!(
				stream_id,
				loss,
				loss_events = self.events,
				lost_packets = self.packets,
				suppressed,
				"RTP packets lost, waiting for the next keyframe"
			);
		}
	}
}

#[derive(Default)]
struct WarnLimit {
	last_emit: Option<kio::clock::Instant>,
	suppressed: u64,
}

impl WarnLimit {
	fn record(&mut self, now: kio::clock::Instant) -> Option<u64> {
		if self
			.last_emit
			.is_some_and(|last| now - last < std::time::Duration::from_secs(60))
		{
			self.suppressed = self.suppressed.saturating_add(1);
			return None;
		}
		self.last_emit = Some(now);
		Some(std::mem::take(&mut self.suppressed))
	}
}

/// Evidence for placing an RTP clock before publishing its first frame.
#[derive(Clone, Copy)]
struct Arrivals {
	/// Latest possible origin in Unix microseconds across all frames, including replay.
	bound: i128,
	highest_pts: i64,
	window_pts_us: i128,
	window_at: kio::clock::Instant,
	live: bool,
}

/// Where one stream's RTP time zero is on the wall clock, in Unix microseconds.
#[derive(Clone, Copy)]
enum StreamClock {
	/// Not placed yet.
	Unplaced {
		/// Where the camera's latest sender report puts it.
		report: Option<i128>,
		arrivals: Option<Arrivals>,
	},
	/// Placed, for good: moving it would step the stream's timestamps.
	Placed(i128),
}

impl Stream {
	fn new(track: Track, resume: Option<Resume>) -> Self {
		Self {
			track,
			resume,
			last: None,
			started: false,
			held: None,
			losses: Losses::default(),
			opened: None,
			fresh: true,
			clock: StreamClock::Unplaced {
				report: None,
				arrivals: None,
			},
		}
	}

	/// Whether a frame `elapsed` units of `rate` Hz in, which arrived at `received`, landed too far
	/// from the stream's previous frame: a camera resetting its RTP clock.
	fn jumped(&self, elapsed: i64, rate: u32, received: kio::clock::Instant) -> bool {
		let Some((last, arrived)) = self.last else {
			return false;
		};
		let delta = i128::from(elapsed) - i128::from(last);
		let slack = MAX_FORWARD + received.saturating_duration_since(arrived);
		let forward = slack.as_micros() as i128 * i128::from(rate) / 1_000_000;
		delta < -backward(rate) || delta > forward
	}

	/// Keep a sender report putting the stream's zero at `zero`, while it is not placed.
	fn report(&mut self, zero: i128) {
		if let StreamClock::Unplaced { report, .. } = &mut self.clock {
			*report = Some(zero);
		}
	}

	/// Note a frame `elapsed` units of `rate` Hz in, which arrived at `arrival`.
	fn arrived(&mut self, elapsed: i64, rate: u32, arrival: i128, received: kio::clock::Instant) {
		let StreamClock::Unplaced { arrivals, .. } = &mut self.clock else {
			return;
		};
		let pts = micros(elapsed, rate);
		let zero = arrival - pts;
		// Wall time bounds placement. Only monotonic time can measure playback pace.
		let bound = arrivals.map_or(zero, |a| a.bound.min(zero));
		if let Some(a) = arrivals {
			a.bound = bound;
			// B-frames arrive after their future reference. Only advancing PTS measures pace.
			if elapsed <= a.highest_pts {
				return;
			}
			a.highest_pts = elapsed;
			// Aggregated AAC frames share a packet arrival. Only the first measures pace.
			if matches!(self.track, Track::Aac { .. }) && self.last.is_some_and(|(_, at)| at == received) {
				return;
			}
			let duration = received.saturating_duration_since(a.window_at);
			if (pts - a.window_pts_us).abs_diff(duration.as_micros() as i128) <= SETTLE_JITTER.as_micros() {
				a.live = duration >= SETTLE_WINDOW;
				return;
			}
		}
		*arrivals = Some(Arrivals {
			bound,
			highest_pts: elapsed,
			window_pts_us: pts,
			window_at: received,
			live: false,
		});
	}

	/// Place the stream at its sender report, or at its arrivals when it has none or the report is
	/// far from them, returning its zero; `None` before its first frame.
	fn place(&mut self, stream_id: usize) -> Option<i128> {
		let (report, bound) = match self.clock {
			StreamClock::Placed(zero) => return Some(zero),
			StreamClock::Unplaced { report, arrivals } => (report, arrivals?.bound),
		};
		let zero = match report {
			Some(report) => {
				// The shortest any frame took from its capture to its arrival.
				let latency = bound - report;
				if usable(report, bound) {
					tracing::info!(
						stream_id,
						capture_latency_ms = latency as f64 / 1000.0,
						"stream placed at its sender report"
					);
					// A camera clock a little ahead puts capture after arrival: no frame is from the future.
					report.min(bound)
				} else {
					tracing::warn!(
						stream_id,
						latency_ms = latency as f64 / 1000.0,
						"sender report far from the frame's arrival, placing the stream at its arrival"
					);
					bound
				}
			}
			None => {
				tracing::info!(stream_id, "stream placed at its arrival, without a sender report");
				bound
			}
		};
		self.clock = StreamClock::Placed(zero);
		Some(zero)
	}
}

/// Whether a sender report putting a stream's zero at `report` agrees with its arrivals, which put
/// it no later than `bound`: within an encoder and network's latency of them.
fn usable(report: i128, bound: i128) -> bool {
	(-(MAX_CAPTURE_LEAD.as_micros() as i128)..=MAX_CAPTURE_LATENCY.as_micros() as i128).contains(&(bound - report))
}

/// The session's tracks, indexed by retina stream id.
struct Ingest {
	streams: Vec<Option<Stream>>,
	/// Whether the session carries video, so audio waits for its first keyframe.
	video: bool,
	/// Whether any video stream published its first keyframe.
	started: bool,
	/// Every stream's timestamp base, so the session shifts onto the catalog's clock by one offset.
	timebase: moq_mux::catalog::Timebase,
	catalog: moq_mux::catalog::Producer,
	/// Whether the session is placed on the catalog's clock yet.
	timing: Timing,
}

/// Where the session stands on the catalog's clock.
enum Timing {
	/// No RTSP session, so no held frames or catalog reservation.
	Idle,
	/// Not placed yet: holding the catalog, and the frames received meanwhile.
	Waiting(Box<Waiting>),
	/// Placed: the timebase's zero is `reference`, in Unix microseconds, [`LEAD`] before the
	/// earliest stream zero, so each stream's timestamps are its own moved by its zero's distance
	/// from it. Placed `at` that instant, which a stream's wait for its first keyframe counts from.
	Placed {
		reference: i128,
		catalog_zero: Option<i128>,
		at: kio::clock::Instant,
	},
}

struct Waiting {
	/// Withholds the catalog, so nothing fixes its clock before [`Timebase::place`].
	///
	/// [`Timebase::place`]: moq_mux::catalog::Timebase::place
	gate: moq_mux::catalog::Reserved,
	/// How long after the first held frame to wait for the sender reports: [`REPORT_INTERVAL`].
	wait: std::time::Duration,
	/// When the first frame was held, which the wait counts from.
	since: Option<kio::clock::Instant>,
	/// The frames to publish once placed, in order: each stream's from its latest keyframe, each
	/// with the video parameters its stream had then, since retina strips in-band parameter sets
	/// and a later frame may change the stream's.
	held: Vec<(CodecItem, Option<VideoParameters>)>,
	/// The payload and parameter set bytes `held` keeps.
	bytes: usize,
}

impl Timing {
	fn waiting(catalog: &moq_mux::catalog::Producer, wait: std::time::Duration) -> Self {
		Self::Waiting(Box::new(Waiting {
			gate: catalog.reserve(),
			wait,
			since: None,
			held: Vec::new(),
			bytes: 0,
		}))
	}

	/// When a report wait holding frames ends.
	fn due(&self) -> Option<kio::clock::Instant> {
		match self {
			Self::Waiting(waiting) => waiting.since.map(|since| since.saturating_add(waiting.wait)),
			Self::Idle | Self::Placed { .. } => None,
		}
	}
}

impl Waiting {
	/// Hold a frame of `stream_id`, keeping only what a decoder needs: a video stream from its
	/// latest random access point on, and audio from the first video held on in a session with
	/// video, since audio waits for the video's first keyframe.
	fn hold(&mut self, item: CodecItem, params: Option<VideoParameters>, video: bool) {
		if let Some((stream_id, ..)) = media(&item) {
			self.since.get_or_insert_with(kio::clock::now);
			// Only a picture whole at once replaces what is held: a gradual-refresh recovery point,
			// which retina calls no random access point, is whole only once its refresh completes.
			// A damaged keyframe publishes nothing, so it never evicts a clean group held before it.
			if matches!(&item, CodecItem::VideoFrame(frame) if frame.is_random_access_point() && frame.loss() == 0) {
				self.held
					.retain(|(held, _)| media(held).is_none_or(|(id, ..)| id != stream_id));
			}
		}
		self.held.push((item, params));
		if video {
			let first = self
				.held
				.iter()
				.position(|(held, _)| matches!(held, CodecItem::VideoFrame(_)))
				.unwrap_or(self.held.len());
			self.held.drain(..first);
		}
		self.bytes = self
			.held
			.iter()
			.map(|(held, params)| payload(held).len() + params.as_ref().map_or(0, |params| params.extra_data().len()))
			.sum();
	}
}

/// Seconds from the NTP epoch (1900) to the Unix one (1970).
const NTP_UNIX: i128 = 2_208_988_800;

/// An NTP timestamp (Q32.32 seconds since 1900) in Unix microseconds.
///
/// NTP seconds wrap in 2036. Values below 2^31 belong to the next era (RFC 4330 §3).
fn ntp_unix_micros(ntp: u64) -> i128 {
	let mut secs = i128::from(ntp >> 32);
	if secs < 1 << 31 {
		secs += 1 << 32;
	}
	(secs - NTP_UNIX) * 1_000_000 + ((i128::from(ntp & 0xFFFF_FFFF) * 1_000_000) >> 32)
}

/// Microseconds from the Unix epoch to `wall`, negative before it.
fn unix_micros(wall: kio::clock::Wall) -> i128 {
	let epoch = kio::clock::Wall::UNIX_EPOCH;
	wall.saturating_duration_since(epoch).as_micros() as i128
		- epoch.saturating_duration_since(wall).as_micros() as i128
}

/// `elapsed` units of a `rate` Hz clock in microseconds, rounded down.
fn micros(elapsed: i64, rate: u32) -> i128 {
	(i128::from(elapsed) * 1_000_000).div_euclid(i128::from(rate))
}

/// A sender report's stream, and where it puts the stream's zero, in Unix microseconds.
fn sender_report(rtcp: &retina::rtcp::ReceivedCompoundPacket) -> Option<(usize, i128)> {
	let at = rtcp.rtp_timestamp()?;
	let Some(Ok(Some(report))) = rtcp.pkts().next().map(|pkt| pkt.as_sender_report()) else {
		return None;
	};
	let ntp = report.ntp_timestamp().0;
	if ntp == 0 {
		return None;
	}
	let zero = ntp_unix_micros(ntp) - micros(at.elapsed(), at.clock_rate().get());
	Some((rtcp.stream_id(), zero))
}

/// The video parameters `item`'s stream has now.
fn parameters<'a>(streams: &'a [retina::client::Stream], item: &CodecItem) -> Option<&'a VideoParameters> {
	let CodecItem::VideoFrame(frame) = item else {
		return None;
	};
	match streams.get(frame.stream_id())?.parameters()? {
		ParametersRef::Video(params) => Some(params),
		_ => None,
	}
}

/// A media item's payload, empty for anything else.
fn payload(item: &CodecItem) -> &[u8] {
	match item {
		CodecItem::VideoFrame(frame) => frame.data(),
		CodecItem::AudioFrame(frame) => frame.data(),
		_ => &[],
	}
}

/// A media item's stream, RTP timestamp, and arrival.
fn media(item: &CodecItem) -> Option<(usize, retina::Timestamp, kio::clock::Instant)> {
	match item {
		CodecItem::VideoFrame(frame) => Some((
			frame.stream_id(),
			frame.timestamp(),
			kio::clock::Instant::from_std(frame.end_ctx().received()),
		)),
		CodecItem::AudioFrame(frame) => Some((
			frame.stream_id(),
			frame.timestamp(),
			kio::clock::Instant::from_std(frame.ctx().received()),
		)),
		_ => None,
	}
}

/// Dropping the [`Client::pull`] future stops the session: its tracks end cleanly, so a caller
/// restarting a broadcast never leaves subscribers with a dropped track. A failed pull
/// [aborts](Ingest::abort) them first.
impl Drop for Ingest {
	fn drop(&mut self) {
		if let Err(err) = self.finish() {
			tracing::warn!(%err, "failed to finish an RTSP track");
		}
	}
}

/// [`MAX_BACKWARD`] in units of a `rate` Hz clock.
fn backward(rate: u32) -> i128 {
	MAX_BACKWARD.as_micros() as i128 * i128::from(rate) / 1_000_000
}

/// A timestamp or decoder configuration no longer continues this broadcast.
struct Jump;

impl Ingest {
	fn new(
		client: &Client,
		tracks: &[Source],
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> Result<Self> {
		let reserved = catalog.reserve();
		let mut ingest = Ingest {
			streams: Vec::new(),
			video: tracks.iter().any(|track| !matches!(track.kind, Kind::Aac(_))),
			started: false,
			timebase: catalog.timebase(),
			catalog: catalog.clone(),
			timing: Timing::waiting(catalog, client.report_wait),
		};
		for source in tracks {
			let index = source.index;
			let (suffix, priority) = match source.kind {
				Kind::H264 => (".avc3", hang::catalog::PRIORITY.video),
				Kind::H265 => (".hev1", hang::catalog::PRIORITY.video),
				Kind::Aac(_) => (".aac", hang::catalog::PRIORITY.audio),
			};
			let track = broadcast.unique_track(suffix, catalog.track_info(priority));
			let resume = client.on_demand.then(|| Resume {
				reader: track.consume(),
				parameters: None,
				after: None,
			});
			let track = match &source.kind {
				Kind::H264 => Track::Video(Box::new(Video::H264 {
					split: h264::Split::new(),
					import: h264::Import::new(track, reserved.clone(), Default::default())?,
				})),
				Kind::H265 => Track::Video(Box::new(Video::H265 {
					split: h265::Split::new(),
					import: h265::Import::new(track, reserved.clone(), Default::default())?,
				})),
				Kind::Aac(audio) => {
					let Some(params) = audio else {
						return Err(Error::Rtsp("AAC stream without an AudioSpecificConfig".to_string()));
					};
					let config = aac::config(params.extra_data())?;
					Track::Aac {
						import: Box::new(aac::Import::new(track, reserved.clone(), config)?),
						join: moq_mux::container::Join::default(),
					}
				}
			};
			ingest.streams.resize_with(index, || None);
			ingest.streams.push(Some(Stream::new(track, resume)));
		}
		Ok(ingest)
	}

	fn probed(&self) -> bool {
		matches!(self.timing, Timing::Placed { .. })
			&& self
				.streams
				.iter()
				.flatten()
				.all(|stream| stream.started || matches!(stream.track, Track::Aac { .. }))
	}

	fn pause(&mut self) -> Result<()> {
		self.timing = Timing::Idle;
		self.started = false;
		for slot in &mut self.streams {
			let Some(stream) = slot else { continue };
			stream.track.pause(stream.started)?;
			if stream.started
				&& let Some(resume) = &mut stream.resume
				&& let Poll::Ready(Some(position)) = resume.reader.poll_largest(&kio::Waiter::noop())
			{
				resume.after = Some(position.group);
			}
			*slot = slot.take().map(|old| Stream {
				losses: old.losses,
				..Stream::new(old.track, old.resume)
			});
		}
		Ok(())
	}

	/// Publish one depacketized item, or report that the timeline jumped. Until the session is
	/// placed on the catalog's clock, items are held, then published in order.
	fn push(&mut self, item: CodecItem, streams: &[retina::client::Stream]) -> Result<Option<Jump>> {
		// A stream whose first frame comes after the session is placed is placed then, on these.
		match &item {
			CodecItem::Rtcp(rtcp) => {
				if let Some((stream_id, zero)) = sender_report(rtcp)
					&& let Some(stream) = self.streams.get_mut(stream_id).and_then(Option::as_mut)
				{
					stream.report(zero);
				}
			}
			item => {
				if let Some((stream_id, timestamp, received)) = media(item)
					&& let Some(stream) = self.streams.get_mut(stream_id).and_then(Option::as_mut)
				{
					let (elapsed, rate) = (timestamp.elapsed(), timestamp.clock_rate().get());
					// Checked as each frame arrives, held or not, so a reset during a report wait
					// neither evicts what was held nor moves the stream's placement.
					if stream.jumped(elapsed, rate, received) {
						// What came before the jump still publishes.
						self.expire(true)?;
						return Ok(Some(Jump));
					}
					if matches!(stream.clock, StreamClock::Unplaced { .. }) {
						let now = kio::clock::now();
						let arrival = unix_micros(kio::clock::wall())
							- now.saturating_duration_since(received).as_micros() as i128;
						stream.arrived(elapsed, rate, arrival, received);
					}
					stream.last = Some((elapsed, received));
				}
			}
		}

		let Timing::Waiting(waiting) = &mut self.timing else {
			let params = parameters(streams, &item);
			return self.publish(item, params);
		};
		if media(&item).is_some_and(|(stream_id, ..)| self.streams.get(stream_id).is_some_and(Option::is_some)) {
			let params = parameters(streams, &item).cloned();
			waiting.hold(item, params, self.video);
		}
		// Checked here too, not only when the pull loop wakes for it: a timeout polls the session
		// first, so frames that keep arriving ready would hold that wake off.
		self.expire(false)
	}

	/// Even a plausible report may be a fast camera replaying old frames. Wait for
	/// every stream to advance at live pace before trusting its arrival bound.
	fn ready(&self, ending: bool) -> bool {
		let Timing::Waiting(waiting) = &self.timing else {
			return false;
		};
		let Some(since) = waiting.since else {
			return false;
		};
		ending
			|| waiting.held.len() >= MAX_HELD
			|| waiting.bytes >= MAX_HELD_BYTES
			|| kio::clock::now() >= since.saturating_add(waiting.wait)
			|| self.streams.iter().flatten().all(|s| {
				matches!(s.clock,
					StreamClock::Unplaced { report: Some(report), arrivals: Some(Arrivals { bound, live: true, .. }) } if usable(report, bound)
				)
			})
	}

	/// Retain the camera's relative offsets even if its wall clock is wrong. The
	/// smallest arrival minus capture across the group bounds one common correction.
	fn align(&mut self) {
		let mapping = |s: &Stream| match s.clock {
			StreamClock::Unplaced {
				report: Some(origin),
				arrivals: Some(a),
			} => Some((origin, a.bound - origin)),
			_ => None,
		};
		let mut latencies = self
			.streams
			.iter()
			.flatten()
			.filter_map(mapping)
			.map(|(_, latency)| latency);
		let mut reports = latencies.clone();
		let Some(first) = reports.next() else { return };
		let Some(rest) = reports.min() else { return };
		let bound = first.min(rest);
		// A common wall-clock error preserves relative times. Incompatible
		// latencies mean the reports cannot describe the same sender clock.
		if latencies.any(|latency| latency - bound > MAX_CAPTURE_LATENCY.as_micros() as i128) {
			return;
		}
		let shift = if usable(0, bound) { bound.min(0) } else { bound };
		for stream in self.streams.iter_mut().flatten() {
			if let Some((origin, _)) = mapping(stream) {
				stream.clock = StreamClock::Placed(origin + shift);
			}
		}
	}

	/// Place a session still waiting once its report wait is over, or once it ends, and publish
	/// what it held. The pull loop wakes for the first.
	fn expire(&mut self, ending: bool) -> Result<Option<Jump>> {
		if !self.ready(ending) {
			return Ok(None);
		}
		self.align();
		let reference = self
			.streams
			.iter_mut()
			.enumerate()
			.filter_map(|(stream_id, stream)| stream.as_mut()?.place(stream_id))
			.min()
			.expect("a held frame bounds its stream")
			- LEAD.as_micros() as i128;

		// A host whose wall clock is unset has no wall to place on: the timebase then anchors on the
		// first frame's arrival, as any importer's does.
		let catalog_zero = if kio::clock::wall() >= moq_net::clock::EPOCH {
			let wall = u64::try_from(reference)
				.ok()
				.and_then(|micros| kio::clock::Wall::UNIX_EPOCH.checked_add(std::time::Duration::from_micros(micros)))
				.ok_or_else(|| Error::Rtsp(format!("the session starts before 1970, at {reference} µs")))?;
			self.timebase.place(moq_net::Timestamp::ZERO, wall)?;
			Some(unix_micros(self.catalog.clock().wall_clock(moq_net::Timestamp::ZERO)?))
		} else {
			None
		};

		// The session is placed: the catalog may go out.
		let Timing::Waiting(waiting) = std::mem::replace(
			&mut self.timing,
			Timing::Placed {
				reference,
				catalog_zero,
				at: kio::clock::now(),
			},
		) else {
			unreachable!("only a waiting session is released");
		};
		let Waiting { gate, held, .. } = *waiting;
		drop(gate);
		for (item, params) in held {
			if let Some(jump) = self.publish(item, params.as_ref())? {
				return Ok(Some(jump));
			}
		}
		Ok(None)
	}

	/// Publish one depacketized item under its stream's video `params`.
	fn publish(&mut self, item: CodecItem, params: Option<&VideoParameters>) -> Result<Option<Jump>> {
		// An audio frame's length in clock units, so the frame that fills a group closes it.
		let (stream_id, timestamp, data, changed, loss, length) = match &item {
			CodecItem::VideoFrame(frame) => (
				frame.stream_id(),
				frame.timestamp(),
				frame.data(),
				frame.has_new_parameters(),
				frame.loss(),
				None,
			),
			CodecItem::AudioFrame(frame) => (
				frame.stream_id(),
				frame.timestamp(),
				frame.data(),
				false,
				// AAC packets decode alone, and the decoder conceals a lost one.
				0,
				Some(frame.frame_length().get()),
			),
			_ => return Ok(None),
		};
		let Timing::Placed {
			reference,
			catalog_zero,
			..
		} = self.timing
		else {
			unreachable!("frames publish once the session is placed");
		};
		let Some(stream) = self.streams.get_mut(stream_id).and_then(Option::as_mut) else {
			return Ok(None);
		};

		// Even a picture before catalog zero may update the next keyframe's parameters.
		stream.fresh |= changed;
		let elapsed = timestamp.elapsed();
		let rate = timestamp.clock_rate().get();
		// A stream whose first frame came after the session was placed is placed on that frame.
		let zero = stream.place(stream_id).expect("an arrived frame bounds its stream");
		let offset = ((zero - reference) * i128::from(rate)).div_euclid(1_000_000);
		let Ok(units) = u64::try_from(i128::from(elapsed) + offset) else {
			// Captured more than [`LEAD`] before the session's start, such as a replay from long
			// before PLAY: the timebase has no time for it, so drop it.
			return Ok(None);
		};
		// A fixed catalog can start after this session's zero. Test the signed shift
		// in whole ticks before asking Timebase to represent it as an unsigned timestamp.
		if let Some(origin) = catalog_zero
			&& i128::from(units) + ((reference - origin) * i128::from(rate)).div_euclid(1_000_000) < 0
		{
			return Ok(None);
		}
		let pts = moq_net::Timestamp::from_scale(units, u64::from(rate)).map_err(moq_mux::Error::from)?;
		let pts = self.timebase.shift(pts)?;
		if let Some(after) = stream.resume.as_ref().and_then(|resume| resume.after)
			&& pts
				.convert(hang::container::TIMESCALE)
				.map_err(moq_mux::Error::from)?
				.value() <= after
		{
			return Ok(None);
		}

		match &mut stream.track {
			Track::Video(video) => {
				if stream.opened.is_some_and(|opened| elapsed < opened) {
					return Ok(None);
				}
				if loss > 0 {
					// The pictures after a lost packet reference what it carried, so hold the
					// video until the next keyframe rather than publish a broken chain. This
					// access unit is damaged too, even when it is a keyframe, so drop it.
					if stream.started && stream.held.is_none() {
						let now = kio::clock::now();
						stream.losses.record(stream_id, loss, now);
						stream.held = Some(now);
					}
					video.reset();
					return Ok(None);
				}
				let frames = video.split(data, params.filter(|_| stream.fresh), pts)?;
				let keyframe = frames.iter().any(|frame| frame.keyframe);
				// SDP can be stale until the first IDR overrides it. Compare the actual
				// parameter sets at a clean random access point, including held frames.
				if keyframe
					&& stream.fresh && let Some(resume) = &mut stream.resume
				{
					let Some(sets) = params.map(VideoParameters::codec_params) else {
						return Ok(None);
					};
					if resume.parameters.get_or_insert_with(|| sets.clone()) != sets {
						return Ok(Some(Jump));
					}
				}
				stream.fresh &= !keyframe;
				if !stream.started || stream.held.is_some() {
					// Publish nothing before a keyframe, by the splitter's reckoning (an IDR, an
					// H.264 recovery point, or any H.265 IRAP picture).
					if !frames.first().is_some_and(|frame| frame.keyframe) {
						return Ok(None);
					}
					stream.started = true;
					stream.held = None;
					stream.opened = Some(elapsed);
					self.started = true;
				}
				video.decode(frames)?;
			}
			Track::Aac { import, join } => {
				if !stream.started {
					// Audio waits for the first keyframe too.
					if self.video && !self.started {
						return Ok(None);
					}
					stream.started = true;
				}
				import.decode(data, Some(pts))?;
				// Each packet forwards as it is written; its group closes once it carries a join.
				let length = moq_net::Timestamp::from_scale(length.map_or(0, u64::from), u64::from(rate));
				let end = length
					.and_then(|length| pts.checked_add(length))
					.map_err(moq_mux::Error::from)?;
				if let Some(end) = join.fill(pts, end) {
					import.cut(Some(end))?;
				}
			}
		}
		Ok(None)
	}

	/// When the first video stream still owed a keyframe gives up: its first since the session
	/// was placed (or since `playing`, while nothing is held), or its next since a loss held it.
	fn keyframe_deadline(
		&self,
		playing: kio::clock::Instant,
		timeout: std::time::Duration,
	) -> Option<kio::clock::Instant> {
		// Frames held for sender reports publish when the wait ends, on its own clock, so no
		// keyframe is owed before then.
		let first = match &self.timing {
			Timing::Waiting(waiting) if waiting.since.is_some() => return None,
			Timing::Idle => return None,
			Timing::Waiting(_) => playing,
			Timing::Placed { at, .. } => *at,
		};
		self.streams
			.iter()
			.flatten()
			.filter(|stream| matches!(stream.track, Track::Video(_)))
			.filter_map(|stream| match stream.held {
				Some(held) => Some(held),
				None if !stream.started => Some(first),
				None => None,
			})
			.map(|since| since.saturating_add(timeout))
			.min()
	}

	/// Drop every track unfinished, aborting it for its readers.
	fn abort(&mut self) {
		self.streams.clear();
	}

	/// Flush every track and end it cleanly, reporting the first failure.
	fn finish(&mut self) -> Result<Finished> {
		let mut result = Ok(());
		let mut tracks = Vec::new();
		for stream in self.streams.drain(..).flatten() {
			match stream.track.finish() {
				Ok(track) => tracks.push(track),
				Err(err) => result = Err(Error::from(err)),
			}
		}
		result.map(|()| Finished { tracks })
	}
}

#[cfg(any(test, feature = "_fuzz"))]
pub(crate) mod fuzz;

#[cfg(test)]
mod test;
