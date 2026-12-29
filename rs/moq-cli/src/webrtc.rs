//! WebRTC (WHIP/WHEP) endpoints. Direction picks the HTTP role:
//! - import `--listen` = WHIP server (accept publishes); `--connect` = WHEP client (pull).
//! - export `--listen` = WHEP server (serve plays); `--connect` = WHIP client (push).

use std::net::SocketAddr;

use anyhow::Context;
use axum::http::Method;
use moq_tokio::RedactedUrl;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::moq::{ImportTarget, notify_ready};

/// WebRTC endpoint args: exactly one of `--connect` (WHIP/WHEP client) /
/// `--listen` (WHIP/WHEP server). The parent direction picks WHIP vs WHEP.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(group("webrtc-mode", required))]
pub struct Args {
	/// Dial a remote WHIP/WHEP endpoint URL.
	#[usage(name = "webrtc-connect", long = "connect", value_name = "URL", group = "webrtc-mode")]
	pub connect: Option<Url>,

	/// Bind an HTTP listener for WHIP/WHEP, serving exactly the `--broadcast`
	/// at `http://host:port/<broadcast>`.
	#[usage(name = "webrtc-listen", long = "listen", value_name = "ADDR", group = "webrtc-mode")]
	pub listen: Option<SocketAddr>,

	/// Shared UDP socket for ICE/media (one port for all sessions), bound at startup.
	#[usage(long, requires = "--listen", default = "[::]:0")]
	pub udp_bind: SocketAddr,

	/// Public UDP address(es) advertised as ICE host candidates, as given (repeatable).
	/// Port 0 uses the bound port. By default the gateway advertises the bound address,
	/// or loopback and the host's routed addresses on a wildcard bind.
	#[usage(long, requires = "--listen")]
	pub public_addr: Vec<SocketAddr>,

	/// The most WebRTC sessions connected at once, past which an offer is answered 503.
	/// Unlimited by default.
	#[usage(long, requires = "--listen", env = "MOQ_WEBRTC_MAX_SESSIONS")]
	pub max_sessions: Option<usize>,

	/// Browser CORS policy for the WHIP/WHEP listener.
	#[usage(flatten)]
	pub cors: crate::web::Cors,
}

/// HTTP and ICE settings shared by the WHIP and WHEP listeners.
pub struct Listen {
	/// HTTP address to bind.
	pub addr: SocketAddr,

	/// Shared UDP socket for ICE and media.
	pub udp_bind: SocketAddr,

	/// Public UDP addresses advertised as ICE host candidates.
	pub public_addr: Vec<SocketAddr>,

	/// The most sessions connected at once, if limited.
	pub max_sessions: Option<usize>,

	/// Browser CORS policy for the HTTP listener.
	pub cors: crate::web::Cors,
}

/// WHIP server: accept incoming WebRTC publishes into the Origin as `target.name` (import).
pub async fn listen_import(target: ImportTarget, listen: Listen) -> anyhow::Result<()> {
	let server = bind(&listen).await?;
	let stop = target.ingest.stop.clone();
	let router = whip_router(&server, target)?;
	let result = crate::moq::until_stopped(&stop, serve(router, "WHIP", listen)).await;
	stop.stop();
	server.wait_ingests().await;
	result.unwrap_or(Ok(()))
}

/// WHEP server: serve WebRTC plays of exactly `name` from the Origin (export). Its catalog may
/// reference tracks in any broadcast the Origin reaches, which are not themselves served.
pub async fn listen_export(origin: moq_net::origin::Consumer, name: String, listen: Listen) -> anyhow::Result<()> {
	let server = bind(&listen).await?;
	serve(whep_router(&server, origin, &name)?, "WHEP", listen).await
}

/// A WHIP router whose peers can publish exactly `target.name`, and nothing beneath it.
fn whip_router(server: &moq_webrtc::Server, target: ImportTarget) -> anyhow::Result<axum::Router> {
	let ImportTarget { origin, name, ingest } = target;
	let path = moq_net::Path::new(&name).with_context(|| format!("invalid broadcast name `{name}`"))?;
	let publisher = origin
		.scope_exact("", &[path])
		.with_context(|| format!("failed to scope origin to broadcast `{name}`"))?;
	Ok(server.publish_router(publisher, ingest, None))
}

/// A WHEP router whose peers can play exactly `name`, and nothing beneath it.
fn whep_router(
	server: &moq_webrtc::Server,
	origin: moq_net::origin::Consumer,
	name: &str,
) -> anyhow::Result<axum::Router> {
	let path = moq_net::Path::new(name).with_context(|| format!("invalid broadcast name `{name}`"))?;
	let subscriber = origin
		.scope_exact("", &[path])
		.with_context(|| format!("failed to scope origin to broadcast `{name}`"))?;
	let mut config = moq_webrtc::server::whep::Config::new(subscriber);
	config.references = Some(origin);
	Ok(server.whep_router(config))
}

/// WHEP client: pull a remote broadcast into the Origin under `target.name` (import),
/// announced under `identity` once its catalog names a track.
pub async fn connect_import(target: ImportTarget, url: Url, identity: moq_net::Identity) -> anyhow::Result<()> {
	let name = moq_net::Path::new(&target.name)?;
	let client = moq_webrtc::Client::new(Default::default())?;
	tracing::info!(url = %RedactedUrl::new(&url), %name, "WHEP client pulling");
	let mut pull = moq_webrtc::Pull::new(url, &target.origin, name);
	pull.identity = identity;
	pull.ingest = target.ingest;
	notify_ready();
	Ok(client.pull(pull).await?)
}

/// WHIP client: push a broadcast from the Origin to a remote (export), once it is served,
/// unless `stop` is cancelled first.
pub async fn connect_export(
	origin: moq_net::origin::Consumer,
	url: Url,
	name: String,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	// Wait for the broadcast to be served before dialing; the egress resolves any referenced
	// sibling broadcast through the same origin.
	let path = moq_net::Path::new(&name)?;
	let format = moq_mux::catalog::CatalogFormat::Hang;
	let Some((source, _)) = crate::follow::serving(&origin, path, format, stop.cancelled_owned()).await? else {
		return Ok(());
	};

	tracing::info!(url = %RedactedUrl::new(&url), %name, "WHIP client pushing");
	notify_ready();

	let client = moq_webrtc::Client::new(Default::default())?;
	client.publish(moq_webrtc::Push::new(url, source)).await?;
	Ok(())
}

/// Bind the shared media socket, so a bad `--udp-bind` fails startup.
async fn bind(listen: &Listen) -> anyhow::Result<moq_webrtc::Server> {
	let mut config = moq_webrtc::server::Config::default();
	config.ice_candidates.clone_from(&listen.public_addr);
	config.max_sessions = listen.max_sessions;
	moq_webrtc::Server::bind(listen.udp_bind, config)
		.await
		.with_context(|| format!("failed to bind --udp-bind {}", listen.udp_bind))
}

async fn serve(router: axum::Router, role: &str, listen: Listen) -> anyhow::Result<()> {
	let methods = [Method::POST, Method::PATCH, Method::DELETE, Method::OPTIONS];
	let app = listen.cors.layer(router, &methods)?;
	let listener = moq_tokio::bind::tcp(listen.addr)
		.with_context(|| format!("failed to bind WebRTC listener at {}", listen.addr))?;

	tracing::info!(listen = %listen.addr, role, "serving WebRTC");
	notify_ready();

	crate::web::serve(listener, app, None).await
}

#[cfg(test)]
mod test;
