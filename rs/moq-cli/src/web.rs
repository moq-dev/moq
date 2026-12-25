use anyhow::Context;
use axum::extract::Request;
use axum::handler::HandlerWithoutStateExt;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::{Router, routing::get};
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

/// Serve the `/certificate.sha256` self-signed fingerprint over HTTP, so an
/// `http://` client can pin a `--listen` server's generated cert. `timeout` is the
/// `--listen-timeout` its other connections get.
pub async fn run_web(
	bind: moq_tokio::listen::Bind,
	certificates: moq_tokio::tls::Certificates,
	timeout: Option<std::time::Duration>,
) -> anyhow::Result<()> {
	let listen = tokio::net::lookup_host(bind.to_string())
		.await
		.with_context(|| format!("invalid listen address {bind}"))?
		.next()
		.with_context(|| format!("invalid listen address {bind}"))?;

	async fn handle_404() -> impl IntoResponse {
		(StatusCode::NOT_FOUND, "Not found")
	}

	let fingerprint_handler = move || async move {
		// The first certificate in configuration order, deliberately: this exists
		// to pin one generated self-signed certificate. See the relay's copy.
		match certificates.fingerprints().into_iter().next() {
			Some(fingerprint) => fingerprint.into_response(),
			None => (StatusCode::NOT_FOUND, "no certificate\n").into_response(),
		}
	};

	let cors = Cors {
		origin: vec![HeaderValue::from_static("*")],
	};
	let app = Router::new().route("/certificate.sha256", get(fingerprint_handler));
	let app = cors
		.layer(app, &[Method::GET])?
		.fallback_service(handle_404.into_service());

	// Dual-stack so the cert endpoint answers over IPv4 too, even on Windows
	// where `[::]` is IPv6-only by default.
	let listener = moq_tokio::bind::tcp(listen).with_context(|| format!("failed to bind web listener at {listen}"))?;
	let addr = listener.local_addr().context("failed to resolve web bind address")?;
	tracing::info!(%addr, kind = "http", "listening");
	Ok(moq_relay::listener::Server::tcp(listener)
		.with_timeout(timeout)
		.serve(app)
		.await?)
}

#[cfg(test)]
mod test;
