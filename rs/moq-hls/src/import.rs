//! HLS import: pull an HLS master/media playlist and publish it into MoQ.
//!
//! Watches an HLS master or media playlist, downloads each fMP4 segment as it
//! appears, and feeds it through moq-mux's fMP4 importer (which publishes a
//! `hang` broadcast + catalog). Classic HLS only for now (no LL-HLS partial
//! segments on the import side).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use moq_mux::catalog::Producer as CatalogProducer;
use moq_mux::container::fmp4::Import as Fmp4;
use moq_mux::select;
use rand::RngExt;
use reqwest::Client;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tracing::{debug, info, warn};
use url::Url;

use crate::error::redact;
use crate::{Error, Result, SequenceKind};

mod playlist;
use playlist::{Audio, ByteRange, Map, Master, Media, Resolution, Segment, Variant};

/// Per-request timeout for the default HTTP client (playlist + segment fetches).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Backoff bounds for retrying a failed import step, so a transient upstream error (a 503, a
/// dropped connection) doesn't tear down the whole import.
///
/// The budget is short on purpose: a failure that clears within it was transient, and one that
/// doesn't is an outage the caller should hear about rather than one the import papers over while
/// publishing nothing. No error is classified; the budget is the filter.
const STEP_RETRY_MIN: Duration = Duration::from_secs(1);
const STEP_RETRY_MAX: Duration = Duration::from_secs(5);
const STEP_RETRY_BUDGET: Duration = Duration::from_secs(10);

/// How far back from the live edge to start when (re-)anchoring to a playlist window.
///
/// A live window is commonly 30s or more of media. Starting at its oldest segment would
/// publish that much stale media before reaching live, so join a few segments back
/// instead: enough to prime a player's buffer, without the lag.
const ANCHOR_SEGMENTS: usize = 3;

/// How many consecutive failed steps retire a rendition (see [`TrackState::evict`]).
///
/// Enough to ride out a transient fetch error or a stale playlist, short enough that a
/// genuinely dead variant leaves the catalog within a few seconds.
const MAX_RENDITION_FAILURES: usize = 3;

/// The largest playlist held, since its tags apply across the whole of it.
///
/// A live playlist lists its whole window, and an `EVENT` playlist every segment since it began:
/// a day of 2 s segments with long signed URIs is about 15 MiB.
const MAX_PLAYLIST_BYTES: usize = 16 * 1024 * 1024;

/// The largest init segment held, since one is fetched whole before it replaces a generation.
///
/// Room for the largest `moov` the fMP4 importer accepts (2 MiB) beside an `ftyp` and any
/// boxes it skips. Real init segments are a few kilobytes.
const MAX_INIT_BYTES: usize = 4 * 1024 * 1024;

/// How much of a local file one read takes.
const FILE_CHUNK_BYTES: usize = 64 * 1024;

/// Configuration for the HLS import loop.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// The master or media playlist URL to import. Local files use a `file://` URL.
	/// Every resource and redirect hop must share its scheme, host, and port.
	pub playlist: Url,

	/// Republish each fMP4 fragment whole as CMAF instead of splitting it into one Legacy frame per
	/// sample. See [`fmp4::Import::with_cmaf`](moq_mux::container::fmp4::Import::with_cmaf).
	pub cmaf: bool,
}

// The playlist URL may carry credentials in its userinfo or a signed query.
impl std::fmt::Debug for Config {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Config")
			.field("playlist", &crate::error::redact(&self.playlist).as_str())
			.field("cmaf", &self.cmaf)
			.finish()
	}
}

impl Config {
	/// Create an import configuration for `playlist`.
	pub fn new(playlist: Url) -> Self {
		Self { playlist, cmaf: false }
	}
}

/// Result of a single import step.
struct StepOutcome {
	/// Number of media segments written during this step.
	wrote_segments: usize,
	/// Target segment duration (in seconds) from the playlist, if known.
	target_duration: Option<u64>,
	/// Renditions that ingested without error, however many segments each wrote.
	///
	/// A live playlist with no new segments yet still counts: that's a healthy rendition with
	/// nothing to add this pass, not a failure. Counting segments instead would read a quiet
	/// playlist as a dead one.
	ok: usize,
	/// A rendition failure from this step, if any.
	///
	/// [`OnFailure::Warn`] keeps the other renditions going after one fails, so a step can report
	/// `Ok` having imported nothing at all. The loop needs to tell that apart from a quiet playlist
	/// with no new segments, or it treats a permanently broken source as steady progress.
	///
	/// When several renditions fail, this is the one whose failure another pass could still clear,
	/// so a single permanently-dead variant doesn't end an import the others could still serve.
	failed: Option<Failure>,
	/// Every rendition's playlist carries `EXT-X-ENDLIST` and its last segment is imported.
	ended: bool,
}

/// What a failure means for the import, decided where it happens so the loop never reads the error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
	/// Refused input or media, which ends the whole import: no later pass accepts it, and no
	/// sibling rendition covers for it.
	Fatal,
	/// The origin's final answer for one resource. Another rendition can still carry the import,
	/// but no later pass changes it.
	Settled,
	/// Another pass may clear it, within the backoff budget.
	Retry,
}

/// An import error with what it means for the import.
///
/// Any plain error converts through `?` and may be retried unless the origin's status settles it.
/// Only [`Failure::fatal`] ends the import for every rendition, so code that can refuse input
/// returns this type, never the bare error.
#[derive(Debug)]
struct Failure {
	error: Error,
	outcome: Outcome,
}

type Attempt<T> = std::result::Result<T, Failure>;

impl Failure {
	fn fatal(error: Error) -> Self {
		Self {
			error,
			outcome: Outcome::Fatal,
		}
	}

	/// Media the importer refused, which it would refuse on every later pass too.
	fn decode(rendition: &str, source: moq_mux::Error) -> Self {
		Self::fatal(Error::Decode {
			rendition: rendition.to_string(),
			source,
		})
	}

	fn into_error(self) -> Error {
		self.error
	}
}

impl<E: Into<Error>> From<E> for Failure {
	/// A response that arrived is the server's answer, and only a narrow set of statuses invites
	/// another attempt: request timeout, rate limit, and the gateway/overload statuses. Every other
	/// status, `404` and `403` included, is settled. A failure with no answer at all is left to the
	/// backoff budget.
	fn from(error: E) -> Self {
		let error = error.into();
		let outcome = match error.status() {
			None | Some(408 | 429 | 502 | 503 | 504) => Outcome::Retry,
			Some(_) => Outcome::Settled,
		};
		Self { error, outcome }
	}
}

/// What a step does when a rendition fails.
#[derive(Clone, Copy)]
enum OnFailure {
	/// Fail the whole step. Used at startup, where a rendition that can't be imported
	/// means a broken import, and reporting it beats signalling readiness for nothing.
	Fail,
	/// Log it and keep the other renditions going. Used by the steady-state loop, where a
	/// transient upstream error must not tear the import down.
	Warn,
}

/// A resource to fetch: a URL, optionally narrowed to a resolved byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Resource {
	url: Url,
	range: Option<ResolvedRange>,
}

/// An HLS byte range with its offset resolved (HLS allows omitting it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolvedRange {
	start: u64,
	length: u64,
}

/// Tracks the end of the previous range so an offset-less `EXT-X-BYTERANGE` can chain
/// onto it, as HLS requires.
#[derive(Clone, Debug, Default)]
struct RangeCursor {
	previous: Option<(Url, u64)>,
}

impl RangeCursor {
	fn resolve(&mut self, url: Url, range: Option<ByteRange>) -> Result<Resource> {
		let Some(range) = range else {
			self.previous = None;
			return Ok(Resource { url, range: None });
		};

		let start = match range.offset {
			Some(offset) => offset,
			None => self
				.previous
				.as_ref()
				.filter(|(previous_url, _)| previous_url == &url)
				.map(|(_, end)| *end)
				.ok_or_else(|| Error::MissingByteRangeOffset { url: redact(&url) })?,
		};
		let end = start
			.checked_add(range.length)
			.filter(|_| range.length > 0)
			.ok_or_else(|| Error::InvalidByteRange {
				url: redact(&url),
				start,
				length: range.length,
			})?;

		self.previous = Some((url.clone(), end));
		Ok(Resource {
			url,
			range: Some(ResolvedRange {
				start,
				length: range.length,
			}),
		})
	}
}

fn resolve_map(url: Url, range: Option<ByteRange>) -> Result<Resource> {
	// EXT-X-MAP ranges require explicit offsets; they do not chain like media ranges.
	RangeCursor::default().resolve(url, range)
}

/// Whether `url` shares `entry`'s scheme, host, and port.
///
/// `file:` URLs have opaque origins in [`Url::origin`], so compare the parts directly.
fn same_origin(entry: &Url, url: &Url) -> bool {
	entry.scheme() == url.scheme()
		&& entry.host() == url.host()
		&& entry.port_or_known_default() == url.port_or_known_default()
}

/// Fetches playlists and segments over HTTP or from the filesystem, applying HLS byte
/// ranges (and validating that the server honored them).
struct Fetcher {
	/// `None` for a `file` playlist: every fetch stays on its scheme, so it never needs one, nor
	/// the system trust roots building one loads.
	client: Option<Client>,
	/// The caller's playlist URL. A playlist is untrusted, so every fetch stays on its origin.
	entry: Url,
}

impl Fetcher {
	fn new(config: &Config) -> Result<Self> {
		let entry = config.playlist.clone();
		if !matches!(entry.scheme(), "file" | "http" | "https") {
			return Err(Error::ResourceRefused);
		}

		if entry.scheme() == "file" {
			return Ok(Self { client: None, entry });
		}

		// An intermediate hop is already a request to its origin, so check each one before
		// following it. A stopped hop reaches `fetch` as a redirect response, refused there.
		let origin = entry.clone();
		let follow = reqwest::redirect::Policy::default();
		let redirect = reqwest::redirect::Policy::custom(move |attempt| {
			if same_origin(&origin, attempt.url()) {
				follow.redirect(attempt)
			} else {
				attempt.stop()
			}
		});

		// reqwest reads rustls's process default and panics without one, so install rind's
		// unless the host already chose a provider.
		moq_crypto::provider::install_default();

		let client = Client::builder()
			.user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
			// Bound playlist/segment fetches so a stuck request can't wedge `run()`.
			.timeout(REQUEST_TIMEOUT)
			.redirect(redirect)
			.build()
			.map_err(crate::Error::http)?;
		Ok(Self {
			client: Some(client),
			entry,
		})
	}

	/// Fetch a playlist, with the URL its relative URIs resolve against: where any redirects ended.
	async fn playlist(&self, url: Url) -> Attempt<(Bytes, Url)> {
		let body = self.open(&Resource { url, range: None }).await?;
		let served = body.url.clone();
		Ok((body.hold(MAX_PLAYLIST_BYTES).await?, served))
	}

	/// Open `resource` for reading a chunk at a time, refusing it if an HTTP origin answered
	/// with anything but its content.
	async fn open(&self, resource: &Resource) -> Attempt<Body> {
		let url = &resource.url;
		if !same_origin(&self.entry, url) {
			return Err(Failure::fatal(Error::ResourceRefused));
		}
		// Same origin, so a file URL exactly when the entry is one.
		let Some(client) = &self.client else {
			let path = url.to_file_path().map_err(|_| Error::InvalidFileUrl)?;
			#[cfg(any(test, feature = "_fuzz"))]
			if !fuzz::readable(&path) {
				return Err(Failure::fatal(Error::ResourceRefused));
			}
			let mut file = tokio::fs::File::open(&path).await?;
			let source = match resource.range {
				Some(range) => {
					file.seek(SeekFrom::Start(range.start)).await?;
					Source::File(file.take(range.length))
				}
				None => Source::File(file.take(u64::MAX)),
			};
			return Ok(Body::new(url.clone(), resource.range, source));
		};
		let response = Self::request(client, resource)
			.send()
			.await
			.map_err(crate::Error::http)?;
		if response.status().is_redirection() {
			return Err(Failure::fatal(Error::ResourceRefused));
		}
		let response = response.error_for_status().map_err(crate::Error::http)?;
		if let Some(range) = resource.range {
			// An origin that ignores `Range` sends the whole resource, which would cost every
			// earlier byte of the file for each segment.
			if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
				return Err(Error::ByteRangeIgnored {
					url: redact(url),
					status: response.status().as_u16(),
				}
				.into());
			}
			Self::validate_content_range(url, range, response.headers())?;
		}
		Ok(Body::new(
			response.url().clone(),
			resource.range,
			Source::Http(response),
		))
	}

	fn request(client: &Client, resource: &Resource) -> reqwest::RequestBuilder {
		let mut request = client.get(resource.url.clone());
		if let Some(range) = resource.range {
			let end = range.start + range.length - 1;
			request = request.header(reqwest::header::RANGE, format!("bytes={}-{}", range.start, end));
		}
		request
	}

	fn validate_content_range(url: &Url, range: ResolvedRange, headers: &reqwest::header::HeaderMap) -> Result<()> {
		let end = range.start + range.length - 1;
		let actual = headers
			.get(reqwest::header::CONTENT_RANGE)
			.and_then(|value| value.to_str().ok())
			.unwrap_or("<missing>");
		let bounds = actual
			.split_once(' ')
			.filter(|(unit, _)| unit.eq_ignore_ascii_case("bytes"))
			.and_then(|(_, value)| value.split_once('/'))
			.and_then(|(bounds, _)| bounds.split_once('-'))
			.and_then(|(start, end)| Some((start.parse().ok()?, end.parse().ok()?)));
		if bounds != Some((range.start, end)) {
			return Err(Error::ByteRangeResponseMismatch {
				url: redact(url),
				start: range.start,
				end,
			});
		}
		Ok(())
	}
}

/// Where a [`Body`] reads from.
enum Source {
	Http(reqwest::Response),
	/// A local file, limited to its byte range if it has one.
	File(tokio::io::Take<tokio::fs::File>),
}

/// A fetched resource's body, read as it arrives so nothing holds more of it than it needs.
struct Body {
	/// The URL that served the body, after any redirects.
	url: Url,
	/// The byte range requested, which the body must fill exactly.
	range: Option<ResolvedRange>,
	source: Source,
	/// Bytes read so far.
	read: usize,
}

impl Body {
	fn new(url: Url, range: Option<ResolvedRange>, source: Source) -> Self {
		Self {
			url,
			range,
			source,
			read: 0,
		}
	}

	/// The next chunk of the body, or `None` once it has ended with every byte its range asked for.
	async fn chunk(&mut self) -> Result<Option<Bytes>> {
		let chunk = match &mut self.source {
			Source::Http(response) => response.chunk().await.map_err(crate::Error::http)?,
			Source::File(file) => {
				let mut chunk = BytesMut::with_capacity(FILE_CHUNK_BYTES);
				file.read_buf(&mut chunk).await?;
				Some(chunk.freeze()).filter(|chunk| !chunk.is_empty())
			}
		};
		let read = self.read + chunk.as_ref().map_or(0, Bytes::len);
		if let Some(range) = self.range {
			let length = u64::try_from(read).unwrap_or(u64::MAX);
			// An overrun fails as it arrives, and a short body once it ends.
			if length > range.length || (chunk.is_none() && length != range.length) {
				return Err(Error::ByteRangeLengthMismatch {
					url: redact(&self.url),
					expected: range.length,
					actual: read,
				});
			}
		}
		self.read = read;
		Ok(chunk)
	}

	/// Read the whole body, refusing it once it passes `limit` bytes.
	async fn hold(mut self, limit: usize) -> Result<Bytes> {
		let mut body = BytesMut::new();
		while let Some(chunk) = self.chunk().await? {
			if body.len() + chunk.len() > limit {
				return Err(Error::ResourceTooLarge {
					url: redact(&self.url),
					limit,
				});
			}
			body.extend_from_slice(&chunk);
		}
		Ok(body.freeze())
	}
}

/// The publish side every rendition writes into: one broadcast and its shared catalog.
#[derive(Clone)]
struct Sink {
	broadcast: moq_net::broadcast::Producer,
	catalog: CatalogProducer,
	/// The playlist's one timestamp base. Every rendition, and every importer replacing one on a
	/// new `EXT-X-MAP`, shifts by its offset: separate offsets would shift each by its own first
	/// fragment's arrival.
	timebase: moq_mux::catalog::Timebase,
	/// Republish fragments whole rather than unwrapping their samples.
	cmaf: bool,
}

impl Sink {
	fn new(broadcast: moq_net::broadcast::Producer, catalog: CatalogProducer, cmaf: bool) -> Self {
		let timebase = catalog.timebase();
		Self {
			broadcast,
			catalog,
			timebase,
			cmaf,
		}
	}

	/// Mint an fMP4 importer that publishes only the roles in `select`.
	fn importer(&self, select: &select::Broadcast) -> Fmp4 {
		// A reservation (not a bare clone) so this init's tracks publish together.
		// The pass holds a separate reservation across every rendition; this one
		// only covers the tracks this init segment declares.
		Fmp4::new(self.broadcast.clone(), self.catalog.reserve())
			.with_timebase(self.timebase.clone())
			.with_select(select.clone())
			.with_cmaf(self.cmaf)
	}
}

/// One HLS rendition being imported: its playlist cursor plus the fMP4 importer that
/// publishes it. The importer lives here (rather than on [`Import`]) so a rendition owns
/// everything it needs to make progress.
struct TrackState {
	/// Human-readable name for logs, e.g. `video[0]` or `audio[0]`.
	label: String,
	playlist: Url,
	/// Which roles this playlist's importer publishes (a muxed variant alongside a
	/// separate audio rendition publishes video only).
	select: select::Broadcast,
	// Keep the playlist metadata across init segment changes.
	audio_lang: Option<String>,
	audio_label: Option<String>,
	audio_preference: i32,
	sink: Sink,
	/// The current init segment's importer, minted by [`Self::ensure_map`].
	generation: Option<Generation>,
	/// The last generation's tracks once its playlist ended or [`Import::finish`] ended them, kept
	/// servable while held.
	finished: Option<moq_mux::container::fmp4::Finished>,
	/// Tracks a finished generation failed on their own, by name; see [`Finished::failed`]. A live
	/// import may retire generations forever, so only the first retired one with failures is kept.
	failed: Vec<String>,
	next_sequence: Option<u64>,
	media_range: RangeCursor,
	/// Consecutive failed ingest attempts, reset by any successful one. See
	/// [`MAX_RENDITION_FAILURES`].
	failures: usize,
	/// The playlist carries `EXT-X-ENDLIST` and its last segment is imported: nothing follows.
	ended: bool,
	/// This track has joined the playlist while it was live. Unlike `next_sequence`, eviction
	/// does not forget it, so a playlist that ends while the rendition recovers still finishes.
	followed: bool,
}

/// One init segment's importer, and where it reached on the media timeline.
struct Generation {
	/// The `EXT-X-MAP` resource the importer was initialized from.
	map: Resource,
	importer: Fmp4,
	/// The discontinuity sequence of the last segment imported, `None` before the first.
	discontinuity: Option<u64>,
}

impl TrackState {
	fn new(label: String, playlist: Url, select: select::Broadcast, sink: Sink) -> Self {
		Self {
			label,
			playlist,
			select,
			audio_lang: None,
			audio_label: None,
			audio_preference: 0,
			sink,
			generation: None,
			finished: None,
			failed: Vec::new(),
			next_sequence: None,
			media_range: RangeCursor::default(),
			failures: 0,
			ended: false,
			followed: false,
		}
	}

	fn set_audio(&mut self, entry: Audio) {
		self.audio_lang = entry
			.language
			.filter(|lang| !lang.trim().is_empty())
			.map(str::to_string);
		self.audio_label = (!entry.name.trim().is_empty()).then(|| entry.name.to_string());
		self.audio_preference = i32::from(entry.default);
	}

	/// Give up on this rendition's current importer generation after repeated failures.
	///
	/// Dropping the importer drops its tracks unfinished and retires their catalog entries and HLS
	/// records, so players stop selecting a rendition that no longer advances; a later successful
	/// step rebuilds it from the init segment.
	fn evict(&mut self) {
		self.generation = None;
		self.reanchor();
	}

	/// Fetch this track's current media playlist and consume any fresh segments,
	/// recording the playlist's target duration if not already known.
	async fn ingest(&mut self, fetcher: &Fetcher, target_duration: &mut Option<u64>) -> Attempt<usize> {
		// Reloads request the listed URL, so a redirect that moves is followed anew each time.
		let (body, base) = fetcher.playlist(self.playlist.clone()).await?;
		let playlist = Media::parse(&body)?;
		let end = sequence_end(&playlist)?;
		if target_duration.is_none() {
			*target_duration = Some(playlist.target_duration);
		}

		let consumed = self.consume_segments(fetcher, &playlist, &base).await?;
		self.ended = playlist.end_list && self.next_sequence.is_none_or(|next| next == end);
		// Nothing follows, so the rendition finishes now rather than with the whole import: a
		// sibling that stays live takes over the caption channels it carried.
		if self.ended
			&& let Some(generation) = self.generation.take()
		{
			let finished = generation
				.importer
				.finish()
				.map_err(|source| Failure::decode(&self.label, source))?;
			self.failed.extend_from_slice(finished.failed());
			self.finished = Some(finished);
		}
		Ok(consumed)
	}

	/// Where in `playlist`'s segments this track resumes, re-anchoring (and warning) if the
	/// upstream window moved out from under us.
	fn anchor(&mut self, playlist: &Media<'_>) -> Attempt<usize> {
		let playlist_seq = playlist.media_sequence;
		let last_playlist_seq = sequence_end(playlist)?;

		// First step: starting mid-window is normal, so no warning.
		let Some(next) = self.next_sequence else {
			return self.join(playlist);
		};

		if next > last_playlist_seq {
			warn!(
				label = %self.label,
				next_sequence = next,
				playlist_sequence = playlist_seq,
				last_playlist_sequence = last_playlist_seq,
				"imported ahead of playlist (upstream sequence reset?), re-anchoring near the live edge"
			);
			self.reanchor();
			return self.join(playlist);
		}

		if next < playlist_seq {
			warn!(
				label = %self.label,
				next_sequence = next,
				playlist_sequence = playlist_seq,
				"fell behind the playlist window, resuming from its oldest segment"
			);
			self.reanchor();
			return Ok(0);
		}

		Ok((next - playlist_seq) as usize)
	}

	/// Where this track joins `playlist` when it has no position in it yet.
	///
	/// The window is joined near its edge (see [`ANCHOR_SEGMENTS`]). A playlist that had already
	/// ended before this track ever saw it live is refused: joining its tail would end the import
	/// cleanly having published an arbitrary suffix of the recording, and replaying it whole would
	/// burst it out faster than real time, withholding the catalog until the last segment
	/// downloads. One that ended after it was followed live, even while this track had no position
	/// in it (it was empty, or the rendition was evicted), is the live stream ending.
	fn join(&mut self, playlist: &Media<'_>) -> Attempt<usize> {
		if !playlist.end_list {
			self.followed = true;
		} else if !self.followed {
			return Err(Failure::fatal(Error::PlaylistEnded));
		}
		Ok(playlist.count.saturating_sub(ANCHOR_SEGMENTS))
	}

	/// Forget where we were, so the next pushed segment rejoins the importer.
	/// The byte-range cursor needs no reset: `consume_segments` rebuilds it from the
	/// playlist prefix on every step.
	fn reanchor(&mut self) {
		self.next_sequence = None;
	}

	/// Import `playlist`'s fresh segments, resolving its relative URIs against `base`.
	async fn consume_segments(&mut self, fetcher: &Fetcher, playlist: &Media<'_>, base: &Url) -> Attempt<usize> {
		let playlist_seq = playlist.media_sequence;
		let total_segments = playlist.count;

		let skip = self.anchor(playlist)?;
		let to_process = total_segments.saturating_sub(skip);

		debug!(
			label = %self.label,
			playlist_sequence = playlist_seq,
			next_sequence = ?self.next_sequence,
			skip,
			total_segments,
			to_process,
			"consuming HLS segments"
		);

		if to_process == 0 {
			return Ok(0);
		}

		// Replay the skipped prefix. HLS defines this state relative to the whole playlist
		// rather than to the segments we happen to download, so joining mid-window (which
		// we do by design) has to reconstruct it rather than start blank:
		//
		// - the discontinuity counter, which names the media timeline,
		// - the `EXT-X-MAP` still in effect, since it applies until the next one,
		// - the byte-range cursor an offset-less `EXT-X-BYTERANGE` chains from.
		//
		// Rebuilding from the playlist is idempotent, so a contiguous resume lands on
		// exactly the state it left off with.
		let mut discontinuity_seq = playlist.discontinuity_sequence;
		let mut map = None;
		self.media_range = RangeCursor::default();
		let mut segments = playlist.segments();
		for segment in segments.by_ref().take(skip) {
			let segment = segment?;
			if segment.discontinuity {
				discontinuity_seq = bump_discontinuity(discontinuity_seq)?;
			}
			if segment.map.is_some() {
				map = segment.map;
			}
			if !segment.uri.is_empty() {
				let url = resolve_uri(base, segment.uri)?;
				self.media_range.resolve(url, segment.byte_range)?;
			}
		}

		let base_seq = playlist_seq + skip as u64;

		for (i, segment) in segments.enumerate() {
			let segment = segment?;
			let sequence = base_seq + i as u64;
			if segment.discontinuity {
				discontinuity_seq = bump_discontinuity(discontinuity_seq)?;
			}
			if segment.map.is_some() {
				map = segment.map;
			}
			if segment.gap {
				self.skip_gap(&segment, base, sequence)?;
				continue;
			}
			if let Some(map) = map {
				// Up to a target duration of media, listed for up to another before the next reload.
				let jitter = Duration::from_secs(playlist.target_duration).saturating_mul(2);
				self.ensure_map(fetcher, map, base, jitter, sequence, discontinuity_seq)
					.await?;
			}
			self.push_segment(fetcher, &segment, base, sequence, discontinuity_seq)
				.await?;
		}

		info!(label = %self.label, consumed = to_process, "consumed HLS segments");
		Ok(to_process)
	}

	/// Point this track at `map`'s init segment, replacing the importer if it changed.
	///
	/// `jitter` is what its tracks declare, as each segment is imported whole at the first reload
	/// that lists it. `sequence` and `discontinuity_sequence` belong to the segment that needs `map`.
	async fn ensure_map(
		&mut self,
		fetcher: &Fetcher,
		map: Map<'_>,
		base: &Url,
		jitter: Duration,
		sequence: u64,
		discontinuity_sequence: u64,
	) -> Attempt<()> {
		let url = resolve_uri(base, map.uri)?;
		let resource = resolve_map(url, map.byte_range)?;

		// The resolved resource IS the init segment's identity: same bytes, same generation.
		if self
			.generation
			.as_ref()
			.is_some_and(|generation| generation.map == resource)
		{
			return Ok(());
		}

		// Held whole, so a transfer that fails part way leaves the current generation untouched.
		let bytes = fetcher.open(&resource).await?.hold(MAX_INIT_BYTES).await?;
		let mut importer = self.sink.importer(&self.select).with_jitter(jitter);
		if let Some(lang) = &self.audio_lang {
			importer = importer.with_audio_lang(lang);
		}
		if let Some(label) = &self.audio_label {
			importer = importer.with_audio_label(label);
		}
		importer = importer.with_audio_preference(self.audio_preference);

		// The importer buffers internally, so a fully-parsed init segment leaves it
		// initialized; any trailing partial atom just waits for the next segment. A
		// segment that never yields a moov surfaces later as a decode error.
		importer.decode(&bytes)?;

		// The old generation must finish before retiring its catalog entries, so a subscriber
		// draining its final group sees a clean end instead of a dropped producer.
		// A text cue the old init held has no next fragment to end it. Across a discontinuity or a
		// skip, its end was lost anyway, so drop it as a gap does. On a contiguous change, finishing
		// fails only that track, which its subscribers see; the other tracks keep importing.
		if let Some(mut previous) = self.generation.take() {
			if self.next_sequence != Some(sequence) || previous.discontinuity != Some(discontinuity_sequence) {
				previous.importer.rejoin()?;
			}
			// A truncated segment is a decode failure, which ends the import rather than retrying.
			let finished = previous
				.importer
				.finish()
				.map_err(|source| Failure::decode(&self.label, source))?;
			for track in finished.failed() {
				warn!(label = %self.label, %track, "HLS init segment generation failed a track");
			}
			if self.failed.is_empty() {
				self.failed.extend_from_slice(finished.failed());
			}
		}
		self.generation = Some(Generation {
			map: resource,
			importer,
			discontinuity: None,
		});
		info!(label = %self.label, "loaded HLS init segment generation");
		Ok(())
	}

	/// Pass over an `EXT-X-GAP` entry without requesting it: the source has no media there, so its
	/// URI is not loaded. Open groups close without an end, as for a skipped sequence, so a reader
	/// sees the gap rather than a group that seems to run up to the media after it.
	fn skip_gap(&mut self, segment: &Segment<'_>, base: &Url, sequence: u64) -> Result<()> {
		// A gap keeps its slot in a byte-range chain, so the next implicit offset follows it.
		if !segment.uri.is_empty() {
			let url = resolve_uri(base, segment.uri)?;
			self.media_range.resolve(url, segment.byte_range)?;
		}
		if let Some(generation) = self.generation.as_mut() {
			generation.importer.rejoin()?;
		}
		self.next_sequence = Some(sequence + 1);
		Ok(())
	}

	async fn push_segment(
		&mut self,
		fetcher: &Fetcher,
		segment: &Segment<'_>,
		base: &Url,
		sequence: u64,
		discontinuity_sequence: u64,
	) -> Attempt<()> {
		if segment.uri.is_empty() {
			return Err(Error::EmptySegmentUri.into());
		}

		let url = resolve_uri(base, segment.uri)?;
		let mut range = self.media_range.clone();
		let resource = range.resolve(url, segment.byte_range)?;
		let mut body = fetcher.open(&resource).await?;

		// `consume_segments` resolves the effective map before every segment, so a missing
		// importer means the playlist never carried an `EXT-X-MAP`.
		let generation = self.generation.as_mut().ok_or(Error::MissingMap)?;
		// Whenever we join, skip ahead, or cross a discontinuity, close the open groups without an
		// end, so a reader sees the media HLS moved past as a gap. The groups after it are keyed
		// by their own keyframes' times, as contiguous segments' are.
		let reanchored =
			self.next_sequence != Some(sequence) || generation.discontinuity != Some(discontinuity_sequence);
		let importer = &mut generation.importer;
		// Only a discontinuity starts a new media timeline; a sequence skip must keep advancing.
		if generation
			.discontinuity
			.is_some_and(|previous| previous != discontinuity_sequence)
		{
			importer.discontinuity()?;
		}
		if reanchored {
			importer.rejoin()?;
		}
		// Every playlist entry is a source segment boundary, so declare it even when the media
		// carries no styp. Every rendition declares the same ones; the HLS segmenter drops a cut
		// that would land inside its minimum segment duration, so the duplicates cost nothing.
		importer.cut()?;
		// Each chunk decodes before the next is read, so a large or endless segment costs no more
		// memory than a chunk, and a slow importer slows the transfer.
		//
		// Once the importer has read part of a segment it cannot take that segment again from the
		// start, so a failed fetch past that point retires the generation and the next pass
		// rejoins with a gap. A decode failure keeps it instead: it ends the import, whose drop
		// leaves the tracks unfinished.
		let mut evict = false;
		let streamed = loop {
			let chunk = match body.chunk().await {
				Ok(Some(chunk)) => chunk,
				Ok(None) => break Ok(()),
				Err(err) => break Err(err.into()),
			};
			evict = true;
			if let Err(source) = importer.decode(&chunk) {
				// Media the importer refuses, such as a timestamp reset, is refused on every later
				// pass too, so it ends the import rather than being retried.
				evict = false;
				break Err(Failure::decode(&self.label, source));
			}
		};
		if let Err(err) = streamed {
			if evict {
				self.evict();
			}
			return Err(err);
		}
		generation.discontinuity = Some(discontinuity_sequence);

		self.media_range = range;
		self.next_sequence = Some(sequence + 1);

		Ok(())
	}
}

/// An [`Import`] whose tracks and catalog finished, keeping them servable while held.
#[must_use = "dropping it releases the finished tracks and catalog"]
pub struct Finished {
	_import: Import,
	failed: Vec<String>,
}

impl Finished {
	/// The tracks that failed on their own while the rest finished, by name: a text cue no later
	/// fragment ended; see [`moq_mux::container::fmp4::Finished::failed`]. Per rendition, it lists
	/// the first retired init segment generation that failed a track and the last generation's
	/// failures; every one is logged as its generation retires.
	pub fn failed(&self) -> &[String] {
		&self.failed
	}
}

/// HLS import that pulls an HLS master or media playlist and feeds the bytes into the
/// fMP4 importer.
///
/// Provides `init()` to publish an initial batch of segments, and `run()` to run the
/// continuous import loop.
pub struct Import {
	sink: Sink,
	fetcher: Fetcher,
	/// The configured master or media playlist URL (file:// or http(s)://).
	playlist: Url,
	/// All discovered video variants (one per HLS rendition).
	video: Vec<TrackState>,
	/// Separate audio playlists shared across variants.
	audio: Vec<TrackState>,
}

const _: () = {
	const fn assert_sync<T: Sync>() {}
	assert_sync::<Import>();
};

impl Import {
	/// Create a new HLS import that will write into the given broadcast.
	///
	/// For an HTTP playlist, installs rind's rustls provider as the process default unless one
	/// already is. A file playlist builds no HTTP client, so it installs none.
	pub fn new(broadcast: moq_net::broadcast::Producer, catalog: CatalogProducer, cfg: Config) -> Result<Self> {
		let fetcher = Fetcher::new(&cfg)?;
		Ok(Self {
			sink: Sink::new(broadcast, catalog, cfg.cmaf),
			fetcher,
			playlist: cfg.playlist,
			video: Vec::new(),
			audio: Vec::new(),
		})
	}

	/// Discover the renditions and import the first batch of segments.
	///
	/// Lets a caller signal readiness once media is actually flowing, so unlike
	/// [`run`](Self::run) this fails rather than retries: a rendition that can't be
	/// imported at startup is a broken import, and saying so beats reporting ready and
	/// then warning forever. [`run`](Self::run) does the same work on its first iteration,
	/// so calling this first is optional.
	pub async fn init(&mut self) -> Result<()> {
		let wrote = self
			.step(OnFailure::Fail)
			.await
			.map_err(Failure::into_error)?
			.wrote_segments;
		if wrote == 0 {
			warn!("HLS playlist had no new segments during init step");
		} else {
			info!(count = wrote, "buffered initial HLS segments");
		}
		Ok(())
	}

	/// Run the import loop until the playlist ends or the import fails.
	///
	/// The playlist ends cleanly once every rendition's playlist carries `EXT-X-ENDLIST` and its
	/// last segment is imported; this then returns `Ok`, and [`finish`](Self::finish) ends the
	/// broadcast. A playlist that never ends runs until cancelled. Import follows live playlists
	/// only: one that has already ended (`EXT-X-ENDLIST`) when a rendition first sees it fails with
	/// [`Error::PlaylistEnded`], rather than importing its tail and ending as if it were whole.
	///
	/// An `EXT-X-DISCONTINUITY` keeps the source's timestamps: a forward jump continues the same
	/// tracks, and a changed `EXT-X-MAP` starts a fresh generation of them. Timestamps that go
	/// backwards on the same tracks, such as an encoder restart that reuses its init segment,
	/// are a decode failure rather than a group that rewinds.
	///
	/// Any segment the importer fails to decode ends the import with [`Error::Decode`] and is
	/// never retried. A failed fetch is logged and retried with escalating backoff, and the import
	/// ends with the last error once the backoff budget is spent, so a broken source surfaces
	/// within seconds instead of looping forever. A settled answer ends the import immediately: an
	/// HTTP status the origin actually sent, such as a `404` playlist, or
	/// [`Error::PlaylistEnded`], since no amount of waiting changes either.
	pub async fn run(&mut self) -> Result<()> {
		let mut delay = STEP_RETRY_MIN;
		let mut deadline = kio::clock::now().saturating_add(STEP_RETRY_BUDGET);

		loop {
			// A step where *nothing* ingested while a rendition was failing is a failed pass wearing
			// an `Ok`: `step` swallows per-rendition errors so one bad variant doesn't drop the rest.
			// Letting it through would reset the backoff every pass, so a source that returns 404
			// forever would spin at the refresh cadence while publishing nothing.
			//
			// Keyed on renditions that ingested, not on segments written: a healthy live playlist
			// with nothing new this pass writes no segments, and reading that as a failure would end
			// a multi-rendition import over one dead variant the others were covering for.
			let began = kio::clock::now();
			let stepped = match self.step(OnFailure::Warn).await {
				Ok(StepOutcome {
					ok: 0,
					failed: Some(err),
					..
				}) => Err(err),
				stepped => stepped,
			};

			let outcome = match stepped {
				Ok(outcome) => {
					// The source is alive, so the earlier failures no longer describe it.
					delay = STEP_RETRY_MIN;
					deadline = kio::clock::now().saturating_add(STEP_RETRY_BUDGET);
					outcome
				}
				// Neither refused media nor a settled answer, such as a 404 playlist, is going to
				// change on the next pass. Everything else rides the backoff budget.
				Err(Failure {
					error,
					outcome: Outcome::Fatal | Outcome::Settled,
				}) => return Err(error),
				Err(Failure {
					error: err,
					outcome: Outcome::Retry,
				}) => {
					let now = kio::clock::now();
					if now >= deadline {
						return Err(err);
					}

					warn!(%err, "HLS import step failed, retrying");
					// Jittered so a fleet of importers pointed at one origin doesn't retry in
					// lockstep, and never past the deadline the budget promised.
					let wait = delay
						.mul_f64(0.5 + kio::clock::rng().random::<f64>() / 2.0)
						.min(deadline - now);
					delay = (delay * 2).min(STEP_RETRY_MAX);
					kio::clock::sleep(wait).await;
					continue;
				}
			};
			if outcome.ended {
				info!("HLS playlist ended");
				return Ok(());
			}
			let delay = refresh_delay(outcome.target_duration, outcome.wrote_segments);

			debug!(
				wrote_segments = outcome.wrote_segments,
				target_duration = ?outcome.target_duration,
				delay_secs = delay.as_secs_f32(),
				"HLS import step complete"
			);

			// From when the playlist load began (RFC 8216 6.3.4): counting from its end would add the
			// time each step took, so the import would fall ever further behind its source.
			kio::clock::sleep_until(began.saturating_add(delay)).await;
		}
	}

	/// Finish every rendition's tracks and the catalog once [`run`](Self::run) returned `Ok`.
	///
	/// The finished tracks stay servable while the import is held, so hand it and the
	/// broadcast to a [`moq_mux::Linger`] to keep them up for late subscribers.
	///
	/// A rendition that fails to finish fails the whole import, dropping every track and the
	/// catalog unfinished. Naturally ended renditions already ran strict `finish` during rendition
	/// ingestion, while live renditions finish at their last complete media.
	/// Dropping the [`Import`] without finishing does the same. A track that failed on its own is
	/// listed in [`Finished::failed`] instead.
	pub fn finish(mut self) -> Result<Finished> {
		let mut failed = Vec::new();
		for track in self.video.iter_mut().chain(self.audio.iter_mut()) {
			if let Some(generation) = track.generation.take() {
				let finished = generation.importer.finish_partial()?;
				track.failed.extend_from_slice(finished.failed());
				track.finished = Some(finished);
			}
			failed.append(&mut track.failed);
		}
		self.sink.catalog.finish()?;
		Ok(Finished { _import: self, failed })
	}

	/// Perform a single import step for all active tracks.
	///
	/// This fetches the current media playlists, consumes any fresh segments,
	/// and returns how many segments were written along with the target
	/// duration to guide scheduling of the next step.
	///
	/// `on_failure` decides what a failing rendition costs: the whole step, or a log line.
	async fn step(&mut self, on_failure: OnFailure) -> Attempt<StepOutcome> {
		self.ensure_tracks().await?;

		// Hold the catalog across the pass. A rendition reserves only once its init
		// segment loads, and that reservation ends at its first frame, before the next
		// rendition is ingested. Without this, the first rendition publishes alone.
		// The hold ends with the pass: a rendition that has no segments yet, or whose
		// init fetch fails, never reserves, and must not withhold the catalog for the
		// rest of the import. Every pass holds, not only the first, because a quiet
		// playlist publishes nothing and the first catalog may be a later pass.
		let _catalog = self.sink.catalog.reserve();

		let mut wrote_segments = 0;
		let mut target_duration = None;
		let mut failed = None;
		let mut ok = 0;

		for track in self.video.iter_mut().chain(self.audio.iter_mut()) {
			// Nothing follows an ended rendition, so polling it again could only fail and evict
			// a finished rendition while its siblings are still catching up.
			if track.ended {
				continue;
			}

			match track.ingest(&self.fetcher, &mut target_duration).await {
				Ok(count) => {
					track.failures = 0;
					wrote_segments += count;
					ok += 1;
				}
				// Refused input or media is settled by policy, not rendition health. No sibling covers
				// for a rendition that ended before it was seen live, or whose media the importer
				// refused: importing the rest would publish a broadcast silently missing it, and
				// evicting it would rejoin it as fresh tracks, accepting the bad media after all.
				Err(failure) if failure.outcome == Outcome::Fatal => return Err(failure),
				Err(failure) => match on_failure {
					OnFailure::Fail => return Err(failure),
					// Keep the other renditions going: one bad variant or segment shouldn't
					// drop the rest or abort the whole step.
					OnFailure::Warn => {
						track.failures += 1;
						if track.failures >= MAX_RENDITION_FAILURES && track.generation.is_some() {
							warn!(label = %track.label, err = %failure.error, failures = track.failures, "rendition import keeps failing, dropping it until it recovers");
							track.evict();
						} else {
							warn!(label = %track.label, err = %failure.error, "rendition import step failed, will retry");
						}
						// Prefer a failure another pass could still clear, so a single
						// permanently-dead variant doesn't end an import the others could still
						// serve. Keeping whichever error came last instead would make the outcome
						// depend on rendition order.
						if failure.outcome == Outcome::Retry || failed.is_none() {
							failed = Some(failure);
						}
					}
				},
			}
		}

		let ended = self.video.iter().chain(self.audio.iter()).all(|track| track.ended);
		Ok(StepOutcome {
			wrote_segments,
			target_duration,
			failed,
			ok,
			ended,
		})
	}

	fn track(&self, label: impl Into<String>, playlist: Url, select: select::Broadcast) -> TrackState {
		TrackState::new(label.into(), playlist, select, self.sink.clone())
	}

	async fn ensure_tracks(&mut self) -> Attempt<()> {
		// Tracks already discovered.
		if !self.video.is_empty() {
			return Ok(());
		}

		let (body, base) = self.fetcher.playlist(self.playlist.clone()).await?;
		let Some(master) = Master::parse(&body)? else {
			// Fallback: treat the provided URL as a single (muxed) media playlist.
			let track = self.track("video[0]", self.playlist.clone(), select_muxed());
			self.video.push(track);
			return Ok(());
		};

		let variants = select_variants(master);
		let primary = variants.first().ok_or(Error::NoVariants)?;

		// Resolve the whole selection before committing it: a bad URI must not leave a
		// partially discovered ladder for the next pass.
		let mut audio = Vec::new();
		let mut muxed = None;
		if let Some(group_id) = primary.audio {
			if master.audio(group_id).next().is_none() {
				warn!(%group_id, "audio group not found in master playlist");
			}
			// The default wins aliases of the same playlist, including the single
			// in-band source. Otherwise keep the first entry in playlist order.
			let defaults = master.audio(group_id).filter(|entry| entry.default);
			let others = master.audio(group_id).filter(|entry| !entry.default);
			let mut seen = HashSet::new();
			for entry in defaults.chain(others) {
				let Some(uri) = entry.uri else {
					muxed.get_or_insert(entry);
					continue;
				};
				let url = resolve_uri(&base, uri)?;
				if seen.insert(url.clone()) {
					let mut track = self.track(format!("audio[{}]", audio.len()), url, select_audio_only());
					track.set_audio(entry);
					audio.push(track);
				}
			}
		}

		// Variants share audio. Without a separate group (or with an in-band entry),
		// take it once from the highest-quality variant.
		let mut video = Vec::new();
		for (index, variant) in variants.iter().enumerate() {
			let url = resolve_uri(&base, variant.uri)?;
			let select = if index == 0 && (audio.is_empty() || muxed.is_some()) {
				select_muxed()
			} else {
				select_video_only()
			};
			let mut track = self.track(format!("video[{index}]"), url, select);
			if let Some(entry) = muxed.take() {
				track.set_audio(entry);
			}
			video.push(track);
		}

		self.video = video;
		self.audio = audio;
		for track in &self.audio {
			info!(audio = redact(&track.playlist).as_str(), "selected audio rendition");
		}
		info!(
			video_variants = variants.len(),
			audio_renditions = self.audio.len(),
			"selected master playlist renditions"
		);

		Ok(())
	}
}

/// Compute the delay before the next import step should run.
fn refresh_delay(target_duration: Option<u64>, wrote_segments: usize) -> Duration {
	let base = target_duration
		.map(|dur| Duration::from_secs(dur.max(1)))
		.unwrap_or_else(|| Duration::from_millis(500));
	if wrote_segments == 0 {
		return base / 2;
	}

	base
}

/// Selection for a variant carrying both video and audio.
fn select_muxed() -> select::Broadcast {
	select::Broadcast::default()
		.video(select::Video::default())
		.audio(select::Audio::default())
}

/// Selection for a video variant that has a separate audio rendition: video only.
fn select_video_only() -> select::Broadcast {
	select::Broadcast::default().video(select::Video::default())
}

/// Selection for a separate audio rendition: audio only.
fn select_audio_only() -> select::Broadcast {
	select::Broadcast::default().audio(select::Audio::default())
}

/// A video codec family the fMP4 importer reads.
///
/// Ordered by how many players decode it: H.264 everywhere, then AV1 and VP9 in every modern
/// browser, then HEVC, which many decode only in hardware.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Family {
	H264,
	Av1,
	Vp9,
	Hevc,
}

impl Family {
	/// The family of the first *video* codec in a `CODECS` list. A list like
	/// `mp4a.40.2,avc1.4d401f` (audio first) must still surface the video codec.
	fn first(codecs: &str) -> Option<Self> {
		const PREFIXES: &[(&str, Family)] = &[
			("avc1.", Family::H264),
			("avc3.", Family::H264),
			("hvc1.", Family::Hevc),
			("hev1.", Family::Hevc),
			("av01.", Family::Av1),
			("vp09.", Family::Vp9),
		];
		codecs.split(',').find_map(|codec| {
			let codec = codec.trim();
			let (_, family) = PREFIXES.iter().find(|(prefix, _)| codec.starts_with(prefix))?;
			Some(*family)
		})
	}
}

/// The variants to import: the most widely decoded codec family's best one per resolution, highest
/// quality first.
fn select_variants(master: Master<'_>) -> Vec<Variant<'_>> {
	// Consider only variants with a known codec family.
	let candidates = || {
		master
			.variants()
			.filter_map(|variant| Some((Family::first(variant.codecs?)?, variant)))
	};
	let Some(target) = candidates().map(|(family, _)| family).min() else {
		return Vec::new();
	};

	// Deduplicate by resolution, keeping the highest-bandwidth variant for each size:
	// same pixels, more bits is the better rendition to re-publish.
	let mut by_resolution: HashMap<Option<Resolution>, Variant> = HashMap::new();
	for (_, variant) in candidates().filter(|(family, _)| *family == target) {
		match by_resolution.entry(variant.resolution) {
			Entry::Vacant(entry) => {
				entry.insert(variant);
			}
			Entry::Occupied(mut entry) => {
				if variant.bandwidth > entry.get().bandwidth {
					entry.insert(variant);
				}
			}
		}
	}

	// The map has no order of its own, so sort highest quality first: track names and
	// logs stay stable across runs.
	let mut selected: Vec<Variant> = by_resolution.into_values().collect();
	selected.sort_by_key(|variant| {
		// Widened so a hostile RESOLUTION neither panics nor wraps into a false rank.
		let pixels = variant
			.resolution
			.map(|r| u128::from(r.width) * u128::from(r.height))
			.unwrap_or(0);
		(std::cmp::Reverse((pixels, variant.bandwidth)), variant.uri)
	});
	selected
}

fn resolve_uri(base: &Url, value: &str) -> std::result::Result<Url, url::ParseError> {
	if let Ok(url) = Url::parse(value) {
		return Ok(url);
	}

	base.join(value)
}

/// One past the media sequence of the playlist's last segment, rejecting a window that wraps u64.
///
/// Every sequence a segment of the window carries is below this, so validating it once keeps
/// the per-segment arithmetic in range.
fn sequence_end(playlist: &Media<'_>) -> Result<u64> {
	playlist
		.media_sequence
		.checked_add(playlist.count as u64)
		.ok_or(Error::SequenceOverflow {
			kind: SequenceKind::Media,
			value: playlist.media_sequence,
		})
}

/// Advance the running discontinuity sequence, rejecting a u64 wrap on absurd input.
fn bump_discontinuity(sequence: u64) -> Result<u64> {
	sequence.checked_add(1).ok_or(Error::SequenceOverflow {
		kind: SequenceKind::Discontinuity,
		value: sequence,
	})
}

#[cfg(any(test, feature = "_fuzz"))]
pub(crate) mod fuzz;

#[cfg(test)]
mod tests;
