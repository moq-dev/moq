//! `server publish`: WHIP server (RFC 9725).
//!
//! `POST /<broadcast-path>` accepts an SDP offer (`Content-Type: application/sdp`)
//! and returns an SDP answer. The request path becomes the broadcast name on
//! the upstream publish origin.

#[cfg(feature = "server")]
use axum::{
	Router,
	body::Bytes,
	extract::{OriginalUri, Path, State},
	http::{HeaderMap, HeaderValue, StatusCode, header},
	response::{IntoResponse, Response as HttpResponse},
	routing::post,
};
use str0m::Candidate;

use crate::{Error, Result, ingest::IngestSink, rate, sdp, server::Server, session};

pub use crate::server::Response;

#[cfg(feature = "server")]
#[derive(Clone)]
struct RouterState {
	server: Server,
	publisher: moq_net::origin::Producer,
	ingest: moq_mux::Ingest,
	rate: Option<moq_net::bandwidth::Limit>,
}

/// Build the WHIP axum router. Only with the `server` feature.
#[cfg(feature = "server")]
pub(crate) fn router(
	server: Server,
	publisher: moq_net::origin::Producer,
	ingest: moq_mux::Ingest,
	rate: Option<moq_net::bandwidth::Limit>,
) -> Router {
	Router::new()
		.route("/{*path}", post(handle).delete(delete))
		.with_state(RouterState {
			server,
			publisher,
			ingest,
			rate,
		})
}

#[cfg(feature = "server")]
async fn handle(
	State(state): State<RouterState>,
	Path(path): Path<String>,
	OriginalUri(uri): OriginalUri,
	headers: HeaderMap,
	body: Bytes,
) -> HttpResponse {
	// Keep post-stop traffic out of the drain. Recheck after registering so a
	// racing drain either waits for us or sees a request that cannot publish.
	if state.ingest.stop.is_stopped() {
		return StatusCode::SERVICE_UNAVAILABLE.into_response();
	}
	let active = state.server.inner.ingests.consume();
	if state.ingest.stop.is_stopped() {
		return StatusCode::SERVICE_UNAVAILABLE.into_response();
	}
	match accept_offer(&state, &path, &headers, body).await {
		Ok(response) => {
			let Response {
				resource_id,
				answer,
				session,
				..
			} = response;
			let mut response_headers = HeaderMap::new();
			response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/sdp"));
			if let Some(loc) = crate::server::session_location(&uri, &resource_id) {
				response_headers.insert(header::LOCATION, loc);
			}
			crate::task::detach(async move {
				let _active = active;
				let _ = session.run().await;
			});
			(StatusCode::CREATED, response_headers, answer).into_response()
		}
		Err(err) => {
			tracing::warn!(%err, "whip request failed");
			(status_for(&err), err.to_string()).into_response()
		}
	}
}

/// Router glue: enforce the WHIP `Content-Type` then hand the raw offer to
/// [`accept`], using the request path as the (unauthenticated) broadcast name.
#[cfg(feature = "server")]
async fn accept_offer(state: &RouterState, path: &str, headers: &HeaderMap, body: Bytes) -> Result<Response> {
	if !crate::server::is_sdp(headers) {
		return Err(Error::InvalidSdp("expected Content-Type: application/sdp".into()));
	}
	let offer = std::str::from_utf8(&body).map_err(|err| Error::InvalidSdp(err.to_string()))?;
	let broadcast = moq_net::Path::new(path)?;
	let mut request = Request::new(&state.publisher, broadcast, offer);
	request.ingest = state.ingest.clone();
	request.rate = state.rate.clone();
	accept(&state.server, request).await
}

#[cfg(feature = "server")]
async fn delete(State(state): State<RouterState>, Path(path): Path<String>) -> StatusCode {
	crate::server::delete(&state.server, &path)
}

/// A WHIP publish for [`accept`]: the raw SDP offer, the producer and broadcast its media
/// goes to, and how it is published.
#[non_exhaustive]
pub struct Request<'a> {
	/// The producer the media is published into.
	pub publisher: &'a moq_net::origin::Producer,
	/// The broadcast to publish, relative to the producer's root.
	pub broadcast: moq_net::Path,
	/// The raw SDP offer.
	pub offer: &'a str,
	/// How the ingested broadcast is published.
	pub ingest: moq_mux::Ingest,
	/// A live cap on the media the publisher sends, or `None` (the default) to never cap it.
	///
	/// [`accept`] steers the encoder under it with TIAS and REMB and closes a session that runs
	/// past the cap plus its burst. This counts authenticated RTP payload even for
	/// incomplete frames, excluding padding and redundant RTX probes. Clones
	/// share the cap, with independent credit for each session.
	pub rate: Option<moq_net::bandwidth::Limit>,
}

impl<'a> Request<'a> {
	/// Publish the media negotiated by `offer` into `publisher` under `broadcast` with the
	/// default [`Ingest`](moq_mux::Ingest), uncapped.
	pub fn new(publisher: &'a moq_net::origin::Producer, broadcast: impl Into<moq_net::Path>, offer: &'a str) -> Self {
		Self {
			publisher,
			broadcast: broadcast.into(),
			offer,
			ingest: moq_mux::Ingest::default(),
			rate: None,
		}
	}
}

/// Accept a WHIP SDP offer and publish the negotiated WebRTC media into the
/// [`Request`]'s producer under its broadcast.
///
/// This is the negotiation core behind [`Server::publish_router`], exposed so an embedder can
/// own the HTTP route and authentication: verify the request, resolve the
/// authorized broadcast name, scope `publisher` to the caller's grants, then hand
/// the raw SDP offer here. Taking the producer explicitly (rather than using the
/// server's) lets the embedder publish through a *scoped* origin, so the publish
/// scope is enforced by moq-net exactly as for a native session; the bundled
/// [`Server::publish_router`] passes the server's own (unauthenticated) producer. It parses the
/// offer, registers a media session on the shared mux, announces the
/// broadcast under a fresh identity once negotiation succeeds (so a fast subscriber
/// doesn't 404 in the gap before the first RTP packet, and a reconnecting
/// encoder replaces a stale session's broadcast at once), and returns the SDP answer plus an opaque `resource_id` for the WHIP
/// `Location` header. The caller must run the returned [`Response`] to drive the
/// RTP->MoQ session.
///
/// The offer is the raw SDP body; the caller is responsible for checking the
/// `Content-Type: application/sdp` request header. Fails with
/// [`Error::InvalidSdp`] on a malformed offer and surfaces
/// `moq_net::Error::Stream(StreamError::Unauthorized)` if the broadcast is
/// outside the producer's scope.
///
/// The request's [rate](Request::rate) caps the session's media; it is uncapped by default. The answer
/// carries a `b=TIAS` line at the cap it holds when the offer is accepted, and the session
/// repeats a REMB on every video line that negotiated one, following
/// [`Limit::set`](moq_net::bandwidth::Limit::set) at once. Both steer to nine tenths of the
/// cap, leaving room for audio and keyframe overshoot. A publisher that ignores them, sending
/// media past the cap plus its burst, ends [`Response::run`] with [`Error::RateLimited`].
/// moq-webrtc never renegotiates, so the TIAS stays at the starting cap: a session that
/// starts uncapped steers only through REMB, and raising or lifting a starting cap frees the
/// publisher only as far as that TIAS allows.
///
/// A peer that ends the session with a `DELETE` or DTLS close_notify leaves its finished broadcast up for the
/// ingest's [linger](moq_mux::Ingest::linger). [Stop](moq_mux::Ingest::stop) finishes the
/// tracks immediately and interrupts any linger.
pub async fn accept(server: &Server, request: Request<'_>) -> Result<Response> {
	let Request {
		publisher,
		broadcast,
		offer,
		ingest,
		rate,
	} = request;
	let sdp::Offer {
		sdp: offer,
		refused,
		password,
	} = sdp::parse_offer(offer, sdp::Lines::Every)?;

	// Create the broadcast hidden up front, so an out-of-scope offer is refused before
	// any mux work. It announces only once negotiation succeeds (below).
	// The session's sink holds the route, so it stays announced until the session ends.
	// A budget of its own, so this publisher's newest groups never crowd out another's.
	let limited = (ingest.live_edges).map(|limit| publisher.clone().with_live_edges(Some(limit)));
	let publisher = limited.as_ref().unwrap_or(publisher);
	let route = publisher.route(&broadcast, moq_net::origin::RouteOptions::hidden())?;
	let sink = Box::new(IngestSink::routed(route.clone(), ingest.catalog())?);

	// Register a session on the shared media mux: known ICE credentials (so the
	// demux routes this peer's STUN by ufrag), an inbox to read datagrams from,
	// and a guard the session task holds for its lifetime (unregisters on exit).
	let mux = server.mux();
	let (creds, inbound, registration) = mux.register(password.clone())?;
	let raw_packets = rate.is_some();
	let mut rtc = session::rtc_config()
		.enable_raw_packets(raw_packets)
		.set_local_ice_credentials(creds)
		.build(kio::clock::now().into_std());
	for addr in mux.candidates() {
		let cand = Candidate::host(*addr, "udp").map_err(Error::rtc)?;
		rtc.add_local_candidate(cand);
	}

	let answer = rtc.sdp_api().accept_offer(offer).map_err(Error::rtc)?;

	// Announce only once negotiation succeeded, so a failed offer leaves a live
	// session's broadcast alone, but before returning the answer, so a fast
	// subscriber doesn't see a 404 in the gap before the first RTP packet. Each
	// offer is its own route under a fresh identity, so a reconnect replaces a
	// stale session's broadcast instead of resuming into it.
	route.announce()?;
	let identity = route.identity();

	let resource_id = sdp::new_resource_id();
	let socket =
		crate::ice::Socket::new(mux.socket(), mux.candidates().to_vec(), inbound)?.with_stats(publisher.stats());
	let mut session = session::Session::ingest(rtc, socket, sink, raw_packets)?;
	session.set_peer_password(password);
	let mut cap = None;
	if let Some(mut rate) = rate {
		cap = rate.get();
		session = session.with_rate(rate);
	}

	// Register before returning so a DELETE that races the first packet still
	// finds the session; Response::run unregisters itself when it ends.
	let cancel = server.register_session(resource_id.clone());
	tracing::info!(%broadcast, %identity, cap = cap.map(|cap| cap.rate.as_bps()), "whip publish accepted");

	let mut answer = sdp::render_answer(&answer, &refused);
	if let Some(cap) = cap {
		answer = sdp::cap_answer(&answer, rate::steer(cap));
	}
	Ok(Response {
		resource_id: resource_id.clone(),
		answer,
		session: crate::server::AcceptedSession {
			session,
			registration,
			cancel,
			kind: super::Kind::Whip {
				stop: ingest.stop,
				linger: ingest.linger,
			},
			_resource: super::Resource {
				server: server.clone(),
				resource_id,
			},
		},
	})
}

#[cfg(feature = "server")]
fn status_for(err: &Error) -> StatusCode {
	match err {
		Error::InvalidSdp(_) | Error::InvalidPath(_) => StatusCode::BAD_REQUEST,
		Error::UnsupportedCodec(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
		Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)) => StatusCode::UNAUTHORIZED,
		_ => StatusCode::INTERNAL_SERVER_ERROR,
	}
}

#[cfg(test)]
mod tests {
	use str0m::{
		format::Codec,
		media::{Direction, MediaKind},
	};

	use super::*;

	/// An encoder's offer to send one Opus track.
	fn offer() -> String {
		let mut rtc = session::rtc_with_codecs(&[Codec::Opus]);
		let mut api = rtc.sdp_api();
		api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
		let (offer, _pending) = api.apply().expect("an offer");
		offer.to_sdp_string()
	}

	/// A capped session's answer bounds the encoder at nine tenths of the cap with TIAS, in
	/// a description str0m still parses, and an uncapped one carries no bandwidth line.
	#[tokio::test]
	async fn a_capped_answer_carries_tias() {
		kio::clock::host_time(); // real sockets
		let server = Server::bind("127.0.0.1:0".parse().unwrap(), crate::server::Config::default())
			.await
			.unwrap();
		let origin = moq_tokio::origin::spawn();
		let cap = moq_net::bandwidth::Cap::new(moq_net::bandwidth::Rate::from_mbps(1));
		let offer = offer();
		let path = moq_net::Path::from_static("live/capped");
		let mut capped = Request::new(&origin, path, &offer);
		capped.rate = Some(moq_net::bandwidth::Limit::new(cap));
		let capped = accept(&server, capped).await.unwrap();
		assert!(capped.answer.contains("\r\nb=TIAS:900000\r\n"), "{}", capped.answer);
		str0m::change::SdpAnswer::from_sdp_string(&capped.answer).expect("str0m parses the capped answer");

		let path = moq_net::Path::from_static("live/uncapped");
		let uncapped = accept(&server, Request::new(&origin, path, &offer)).await.unwrap();
		assert!(!uncapped.answer.contains("\r\nb="), "{}", uncapped.answer);
	}

	/// An advertised address reaches the answer as given, its port included, so a NAT can
	/// forward another public port to the bound one; a port of 0 takes the bound port.
	#[tokio::test]
	async fn an_advertised_candidate_keeps_its_port() {
		kio::clock::host_time(); // real sockets
		let config = crate::server::Config {
			ice_candidates: vec!["203.0.113.1:5000".parse().unwrap(), "[2001:db8::1]:0".parse().unwrap()],
		};
		let server = Server::bind("127.0.0.1:0".parse().unwrap(), config).await.unwrap();
		let bound = server.local_addr().port();
		let origin = moq_tokio::origin::spawn();
		let offer = offer();
		let path = moq_net::Path::from_static("live/nat");
		let response = accept(&server, Request::new(&origin, path, &offer)).await.unwrap();

		let hosts: Vec<_> = response
			.answer
			.lines()
			.filter(|line| line.starts_with("a=candidate:"))
			.map(|line| line.split(' ').skip(4).take(2).collect::<Vec<_>>().join(" "))
			.collect();
		assert_eq!(hosts, ["203.0.113.1 5000".to_string(), format!("2001:db8::1 {bound}")]);
	}

	/// A session that never connects drops its tracks
	/// unfinished rather than ending them cleanly.
	#[tokio::test(start_paused = true)]
	async fn a_session_that_never_connects_drops_its_tracks() {
		let server = Server::bind("127.0.0.1:0".parse().unwrap(), crate::server::Config::default())
			.await
			.unwrap();
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let session = accept(
			&server,
			Request::new(&origin, moq_net::Path::from_static("live/cam0"), &offer()),
		)
		.await
		.unwrap();
		let broadcast = consumer.request("live/cam0", None).await.unwrap();
		let mut catalog = broadcast
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();

		let ended = session.run().await;
		assert!(matches!(ended, Err(crate::Error::IceTimeout)), "{ended:?}");
		let end = loop {
			match catalog.recv_group().await {
				Ok(Some(_)) => continue,
				end => break end.map(|_| ()),
			}
		};
		assert!(matches!(end, Err(moq_net::Error::Dropped)), "{end:?}");
	}

	/// An encoder reconnecting to the same broadcast while its stale session is still
	/// open restarts the broadcast at once: each offer is its own identity, so a fresh
	/// request reaches the reconnect, while the stale viewer stays on the old one until
	/// it leaves.
	#[tokio::test]
	async fn a_reconnect_replaces_the_stale_session() {
		kio::clock::host_time(); // real sockets
		let server = Server::bind("127.0.0.1:0".parse().unwrap(), crate::server::Config::default())
			.await
			.unwrap();
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let _stale_session = accept(
			&server,
			Request::new(&origin, moq_net::Path::from_static("live/cam0"), &offer()),
		)
		.await
		.unwrap();
		let stale = consumer.request("live/cam0", None).await.unwrap();
		let mut catalog = stale
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();

		let _fresh_session = accept(
			&server,
			Request::new(&origin, moq_net::Path::from_static("live/cam0"), &offer()),
		)
		.await
		.unwrap();
		// The session binds a real UDP socket, so this runs on the wall clock.
		let stale_viewer = kio::clock::timeout(std::time::Duration::from_millis(200), async {
			loop {
				match catalog.recv_group().await {
					Ok(Some(_)) => continue,
					other => return other.map(|_| ()),
				}
			}
		})
		.await;
		assert!(stale_viewer.is_err(), "the stale viewer ended: {stale_viewer:?}");
		let fresh = consumer.request("live/cam0", None).await.unwrap();
		assert!(!fresh.is_clone(&stale), "viewers reach the reconnected session");
	}
}
