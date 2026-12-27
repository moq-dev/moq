//! `server subscribe`: WHEP server.
//!
//! `POST /<broadcast-path>` accepts a WHEP SDP offer and returns an SDP
//! answer sourced from the matching MoQ broadcast on the subscribe origin.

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

use std::net::IpAddr;
use std::time::Duration;

use crate::{Error, Result, egress::EgressSource, sdp, server::Server, session};

pub use crate::server::Response;

#[cfg(feature = "server")]
#[derive(Clone)]
struct RouterState {
	server: Server,
	config: Config,
	/// Watches the whole subscribe scope while the router lives, so a lazily discovering
	/// client session asks its peer once rather than once per offered path, which an
	/// unauthenticated caller could otherwise name without bound.
	_watch: std::sync::Arc<moq_net::announce::Consumer>,
}

/// How long WHEP negotiation waits for the broadcast's first catalog snapshot
/// before failing the request. A broadcast can be announced (or served by a
/// dynamic origin fallback) yet never publish a catalog; without a bound the
/// `accept` future parks forever inside the HTTP handler, leaking the request.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(5);

/// What a [`Server::whep_router`] serves. Only with the `server` feature.
#[cfg(feature = "server")]
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// The broadcasts a request may play.
	pub subscriber: moq_net::origin::Consumer,
	/// Where a played catalog's `broadcast` references resolve (see [`Request::references`]).
	pub references: Option<moq_net::origin::Consumer>,
}

#[cfg(feature = "server")]
impl Config {
	/// Serve the broadcasts on `subscriber`, resolving their references there too.
	pub fn new(subscriber: moq_net::origin::Consumer) -> Self {
		Self {
			subscriber,
			references: None,
		}
	}
}

#[cfg(feature = "server")]
impl std::fmt::Debug for Config {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let references = self.references.as_ref().map(|origin| origin.allowed());
		f.debug_struct("Config")
			.field("subscriber", &self.subscriber.allowed())
			.field("references", &references)
			.finish()
	}
}

/// Build the WHEP axum router. Only with the `server` feature.
#[cfg(feature = "server")]
pub(crate) fn router(server: Server, config: Config) -> Router {
	if let Some(references) = &config.references {
		assert_eq!(
			references.root(),
			config.subscriber.root(),
			"references need the subscriber's root"
		);
	}
	Router::new()
		.route("/{*path}", post(handle).delete(delete))
		.with_state(RouterState {
			_watch: std::sync::Arc::new(config.subscriber.clone().with_hidden(true).announced()),
			server,
			config,
		})
}

#[cfg(feature = "server")]
async fn handle(
	state: State<RouterState>,
	path: Path<String>,
	OriginalUri(uri): OriginalUri,
	remote: super::Remote,
	headers: HeaderMap,
	body: Bytes,
) -> HttpResponse {
	let (state, path) = (state.0, path.0);
	match accept_offer(&state, &path, super::remote_ip(remote), &headers, body).await {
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
				let _ = session.run().await;
			});
			(StatusCode::CREATED, response_headers, answer).into_response()
		}
		Err(err) => {
			tracing::warn!(%err, "whep request failed");
			(status_for(&err), err.to_string()).into_response()
		}
	}
}

/// Router glue: enforce the WHEP `Content-Type` then hand the raw offer to
/// [`accept`], using the request path as the (unauthenticated) broadcast name.
#[cfg(feature = "server")]
async fn accept_offer(
	state: &RouterState,
	path: &str,
	remote: Option<IpAddr>,
	headers: &HeaderMap,
	body: Bytes,
) -> Result<Response> {
	if !crate::server::is_sdp(headers) {
		return Err(Error::InvalidSdp("expected Content-Type: application/sdp".into()));
	}
	let offer = std::str::from_utf8(&body).map_err(|err| Error::InvalidSdp(err.to_string()))?;
	let mut request = Request::new(&state.config.subscriber, moq_net::Path::new(path)?, offer);
	request.references = state.config.references.as_ref();
	request.remote = remote;
	accept(&state.server, request).await
}

#[cfg(feature = "server")]
async fn delete(State(state): State<RouterState>, Path(path): Path<String>) -> StatusCode {
	crate::server::delete(&state.server, &path)
}

/// A WHEP play for [`accept`]: the raw SDP offer, and the consumer and broadcast its media
/// comes from.
#[non_exhaustive]
pub struct Request<'a> {
	/// The consumer the broadcast is read from.
	pub subscriber: &'a moq_net::origin::Consumer,
	/// The broadcast to play, relative to the consumer's root.
	pub broadcast: moq_net::Path,
	/// The raw SDP offer.
	pub offer: &'a str,
	/// Live limit on this viewer's RTP media payload, including NACK repairs.
	/// Leave headroom for RTP, SRTP and UDP overhead. Each viewer gets its own burst,
	/// even when sharing a limit. Admitted video groups are paced to completion.
	/// Video groups without initial credit are skipped. Audio waits up to 100 ms from
	/// enqueue for credit and is skipped while paused.
	/// Repairs without spare credit are dropped, so loss can stall decoding until
	/// the next keyframe. A packet larger than the burst earns the excess before
	/// it is sent whole. Defaults to uncapped.
	pub rate: Option<moq_net::bandwidth::Limit>,
	/// Where the catalog's `broadcast` references resolve, defaulting to
	/// [`subscriber`](Self::subscriber). References are relative to the catalog's path, so this
	/// must have the subscriber's [root](moq_net::origin::Consumer::root).
	///
	/// Set a wider scope to serve one broadcast that draws on others, such as a transcode
	/// pointing back at `../source`, without letting a request play those. A catalog then reaches
	/// any broadcast in this scope, so grant no more than the viewer may see. A reference it
	/// can't reach is not played, and its path is logged.
	pub references: Option<&'a moq_net::origin::Consumer>,
	/// The HTTP peer's IP for [pending session eviction](super::Config::max_sessions).
	/// Supply a trusted address when available. All unknown peers share one bucket.
	pub remote: Option<IpAddr>,
}

impl<'a> Request<'a> {
	/// Play `broadcast` (a path relative to `subscriber`'s root) to the peer that sent `offer`.
	pub fn new(subscriber: &'a moq_net::origin::Consumer, broadcast: impl Into<moq_net::Path>, offer: &'a str) -> Self {
		Self {
			subscriber,
			broadcast: broadcast.into(),
			offer,
			rate: None,
			references: None,
			remote: None,
		}
	}
}

/// Accept a WHEP SDP offer and egress the [`Request`]'s broadcast to the negotiated WebRTC
/// peer.
///
/// This is the negotiation core behind [`Server::subscribe_router`], exposed so an embedder can own
/// the HTTP route and authentication: verify the request, resolve the authorized
/// broadcast name, scope `subscriber` to the caller's grants, then hand the raw
/// SDP offer here. Taking the consumer explicitly (rather than using the server's)
/// lets the embedder egress through a *scoped* origin, so the subscribe scope is
/// enforced by moq-net exactly as for a native session; the bundled [`Server::subscribe_router`]
/// passes the server's own (unauthenticated) consumer. It parses the offer,
/// resolves the broadcast on `subscriber`, restricts the answer to the codecs the
/// catalog actually has and to at most one audio and one video line (rejecting the
/// rest, as it does data channels), registers a media session on the shared mux, and
/// returns the SDP answer plus an opaque `resource_id` for the WHEP `Location`
/// header. The caller must run the returned [`Response`] to drive the MoQ->RTP
/// session. Mirrors [`whip::accept`](super::whip::accept).
///
/// Each call watches `broadcast` while it resolves. A caller serving many paths from one
/// lazily discovering client session should hold an `announced()` stream over its scope,
/// as [`Server::subscribe_router`] does, so each call rides that one watch.
///
/// `offer` is the raw SDP body; the caller is responsible for checking the
/// `Content-Type: application/sdp` request header. Fails with [`Error::InvalidSdp`]
/// on a malformed offer, and surfaces a broadcast still unannounced after 5s (or one
/// outside `subscriber`'s scope) as [`Error::Moq`], and [`Request::references`] rooted elsewhere
/// than `subscriber` as [`Error::ReferenceRoot`].
pub async fn accept(server: &Server, request: Request<'_>) -> Result<Response> {
	let Request {
		subscriber,
		broadcast,
		offer,
		rate,
		references,
		remote,
	} = request;
	let references = references.unwrap_or(subscriber);
	if references.root() != subscriber.root() {
		return Err(Error::ReferenceRoot);
	}
	let sdp::Offer {
		sdp: offer,
		refused,
		password,
	} = sdp::parse_offer(offer, sdp::Lines::FirstOfKind)?;
	let mux = server.mux();
	if mux.is_full() {
		return Err(Error::SessionLimit);
	}

	let source = resolve(subscriber, references, broadcast).await?;
	let codecs = source.catalog_codecs();
	if codecs.is_empty() {
		return Err(Error::NoRenditions);
	}

	// Register a session on the shared media mux (see whip::accept). Restrict our
	// CodecConfig before accept_offer so the answer intersects the peer's offer
	// with what the catalog actually has, instead of agreeing to a codec we can't
	// fulfil; set the mux's known ICE credentials on the same config.
	let (creds, inbound, registration) = mux.register(Some(password.clone()), remote)?;
	let raw_packets = rate.is_some();
	let mut rtc = session::rtc_config_with_codecs(&codecs)
		.set_ice_lite(true)
		.enable_raw_packets(raw_packets)
		.set_local_ice_credentials(creds)
		.build(kio::clock::now().into_std());
	for addr in mux.candidates() {
		let cand = Candidate::host(*addr, "udp").map_err(Error::rtc)?;
		rtc.add_local_candidate(cand);
	}

	let answer = rtc.sdp_api().accept_offer(offer).map_err(Error::rtc)?;
	let resource_id = sdp::new_resource_id();
	let socket = server.socket(inbound, subscriber.stats())?;
	let mut session = session::Session::egress(rtc, socket, source, raw_packets)?;
	session.set_ice_lite(password);
	if let Some(limit) = rate {
		session.pace(limit);
	}

	// Register before returning so a DELETE that races startup still finds the
	// session; Response::run unregisters itself when it ends.
	let cancel = server.register_session(resource_id.clone());

	Ok(Response {
		resource_id: resource_id.clone(),
		answer: sdp::render_answer(&answer, &refused),
		session: crate::server::AcceptedSession {
			session,
			registration,
			cancel,
			kind: super::Kind::Whep,
			_resource: super::Resource {
				server: server.clone(),
				resource_id,
			},
		},
	})
}

/// Resolve `path` on the subscribe origin and wait for its first catalog.
///
/// Following the path watches it while it resolves, which is what makes a lazily
/// discovering client session ask its peer about it, and waits out a publisher that has not
/// announced yet. The `Source` resolves any sibling broadcast a rendition's catalog `broadcast` field
/// references (e.g. `./source`) through `references`.
///
/// Both waits share one bound, or an unannounced broadcast, or an announced-but-catalog-less
/// one, would park the handler forever. No route by the deadline is
/// [`moq_net::StreamError::Unroutable`], so the WHEP client sees a 404 and retries (typical).
async fn resolve(
	subscriber: &moq_net::origin::Consumer,
	references: &moq_net::origin::Consumer,
	path: moq_net::Path,
) -> Result<EgressSource> {
	let deadline = kio::clock::now().saturating_add(CATALOG_TIMEOUT);
	let mut following = subscriber.follow(path, None)?;
	let broadcast = kio::clock::timeout_at(deadline, following.available())
		.await
		.map_err(|_| Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unroutable)))??
		.ok_or(Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unroutable)))?;
	kio::clock::timeout_at(
		deadline,
		EgressSource::new(moq_mux::Source::new(references.clone(), broadcast)),
	)
	.await
	.map_err(|_| Error::CatalogTimeout)?
}

#[cfg(feature = "server")]
fn status_for(err: &Error) -> StatusCode {
	match err {
		Error::InvalidSdp(_) | Error::InvalidPath(_) => StatusCode::BAD_REQUEST,
		Error::UnsupportedCodec(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
		Error::SessionLimit => StatusCode::SERVICE_UNAVAILABLE,
		// The router takes no credentials, so a path outside its scope is one it does not serve.
		Error::Moq(moq_net::Error::Stream(
			moq_net::StreamError::NotFound | moq_net::StreamError::Unroutable | moq_net::StreamError::Unauthorized,
		)) => StatusCode::NOT_FOUND,
		_ => StatusCode::INTERNAL_SERVER_ERROR,
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use bytes::Bytes;

	use crate::codec::{Bridge, Frame};

	const TIMEOUT: Duration = Duration::from_secs(10);

	/// A plain (lazily discovering) moq-lite client subscribing from a server that
	/// publishes `pub_origin`, over loopback TCP.
	async fn lazy_client(
		pub_origin: moq_net::origin::Producer,
	) -> (
		moq_net::origin::Producer,
		moq_tokio::Connection,
		tokio::task::JoinHandle<()>,
	) {
		let sub_origin = moq_tokio::origin::spawn();

		let mut listen = moq_tokio::listen::Config::default();
		listen.tcp.bind = Some("127.0.0.1:0".parse().expect("addr"));
		let mut server = listen
			.init(Default::default())
			.expect("server")
			.listen()
			.await
			.expect("listen");
		let addr = server.tcp_local_addr().expect("tcp listener bound");
		let accept = tokio::spawn(async move {
			let request = server.accept().await.expect("accept");
			let session = request
				.with_publisher(&pub_origin)
				.ok()
				.await
				.expect("publisher session");
			let _ = session.closed().await;
		});

		let client = moq_tokio::connect::Config::default()
			.init(Default::default())
			.expect("client")
			.with_subscriber(sub_origin.clone())
			.with_reconnect(false);
		let url: url::Url = format!("tcp://{addr}/").parse().expect("url");
		let connection = kio::clock::timeout(TIMEOUT, client.connect(url))
			.await
			.expect("connect timed out")
			.expect("connect");
		(sub_origin, connection, accept)
	}

	/// A plain moq-lite client origin asks its peer only about watched paths, so resolving
	/// a WHEP play must watch the broadcast rather than request it blind.
	#[tokio::test]
	async fn a_broadcast_resolves_through_a_lazy_client_session() {
		kio::clock::host_time(); // real sockets
		let pub_origin = moq_tokio::origin::spawn();

		let source = pub_origin
			.route("cam", moq_net::origin::RouteOptions::default())
			.expect("create broadcast");
		let catalog =
			moq_mux::catalog::Producer::new(&mut source.broadcast().clone(), moq_mux::catalog::Config::default())
				.expect("create catalog");
		let mut opus = crate::codec::opus::Bridge::new(source.broadcast().clone(), catalog, 48_000, 2)
			.expect("create Opus bridge");
		opus.push(Frame {
			timestamp_us: 20_000,
			payload: Bytes::from_static(&[0xfc, 0xff, 0xfe]),
		})
		.expect("publish packet");

		let (sub_origin, _connection, accept) = lazy_client(pub_origin).await;

		let subscriber = sub_origin.consume();
		let resolved = super::resolve(&subscriber, &subscriber, moq_net::Path::from_static("cam"))
			.await
			.expect("the broadcast resolves");
		assert!(!resolved.catalog_codecs().is_empty());

		accept.abort();
	}

	/// The router watches its whole subscribe scope, so an offer's lookup rides one
	/// request to the peer rather than opening its own for every path a caller names.
	#[cfg(feature = "server")]
	#[tokio::test]
	async fn offers_ride_the_routers_scope_watch() {
		let pub_origin = moq_tokio::origin::spawn();
		let other = pub_origin
			.route("other", moq_net::origin::RouteOptions::default())
			.expect("create broadcast");
		let (sub_origin, _connection, accept) = lazy_client(pub_origin).await;

		let server = crate::server::Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
			.await
			.unwrap();
		let _router = super::router(server, super::Config::new(sub_origin.consume()));
		let missing = kio::clock::timeout(TIMEOUT, sub_origin.consume().request("missing", None))
			.await
			.expect("sync timed out");
		assert!(
			matches!(missing, Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))),
			"the missing path resolved"
		);

		// Nothing watches `other` on its own, yet the synced lookup already discovered it.
		sub_origin
			.consume()
			.request("other", None)
			.await
			.expect("discovered through the scope watch");

		drop(other);
		accept.abort();
	}
}
