use bytes::Bytes;
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite;

use axum::{
	extract::{ConnectInfo, Extension, OriginalUri, Request, State},
	http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header, uri::Authority},
	response::Response,
};

use crate::listener::{Io, Stream};
use crate::{web::MtlsPeer, web::ServerName, web::WebState, web::landing_response};

#[expect(
	clippy::too_many_arguments,
	reason = "one axum extractor per fact the upgrade needs; there is no struct to fold them into"
)]
pub(crate) async fn serve_ws(
	OriginalUri(uri): OriginalUri,
	mtls: Option<Extension<MtlsPeer>>,
	server_name: Option<Extension<ServerName>>,
	ConnectInfo(remote): ConnectInfo<std::net::SocketAddr>,
	socket_stats: Option<Extension<crate::web::SocketStats>>,
	admission: Option<Extension<crate::listener::Admission>>,
	Extension(versions): Extension<moq_net::Versions>,
	State(state): State<Arc<WebState>>,
	mut request: Request,
) -> axum::response::Result<Response> {
	// If this isn't a WebSocket upgrade (e.g. a plain browser visit), serve
	// the informational landing page instead of an error response.
	let Some(key) = upgrade_key(&request) else {
		return Ok(landing_response());
	};

	// Carry the TCP accept guard through the upgrade. A later keep-alive
	// upgrade enters here; after the drain commits, it receives 503 instead.
	let active = admission
		.and_then(|Extension(admission)| admission.take())
		.or_else(|| state.shutdown.admission.enter())
		.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
	let links = state.cluster.takes_links();
	let protocol = negotiate_subprotocol(request.headers(), &versions, links)?;

	let url = request_url(&uri, request.headers()).ok_or(StatusCode::BAD_REQUEST)?;
	let mut options = moq_tokio::websocket::Options::new(url, state.server.clone(), active);
	options.link.remote = Some(remote);
	options.link.alpn = Some(protocol.clone());
	options.link.server_name = server_name.map(|Extension(ServerName(name))| name);
	options.identity = mtls.map(|Extension(MtlsPeer(identity))| identity);
	options.socket = socket_stats.map(|Extension(stats)| stats.0);
	options.quic = state.quic.clone();

	let upgrade = hyper::upgrade::on(&mut request);
	tokio::spawn(crate::task::boxed(async move {
		let upgraded = match upgrade.await {
			Ok(upgraded) => upgraded,
			Err(err) => {
				tracing::debug!(%err, "WebSocket upgrade failed");
				return;
			}
		};
		serve_upgraded(upgraded, options, state).await;
	}));
	Ok(switching_protocols(&key, &protocol))
}

/// The URL the client dialed, or `None` if it is malformed.
///
/// hyper allows `/`, `?`, `#`, and `@` in a `Host` header, any of which would let it replace the
/// path and query of the request target, so the authority is parsed on its own first.
fn request_url(uri: &Uri, headers: &HeaderMap) -> Option<url::Url> {
	let authority = match uri.authority() {
		Some(authority) => authority.clone(),
		None => Authority::try_from(headers.get(header::HOST)?.as_bytes()).ok()?,
	};
	let path = uri.path_and_query()?.as_str();
	if authority.as_str().contains('@') || !path.starts_with('/') {
		return None;
	}
	let url = url::Url::parse(&format!("ws://{authority}{path}")).ok()?;
	let clean = url.has_host() && url.username().is_empty() && url.password().is_none() && url.fragment().is_none();
	clean.then_some(url)
}

/// The `Sec-WebSocket-Key` of an HTTP/1.1 WebSocket upgrade, or `None` for any other request.
fn upgrade_key(request: &Request) -> Option<HeaderValue> {
	let headers = request.headers();
	// A comma-separated header that lists `token`, ignoring case.
	let lists = |name: header::HeaderName, token: &str| {
		headers.get_all(name).iter().any(|value| {
			value
				.as_bytes()
				.split(|&b| b == b',')
				.any(|item| item.trim_ascii().eq_ignore_ascii_case(token.as_bytes()))
		})
	};
	let upgrade = request.version() == axum::http::Version::HTTP_11
		&& request.method() == Method::GET
		&& lists(header::CONNECTION, "upgrade")
		&& lists(header::UPGRADE, "websocket")
		&& headers
			.get(header::SEC_WEBSOCKET_VERSION)
			.is_some_and(|version| version == "13")
		// hyper hands this out only for a connection that can switch protocols.
		&& request.extensions().get::<hyper::upgrade::OnUpgrade>().is_some();
	upgrade
		.then(|| headers.get(header::SEC_WEBSOCKET_KEY).cloned())
		.flatten()
}

/// The 101 response accepting the upgrade keyed `key` with `protocol`.
fn switching_protocols(key: &HeaderValue, protocol: &str) -> Response {
	Response::builder()
		.status(StatusCode::SWITCHING_PROTOCOLS)
		.header(header::CONNECTION, "upgrade")
		.header(header::UPGRADE, "websocket")
		.header(
			header::SEC_WEBSOCKET_ACCEPT,
			tungstenite::handshake::derive_accept_key(key.as_bytes()),
		)
		.header(header::SEC_WEBSOCKET_PROTOCOL, protocol)
		.body(axum::body::Body::empty())
		.expect("every header is a valid value")
}

/// How many upgrades reclaimed the listener's socket, so a test can tell the direct path ran.
#[cfg(test)]
pub(crate) static RECLAIMED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Reclaim the socket from under hyper's upgrade and serve a session on it.
///
/// The relay's web listener hands hyper a classified plain or TLS stream, which comes back whole with
/// whatever hyper read past the request, so qmux polls the socket directly rather than through
/// hyper's boxed IO. `axum_server` serves it with hyper-util's auto builder, which wraps the stream
/// in a private rewind type, so only hyper-util's own downcast can see through it. A router served
/// by another HTTP server keeps the boxed IO.
async fn serve_upgraded(
	upgraded: hyper::upgrade::Upgraded,
	options: moq_tokio::websocket::Options,
	state: Arc<WebState>,
) {
	match hyper_util::server::conn::auto::upgrade::downcast::<TokioIo<Io<Stream>>>(upgraded) {
		Ok(parts) => {
			#[cfg(test)]
			RECLAIMED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			serve_socket(parts.io.into_inner().into_inner(), parts.read_buf, options, state).await
		}
		Err(upgraded) => serve_socket(TokioIo::new(upgraded), Bytes::new(), options, state).await,
	}
}

/// Establish QMux on `io` with its driver on the shared runtime, then read SETUP.
async fn accept<S>(io: S, options: moq_tokio::websocket::Options) -> moq_tokio::Result<moq_tokio::server::Peer>
where
	S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
	let (setup, driver) = moq_tokio::websocket::accept(io, options).await?;
	tokio::spawn(crate::task::boxed(driver));
	setup.read_peer().await
}

/// Run a session over the WebSocket on `io`, after `read`, the bytes hyper already
/// read past the request.
///
/// A client sends no frame until it has the 101, so bytes already read past the request
/// came from a peer that broke the handshake, and the connection is dropped.
async fn serve_socket<S>(io: S, read: Bytes, options: moq_tokio::websocket::Options, state: Arc<WebState>)
where
	S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
	if !read.is_empty() {
		tracing::debug!(
			bytes = read.len(),
			"dropped a WebSocket client that sent frames before the upgrade"
		);
		return;
	}
	let Some(peer) = state.shutdown.until_deadline(accept(io, options)).await else {
		return;
	};
	let peer = match peer {
		Ok(peer) => peer,
		Err(err) => {
			tracing::debug!(%err, "failed to accept WebSocket SETUP");
			return;
		}
	};
	// Numbered like a QUIC accept, so its `conn{id=...}` never reuses a QUIC one's id.
	crate::connection::Connection::peer(peer, state.cluster.clone(), state.auth.clone())
		.with_id(state.cluster.next_connection_id())
		.with_shutdown(state.shutdown.clone())
		.with_sessions(state.sessions.clone())
		.run()
		.await;
}

/// Pick a subprotocol for the upgrade, or fail the handshake outright.
///
/// We advertise the configured qmux × moq-net subprotocol matrix, with bare
/// qmux fallbacks last, and pick the first entry that the client also offered, so
/// a modern client lands on `qmux-01.moq-lite-06`; one that only offers a bare
/// `qmux-0X` negotiates the moq version via SETUP.
///
/// When none of the offered subprotocols are ours, the qmux-over-WebSocket draft
/// requires us to fail the handshake rather than upgrade with no selection: the
/// client MUST treat a missing `Sec-WebSocket-Protocol` response header as a
/// failure anyway, so upgrading only wastes a connection that has already agreed
/// on nothing. A client that offers none at all names no QMux version either.
fn negotiate_subprotocol(headers: &HeaderMap, versions: &moq_net::Versions, links: bool) -> Result<String, StatusCode> {
	let supported = supported_subprotocols(versions, links);
	let requested = headers
		.get_all(header::SEC_WEBSOCKET_PROTOCOL)
		.iter()
		.flat_map(|value| value.as_bytes().split(|&b| b == b','));
	select_subprotocol(requested, &supported).cloned().ok_or_else(|| {
		tracing::debug!("rejecting WebSocket upgrade: no supported subprotocol offered");
		StatusCode::BAD_REQUEST
	})
}

/// Our most preferred subprotocol among those the client offered.
fn select_subprotocol<'a, 'b>(
	requested: impl IntoIterator<Item = &'a [u8]>,
	supported: &'b [String],
) -> Option<&'b String> {
	let requested: Vec<&[u8]> = requested.into_iter().map(<[u8]>::trim_ascii).collect();
	supported
		.iter()
		.find(|supported| requested.contains(&supported.as_bytes()))
}

/// QMux wire-format versions that can ride under a `{prefix}.{alpn}` pair.
/// Newest first so axum's exact-string match picks the freshest one.
const QMUX_VERSIONS: &[qmux::Version] = &[qmux::Version::QMux01, qmux::Version::QMux00];

/// Subprotocols to advertise on the WebSocket upgrade.
///
/// Generates the cross product of `versions` × [`QMUX_VERSIONS`], with
/// the bare qmux fallbacks (`qmux-02`, `qmux-01`, `qmux-00`) appended last so
/// versioned subprotocols always win the exact-string match axum performs.
/// Without the versioned entries, axum picks a bare fallback, qmux can't
/// resolve a moq version from it, and the relay silently downgrades clients to
/// Lite02 via SETUP-based negotiation.
///
/// No moq-transport version pairs with qmux-00: every draft this build speaks is
/// 18 or newer, and those require qmux-01. A link, which `links` takes, does too, and goes
/// before every MoQ version: it carries the client's session, and its tunnels too.
fn supported_subprotocols(versions: &moq_net::Versions, links: bool) -> Vec<String> {
	let mut out = Vec::new();
	if links {
		out.push(format!("{}{}", qmux::Version::QMux01.prefix(), kixel_net::ALPN));
	}
	for version in versions.iter() {
		for &qmux in QMUX_VERSIONS {
			if qmux == qmux::Version::QMux00 && !version.is_lite() {
				continue;
			}
			// Versions that share an ALPN (moq-lite-01 and -02) advertise it once.
			let entry = format!("{}{}", qmux.prefix(), version.alpn());
			if !out.contains(&entry) {
				out.push(entry);
			}
		}
	}
	for version in qmux::Version::ALL {
		out.push(version.alpn().to_string());
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;
	use axum::{Router, routing::any};
	use std::{
		pin::Pin,
		sync::atomic::{AtomicBool, Ordering},
		task::{Context, Poll},
		time::Duration,
	};
	use tokio::sync::mpsc;
	// Brings `qmux::Session::protocol` and `::closed` into scope.
	use moq_net::transport::poll::Session as _;

	/// The newest moq ALPN both sides agree on. Derived from the same source
	/// of truth that `supported_subprotocols` and `qmux::ws::Client::with_protocols`
	/// consume, so adding a new ALPN doesn't break these tests independently
	/// of the production logic.
	fn newest_moq_alpn() -> &'static str {
		moq_net::ALPNS.first().copied().expect("moq_net::ALPNS is empty")
	}

	fn preferred_qmux_prefix() -> &'static str {
		QMUX_VERSIONS.first().expect("QMUX_VERSIONS is empty").prefix()
	}

	fn versions(names: &[&str]) -> moq_net::Versions {
		names
			.iter()
			.map(|name| name.parse().unwrap())
			.collect::<Vec<moq_net::Version>>()
			.into()
	}

	#[test]
	fn supported_subprotocols_lists_full_matrix() {
		let drafts: Vec<_> = ["moq-transport-18", "moq-transport-20", "moq-transport-22"]
			.into_iter()
			.map(|name| name.parse::<moq_net::Version>().unwrap().alpn())
			.collect();

		let list = supported_subprotocols(&moq_net::Versions::default(), false);

		// Newest moq ALPN under the preferred prefix must come first so axum
		// picks it whenever the client offers it.
		let expected_first = format!("{}{}", preferred_qmux_prefix(), newest_moq_alpn());
		assert_eq!(list.first().map(String::as_str), Some(expected_first.as_str()));

		// Every moq ALPN must appear under every qmux wire version, except the
		// illegal `qmux-00.moqt-{18,20,22}` pairs (moq-transport-18 and newer need qmux-01).
		for &version in QMUX_VERSIONS {
			for &alpn in moq_net::ALPNS {
				let entry = format!("{}{alpn}", version.prefix());
				if version == qmux::Version::QMux00 && drafts.contains(&alpn) {
					assert!(!list.contains(&entry), "illegal pair {entry} must not be advertised");
					continue;
				}
				assert!(list.contains(&entry), "missing {entry}");
			}
		}

		// Bare qmux fallbacks must come after every versioned entry so they
		// only win when the client offers nothing better. A bare entry first
		// would silently downgrade modern clients to Lite02.
		let last_versioned_idx = list
			.iter()
			.rposition(|s| s.contains('.'))
			.expect("no versioned entries");
		for version in qmux::Version::ALL {
			let bare = version.alpn();
			let bare_idx = list
				.iter()
				.position(|s| s == bare)
				.unwrap_or_else(|| panic!("missing bare fallback {bare}"));
			assert!(
				bare_idx > last_versioned_idx,
				"bare {bare} must come after every versioned entry, got {list:?}",
			);
		}
	}

	#[test]
	fn supported_subprotocols_only_lists_configured_alpns() {
		let list = supported_subprotocols(&versions(&["moq-transport-18"]), false);

		assert!(list.contains(&"qmux-01.moqt-18".to_string()));
		assert!(!list.contains(&"qmux-00.moqt-18".to_string()));
		assert!(list.iter().all(|entry| !entry.contains("moq-lite")));
		assert!(list.iter().all(|entry| !entry.contains("moqt-22")));
	}

	/// A link goes over QMux 1 alone, ahead of any MoQ version its client offers too.
	#[test]
	fn supported_subprotocols_lists_links_before_every_moq_version() {
		let versions = moq_net::Versions::default();
		let link = format!("qmux-01.{}", kixel_net::ALPN);
		let is_link = |entry: &&String| entry.ends_with(kixel_net::ALPN);
		assert_eq!(
			supported_subprotocols(&versions, false).iter().filter(is_link).count(),
			0
		);

		let list = supported_subprotocols(&versions, true);
		assert_eq!(list.iter().filter(is_link).collect::<Vec<_>>(), [&link]);
		let select = |requested: &[&[u8]]| select_subprotocol(requested.iter().copied(), &list).cloned();
		let moq = format!("qmux-01.{}", newest_moq_alpn());
		assert_eq!(select(&[moq.as_bytes(), link.as_bytes()]), Some(link.clone()));
		assert_eq!(select(&[moq.as_bytes()]), Some(moq));
		assert_eq!(select(&[b"qmux-01", link.as_bytes()]), Some(link.clone()));
	}

	#[test]
	fn supported_subprotocols_preserves_moq_preference_across_qmux_versions() {
		let list = supported_subprotocols(&versions(&["moq-lite-06", "moq-transport-18"]), false);
		let preferred = list
			.iter()
			.position(|entry| entry == "qmux-00.moq-lite-06")
			.expect("missing preferred moq-lite-06 pair");
		let newer_qmux = list
			.iter()
			.position(|entry| entry == "qmux-01.moqt-18")
			.expect("missing moqt-18 pair");

		assert!(
			preferred < newer_qmux,
			"configured MoQ preference must outrank QMux version preference: {list:?}",
		);
	}

	#[test]
	fn select_subprotocol_requires_a_match_when_any_are_offered() {
		let supported = supported_subprotocols(&moq_net::Versions::default(), false);
		let known = supported.first().expect("no supported subprotocols").clone();
		let select = |requested: &[&[u8]]| select_subprotocol(requested.iter().copied(), &supported).cloned();

		// Offering nothing names no QMux version, and neither does a blank header.
		assert_eq!(select(&[]), None);
		assert_eq!(select(&[b"", b"  "]), None);
		// The retired legacy wire format is no longer ours.
		assert_eq!(select(&[b"webtransport"]), None);

		// Something we know, alone or among identifiers we don't, padded as a header list is.
		assert_eq!(select(&[known.as_bytes()]), Some(known.clone()));
		assert_eq!(
			select(&[b"bogus-99", format!(" {known}").as_bytes()]),
			Some(known.clone())
		);

		// Nothing we know: the draft says fail the handshake.
		assert_eq!(select(&[b"bogus-99"]), None);
		assert_eq!(select(&[b"bogus-99", b"soap"]), None);

		// Near misses must not sneak through a prefix or substring match.
		assert_eq!(select(&[format!("{known}-next").as_bytes()]), None);

		// Our preference wins over the client's order.
		let fallback = supported.last().expect("no supported subprotocols");
		assert_eq!(select(&[fallback.as_bytes(), known.as_bytes()]), Some(known.clone()));
	}

	/// Only the request target may set the path and query, whatever the `Host` header holds.
	#[test]
	fn request_url_rejects_authority_smuggling() {
		let url = |target: &str, host: &[u8]| {
			let mut headers = HeaderMap::new();
			headers.insert(header::HOST, HeaderValue::from_bytes(host).unwrap());
			request_url(&target.parse().unwrap(), &headers)
		};

		for host in ["example.com", "example.com:4443", "127.0.0.1:4443", "[::1]:4443"] {
			let url = url("/room/a?jwt=x&y=/z", host.as_bytes()).expect(host);
			assert_eq!(url.as_str(), format!("ws://{host}/room/a?jwt=x&y=/z"));
		}
		// An absolute target names the authority itself.
		assert_eq!(
			url("ws://example.com/room?jwt=x", b"other.com/smuggled#")
				.unwrap()
				.as_str(),
			"ws://example.com/room?jwt=x"
		);

		for host in [
			"relay.example.com/other?jwt=x#",
			"relay.example.com/other?jwt=T&x=",
			"relay.example.com?q=1",
			"relay.example.com#",
			"relay.example.com\\other",
			"user@relay.example.com",
			"user:pass@relay.example.com",
			"@relay.example.com",
			"relay.example.com other",
			"relay.example.com\tother",
			"relay.example.com, other.com",
			"relay.example.com:port",
			":4443",
			"",
		] {
			assert_eq!(url("/room", host.as_bytes()), None, "{host:?}");
		}
		assert_eq!(url("/room", b"relay\xff.example.com"), None);
		assert_eq!(request_url(&"/room".parse().unwrap(), &HeaderMap::new()), None);

		for target in [
			"*",
			"example.com:80",
			"ws://user@example.com/room",
			"ws://example.com?jwt=x",
		] {
			assert_eq!(url(target, b"example.com"), None, "{target:?}");
		}
	}

	/// The relay's own upgrade handler answers a smuggled `Host` with a 400.
	#[tokio::test]
	async fn upgrade_rejects_authority_smuggling() {
		let mut config = crate::Config::default();
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.web.ws = true;
		config.auth.public = vec![moq_auth::Prefix::all()];
		let relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let addr = relay.web_addrs().http.unwrap();
		let serving = tokio::spawn(crate::task::boxed(relay.run()));

		let protocol = Some(qmux::Version::QMux01.alpn());
		for (host, expected) in [
			("relay.example.com", "HTTP/1.1 101"),
			("relay.example.com/other?jwt=x#", "HTTP/1.1 400"),
			("relay.example.com/other?jwt=T&x=", "HTTP/1.1 400"),
			("user@relay.example.com", "HTTP/1.1 400"),
		] {
			let status = handshake_status(addr, host, protocol).await;
			assert!(status.starts_with(expected), "{host}: {status:?}");
		}
		serving.abort();
		let _ = serving.await;
	}

	/// Send a raw WebSocket handshake and return its HTTP status line.
	///
	/// `protocols` is the `Sec-WebSocket-Protocol` request header, omitted when
	/// `None`. Hand-rolled because a qmux client always appends the bare
	/// fallbacks we support, so it can't express "offers only what we reject".
	async fn handshake_status(addr: std::net::SocketAddr, host: &str, protocols: Option<&str>) -> String {
		use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

		let mut request = format!(
			"GET / HTTP/1.1\r\n\
			 Host: {host}\r\n\
			 Upgrade: websocket\r\n\
			 Connection: Upgrade\r\n\
			 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
			 Sec-WebSocket-Version: 13\r\n"
		);
		if let Some(protocols) = protocols {
			request.push_str(&format!("Sec-WebSocket-Protocol: {protocols}\r\n"));
		}
		request.push_str("\r\n");

		let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
		stream.write_all(request.as_bytes()).await.expect("write request");

		// Read through the newline rather than taking whatever one read returns:
		// TCP is free to split the status line across segments. We never read
		// past it, so the headers and body stay in the socket.
		let mut stream = BufReader::new(stream);
		let mut status = Vec::new();
		kio::clock::timeout(Duration::from_secs(5), stream.read_until(b'\n', &mut status))
			.await
			.expect("server did not respond")
			.expect("read response");

		String::from_utf8_lossy(&status).trim_end().to_owned()
	}

	/// A client offering only subprotocols we don't support must fail the
	/// handshake, per draft-lcurley-qmux-websocket. Upgrading anyway leaves the
	/// connection with no negotiated ALPN, which the client is required to treat
	/// as a failure regardless.
	#[tokio::test]
	async fn axum_ws_rejects_unsupported_subprotocols() {
		let (addr, _rx) = spawn_test_server().await;

		let status = handshake_status(addr, "localhost", Some("bogus-99, soap")).await;
		assert!(
			status.starts_with("HTTP/1.1 400"),
			"unsupported subprotocols must fail the handshake, got {status:?}",
		);

		// A supported identifier still upgrades.
		let supported = supported_subprotocols(&moq_net::Versions::default(), false);
		let known = supported.first().expect("no supported subprotocols");
		let status = handshake_status(addr, "localhost", Some(&format!("bogus-99, {known}"))).await;
		assert!(
			status.starts_with("HTTP/1.1 101"),
			"a supported subprotocol must upgrade, got {status:?}",
		);

		// No header at all names no QMux version, so there is nothing to speak.
		let status = handshake_status(addr, "localhost", None).await;
		assert!(
			status.starts_with("HTTP/1.1 400"),
			"offering no subprotocol must fail the handshake, got {status:?}",
		);
	}

	/// What a single accepted WebSocket connection negotiated, as seen by the server.
	#[derive(Debug)]
	struct Observed {
		/// Raw `Sec-WebSocket-Protocol` the upgrade selected (keeps the `qmux-XX.` prefix).
		wire: Option<String>,
		/// The moq app ALPN qmux derived from it (prefix stripped, `None` for bare).
		app: Option<String>,
	}

	/// Spawn an axum server that mirrors `serve_ws`'s upgrade and subprotocol wiring.
	///
	/// Returns its address and a receiver yielding one [`Observed`] per accepted
	/// connection, in acceptance order.
	async fn spawn_test_server() -> (std::net::SocketAddr, mpsc::UnboundedReceiver<Observed>) {
		let (tx, rx) = mpsc::unbounded_channel::<Observed>();

		let route = any(move |mut request: Request| {
			let tx = tx.clone();
			async move {
				let key = upgrade_key(&request).ok_or(StatusCode::BAD_REQUEST)?;
				let wire = negotiate_subprotocol(request.headers(), &moq_net::Versions::default(), false)?;
				let upgrade = hyper::upgrade::on(&mut request);
				let response = switching_protocols(&key, &wire);
				tokio::spawn(crate::task::boxed(async move {
					let upgraded = upgrade.await.expect("upgrade");
					let (session, driver) = qmux::ws::Upgraded::new(TokioIo::new(upgraded), &wire)
						.accept()
						.await
						.expect("the upgrade selected a QMux subprotocol");
					tokio::spawn(crate::task::boxed(driver));
					let _ = tx.send(Observed {
						wire: Some(wire),
						app: session.protocol().map(str::to_owned),
					});
					// Hold the session open so the client stays alive long enough
					// to observe the negotiated subprotocol.
					let _ = session.closed().await;
				}));
				Ok::<_, StatusCode>(response)
			}
		});

		let app = Router::new().route("/", route);
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
			.await
			.expect("bind listener");
		let addr = listener.local_addr().expect("local addr");
		tokio::spawn(crate::task::boxed(async move {
			axum::serve(listener, app).await.expect("axum serve");
		}));
		(addr, rx)
	}

	async fn next_observed(rx: &mut mpsc::UnboundedReceiver<Observed>) -> Observed {
		kio::clock::timeout(Duration::from_secs(5), rx.recv())
			.await
			.expect("server did not report a connection")
			.expect("server channel closed")
	}

	/// Split an advertised `{qmux-XX.}{moq-alpn}` pair into its parts, or `None`
	/// for a bare fallback (`qmux-02`, `qmux-01`, `qmux-00`).
	fn split_pair(entry: &str) -> Option<(qmux::Version, &str)> {
		QMUX_VERSIONS
			.iter()
			.find_map(|&v| entry.strip_prefix(v.prefix()).map(|app| (v, app)))
	}

	/// End-to-end regression: a qmux client offering the full moq ALPN list must
	/// land on the newest moq ALPN (`moq_net::ALPNS[0]`) on both sides. A bug in
	/// `supported_subprotocols` or the subprotocol plumbing collapses this to
	/// `None` / a bare fallback, and moq-net then downgrades to Lite02.
	#[tokio::test]
	async fn axum_ws_negotiates_newest_moq_alpn() {
		let (addr, mut rx) = spawn_test_server().await;

		let (session, driver) = qmux::ws::Client::new()
			.with_protocols(moq_net::ALPNS.iter().map(|&a| (a, &[] as &[qmux::Version])))
			.connect(&format!("ws://{addr}/"))
			.await
			.expect("qmux client connect");
		tokio::spawn(crate::task::boxed(driver));

		assert_eq!(
			session.protocol(),
			Some(newest_moq_alpn()),
			"client side should see the newest moq ALPN, got {:?}",
			session.protocol(),
		);

		let observed = next_observed(&mut rx).await;
		assert_eq!(
			observed.app.as_deref(),
			Some(newest_moq_alpn()),
			"server side should see the newest moq ALPN from the subprotocol",
		);

		drop(session);
	}

	/// Every versioned `(qmux, moq)` pair we advertise must be acceptable: a
	/// client offering exactly that pair negotiates it end-to-end. Conversely,
	/// the excluded `qmux-00.moqt-18` pair must never be selected, even when a
	/// client explicitly offers it.
	#[tokio::test]
	async fn every_advertised_pair_is_acceptable() {
		let (addr, mut rx) = spawn_test_server().await;
		let url = format!("ws://{addr}/");

		for entry in supported_subprotocols(&moq_net::Versions::default(), false) {
			// Bare fallbacks can't be offered in isolation via the qmux client API;
			// they're covered by `axum_ws_negotiates_newest_moq_alpn`.
			let Some((version, app)) = split_pair(&entry) else {
				continue;
			};

			let (session, driver) = qmux::ws::Client::new()
				.with_protocol(app, &[version])
				.connect(&url)
				.await
				.unwrap_or_else(|e| panic!("server rejected advertised pair {entry}: {e}"));
			tokio::spawn(crate::task::boxed(driver));

			let observed = next_observed(&mut rx).await;
			assert_eq!(
				observed.wire.as_deref(),
				Some(entry.as_str()),
				"offered advertised pair {entry}, but server negotiated {:?}",
				observed.wire,
			);
			drop(session);
		}

		// The illegal pair is advertised by nobody (moqt-18 requires qmux-01). A client
		// offering only `qmux-00.moqt-18` still carries qmux's default bare fallbacks
		// (`qmux-01`, etc.), so the server gracefully downgrades to a bare ALPN
		// rather than failing. It just never lands on `moqt-18`.
		let (session, driver) = qmux::ws::Client::new()
			.with_protocol("moqt-18", &[qmux::Version::QMux00])
			.connect(&url)
			.await
			.expect("qmux-00.moqt-18 should downgrade to a bare fallback, not fail");
		tokio::spawn(crate::task::boxed(driver));

		let observed = next_observed(&mut rx).await;
		assert_eq!(
			observed.app, None,
			"qmux-00.moqt-18 must never be selected; expected a bare downgrade, got {:?}",
			observed.app,
		);
		assert!(
			observed.wire.as_deref().is_none_or(|wire| split_pair(wire).is_none()),
			"the illegal pair must downgrade to a bare fallback, got {:?}",
			observed.wire,
		);
		drop(session);
	}

	/// One end of an in-memory connection.
	///
	/// Reading can be frozen: once the flag is set the stream parks forever
	/// instead of yielding data or EOF. That is the failure this is here to model --
	/// a peer whose host or network vanished sends no close frame and no FIN, so
	/// the socket stays readable-but-silent indefinitely.
	struct Pipe {
		io: tokio::io::DuplexStream,
		frozen: Arc<AtomicBool>,
	}

	impl Pipe {
		fn new(io: tokio::io::DuplexStream, frozen: Arc<AtomicBool>) -> Self {
			Self { io, frozen }
		}
	}

	impl AsyncRead for Pipe {
		fn poll_read(
			mut self: Pin<&mut Self>,
			cx: &mut Context<'_>,
			buf: &mut tokio::io::ReadBuf<'_>,
		) -> Poll<std::io::Result<()>> {
			if self.frozen.load(Ordering::Relaxed) {
				return Poll::Pending;
			}
			Pin::new(&mut self.io).poll_read(cx, buf)
		}
	}

	impl AsyncWrite for Pipe {
		fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
			// A peer that went away is hanging up, not an error to surface here: the
			// read half reports the close it sent first.
			match Pin::new(&mut self.io).poll_write(cx, buf) {
				Poll::Ready(Err(err)) if err.kind() == std::io::ErrorKind::BrokenPipe => Poll::Ready(Ok(buf.len())),
				other => other,
			}
		}

		fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
			Pin::new(&mut self.io).poll_flush(cx)
		}

		fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
			Pin::new(&mut self.io).poll_shutdown(cx)
		}
	}

	/// Regression: a WebSocket peer that goes silent without closing must be
	/// reaped by the session's idle timeout, not held open forever.
	///
	/// Without an idle timeout on the server's session, nothing in the stack
	/// bounds this: qmux's handshake timeout has already passed, WebSocket has no
	/// idle timeout of its own, and the OS won't probe for hours. The session,
	/// and every broadcast announced through it, would live until the process
	/// restarts. Time is paused, so the 30s default elapses instantly.
	#[tokio::test(start_paused = true)]
	async fn ping_reaps_a_silent_peer() {
		let alpn = format!("{}{}", preferred_qmux_prefix(), newest_moq_alpn());
		let (server_io, client_io) = tokio::io::duplex(1 << 16);
		let frozen = Arc::new(AtomicBool::new(false));

		let admission = moq_tokio::server::Admission::default();
		let mut options = moq_tokio::websocket::Options::new(
			"ws://localhost/".parse().unwrap(),
			moq_net::Server::new()
				.with_versions(moq_net::Versions::default())
				.with_timeout(None),
			admission.enter().unwrap(),
		);
		options.link.alpn = Some(alpn.clone());
		let server = tokio::spawn(crate::task::boxed(accept(
			Pipe::new(server_io, frozen.clone()),
			options,
		)));

		// A real qmux peer, so the transport handshake completes and its 10s
		// timeout is out of the picture before we go silent. It never speaks moq,
		// so the server is parked awaiting SETUP -- exactly where an idle
		// publisher's session sits between groups.
		let (client, driver) = qmux::ws::Upgraded::new(Pipe::new(client_io, Arc::new(AtomicBool::new(false))), &alpn)
			.connect()
			.await
			.unwrap();
		tokio::spawn(crate::task::boxed(driver));

		// Paused time only advances once every task is idle, so this resolves
		// exactly when both ends have settled.
		kio::clock::sleep(Duration::from_secs(1)).await;
		frozen.store(true, Ordering::Relaxed);

		// Generous versus the 30s deadline: this asserts termination, not timing.
		kio::clock::timeout(Duration::from_secs(300), server)
			.await
			.expect("a silent WebSocket peer must be reaped by the idle timeout")
			.expect("server task panicked")
			.err()
			.expect("the session ends on the keep-alive timeout, never cleanly");

		drop(client);
	}

	/// A peer that upgrades and then never sends SETUP is refused at the deadline,
	/// well before the keep-alive would notice, since its pongs keep it alive.
	#[tokio::test(start_paused = true)]
	async fn stalled_setup_is_closed_at_the_deadline() {
		use moq_net::transport::Error as _;

		let alpn = format!("{}{}", preferred_qmux_prefix(), newest_moq_alpn());
		let (server_io, client_io) = tokio::io::duplex(1 << 16);
		let timeout = Duration::from_secs(10);

		let admission = moq_tokio::server::Admission::default();
		let mut options = moq_tokio::websocket::Options::new(
			"ws://localhost/".parse().unwrap(),
			moq_net::Server::new()
				.with_versions(moq_net::Versions::default())
				.with_timeout(Some(timeout)),
			admission.enter().unwrap(),
		);
		options.link.alpn = Some(alpn.clone());
		let start = kio::clock::now();
		let server = tokio::spawn(crate::task::boxed(accept(
			Pipe::new(server_io, Arc::new(AtomicBool::new(false))),
			options,
		)));

		// A live qmux peer that answers keep-alives but never speaks moq.
		let (client, driver) = qmux::ws::Upgraded::new(Pipe::new(client_io, Arc::new(AtomicBool::new(false))), &alpn)
			.connect()
			.await
			.unwrap();
		tokio::spawn(crate::task::boxed(driver));

		let err = server
			.await
			.expect("server task panicked")
			.err()
			.expect("a peer that never sent SETUP was served");
		assert!(
			matches!(err, moq_tokio::Error::MoqNet(moq_net::Error::Timeout)),
			"{err:#}"
		);
		assert_eq!(start.elapsed(), timeout);

		let closed = client.closed().await;
		assert_eq!(
			closed.session_error().map(|(code, _)| code),
			Some(moq_net::SessionError::Timeout.to_code()),
			"{closed:?}"
		);
	}
}
