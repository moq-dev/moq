//! axum handlers for the HLS endpoints.

use std::ops::Bound;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;

use super::{Server, Unserved, Visit};
use crate::export::{Broadcaster, Cutting, Kind, LowLatency, Rendition, Resource, Route, Sources, limit, segments};

const M3U8: &str = "application/vnd.apple.mpegurl";
const MPD: &str = "application/dash+xml";
const MP4: &str = "video/mp4";

/// How long a rendition lookup waits for the catalog (and its first HLS records) to
/// populate.
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// A broadcast nothing serves, with no ended tail lingering.
const NOT_LIVE: &str = "broadcast not live";
/// A URL whose identity no longer serves: a player reloads the master to reach the one that does.
const IDENTITY_ENDED: &str = "publisher identity not live";
/// A master or manifest with nothing a player could start yet.
const NO_RENDITIONS: &str = "no renditions available";
/// A minted identity, refused under [`Config::named`](super::Config::named).
const MINTED: &str = "publisher identity is minted, not named";
/// A media playlist with nothing to list yet.
const NOT_PLAYABLE: &str = "rendition not playable";
/// A range holding no complete segment.
const NOT_RECORDED: &str = "nothing recorded in range";

fn child_query(query: Option<&str>) -> Option<String> {
	without(query?, &["_HLS_msn", "_HLS_part", "_HLS_skip"])
}

fn query_value<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
	query?.split('&').find_map(|field| {
		let (name, value) = field.split_once('=').unwrap_or((field, ""));
		(name == key).then_some(value)
	})
}

/// The recording a playlist request asks for, or `None` for the live playlist.
fn recorded(query: Option<&str>) -> Result<Option<Recorded>, Response> {
	let time = |name| {
		(query_value(query, name))
			.map(|value| {
				seconds(value).ok_or_else(|| {
					refused(
						StatusCode::BAD_REQUEST,
						"start, end and align are media times in decimal seconds",
					)
				})
			})
			.transpose()
	};
	let (start, end) = (time("start")?, time("end")?);
	if start.is_none() && end.is_none() {
		return Ok(None);
	}
	let start = start.unwrap_or_default();
	if end.is_some_and(|end| end <= start) {
		return Err(refused(StatusCode::BAD_REQUEST, "end must be after start"));
	}
	Ok(Some(Recorded {
		range: (Bound::Included(start), end.map_or(Bound::Unbounded, Bound::Excluded)),
		align: time("align")?,
		child: child_query(query).and_then(|query| without(&query, &["start", "end", "align"])),
	}))
}

/// What a playlist request asks for of a recording.
struct Recorded {
	range: (Bound<Duration>, Bound<Duration>),
	/// Where the variants of the master that listed it start together.
	align: Option<Duration>,
	/// The query the URLs of its segments and inits carry.
	child: Option<String>,
}

/// `query` without the fields `names`.
fn without(query: &str, names: &[&str]) -> Option<String> {
	let kept: Vec<_> = (query.split('&'))
		.filter(|field| !names.contains(&field.split_once('=').map_or(*field, |(name, _)| name)))
		.collect();
	(!kept.is_empty()).then(|| kept.join("&"))
}

/// Parse decimal seconds such as `12.5`, to the nanosecond.
fn seconds(value: &str) -> Option<Duration> {
	let (whole, fraction) = value.split_once('.').unwrap_or((value, "0"));
	let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
	if !digits(whole) || !digits(fraction) || fraction.len() > 9 {
		return None;
	}
	Some(Duration::new(
		whole.parse().ok()?,
		format!("{fraction:0<9}").parse().ok()?,
	))
}

/// `time` as [`seconds`] parses it.
fn decimal(time: Duration) -> String {
	let text = format!("{}.{:09}", time.as_secs(), time.subsec_nanos());
	text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// A blocking reload holds a rendition from the first lookup through the response.
fn delivery(query: Option<&str>) -> Result<Option<(u64, Option<usize>)>, Response> {
	let invalid = || refused(StatusCode::BAD_REQUEST, "invalid blocking reload directives");
	let number = |name| {
		query_value(query, name)
			.map(|value| {
				if !value.bytes().all(|b| b.is_ascii_digit()) {
					return Err(invalid());
				}
				value.parse::<u64>().map_err(|_| invalid())
			})
			.transpose()
	};
	let msn = number("_HLS_msn")?;
	let part = number("_HLS_part")?
		.map(usize::try_from)
		.transpose()
		.map_err(|_| invalid())?;
	match (msn, part) {
		(None, None) => Ok(None),
		(None, Some(_)) => Err(invalid()),
		(Some(msn), part) => Ok(Some((msn, part))),
	}
}

/// What [`Server::respond`] needs to know about a request besides its [`Route`].
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct Request<'a> {
	/// The raw request query (without the leading `?`), propagated to every child URL a
	/// playlist or manifest lists, so a credential carried there reaches the player's follow-up
	/// requests.
	pub query: Option<&'a str>,
	/// Serve only an identity publishing now, answering an ended identity's lingering tail as not
	/// live. A cache in front of several servers asks this, since only the server a request
	/// lands on knows whether a tail still lingers there.
	pub live: bool,
	/// The bytes of a segment asked for, from its `Range` header; ignored on any other resource.
	pub range: Option<super::Range>,
}

impl<'a> Request<'a> {
	/// A request carrying `query` to its child URLs.
	pub fn new(query: Option<&'a str>) -> Self {
		Self {
			query,
			live: false,
			range: None,
		}
	}
}

pub fn router(server: Server) -> Router {
	Router::new().route("/{*path}", get(request)).with_state(server)
}

async fn request(
	State(server): State<Server>,
	uri: Uri,
	RawQuery(query): RawQuery,
	headers: axum::http::HeaderMap,
) -> Response {
	let Some(route) = Route::parse(uri.path()) else {
		return refused(StatusCode::NOT_FOUND, "unknown resource");
	};
	let mut request = Request::new(query.as_deref());
	// Several Range fields ask for several ranges, which a server may ignore as it does a list.
	let mut ranges = headers.get_all(header::RANGE).iter();
	request.range = match (ranges.next(), ranges.next()) {
		(Some(value), None) => value.to_str().ok().and_then(super::Range::parse),
		_ => None,
	};
	server.respond(&route, request).await
}

impl Server {
	/// Answer a parsed [`Route`] from this server's origin: the handler behind
	/// [`router`](Self::router), for an embedder that parses and authorizes the request
	/// itself.
	///
	/// Every 200 OK response carries [`Sources`] in its extensions. Share a cache entry only
	/// when [`Sources::is_shareable`] and after authorizing the route and each source. Match
	/// the query too on playlists and manifests, since child URLs carry it. A filtered master or
	/// DASH manifest lists only visible sources, so never reuse it for a viewer with broader grants.
	///
	/// A refusal answers `no-store` with a short plain-text reason. Init and segment bytes
	/// answer `public` for the playlist window; an embedder whose cache keys differ restamps
	/// `Cache-Control`.
	///
	/// A media playlist asked for with `start` or `end`, media times in decimal seconds, lists that
	/// range of the recording (see [`Rendition::vod`]) rather than the live window: `start=0` for
	/// all of it. A master carries both to its media playlists, along with the `align` they start
	/// together at (see [`Playlist::with_align`](crate::export::vod::Playlist::with_align)) once the
	/// recording holds all of the range. A malformed or empty range, or one no playlist can serve,
	/// answers 400, and one holding no complete segment 404.
	///
	/// A master lists at most 8 MiB, leaving out renditions past that. A media playlist over 64 MiB
	/// answers 400, and one asked for with a query over 8,000 bytes 414, as a master or manifest
	/// does.
	///
	/// A segment still open streams its parts as they are cut, and a [`Range`](super::Range) of
	/// it waits for the parts holding those bytes (see [`Rendition::parts`]). A segment cut short
	/// or gone mid-stream aborts its body rather than ending it early.
	pub async fn respond(&self, route: &Route, request: Request<'_>) -> Response {
		let broadcast = route.broadcast.as_str();
		let Request { query, live, range } = request;
		// Only a playlist repeats the query, on every entry.
		if matches!(
			route.resource,
			Resource::Master | Resource::Manifest | Resource::Media { .. }
		) && child_query(query).is_some_and(|query| query.len() > limit::QUERY)
		{
			return refused(StatusCode::URI_TOO_LONG, "query too long to repeat on every URL");
		}
		match &route.resource {
			Resource::Master => master(self, broadcast, query, live).await,
			Resource::Manifest => manifest(self, broadcast, query, live).await,
			Resource::Media { token, kind, rendition } => {
				media(self, At::new(route, token, *kind, rendition, live), query).await
			}
			Resource::Init {
				token,
				kind,
				rendition,
				hash,
			} => init(self, At::new(route, token, *kind, rendition, live), hash).await,
			Resource::Segment {
				token,
				kind,
				rendition,
				segment: id,
			} => segment(self, At::new(route, token, *kind, rendition, live), id, range).await,
		}
	}
}

async fn master(server: &Server, broadcast: &str, query: Option<&str>, live: bool) -> Response {
	let visit = match server.current(broadcast, live).await {
		Ok(visit) => visit,
		Err(unserved) => return refuse(unserved),
	};
	visit.answer(master_of(&visit.broadcaster, query).await)
}

async fn master_of(broadcaster: &Broadcaster, query: Option<&str>) -> Response {
	let recorded = match recorded(query) {
		Ok(recorded) => recorded,
		Err(response) => return response,
	};
	let mut child = child_query(query);
	let start_info = if let Some(recorded) = &recorded {
		let _ = kio::clock::timeout(READY_TIMEOUT, broadcaster.recorded()).await;
		kio::clock::timeout(READY_TIMEOUT, broadcaster.vod_start_info(recorded.range))
			.await
			.ok()
			.flatten()
	} else {
		None
	};
	if recorded.is_some() {
		// Players line variants up by where their playlists start, so each has to know where the
		// others do. Those of a recording that still grows are reloaded, so their numbers do.
		child = child.and_then(|query| without(&query, &["align"]));
		if let (Some(start), Some(query)) = (
			start_info.as_ref().filter(|info| info.complete).map(|info| info.start),
			&mut child,
		) {
			query.push_str(&format!("&align={}", decimal(start)));
		}
	} else {
		broadcaster.start_watching();
		// A master listing no variant is unplayable: wait for one that can start, else answer
		// unavailable.
		let _ = kio::clock::timeout(READY_TIMEOUT, broadcaster.advertised()).await;
	}
	let (video, audio, sources) = broadcaster.variants(child.as_deref(), recorded.is_some());
	if video.is_empty() && audio.is_empty() {
		return refused(StatusCode::NOT_FOUND, NO_RENDITIONS);
	}
	let mut playlist = crate::export::master::render_live(&video, &audio);
	if let Some(offset) = start_info.and_then(|info| info.offset) {
		const INDEPENDENT: &str = "#EXT-X-INDEPENDENT-SEGMENTS\n";
		let at = playlist.find(INDEPENDENT).expect("master independence tag") + INDEPENDENT.len();
		playlist.insert_str(
			at,
			&format!("#EXT-X-START:TIME-OFFSET={:.5},PRECISE=YES\n", offset.as_secs_f64()),
		);
	}
	m3u8((playlist, sources))
}

async fn manifest(server: &Server, broadcast: &str, query: Option<&str>, live: bool) -> Response {
	let visit = match server.current(broadcast, live).await {
		Ok(visit) => visit,
		Err(unserved) => return refuse(unserved),
	};
	visit.answer(manifest_of(&visit.broadcaster, query).await)
}

async fn manifest_of(broadcaster: &Broadcaster, query: Option<&str>) -> Response {
	broadcaster.start_watching();
	let _ = kio::clock::timeout(READY_TIMEOUT, broadcaster.ready()).await;
	if broadcaster.is_empty() {
		return refused(StatusCode::NOT_FOUND, NO_RENDITIONS);
	}
	// A manifest whose renditions are all empty confuses players; give the broadcast a moment
	// to index its first complete segment before answering.
	let _ = kio::clock::timeout(READY_TIMEOUT, broadcaster.represented()).await;
	// Each representation names its init by hash, which an inline codec only learns from media.
	// A player keeps the adaptation sets of the first manifest it loads, so wait for one video
	// init rather than every init: a stuck rendition never holds a sibling that can play.
	let _ = kio::clock::timeout(READY_TIMEOUT, broadcaster.video_init()).await;
	let child = child_query(query);
	match broadcaster.manifest_with_sources(child.as_deref()) {
		Ok(Some(manifest)) => mpd(manifest),
		Ok(None) => refused(StatusCode::NOT_FOUND, NO_RENDITIONS),
		Err(err) => server_error(err),
	}
}

/// A playlist over what a rendition recorded.
async fn vod(server: &Server, at: At<'_>, recorded: Recorded) -> Response {
	// The visit holds the path followed until the response is ready.
	let (visit, rendition) = match rendition_found(server, at, Found::Rendition).await {
		Ok(found) => found,
		Err(refusal) => return refusal.response(),
	};
	let demand = rendition.demand();
	let mut playlist = rendition.vod(recorded.range);
	if let Some(align) = recorded.align {
		playlist = playlist.with_align(align);
	}
	let response = match playlist.render_with_sources(recorded.child.as_deref()).await {
		Ok(Some(playlist)) => m3u8(playlist),
		Ok(None) if rendition.is_minted() => refuse(Unserved::Minted),
		Ok(None) => refused(StatusCode::NOT_FOUND, NOT_RECORDED),
		Err(err) => playlist_error(err),
	};
	demanded(visit.answer(response), demand)
}

async fn media(server: &Server, at: At<'_>, query: Option<&str>) -> Response {
	match recorded(query) {
		Ok(None) => {}
		Ok(Some(recorded)) => return vod(server, at, recorded).await,
		Err(response) => return response,
	}
	// The visit holds the path followed until the response is ready.
	let (mut visit, mut rendition) = match rendition_for(server, at).await {
		Ok(found) => found,
		Err(refusal) => return refusal.response(),
	};
	if !server.inner.config.low_latency {
		return visit.answer(classic(&rendition, query).await);
	}
	let directives = if rendition.ended() {
		None
	} else {
		match delivery(query) {
			Ok(target) => target,
			Err(response) => return response,
		}
	};
	let blocking = directives.is_some();
	let skip = matches!(query_value(query, "_HLS_skip"), Some("YES" | "v2"));
	let child = child_query(query);
	let query = child.as_deref();
	let timeout_duration = Duration::from_secs(rendition.target_duration().saturating_mul(3));
	let deadline = kio::clock::now().saturating_add(timeout_duration);
	let lazy = rendition.is_lazy();
	let mut demand = rendition.request(true);
	let serve = async {
		loop {
			let reload = directives.map(|(msn, part)| (msn, part, rendition.resets()));
			let reloaded = if !blocking && !lazy {
				kio::clock::timeout(READY_TIMEOUT, rendition.reload(reload))
					.await
					.is_ok()
			} else {
				rendition.reload(reload).await
			};
			if !reloaded && blocking {
				return refused(StatusCode::BAD_REQUEST, "blocking reload too far ahead");
			}
			if !reloaded {
				break;
			}
			if !rendition.ended() {
				break;
			}
			let Ok((replacement_visit, replacement)) = rendition_for(server, at).await else {
				break;
			};
			if Arc::ptr_eq(&replacement, &rendition) {
				break;
			}
			drop(demand);
			visit = replacement_visit;
			rendition = replacement;
			demand = rendition.request(true);
		}
		// Bytes that stall past one more target duration cost the last segment its parts, not the
		// player its `EXT-X-ENDLIST`.
		let last_cut = Duration::from_secs(rendition.target_duration()).min(READY_TIMEOUT);
		let mut until = kio::clock::now().saturating_add(last_cut);
		if blocking {
			until = until.min(deadline);
		}
		let _ = kio::clock::timeout_at(until, rendition.last_cut()).await;
		let siblings = visit.broadcaster.siblings();
		let hold_back = siblings
			.iter()
			.filter_map(|(r, _)| r.known_playlist_target())
			.chain(rendition.known_playlist_target())
			.max();
		let low_latency = hold_back.map(|hold_back| LowLatency { hold_back, skip });
		let loaded = if !blocking && !lazy {
			match kio::clock::timeout(READY_TIMEOUT, rendition.load_playlist(query, low_latency)).await {
				Ok(result) => result,
				Err(_) => rendition.render_playlist(query, low_latency),
			}
		} else {
			rendition.load_playlist(query, low_latency).await
		};
		let response = match loaded {
			Ok(Some((mut body, mut sources))) => {
				if !body.ends_with("#EXT-X-ENDLIST\n") {
					let mut room = limit::Room::new(limit::MASTER);
					for (sibling, include) in siblings {
						// Two includes of one broadcast share its renditions but not their URLs.
						let id = |include: Option<&crate::export::Include>| include.map(|at| at.id.clone());
						if Arc::ptr_eq(&sibling, &rendition) && id(include.as_deref()) == id(at.route.include.as_ref())
						{
							continue;
						}
						let Some((msn, part)) = sibling.last_part() else {
							continue;
						};
						let uri = (visit.broadcaster).sibling_uri(
							&sibling,
							include.as_deref(),
							query,
							at.route.include.is_some(),
						);
						if !room.take(uri.len()) {
							continue;
						}
						sibling.add_sources(&mut sources);
						use std::fmt::Write;
						let _ = writeln!(
							body,
							"#EXT-X-RENDITION-REPORT:URI=\"{uri}\",LAST-MSN={msn},LAST-PART={part}"
						);
					}
					room.warn("rendition reports");
				}
				m3u8((body, sources))
			}
			Ok(None) => not_playable(&rendition),
			Err(err) => playlist_error(err),
		};
		visit.answer(demanded(response, demand))
	};
	// A lazy encode may take longer than catalog discovery. Blocking reloads have
	// their own deadline of three target durations.
	if blocking {
		kio::clock::timeout_at(deadline, serve)
			.await
			.unwrap_or_else(|_| refused(StatusCode::SERVICE_UNAVAILABLE, "blocking reload timed out"))
	} else {
		serve.await
	}
}

/// A classic HLS media playlist, which indexes no parts and ignores `_HLS_*` directives.
async fn classic(rendition: &Arc<Rendition>, query: Option<&str>) -> Response {
	let demand = rendition.demand();
	let child = child_query(query);
	let playlist = rendition.playlist_with_sources(child.as_deref());
	let loaded = if rendition.is_lazy() {
		// Unbounded on purpose: this request's demand starts an on-demand encode, whose first
		// segment can take longer than `READY_TIMEOUT`. The wait ends with the client's connection.
		playlist.await
	} else {
		kio::clock::timeout(READY_TIMEOUT, playlist).await.unwrap_or(Ok(None))
	};
	let response = match loaded {
		Ok(Some(playlist)) => m3u8(playlist),
		Ok(None) => not_playable(rendition),
		Err(err) => playlist_error(err),
	};
	demanded(response, demand)
}

/// The answer to a media playlist that failed, or that would be too long.
fn playlist_error(err: crate::Error) -> Response {
	if err.is_range_refused() {
		tracing::debug!(%err, "hls range refused");
		return refused(StatusCode::BAD_REQUEST, "range not servable as one playlist");
	}
	server_error(err)
}

/// The refusal of a media playlist with nothing to render.
fn not_playable(rendition: &Rendition) -> Response {
	match rendition.is_minted() {
		true => refuse(Unserved::Minted),
		false => refused(StatusCode::NOT_FOUND, NOT_PLAYABLE),
	}
}

async fn init(server: &Server, at: At<'_>, hash: &str) -> Response {
	// The visit holds the path followed until the response is ready.
	let recorded = hash.contains('.');
	let found = if recorded { Found::Rendition } else { Found::Playable };
	let (visit, rendition) = match rendition_found(server, at, found).await {
		Ok(found) => found,
		Err(refusal) => return refusal.response(),
	};
	let demand = rendition.demand();
	let response = match rendition.init_with_sources(hash).await {
		Ok(None) if rendition.is_minted() => refuse(Unserved::Minted),
		result => media_result(result, server, "init segment not available"),
	};
	let response = visit.answer(response);
	if rendition.is_lazy() {
		demanded(response, demand)
	} else {
		response
	}
}

async fn segment(server: &Server, at: At<'_>, id: &segments::Id, range: Option<super::Range>) -> Response {
	// Another build's rules may cut that segment into other bytes, so its URL never names one
	// here, however long anything is waited for.
	if !segments::current(&id.tag) {
		return refused(StatusCode::NOT_FOUND, SEGMENT_MISSING);
	}
	// The visit holds the path followed until the response is ready, or streamed. A segment's
	// parts may be served before any segment is listed, so only its rendition is waited for.
	let (visit, rendition) = match rendition_found(server, at, Found::Rendition).await {
		Ok(found) => found,
		Err(refusal) => return refusal.response(),
	};
	let recorded = if !visit.broadcaster.is_watching() {
		match rendition.recorded(id).await {
			Ok(Some(parts)) => {
				let sources = parts.sources();
				Some((parts, sources))
			}
			Ok(None) => {
				visit.broadcaster.start_watching();
				None
			}
			Err(err) => return server_error(err),
		}
	} else {
		None
	};
	let demand = rendition.demand();
	// A cold server may have yet to index a segment another server listed, so give its index a
	// moment rather than answering a spurious 404.
	if recorded.is_none() {
		let _ = kio::clock::timeout(READY_TIMEOUT, rendition.indexed(id)).await;
	}
	let response = match range {
		None => whole(server, &rendition, id, recorded).await,
		Some(range) => ranged(server, &rendition, id, range, recorded).await,
	};
	let response = match response {
		Ok(Served::Bytes(response)) => visit.answer(response),
		Ok(Served::Streaming(stream)) => {
			let response = visit.answer(stream.response(server));
			// The path stays followed while the segment streams.
			return held(response, Some(visit), rendition.is_lazy().then_some(demand));
		}
		Err(response) => visit.answer(response),
	};
	if rendition.is_lazy() {
		demanded(response, demand)
	} else {
		response
	}
}

const SEGMENT_MISSING: &str = "segment not available";

/// A segment response: whole bytes, or parts streamed as they are cut.
enum Served {
	Bytes(Response),
	Streaming(Stream),
}

/// The whole segment `id` names: its bytes once listed, else streamed part by part while open.
async fn whole(
	server: &Server,
	rendition: &Arc<Rendition>,
	id: &segments::Id,
	recorded: Option<(segments::Parts, Sources)>,
) -> Result<Served, Response> {
	let missing = || match rendition.is_minted() {
		true => refuse(Unserved::Minted),
		false => refused(StatusCode::NOT_FOUND, SEGMENT_MISSING),
	};
	let Some((mut parts, sources)) = (match recorded {
		Some(recorded) => Some(recorded),
		None => rendition.parts_with_sources(id).await.map_err(server_error)?,
	}) else {
		return Err(missing());
	};
	if parts.listed() {
		// The cut ends unavailable if a generation change while fetching swapped the rows.
		return match kio::wait(|waiter| parts.poll_whole(waiter))
			.await
			.map_err(server_error)?
		{
			Some(body) => Ok(Served::Bytes(segment_bytes((body, sources), server))),
			None => Err(missing()),
		};
	}
	// Nothing is answered before a part is cut, so a segment gone before then is still a 404.
	let first = match kio::wait(|waiter| parts.poll_cut(waiter)).await.map_err(server_error)? {
		Cutting::Part(part) => part.bytes,
		Cutting::Whole(_) | Cutting::Unavailable => return Err(missing()),
	};
	Ok(Served::Streaming(Stream {
		first: Some(first),
		parts,
		sources,
		park: kio::Park::default(),
	}))
}

/// The bytes `range` asks for of the segment `id` names, once the parts holding them are cut.
async fn ranged(
	server: &Server,
	rendition: &Arc<Rendition>,
	id: &segments::Id,
	range: super::Range,
	recorded: Option<(segments::Parts, Sources)>,
) -> Result<Served, Response> {
	let missing = || match rendition.is_minted() {
		true => refuse(Unserved::Minted),
		false => refused(StatusCode::NOT_FOUND, SEGMENT_MISSING),
	};
	let Some((mut parts, sources)) = (match recorded {
		Some(recorded) => Some(recorded),
		None => rendition.parts_with_sources(id).await.map_err(server_error)?,
	}) else {
		return Err(missing());
	};
	// A listed segment answers once whole, with its length. One still growing answers once the
	// parts the range needs are cut, its length unknown, unless it finishes first.
	let growing = !parts.listed();
	// The parts read so far, each shared with every other reader.
	let mut cut = Vec::new();
	let mut read = 0u64;
	let whole = loop {
		if growing && range.reached(read) {
			break None;
		}
		match kio::wait(|waiter| parts.poll_cut(waiter)).await.map_err(server_error)? {
			Cutting::Part(part) => {
				read += part.bytes.len() as u64;
				cut.push(part.bytes);
			}
			Cutting::Whole(body) => break Some(body),
			Cutting::Unavailable => return Err(missing()),
		}
	};
	let response = match whole {
		Some(body) => {
			let total = body.len() as u64;
			let Some((first, last)) = range.within(total) else {
				return Ok(Served::Bytes(unsatisfiable(total)));
			};
			let body = body.slice(first as usize..=last as usize);
			partial(body, first, last, Some(total), sources, server)
		}
		None => {
			let (first, last) = range.growing(read);
			partial(span(&cut, first, last), first, last, None, sources, server)
		}
	};
	Ok(Served::Bytes(response))
}

/// Bytes `first` through `last` of `parts` back to back: a slice of one part when they fall within
/// it, else the slices of each joined.
fn span(parts: &[Bytes], first: u64, last: u64) -> Bytes {
	let mut slices = Vec::new();
	let mut offset = 0u64;
	for part in parts {
		let end = offset + part.len() as u64;
		if end > first && offset <= last {
			let from = first.max(offset) - offset;
			let to = last.min(end - 1) - offset;
			slices.push(part.slice(from as usize..=to as usize));
		}
		offset = end;
	}
	match slices.len() {
		1 => slices.pop().expect("one slice"),
		_ => slices.concat().into(),
	}
}

/// A `206 Partial Content` answering bytes `first` to `last` of a segment `total` long, when known.
fn partial(body: Bytes, first: u64, last: u64, total: Option<u64>, sources: Sources, server: &Server) -> Response {
	let length = total.map_or_else(|| "*".to_string(), |total| total.to_string());
	(
		StatusCode::PARTIAL_CONTENT,
		axum::Extension(sources),
		[(header::CONTENT_RANGE, format!("bytes {first}-{last}/{length}"))],
		media_bytes(body, server),
	)
		.into_response()
}

/// A `416 Range Not Satisfiable` for a segment `total` long, or as long as read so far.
fn unsatisfiable(total: u64) -> Response {
	(
		StatusCode::RANGE_NOT_SATISFIABLE,
		[
			(header::CACHE_CONTROL, "no-store".to_string()),
			(header::CONTENT_RANGE, format!("bytes */{total}")),
		],
	)
		.into_response()
}

/// A segment's parts streamed as they are cut, after the first.
struct Stream {
	first: Option<Bytes>,
	parts: segments::Parts,
	sources: Sources,
	park: kio::Park,
}

impl Stream {
	/// A chunked `200 OK` streaming the segment.
	fn response(self, server: &Server) -> Response {
		let sources = self.sources.clone();
		let mut response = media_bytes(Bytes::new(), server);
		*response.body_mut() = axum::body::Body::new(self);
		(axum::Extension(sources), response).into_response()
	}
}

impl http_body::Body for Stream {
	type Data = Bytes;
	type Error = crate::Error;

	fn poll_frame(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Option<Result<http_body::Frame<Bytes>, crate::Error>>> {
		let this = &mut *self;
		if let Some(first) = this.first.take() {
			return Poll::Ready(Some(Ok(http_body::Frame::data(first))));
		}
		let parts = &mut this.parts;
		// Cut short, the body fails rather than ends, so the player never takes it for whole.
		match std::task::ready!(this.park.poll(cx, |waiter| parts.poll_next(waiter))) {
			Ok(Some(part)) => Poll::Ready(Some(Ok(http_body::Frame::data(part.bytes)))),
			Ok(None) => Poll::Ready(None),
			Err(err) => Poll::Ready(Some(Err(err))),
		}
	}
}

/// Hold `visit` and `demand` through the HTTP body's lifetime.
fn held(response: Response, visit: Option<Visit>, demand: Option<crate::export::Demand>) -> Response {
	let (parts, body) = response.into_parts();
	Response::from_parts(
		parts,
		axum::body::Body::new(Demanded {
			body,
			_demand: demand,
			_visit: visit,
		}),
	)
}

/// Retain demand through the HTTP body's lifetime, including backpressure from a slow player.
fn demanded(response: Response, demand: crate::export::Demand) -> Response {
	held(response, None, Some(demand))
}

struct Demanded {
	body: axum::body::Body,
	_demand: Option<crate::export::Demand>,
	_visit: Option<Visit>,
}

impl http_body::Body for Demanded {
	type Data = Bytes;
	type Error = axum::Error;
	fn poll_frame(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
		Pin::new(&mut self.body).poll_frame(cx)
	}
	fn is_end_stream(&self) -> bool {
		self.body.is_end_stream()
	}
	fn size_hint(&self) -> http_body::SizeHint {
		self.body.size_hint()
	}
}

/// A rendition of one publisher identity, as an identity-scoped URL names it.
#[derive(Clone, Copy)]
struct At<'a> {
	route: &'a Route,
	identity: &'a str,
	kind: Kind,
	rendition: &'a str,
	/// Whether to refuse an ended identity's lingering tail (see [`Request::live`]).
	live: bool,
}

impl<'a> At<'a> {
	fn new(route: &'a Route, identity: &'a str, kind: Kind, rendition: &'a str, live: bool) -> Self {
		Self {
			route,
			identity,
			kind,
			rendition,
			live,
		}
	}
}

/// Why no rendition answers an identity-scoped URL.
enum Refusal {
	Unserved(Unserved),
	/// The URL's identity no longer serves.
	Ended,
	/// The identity lists no such rendition.
	Unknown,
	Failed(crate::Error),
}

impl Refusal {
	fn response(self) -> Response {
		match self {
			Self::Unserved(unserved) => refuse(unserved),
			Self::Ended => refused(StatusCode::NOT_FOUND, IDENTITY_ENDED),
			Self::Unknown => refused(StatusCode::NOT_FOUND, "unknown rendition"),
			Self::Failed(err) => server_error(err),
		}
	}
}

/// Resolve a rendition and the visit to the broadcaster serving it, waiting for the catalog to
/// populate.
async fn rendition_for(server: &Server, at: At<'_>) -> Result<(Visit, Arc<Rendition>), Refusal> {
	rendition_found(server, at, Found::Playable).await
}

/// What a request waits for before looking up its rendition.
#[derive(Clone, Copy)]
enum Found {
	/// Any rendition with a playable playlist, as a playlist request needs.
	Playable,
	/// The rendition itself, as a segment request needs: its parts may be cut before it lists one.
	Rendition,
}

/// [`rendition_for`], waiting for what `found` says.
async fn rendition_found(server: &Server, at: At<'_>, found: Found) -> Result<(Visit, Arc<Rendition>), Refusal> {
	let visit = server
		.identity(at.route.broadcast.as_str(), at.identity, at.live)
		.await
		.map_err(Refusal::Unserved)?
		.ok_or(Refusal::Ended)?;
	let broadcaster = &visit.broadcaster;
	if matches!(found, Found::Playable) {
		broadcaster.start_watching();
	}
	let rendition = match &at.route.include {
		// Resolve a cold edge's include before looking up its rendition. This
		// bounds discovery only; the requested rendition's first encode waits below.
		Some(include) => {
			match kio::clock::timeout(READY_TIMEOUT, broadcaster.include(include, at.kind, at.rendition)).await {
				Ok(Ok(crate::export::include::Lookup::Found(rendition))) => rendition,
				Ok(Ok(crate::export::include::Lookup::Ended)) => return Err(Refusal::Ended),
				Ok(Ok(crate::export::include::Lookup::Unknown)) | Err(_) => return Err(Refusal::Unknown),
				Ok(Err(err)) => return Err(Refusal::Failed(err)),
			}
		}
		None => match found {
			Found::Playable => {
				let _ = kio::clock::timeout(READY_TIMEOUT, broadcaster.ready()).await;
				broadcaster.rendition(at.kind, at.rendition).ok_or(Refusal::Unknown)?
			}
			Found::Rendition => kio::clock::timeout(READY_TIMEOUT, broadcaster.found(at.kind, at.rendition))
				.await
				.ok()
				.flatten()
				.ok_or(Refusal::Unknown)?,
		},
	};
	Ok((visit, rendition))
}

fn m3u8((body, sources): (String, Sources)) -> Response {
	// Playlists mutate as the live edge advances, so they must not be cached.
	(
		axum::Extension(sources),
		[(header::CONTENT_TYPE, M3U8), (header::CACHE_CONTROL, "no-cache")],
		body,
	)
		.into_response()
}

fn mpd((body, sources): (String, Sources)) -> Response {
	// Like the playlists: the manifest mutates as the live edge advances.
	(
		axum::Extension(sources),
		[(header::CONTENT_TYPE, MPD), (header::CACHE_CONTROL, "no-cache")],
		body,
	)
		.into_response()
}

fn media_result(result: crate::Result<Option<(Bytes, Sources)>>, server: &Server, missing: &'static str) -> Response {
	match result {
		Ok(Some((bytes, sources))) => (axum::Extension(sources), media_bytes(bytes, server)).into_response(),
		Ok(None) => refused(StatusCode::NOT_FOUND, missing),
		Err(err) => server_error(err),
	}
}

/// A whole segment: its bytes, saying ranges of it are served.
fn segment_bytes((bytes, sources): (Bytes, Sources), server: &Server) -> Response {
	let mut response = (axum::Extension(sources), media_bytes(bytes, server)).into_response();
	response
		.headers_mut()
		.insert(header::ACCEPT_RANGES, header::HeaderValue::from_static("bytes"));
	response
}

fn media_bytes(body: Bytes, server: &Server) -> Response {
	// Init/segment bytes never change while their URL is listed, but a run spliced into one
	// identity without a generation (see `Broadcaster::set_generation`) can repeat the old run's
	// segment numbers and pts with different media. Cap shared caching at the playlist window -
	// every concurrent viewer of the live window still hits the cache, while a stale run's bytes
	// age out as fast as the window that stopped listing them.
	let max_age = server.inner.config.export.window.as_secs().max(1);
	(
		[
			(header::CONTENT_TYPE, MP4.to_string()),
			(header::CACHE_CONTROL, format!("public, max-age={max_age}")),
		],
		body,
	)
		.into_response()
}

/// A refusal with its plain-text `reason`. The resource may appear later (a segment not yet
/// produced, a broadcast about to go live), so a CDN never pins it.
fn refused(status: StatusCode, reason: &'static str) -> Response {
	(status, [(header::CACHE_CONTROL, "no-store")], reason).into_response()
}

fn refuse(unserved: Unserved) -> Response {
	match unserved {
		Unserved::NotLive => refused(StatusCode::NOT_FOUND, NOT_LIVE),
		Unserved::Minted => refused(StatusCode::CONFLICT, MINTED),
	}
}

fn server_error(err: crate::Error) -> Response {
	// A catalog denied mid-stream still answers as a denial.
	if err.is_denied() {
		tracing::debug!(%err, "hls reference denied");
		return refused(StatusCode::FORBIDDEN, "broadcast denied");
	}
	tracing::warn!(%err, "hls request failed");
	refused(StatusCode::INTERNAL_SERVER_ERROR, "hls request failed")
}

#[cfg(test)]
mod tests {
	mod cold_master;
	mod continuity;
	mod delta;
	mod grace;
	mod open_segment;
	mod parts;

	use super::*;

	#[test]
	fn ll_query_directives_stay_on_the_playlist_request() {
		assert_eq!(
			child_query(Some("jwt=abc&_HLS_msn=12&_HLS_part=3&x=1&_HLS_skip=YES")),
			Some("jwt=abc&x=1".to_string())
		);
		assert_eq!(child_query(Some("_HLS_msn=12")), None);
		assert_eq!(query_value(Some("jwt=abc&_HLS_msn=12"), "_HLS_msn"), Some("12"));
	}

	/// A millisecond track: the frames written here carry timestamps. It sets no publisher max
	/// age, so the segments a playlist lists stay fetchable once superseded.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None)
	}

	const TIMEOUT: Duration = Duration::from_secs(10);

	/// A server that opted into Low-Latency HLS.
	fn low_latency() -> crate::server::Config {
		crate::server::Config {
			low_latency: true,
			..Default::default()
		}
	}

	/// The identity each test's catalog broadcast announces.
	const RUN: &str = "01920000-0000-7000-8000-000000000000";
	/// The URL token of the named [`RUN`]: the first 64 bits of SHA-256 over `0x00 || RUN`.
	const AT: &str = "82dbe9b7c7e4dd2d";

	fn run() -> moq_net::origin::RouteOptions {
		moq_net::origin::RouteOptions::default().with_identity(RUN.parse().unwrap(), 0)
	}

	fn vp8_frame(micros: u64, keyframe: bool) -> moq_mux::container::Frame {
		let payload = if keyframe {
			&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00][..]
		} else {
			&[0x31, 0x00, 0x00][..]
		};
		moq_mux::container::Frame::new(
			moq_net::Timestamp::from_micros(micros).unwrap(),
			bytes::Bytes::copy_from_slice(payload),
		)
		.with_keyframe(keyframe)
	}

	/// A catalog config declaring a two-second join interval up front, so its renditions are listed.
	fn hls_config() -> moq_mux::catalog::Config {
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		catalog.sync.interval = Some(Duration::from_secs(2));
		moq_mux::catalog::Config::default().with_catalog(catalog)
	}

	fn video_config() -> hang::catalog::VideoConfig {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(30.0);
		config
	}

	async fn oneshot(app: axum::Router, uri: &str) -> axum::http::Response<axum::body::Body> {
		use tower::ServiceExt;
		app.oneshot(
			axum::extract::Request::builder()
				.uri(uri)
				.body(axum::body::Body::empty())
				.unwrap(),
		)
		.await
		.unwrap()
	}

	async fn wait_listed(app: &axum::Router, playlist: &str, segment: &str) {
		let deadline = kio::clock::now().saturating_add(TIMEOUT);
		let mut last = String::new();
		loop {
			let response = oneshot(app.clone(), playlist).await;
			if response.status() == StatusCode::OK {
				let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
				last = String::from_utf8_lossy(&body).into_owned();
				if last.contains(segment) {
					return;
				}
			}
			assert!(
				kio::clock::now() < deadline,
				"{playlist} never listed {segment}: {last}"
			);
			kio::clock::sleep(Duration::from_millis(50)).await;
		}
	}

	fn publish_video(
		broadcast: &mut moq_net::broadcast::Producer,
		config: hang::catalog::VideoConfig,
		track: impl Into<Option<moq_net::track::Info>>,
	) -> (
		moq_mux::catalog::Producer,
		(),
		moq_net::track::Producer,
		moq_mux::container::Producer<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>,
	) {
		let catalog = moq_mux::catalog::Producer::new(broadcast, hls_config()).unwrap();
		let reserved = catalog.reserve();
		let track = broadcast.create_track("video0", track).unwrap();
		let media = reserved
			.video(
				track.clone(),
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
				config,
			)
			.unwrap();
		drop(reserved);
		(catalog, (), track, media)
	}

	fn write_three_gops(
		media: &mut moq_mux::container::Producer<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>,
	) {
		media.write(vp8_frame(0, true)).unwrap();
		media.write(vp8_frame(1_000_000, false)).unwrap();
		media.write(vp8_frame(2_000_000, true)).unwrap();
		media.write(vp8_frame(3_000_000, false)).unwrap();
		media.write(vp8_frame(4_000_000, true)).unwrap();
	}

	fn avc3_frame(micros: u64, keyframe: bool) -> moq_mux::container::Frame {
		let payload = if keyframe {
			bytes::Bytes::from(avc3_keyframe(640))
		} else {
			bytes::Bytes::from_static(&[0, 0, 0, 1, 0x41, 0x88, 0x88])
		};
		moq_mux::container::Frame::new(moq_net::Timestamp::from_micros(micros).unwrap(), payload)
			.with_keyframe(keyframe)
	}

	fn avc3_keyframe(width: u32) -> Vec<u8> {
		let mut bits = String::new();
		let mut ue = |value: u32| {
			let code = format!("{:b}", value + 1);
			bits.push_str(&"0".repeat(code.len() - 1));
			bits.push_str(&code);
		};
		for value in [0, 0, 2] {
			ue(value);
		}
		ue(1);
		bits.push('0');
		for size in [width, 240] {
			let code = format!("{:b}", size / 16);
			bits.push_str(&"0".repeat(code.len() - 1));
			bits.push_str(&code);
		}
		bits.push_str("11001");
		while !bits.len().is_multiple_of(8) {
			bits.push('0');
		}
		let mut keyframe = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f];
		keyframe.extend((bits.as_bytes().chunks(8)).map(|byte| {
			let byte = std::str::from_utf8(byte).unwrap();
			u8::from_str_radix(byte, 2).unwrap()
		}));
		keyframe.extend([0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0, 0, 1, 0x65]);
		keyframe.extend([0x88; 99]);
		keyframe
	}

	fn write_three_avc3_gops(
		media: &mut moq_mux::container::Producer<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>,
	) {
		media.write(avc3_frame(0, true)).unwrap();
		media.write(avc3_frame(1_000_000, false)).unwrap();
		media.write(avc3_frame(2_000_000, true)).unwrap();
		media.write(avc3_frame(3_000_000, false)).unwrap();
		media.write(avc3_frame(4_000_000, true)).unwrap();
	}

	async fn status(app: &axum::Router, uri: &str) -> StatusCode {
		oneshot(app.clone(), uri).await.status()
	}

	/// A master listing no variant would be unplayable, so it answers 404 until a rendition can
	/// start.
	#[tokio::test(start_paused = true)]
	async fn master_answers_404_until_a_rendition_can_start() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let (_catalog, _registration, _track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());

		let app = Server::spawned(origin.consume(), Default::default()).router();
		assert_eq!(status(&app, "/live/master.m3u8").await, StatusCode::NOT_FOUND);

		write_three_gops(&mut media);
		wait_listed(&app, "/live/master.m3u8", "video/video0/media.m3u8").await;
	}

	/// A plain live playlist never falls back to a classic render when its only segment is still
	/// open. The bounded wait answers not playable instead of publishing a segment without parts.
	#[tokio::test(start_paused = true)]
	async fn a_stalled_plain_playlist_does_not_fall_back_to_classic() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let (_catalog, _registration, _track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		media.write(vp8_frame(0, true)).unwrap();

		let app = Server::spawned(origin.consume(), low_latency()).router();
		let playlist = format!("/live/@{AT}/video/video0/media.m3u8");
		let request = tokio::spawn(async move { oneshot(app, &playlist).await });
		kio::clock::sleep(READY_TIMEOUT.saturating_mul(2)).await;
		let response = request.await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
	}

	/// A player keeps the adaptation sets of the first manifest it loads, so a fresh edge's first
	/// manifest already lists an inline-codec video rendition, whose init is only known from media.
	#[tokio::test(start_paused = true)]
	async fn the_first_manifest_lists_inline_video() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let inline = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		let (_catalog, _registration, _track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), inline, timed());
		write_three_gops(&mut media);

		let app = Server::spawned(origin.consume(), Default::default()).router();
		let response = oneshot(app, "/live/manifest.mpd").await;
		assert_eq!(response.status(), StatusCode::OK);
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body = String::from_utf8(body.to_vec()).unwrap();
		assert!(body.contains("id=\"video/video0\""), "{body}");
	}

	/// A cold server can answer an inline-codec init as its first request, without a playlist
	/// request having started its root watchers first.
	#[tokio::test(start_paused = true)]
	async fn a_cold_server_serves_an_inline_avc3_init_without_a_playlist() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let mut inline = hang::catalog::VideoConfig::new("avc3.42c01f".parse::<hang::catalog::VideoCodec>().unwrap());
		inline.coded_width = Some(640);
		inline.coded_height = Some(240);
		let (_catalog, _registration, _track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), inline, timed());
		write_three_avc3_gops(&mut media);

		// Learn the deterministic init hash from a separate eager broadcaster. The server under
		// test is a fresh cold edge and receives only the init request below.
		let warm = Server::spawned(origin.consume(), Default::default());
		let broadcaster = warm.broadcaster("live").await.expect("announced");
		broadcaster.ready().await;
		broadcaster
			.rendition(crate::export::Kind::Video, "video0")
			.expect("inline rendition")
			.playlist(None)
			.await
			.expect("inline playlist")
			.expect("inline playlist body");
		let hash = broadcaster
			.rendition(crate::export::Kind::Video, "video0")
			.expect("inline rendition")
			.built_hash();
		drop(broadcaster);
		drop(warm);

		let cold = Server::spawned(origin.consume(), Default::default());
		let uri = format!("/live/@{AT}/video/video0/init.{hash}.mp4");
		let response = oneshot(cold.router(), &uri).await;
		let status = response.status();
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		assert_eq!(status, StatusCode::OK, "{uri}: {}", String::from_utf8_lossy(&body));
	}

	/// A publisher that drops its tracks before its route ends serves its renditions as a tail, so
	/// the first manifest a player loads from it waits for the video init that tail lists, rather
	/// than answering without the inline-codec video it can never add later.
	#[tokio::test(start_paused = true)]
	async fn the_first_manifest_of_a_tail_lists_inline_video() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let inline = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		let (mut catalog, _registration, track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), inline, timed());
		write_three_gops(&mut media);

		// Followed, but nothing has built the video init yet.
		let server = Server::spawned(origin.consume(), Default::default());
		let broadcaster = server.broadcaster("live").await.expect("announced");
		broadcaster.ready().await;
		// Finished cleanly, so its playlists end rather than fail.
		drop((media.finish().unwrap(), track));
		let deadline = kio::clock::now().saturating_add(TIMEOUT);
		while !broadcaster.is_empty() {
			assert!(kio::clock::now() < deadline, "the emptied catalog never arrived");
			kio::clock::sleep(Duration::from_millis(50)).await;
		}
		catalog.finish().unwrap();
		drop(broadcast);
		kio::clock::timeout(TIMEOUT, broadcaster.closed())
			.await
			.expect("never closed");

		let response = oneshot(server.router(), "/live/manifest.mpd").await;
		let status = response.status();
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body = String::from_utf8(body.to_vec()).unwrap();
		assert_eq!(status, StatusCode::OK, "{body}");
		assert!(body.contains("id=\"video/video0\""), "{body}");
	}

	/// Only a request answered successfully keeps its path followed: a player polling its
	/// playlist keeps it, while a stream of refused lookups lets it go after a linger.
	#[tokio::test(start_paused = true)]
	async fn only_a_successful_request_keeps_its_path_followed() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let (_catalog, _registration, _track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		write_three_gops(&mut media);

		let server = Server::spawned(origin.consume(), Default::default());
		let app = server.router();
		let playlist = format!("/live/@{AT}/video/video0/media.m3u8");
		wait_listed(&app, &playlist, ".0.m4s").await;
		let followed = Arc::downgrade(&server.inner.broadcasts.lock().unwrap().followed["live"]);
		let half = (crate::export::Config::default().window + super::super::IDLE_GRACE) / 2;

		for _ in 0..4 {
			kio::clock::sleep(half).await;
			assert_eq!(status(&app, &playlist).await, StatusCode::OK);
		}
		assert_ne!(followed.strong_count(), 0, "a polled path was forgotten");

		for _ in 0..4 {
			kio::clock::sleep(half).await;
			assert_eq!(
				status(&app, &format!("/live/@{AT}/video/missing/media.m3u8")).await,
				StatusCode::NOT_FOUND
			);
		}
		assert_eq!(followed.strong_count(), 0, "refused lookups kept the path followed");
	}

	/// A denied video can never be listed, so it never holds the manifest until the first-video
	/// wait times out: the playable audio is served at once.
	#[tokio::test(start_paused = true)]
	async fn a_denied_video_never_holds_the_manifest() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room/live", run()).unwrap();
		let secret = origin
			.route("room/secret", moq_net::origin::RouteOptions::default())
			.unwrap();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), hls_config()).unwrap();
		let reserved = catalog.reserve();
		let mut config = video_config();
		config.broadcast = Some(moq_net::path::Relative::new("./secret").unwrap());
		let mut video = reserved
			.video(
				secret.broadcast().create_track("video0", timed()).unwrap(),
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
				config,
			)
			.unwrap();
		let mut audio = reserved
			.audio(
				broadcast.broadcast().create_track("audio0", timed()).unwrap(),
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
				hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
			)
			.unwrap();
		drop(reserved);
		write_three_gops(&mut video);
		for micros in [0, 2_000_000, 4_000_000] {
			let keyframe = audio.needs_keyframe();
			audio.write(vp8_frame(micros, keyframe)).unwrap();
			audio.cut(None).unwrap();
		}

		let restricted = origin
			.consume()
			.scope(
				"",
				&moq_net::Prefixes::from("room/live".parse::<moq_net::Prefix>().unwrap()),
			)
			.unwrap();
		let app = Server::spawned(restricted, Default::default()).router();
		let start = kio::clock::now();
		let response = oneshot(app, "/room/live/manifest.mpd").await;
		assert!(start.elapsed() < READY_TIMEOUT, "waited {:?}", start.elapsed());
		assert_eq!(response.status(), StatusCode::OK);
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body = String::from_utf8(body.to_vec()).unwrap();
		assert!(body.contains("id=\"audio/audio0\""), "{body}");
		assert!(!body.contains("id=\"video/video0\""), "{body}");
	}

	/// A restarted publisher gets URLs of its own, whose numbering starts over: the master lists
	/// the replacement, while a player already on the old identity keeps its playlist until that
	/// identity's broadcast closes.
	#[tokio::test(start_paused = true)]
	async fn a_restart_lists_the_replacement_under_its_own_urls() {
		let origin = moq_tokio::origin::spawn();
		let old = origin.route("live", run()).expect("publish");
		let (old_catalog, _, old_track, mut old_media) =
			publish_video(&mut old.broadcast().clone(), video_config(), timed());
		write_three_gops(&mut old_media);

		let server = Server::spawned(origin.consume(), Default::default());
		let app = server.router();
		let old_playlist = format!("/live/@{AT}/video/video0/media.m3u8");
		wait_listed(&app, "/live/master.m3u8", &format!("@{AT}/video/video0/media.m3u8")).await;
		wait_listed(&app, &old_playlist, ".0.m4s").await;

		let broadcaster = server.broadcaster("live").await.expect("broadcaster");
		let rendition = broadcaster.rendition(Kind::Video, "video0").unwrap();
		let tag = rendition.tag();
		let old_segment = format!("/live/@{AT}/video/video0/seg/{tag}.0.m4s");

		let next = moq_net::Identity::random();
		let new = origin
			.route(
				"live",
				moq_net::origin::RouteOptions::default().with_identity(next.clone(), 0),
			)
			.expect("publish");
		let (_new_catalog, _, _new_track, mut new_media) =
			publish_video(&mut new.broadcast().clone(), video_config(), timed());
		write_three_gops(&mut new_media);
		let new_playlist = format!("/live/@{}/video/video0/media.m3u8", crate::export::token(&next));
		wait_listed(
			&app,
			"/live/master.m3u8",
			&format!("@{}/video/video0/media.m3u8", crate::export::token(&next)),
		)
		.await;
		wait_listed(&app, &new_playlist, ".0.m4s").await;
		assert_eq!(status(&app, &old_playlist).await, StatusCode::OK);
		assert_eq!(status(&app, &old_segment).await, StatusCode::OK);

		drop((old_catalog, old_track, old_media, old));
		let deadline = kio::clock::now().saturating_add(TIMEOUT);
		while status(&app, &old_playlist).await != StatusCode::NOT_FOUND {
			assert!(kio::clock::now() < deadline, "the closed identity kept serving");
			kio::clock::sleep(Duration::from_millis(50)).await;
		}
		assert_eq!(status(&app, &old_segment).await, StatusCode::NOT_FOUND);
		assert_eq!(status(&app, &new_playlist).await, StatusCode::OK);
	}

	/// A replaced identity's recording ends at the segments it listed before the takeover, even
	/// while its publisher keeps sending, and the replacement records at once without waiting
	/// on that drain.
	#[tokio::test(start_paused = true)]
	async fn a_replaced_recording_ends_at_what_it_listed() {
		let origin = moq_tokio::origin::spawn();
		let old = origin.route("live", run()).expect("publish");
		let (_old_catalog, _, _old_track, mut old_media) =
			publish_video(&mut old.broadcast().clone(), video_config(), timed());
		// Keyframes at 0, 2, and 4 s list segments 0 and 1; the third waits for its successor.
		write_three_gops(&mut old_media);

		let server = Server::spawned(origin.consume(), Default::default());
		let app = server.router();
		let old_playlist = format!("/live/@{AT}/video/video0/media.m3u8");
		wait_listed(&app, &old_playlist, ".1.m4s").await;
		let replaced = server.broadcaster("live").await.expect("announced");
		let mut old_renditions = replaced.renditions();
		let old_rendition = replaced.rendition(Kind::Video, "video0").expect("listed");
		// Held, not read, until the replacement has recorded.
		let mut old_segments = old_rendition.segments();

		let next = moq_net::Identity::random();
		let new = origin
			.route(
				"live",
				moq_net::origin::RouteOptions::default().with_identity(next.clone(), 0),
			)
			.expect("publish");
		let (_new_catalog, _, _new_track, mut new_media) =
			publish_video(&mut new.broadcast().clone(), video_config(), timed());
		write_three_gops(&mut new_media);

		let deadline = kio::clock::now().saturating_add(TIMEOUT);
		let successor = loop {
			let current = server.broadcaster("live").await.expect("announced");
			if *current.token() == crate::export::token(&next) {
				break current;
			}
			assert!(kio::clock::now() < deadline, "the replacement was never served");
			kio::clock::sleep(Duration::from_millis(50)).await;
		};
		let mut renditions = successor.renditions();
		let rendition = loop {
			match kio::clock::timeout(TIMEOUT, renditions.next()).await {
				Ok(Ok(Some(crate::export::renditions::Event::Added(rendition)))) => break rendition,
				Ok(Ok(Some(_))) => continue,
				_ => panic!("the replacement listed no rendition"),
			}
		};
		let mut segments = rendition.segments();
		let first = kio::clock::timeout(TIMEOUT, segments.next())
			.await
			.expect("the replacement waited on the old drain")
			.unwrap()
			.expect("the replacement recorded");
		assert_eq!(first.segment, 0);

		// The old publisher keeps going: these would list segments 2 and 3.
		old_media.write(vp8_frame(6_000_000, true)).unwrap();
		old_media.write(vp8_frame(8_000_000, true)).unwrap();
		old_media.write(vp8_frame(10_000_000, true)).unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;

		let mut recorded = Vec::new();
		while let Some(segment) = kio::clock::timeout(TIMEOUT, old_segments.next())
			.await
			.expect("the replaced recording never ended")
			.unwrap()
		{
			assert!(segment.media.is_some(), "listed media drains");
			recorded.push(segment.segment);
		}
		assert_eq!(recorded, [0, 1], "exactly what was listed before the takeover");
		let playlist = old_rendition.media_playlist(None).unwrap().expect("listed");
		assert!(playlist.contains("#EXT-X-ENDLIST"), "{playlist}");
		assert!(
			!playlist.contains(&format!("seg/{}.2.m4s", old_rendition.tag())),
			"{playlist}"
		);

		let mut added = 0;
		while let Some(event) = kio::clock::timeout(TIMEOUT, old_renditions.next())
			.await
			.expect("the replaced rendition set never ended")
			.unwrap()
		{
			added += matches!(event, crate::export::renditions::Event::Added(_)) as usize;
		}
		assert_eq!(added, 1);
		assert!(!replaced.is_closed(), "its publisher is still sending");
	}

	/// A server that has yet to index a segment another server listed waits for its index rather
	/// than answering a spurious 404, while a listed segment answers at once.
	#[tokio::test(start_paused = true)]
	async fn a_segment_not_yet_indexed_waits_for_the_index() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let (_catalog, _registration, _track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		write_three_gops(&mut media);

		let server = Server::spawned(origin.consume(), Default::default());
		let app = server.router();
		wait_listed(&app, &format!("/live/@{AT}/video/video0/media.m3u8"), ".1.m4s").await;

		let broadcaster = server.broadcaster("live").await.expect("broadcaster");
		let rendition = broadcaster.rendition(Kind::Video, "video0").unwrap();
		let tag = rendition.tag();
		// Segment 2 lists once the keyframe after it arrives.
		let uri = format!("/live/@{AT}/video/video0/seg/{tag}.2.m4s");
		let next = tokio::spawn({
			let app = app.clone();
			async move { oneshot(app, &uri).await }
		});
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!next.is_finished(), "answered before the index reached it");
		media.write(vp8_frame(6_000_000, true)).unwrap();
		let response = next.await.unwrap();
		assert_eq!(response.status(), StatusCode::OK);

		// A listed segment answers without waiting.
		let start = kio::clock::now();
		assert_eq!(
			status(&app, &format!("/live/@{AT}/video/video0/seg/{tag}.1.m4s")).await,
			StatusCode::OK
		);
		assert_eq!(start.elapsed(), Duration::ZERO, "a listed segment waited");
	}

	/// A dropped media track answers every listing with an uncacheable error rather than ending it
	/// as a complete recording.
	#[tokio::test(start_paused = true)]
	async fn a_dropped_media_track_answers_an_uncacheable_error() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let (mut catalog, _registration, track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		write_three_gops(&mut media);
		media.write(vp8_frame(6_000_000, true)).unwrap();

		let app = Server::spawned(origin.consume(), Default::default()).router();
		wait_listed(&app, &format!("/live/@{AT}/video/video0/media.m3u8"), ".2.m4s").await;
		assert_eq!(status(&app, "/live/manifest.mpd").await, StatusCode::OK);

		// The track drops unfinished while its rendition stays in the catalog, as a relay's copy
		// does when its upstream is lost: dropping the producer retires the rendition, so list it
		// again at once.
		let rendition = catalog.snapshot().video.renditions["video0"].clone();
		drop((track, media));
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert("video0".into(), rendition);
		for uri in [&format!("/live/@{AT}/video/video0/media.m3u8"), "/live/manifest.mpd"] {
			let deadline = kio::clock::now().saturating_add(TIMEOUT);
			let response = loop {
				let response = oneshot(app.clone(), uri).await;
				if response.status() != StatusCode::OK {
					break response;
				}
				assert!(kio::clock::now() < deadline, "{uri} never failed");
				kio::clock::sleep(Duration::from_millis(50)).await;
			};
			assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "{uri}");
			assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store", "{uri}");
		}
	}

	/// Only the URLs the renderers emit are served: the init under its hash, segments under the
	/// current generation. Paused, since a refused lookup waits out [`READY_TIMEOUT`].
	#[tokio::test(start_paused = true)]
	async fn serves_only_versioned_media_urls() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let (_catalog, _registration, _track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		write_three_gops(&mut media);

		let server = Server::spawned(origin.consume(), Default::default());
		let app = server.router();
		wait_listed(&app, &format!("/live/@{AT}/video/video0/media.m3u8"), ".0.m4s").await;
		let broadcaster = server.broadcaster("live").await.expect("broadcaster");
		let rendition = broadcaster.rendition(Kind::Video, "video0").unwrap();
		let tag = rendition.tag();
		broadcaster.set_generation(Some("run-1")).unwrap();

		let response = oneshot(app.clone(), &format!("/live/@{AT}/video/video0/media.m3u8")).await;
		let expected = crate::export::Source {
			path: moq_net::Path::from_static("live"),
			identity: Some(RUN.parse().unwrap()),
		};
		assert!(response.extensions().get::<Sources>().unwrap().iter().eq([&expected]));
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let playlist = String::from_utf8(body.to_vec()).unwrap();
		assert!(playlist.contains(&format!("\nseg/run-1.{tag}.0.m4s\n")), "{playlist}");
		let map = playlist.lines().find(|line| line.starts_with("#EXT-X-MAP:")).unwrap();
		let init = map
			.strip_prefix("#EXT-X-MAP:URI=\"")
			.unwrap()
			.strip_suffix('"')
			.unwrap();

		for uri in [
			"/live/master.m3u8".to_string(),
			"/live/manifest.mpd".to_string(),
			format!("/live/@{AT}/video/video0/{init}"),
			format!("/live/@{AT}/video/video0/seg/run-1.{tag}.0.m4s"),
		] {
			let response = oneshot(app.clone(), &uri).await;
			assert_eq!(response.status(), StatusCode::OK, "{uri}");
			assert!(
				response.extensions().get::<Sources>().unwrap().iter().eq([&expected]),
				"{uri}"
			);
		}
		assert_eq!(
			status(&app, &format!("/live/@{AT}/video/video0/init.mp4")).await,
			StatusCode::NOT_FOUND
		);
		assert_eq!(
			status(&app, &format!("/live/@{AT}/video/video0/init.0000000000000000.mp4")).await,
			StatusCode::NOT_FOUND
		);

		assert_eq!(
			status(&app, &format!("/live/@{AT}/video/video0/seg/run-1.{tag}.t0.m4s")).await,
			StatusCode::OK
		);
		assert_eq!(
			status(&app, &format!("/live/@{AT}/video/video0/seg/{tag}.0.m4s")).await,
			StatusCode::NOT_FOUND
		);
		assert_eq!(
			status(&app, &format!("/live/@{AT}/video/video0/seg/run-0.{tag}.0.m4s")).await,
			StatusCode::NOT_FOUND
		);

		// A new run: the previous generation's URLs are refused even for numbers it reuses.
		broadcaster.set_generation(Some("run-2")).unwrap();
		assert_eq!(
			status(&app, &format!("/live/@{AT}/video/video0/seg/run-1.{tag}.0.m4s")).await,
			StatusCode::NOT_FOUND
		);
	}

	#[tokio::test(start_paused = true)]
	async fn denied_sibling_media_answers_403_without_poisoning_allowed_siblings() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("room/live", run()).unwrap();
		let source = origin
			.route("room/source", moq_net::origin::RouteOptions::default())
			.unwrap();
		let secret = origin
			.route("room/secret", moq_net::origin::RouteOptions::default())
			.unwrap();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), hls_config()).unwrap();
		let reserved = catalog.reserve();
		let mut config = video_config();
		config.broadcast = Some(moq_net::path::Relative::new("./source").unwrap());
		let mut allowed = reserved
			.video(
				source.broadcast().create_track("video0", timed()).unwrap(),
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
				config,
			)
			.unwrap();
		let mut config = video_config();
		config.broadcast = Some(moq_net::path::Relative::new("./secret").unwrap());
		let mut denied = reserved
			.video(
				secret.broadcast().create_track("video1", timed()).unwrap(),
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
				config,
			)
			.unwrap();
		drop(reserved);
		write_three_gops(&mut allowed);
		write_three_gops(&mut denied);

		let prefixes = ["room/live", "room/source"]
			.into_iter()
			.map(|path| path.parse::<moq_net::Prefix>().unwrap())
			.collect();
		let restricted = origin.consume().scope("", &prefixes).unwrap();
		let server = Server::spawned(restricted, Default::default());
		let broadcaster = server.broadcaster("room/live").await.unwrap();
		broadcaster.ready().await;
		let tag = |name| broadcaster.rendition(Kind::Video, name).unwrap().resolved_tag();
		let allowed_uri = &format!("/room/live/@{AT}/video/video0/seg/{}.0.m4s", tag("video0"));
		let denied_uri = &format!("/room/live/@{AT}/video/video1/seg/{}.0.m4s", tag("video1"));
		let app = server.router();
		assert_eq!(oneshot(app.clone(), allowed_uri).await.status(), StatusCode::OK);
		for uri in [
			denied_uri,
			&format!("/room/live/@{AT}/video/video1/media.m3u8"),
			&format!("/room/live/@{AT}/video/video1/init.unknown.mp4"),
		] {
			let response = oneshot(app.clone(), uri).await;
			assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
			assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
			// The reason names no detail of the denied reference.
			assert_eq!(
				axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap(),
				"broadcast denied"
			);
		}
		let master = oneshot(app.clone(), "/room/live/master.m3u8").await;
		assert_eq!(master.status(), StatusCode::OK);
		let manifest = oneshot(app.clone(), "/room/live/manifest.mpd").await;
		assert_eq!(manifest.status(), StatusCode::OK);
		for response in [&master, &manifest] {
			let sources = response.extensions().get::<Sources>().unwrap();
			let paths: Vec<_> = sources.iter().map(|s| s.path.as_str()).collect();
			assert_eq!(paths, ["room/live", "room/source"]);
		}
		let master = axum::body::to_bytes(master.into_body(), usize::MAX).await.unwrap();
		let master = String::from_utf8(master.to_vec()).unwrap();
		assert!(master.contains("video/video0/"));
		assert!(!master.contains("video/video1/"));
		let first = |rendition: &Rendition| segments::Id {
			generation: rendition.generation().map(|generation| generation.to_string()),
			tag: rendition.resolved_tag().to_string(),
			at: segments::At::Sequence(0),
		};
		let rendition = broadcaster.rendition(Kind::Video, "video1").unwrap();
		assert!(matches!(
			rendition.segment(&first(&rendition)).await,
			Err(crate::Error::Mux(moq_mux::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::Unauthorized
			))))
		));
		// Broader authority can consume the referenced bytes, but cannot warm the
		// restricted server's export into using them.
		let broad = moq_mux::Source::new(origin.consume(), broadcast.broadcast().consume());
		let referenced = broad
			.resolve(Some(&moq_net::path::Relative::new("./secret").unwrap()))
			.await
			.unwrap();
		let mut group = referenced.track("video1").unwrap().fetch_group(0, None).await.unwrap();
		assert!(group.read_frame().await.unwrap().is_some());
		assert_eq!(oneshot(app.clone(), denied_uri).await.status(), StatusCode::FORBIDDEN);
		assert_eq!(oneshot(app.clone(), allowed_uri).await.status(), StatusCode::OK);
		assert_eq!(
			oneshot(
				app,
				&format!("/room/live/@{AT}/video/video0/seg/{}.9999.m4s", tag("video0"))
			)
			.await
			.status(),
			StatusCode::NOT_FOUND
		);
		// Readiness settles even when no rendition is authorized; it must not need
		// an allowed sibling to wake the server into reporting the typed refusal.
		let only_catalog = origin
			.consume()
			.scope(
				"",
				&moq_net::Prefixes::from("room/live".parse::<moq_net::Prefix>().unwrap()),
			)
			.unwrap();
		let all_denied = Server::spawned(only_catalog, Default::default());
		all_denied.broadcaster("room/live").await.unwrap().ready().await;
		assert_eq!(
			oneshot(all_denied.router(), denied_uri).await.status(),
			StatusCode::FORBIDDEN
		);

		// A records failure refuses listings, but its already-retained media
		// still drains. Authorization checks must not broaden that failure.
		let retained = broadcaster.rendition(Kind::Video, "video0").unwrap();
		retained.fail(crate::Error::Moq(moq_net::Error::Transport("connection lost".into())));
		assert!(retained.media_playlist(None).is_err());
		assert!(retained.latest_init().await.unwrap().is_some());
		assert!(retained.segment(&first(&retained)).await.unwrap().is_some());
	}
}
