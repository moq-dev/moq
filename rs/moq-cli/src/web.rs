use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, header};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use std::pin::Pin;
use std::sync::Arc;

/// Browser CORS policy for HTTP gateway listeners.
#[derive(usage_rs::Args, Clone, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Cors {
	/// Browser origin allowed to call this listener. Repeat to allow multiple.
	#[usage(long = "cors-origin", value_name = "ORIGIN")]
	pub origin: Vec<HeaderValue>,
}

impl Cors {
	/// Let the allowed origins call `router`'s routes with `methods` and any header, answering
	/// every `OPTIONS` request as a preflight.
	pub fn layer(&self, router: Router, methods: &[Method]) -> anyhow::Result<Router> {
		let wildcard = HeaderValue::from_static("*");
		let any = self.origin == [&wildcard];
		anyhow::ensure!(
			any || !self.origin.contains(&wildcard),
			"`--cors-origin *` cannot be combined with specific origins"
		);

		let origins: Arc<[HeaderValue]> = self.origin.clone().into();
		let methods: Vec<&str> = methods.iter().map(Method::as_str).collect();
		let methods = HeaderValue::try_from(methods.join(","))?;

		let cors = move |request: Request, next: Next| {
			let origin = match any {
				true => Some(wildcard.clone()),
				false => request
					.headers()
					.get(header::ORIGIN)
					.filter(|origin| origins.contains(origin))
					.cloned(),
			};
			let methods = methods.clone();

			async move {
				let mut response = match *request.method() {
					Method::OPTIONS => [
						(header::ACCESS_CONTROL_ALLOW_METHODS, methods),
						(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("*")),
					]
					.into_response(),
					_ => next.run(request).await,
				};

				let headers = response.headers_mut();
				if !any {
					headers.append(header::VARY, HeaderValue::from_static("origin"));
				}
				if let Some(origin) = origin {
					headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
				}
				response
			}
		};
		Ok(router.layer(middleware::from_fn(cors)))
	}
}

/// Serve an axum router over TCP, optionally terminating TLS. Used by the HLS
/// and WebRTC (WHIP/WHEP) HTTP endpoints.
pub async fn serve(
	listener: std::net::TcpListener,
	app: Router,
	tls: Option<Arc<rustls::ServerConfig>>,
) -> anyhow::Result<()> {
	let mut server = moq_relay::listener::Server::tcp(listener);
	if let Some(config) = tls {
		server = server.with_tls(config);
	}
	Ok(server.serve(app).await?)
}

/// Bind the TCP side of an explicit `--listen` before reporting readiness. A browser
/// pins a generated QUIC identity over HTTP, while file-backed identities serve HTTPS.
/// The returned future serves it, each WebSocket session through the same admission as QUIC.
pub(super) fn bind(
	addr: std::net::SocketAddr,
	certificates: moq_tokio::tls::Certificates,
	moq: &super::MoqSide,
	serving: super::Serving,
) -> anyhow::Result<Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>> {
	let mut config = moq_relay::web::Config::default();
	let tls = &moq.server.tls;
	if tls.cert.is_empty() {
		config.http.listen = Some(addr);
	} else {
		config.https.listen = Some(addr);
		config.https.cert.clone_from(&tls.cert);
		config.https.key.clone_from(&tls.key);
		config.https.root.clone_from(&tls.root);
	}
	let web = moq_relay::web::Builder::new(serving.auth.clone(), serving.cluster.clone(), certificates, config)
		.with_listen(&moq.server)?
		.with_quic(&moq.quic)
		.with_shutdown(serving.shutdown.clone())
		.build()
		.bind()?;
	let routes = web.session_routes(move |request| serving.clone().serve(request));
	Ok(Box::pin(web.serve(routes)))
}

#[cfg(test)]
mod test;
