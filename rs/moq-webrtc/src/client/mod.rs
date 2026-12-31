//! HTTP-client side: dial a remote WHIP/WHEP endpoint over an SDP exchange.
//!
//! Counterpart to [`crate::server`]. Whereas the server accepts POSTed
//! offers, the client mints the offer with `str0m::Rtc::sdp_api` and POSTs
//! it to the remote URL. Once the answer arrives the same internal session
//! driver takes over, so the per-codec bridges and UDP socket loop are shared.

#[cfg(test)]
mod test;
mod whep;
mod whip;

use bytes::BytesMut;
use kuic_sock::DialPolicy;
use reqwest::{Method, dns, header, redirect};
use std::time::Duration;
use str0m::change::{SdpAnswer, SdpOffer};
use url::Url;

use crate::Error;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE_BODY: usize = 1024 * 1024;

/// Outbound WHIP/WHEP client configuration.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Config {
	/// Which HTTP and ICE destinations to dial. Defaults to every address.
	/// Restricting destinations disables HTTP proxies so the client controls resolution.
	pub policy: DialPolicy,
}

/// A remote WHEP feed and the local broadcast it publishes.
#[non_exhaustive]
pub struct Pull<'a> {
	/// Remote WHEP endpoint.
	pub url: Url,
	/// Origin to publish into.
	pub publisher: &'a moq_net::origin::Producer,
	/// Broadcast path relative to the publisher's root.
	pub broadcast: moq_net::Path,
	/// Publisher identity for this run. Defaults to a fresh identity.
	pub identity: moq_net::Identity,
	/// Catalog, retention and shutdown settings.
	pub ingest: moq_mux::Ingest,
}

impl<'a> Pull<'a> {
	/// Pull into a fresh broadcast with default ingest settings.
	pub fn new(url: Url, publisher: &'a moq_net::origin::Producer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			url,
			publisher,
			broadcast: broadcast.into(),
			identity: moq_net::Identity::random(),
			ingest: Default::default(),
		}
	}
}

/// A remote WHIP endpoint and the local broadcast to publish to it.
#[non_exhaustive]
pub struct Push {
	/// Remote WHIP endpoint.
	pub url: Url,
	/// The resolved broadcast and the origin for any sibling renditions.
	pub source: moq_mux::Source,
	bearer: Option<Bearer>,
}

impl Push {
	/// Push `source` to `url` without a bearer token.
	pub fn new(url: Url, source: moq_mux::Source) -> Self {
		Self {
			url,
			source,
			bearer: None,
		}
	}

	/// Authenticate the WHIP session with a bearer token
	/// ([RFC 9725](https://www.rfc-editor.org/rfc/rfc9725.html#section-4.7)).
	///
	/// Every HTTP request of the session carries it, in place of any userinfo in the URL. The
	/// publish fails if the endpoint redirects to another origin. Fails with
	/// [`Error::InvalidBearerToken`] unless `token` is nonempty, printable ASCII without spaces.
	pub fn with_bearer_token(mut self, token: &str) -> crate::Result<Self> {
		self.bearer = Some(Bearer::new(token)?);
		Ok(self)
	}
}

/// The `Authorization` value of a WHIP session, which never prints its token.
pub(crate) struct Bearer(header::HeaderValue);

impl Bearer {
	fn new(token: &str) -> crate::Result<Self> {
		if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
			return Err(Error::InvalidBearerToken);
		}
		let mut value =
			header::HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| Error::InvalidBearerToken)?;
		value.set_sensitive(true);
		Ok(Self(value))
	}
}

impl std::fmt::Debug for Bearer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Bearer(<redacted>)")
	}
}

/// Outbound WHIP/WHEP dialer.
///
/// Owns a [`reqwest::Client`] reused across calls so connection pooling and
/// rustls config survive between resources.
#[derive(Clone)]
pub struct Client {
	http: reqwest::Client,
	policy: DialPolicy,
	connect_timeout: Duration,
	request_timeout: Duration,
}

impl Client {
	/// Build a dialer with one policy for signaling, redirects and remote ICE peers.
	pub fn new(config: Config) -> crate::Result<Self> {
		let http = builder(&config.policy).build().map_err(Error::http)?;
		Ok(Self {
			http,
			policy: config.policy,
			connect_timeout: CONNECT_TIMEOUT,
			request_timeout: REQUEST_TIMEOUT,
		})
	}

	/// A request of a session, the one place that applies the dial policy, `bearer`, and the
	/// redirects each allows.
	fn request(&self, method: Method, mut url: Url, bearer: Option<&Bearer>) -> crate::Result<reqwest::RequestBuilder> {
		if !permits(&self.policy, &url) {
			return Err(Error::DialRefused);
		}
		let http = if method == Method::DELETE {
			// Do not follow a redirect that could replay the DELETE against another origin.
			builder_with_timeouts(&self.policy, self.connect_timeout, self.request_timeout)
				.redirect(redirect::Policy::none())
				.build()
				.map_err(Error::http)?
		} else if bearer.is_some() {
			// Stripping the header is not enough: a later hop can restore it.
			builder_with_timeouts(&self.policy, self.connect_timeout, self.request_timeout)
				.redirect(redirects(&self.policy, true))
				.build()
				.map_err(Error::http)?
		} else {
			self.http.clone()
		};
		let Some(bearer) = bearer else {
			return Ok(http.request(method, url));
		};
		// reqwest would send userinfo as a second Authorization header.
		url.set_username("").expect("HTTP URL has a host");
		url.set_password(None).expect("HTTP URL has a host");
		Ok(http
			.request(method, url)
			.header(header::AUTHORIZATION, bearer.0.clone()))
	}

	pub(crate) async fn exchange(
		&self,
		url: &Url,
		offer: SdpOffer,
		bearer: Option<&Bearer>,
	) -> crate::Result<reqwest::Response> {
		let res = self
			.request(Method::POST, url.clone(), bearer)?
			.header(header::CONTENT_TYPE, "application/sdp")
			.header(header::ACCEPT, "application/sdp")
			.body(offer.to_sdp_string())
			.send()
			.await
			.map_err(Error::http)?;
		if !res.status().is_success() {
			return Err(Error::HttpStatus(res.status().as_u16()));
		}
		Ok(res)
	}

	/// The answer in `res`, and the ICE password it gives, which str0m keeps to itself.
	pub(crate) async fn answer(&self, res: reqwest::Response) -> crate::Result<(SdpAnswer, Option<String>)> {
		let body = read_body(res).await?;
		answer(
			std::str::from_utf8(&body).map_err(|err| Error::InvalidSdp(err.to_string()))?,
			&self.policy,
		)
	}

	pub(crate) async fn delete(&self, resource: Url, bearer: Option<&Bearer>) -> crate::Result<()> {
		let res = self
			.request(Method::DELETE, resource, bearer)?
			.send()
			.await
			.map_err(Error::http)?;
		// The peer may already have released the resource on close_notify.
		if !res.status().is_success() && res.status() != reqwest::StatusCode::NOT_FOUND {
			return Err(Error::HttpStatus(res.status().as_u16()));
		}
		Ok(())
	}

	/// Pull a WHEP feed, announcing it when the first catalog arrives.
	///
	/// A clean peer close finishes the tracks and keeps them available for the configured
	/// linger. [`moq_mux::Ingest::stop`] finishes without waiting, even during negotiation
	/// or linger. A lost connection drops the tracks unfinished.
	pub async fn pull(&self, pull: Pull<'_>) -> crate::Result<()> {
		whep::pull(self, pull).await
	}

	/// Push a resolved broadcast to a remote WHIP endpoint until the session ends.
	///
	/// It stays on that publisher identity, and fails once the identity's route dies. A
	/// broadcast that ends cleanly closes the peer connection once its last frames are sent,
	/// then sends a `DELETE` if the WHIP server supplied a resource on its origin.
	/// The source's origin resolves a rendition whose catalog `broadcast` field references
	/// a sibling broadcast.
	pub async fn publish(&self, push: Push) -> crate::Result<()> {
		whip::publish(self, push).await
	}
}

async fn read_body(res: reqwest::Response) -> crate::Result<bytes::Bytes> {
	if res.content_length().is_some_and(|size| size > MAX_RESPONSE_BODY as u64) {
		return Err(Error::InvalidSdp("SDP response body exceeds limit".into()));
	}
	let mut body = BytesMut::new();
	let mut res = res;
	while let Some(chunk) = res.chunk().await.map_err(Error::http)? {
		if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BODY {
			return Err(Error::InvalidSdp("SDP response body exceeds limit".into()));
		}
		body.extend_from_slice(&chunk);
	}
	Ok(body.freeze())
}

fn builder(policy: &DialPolicy) -> reqwest::ClientBuilder {
	builder_with_timeouts(policy, CONNECT_TIMEOUT, REQUEST_TIMEOUT)
}

fn builder_with_timeouts(
	policy: &DialPolicy,
	connect_timeout: Duration,
	request_timeout: Duration,
) -> reqwest::ClientBuilder {
	// Install rind's provider unless the host already chose one.
	moq_crypto::provider::install_default();
	// A redirect's Referer would expose the dialed query token to the next origin.
	let mut builder = reqwest::Client::builder()
		.connect_timeout(connect_timeout)
		.timeout(request_timeout)
		.referer(false);
	if *policy != DialPolicy::any() {
		// A proxy could resolve the destination itself, bypassing our resolver.
		builder = builder.no_proxy().dns_resolver(Resolver(policy.clone()));
	}
	builder.redirect(redirects(policy, false))
}

/// Follow redirects `policy` permits, only within the dialed origin if `same_origin`.
fn redirects(policy: &DialPolicy, same_origin: bool) -> redirect::Policy {
	let policy = policy.clone();
	redirect::Policy::custom(move |attempt| {
		if !permits(&policy, attempt.url()) {
			return attempt.error(Refused);
		}
		// The first previous URL is the dialed one.
		if same_origin && attempt.previous().first().map(Url::origin) != Some(attempt.url().origin()) {
			return attempt.error(CrossOrigin);
		}
		redirect::Policy::default().redirect(attempt)
	})
}

// Hyper connects to literals without invoking the DNS resolver.
fn permits(policy: &DialPolicy, url: &Url) -> bool {
	matches!(url.scheme(), "http" | "https")
		&& match url.host() {
			Some(url::Host::Ipv4(ip)) => policy.allows(ip.into()),
			Some(url::Host::Ipv6(ip)) => policy.allows(ip.into()),
			Some(url::Host::Domain(_)) => true,
			None => false,
		}
}

#[derive(Debug, thiserror::Error)]
#[error("dial refused by policy")]
pub(crate) struct Refused;

#[derive(Debug, thiserror::Error)]
#[error("refused to follow a redirect to another origin with a bearer token")]
pub(crate) struct CrossOrigin;

struct Resolver(DialPolicy);

impl dns::Resolve for Resolver {
	fn resolve(&self, name: dns::Name) -> dns::Resolving {
		let policy = self.0.clone();
		Box::pin(async move {
			let addresses = tokio::net::lookup_host((name.as_str(), 0)).await?;
			Ok(resolved(addresses, &policy)?)
		})
	}
}

fn resolved(addresses: impl Iterator<Item = std::net::SocketAddr>, policy: &DialPolicy) -> Result<dns::Addrs, Refused> {
	let mut addresses = addresses.peekable();
	let nonempty = addresses.peek().is_some();
	let allowed: Vec<_> = addresses.filter(|addr| policy.allows(addr.ip())).collect();
	if nonempty && allowed.is_empty() {
		return Err(Refused);
	}
	Ok(Box::new(allowed.into_iter()))
}

fn answer(body: &str, policy: &DialPolicy) -> crate::Result<(SdpAnswer, Option<String>)> {
	// str0m exposes candidates read-only. Remove refused attributes at both session
	// and media level, checking the connection address (not the related raddr).
	let mut refused = false;
	let filtered: String = body
		.split_inclusive('\n')
		.filter(|line| {
			let Some(ip) = line
				.strip_prefix("a=candidate:")
				.and_then(|line| line.split_whitespace().nth(4)?.parse().ok())
			else {
				return true;
			};
			let keep = policy.allows(ip);
			refused |= !keep;
			keep
		})
		.collect();
	let answer = SdpAnswer::from_sdp_string(&filtered).map_err(|err| Error::InvalidSdp(err.to_string()))?;
	let candidates =
		|| (answer.session.ice_candidates()).chain(answer.media_lines.iter().flat_map(|m| m.ice_candidates()));
	if refused && candidates().next().is_none() {
		return Err(Error::DialRefused);
	}
	crate::sdp::check_candidates(candidates())?;
	// str0m drops what follows the longest prefix it can parse, so read what it kept.
	let password = crate::sdp::ice_password(&answer.to_sdp_string()).map(str::to_string);
	Ok((answer, password))
}
