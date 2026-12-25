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

use kuic_sock::DialPolicy;
use reqwest::{dns, redirect};
use str0m::change::{SdpAnswer, SdpOffer};
use url::Url;

use crate::Error;

/// Outbound WHIP/WHEP client configuration.
#[derive(Clone, Debug, Default)]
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

/// Outbound WHIP/WHEP dialer.
///
/// Owns a [`reqwest::Client`] reused across calls so connection pooling and
/// rustls config survive between resources.
#[derive(Clone)]
pub struct Client {
	http: reqwest::Client,
	policy: DialPolicy,
}

impl Client {
	/// Build a dialer. The underlying [`reqwest::Client`] (with its connection pool and rustls
	/// config) is created once here and reused across every [`pull_ingest`](Self::pull_ingest) /
	/// [`publish`](Self::publish) call.
	pub fn new() -> crate::Result<Self> {
		Self::with_config(Config::default())
	}

	/// Build a dialer with one policy for signaling, redirects and remote ICE peers.
	pub fn with_config(config: Config) -> crate::Result<Self> {
		let http = builder(&config.policy).build().map_err(Error::http)?;
		Ok(Self {
			http,
			policy: config.policy,
		})
	}

	pub(crate) async fn exchange(&self, url: &Url, offer: SdpOffer) -> crate::Result<reqwest::Response> {
		if !permits(&self.policy, url) {
			return Err(Error::DialRefused);
		}
		let res = self
			.http
			.post(url.clone())
			.header(reqwest::header::CONTENT_TYPE, "application/sdp")
			.header(reqwest::header::ACCEPT, "application/sdp")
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
		let body = res.text().await.map_err(Error::http)?;
		answer(&body, &self.policy)
	}

	pub(crate) async fn delete(&self, resource: Url) -> crate::Result<()> {
		if !permits(&self.policy, &resource) {
			return Err(Error::DialRefused);
		}
		// Do not follow a redirect that could replay the DELETE against another origin.
		let res = builder(&self.policy)
			.redirect(reqwest::redirect::Policy::none())
			.build()
			.map_err(Error::http)?
			.delete(resource)
			.send()
			.await
			.map_err(Error::http)?;
		// The peer may already have released the resource on close_notify.
		if !res.status().is_success() && res.status() != reqwest::StatusCode::NOT_FOUND {
			return Err(Error::HttpStatus(res.status().as_u16()));
		}
		Ok(())
	}

	/// `client pull`: ingest a remote WHEP feed into `broadcast`, publishing its renditions
	/// on `catalog`, until the session ends.
	///
	/// The catalog gets its first update once the session negotiates a track. A clean peer close
	/// finishes the media tracks and catalog so readers can drain them. The caller owns
	/// the broadcast and its announcement. A lost connection drops the tracks unfinished.
	#[deprecated(note = "use Client::pull_ingest with client::Pull")]
	pub async fn pull(
		&self,
		url: Url,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> crate::Result<()> {
		let sink = crate::ingest::IngestSink::new(broadcast.clone(), catalog.clone());
		let mut session = whep::dial(self, url, sink).await?;
		crate::session::end("whep client", session.run().await)?;
		session.finish()?;
		Ok(())
	}

	/// Pull a WHEP feed, announcing it when the first catalog arrives.
	///
	/// A clean peer close finishes the tracks and keeps them available for the configured
	/// linger. [`moq_mux::Ingest::stop`] finishes without waiting, even during negotiation
	/// or linger. A lost connection drops the tracks unfinished.
	pub async fn pull_ingest(&self, pull: Pull<'_>) -> crate::Result<()> {
		whep::pull(self, pull).await
	}

	/// `client publish`: push the broadcast `source` resolved to a remote WHIP endpoint,
	/// until the session ends.
	///
	/// It stays on that publisher identity, and fails once the identity's route dies. A
	/// broadcast that ends cleanly closes the peer connection once its last frames are sent,
	/// then sends a `DELETE` if the WHIP server supplied a resource on its origin.
	/// The source's origin resolves a rendition whose catalog `broadcast` field references
	/// a sibling broadcast.
	pub async fn publish(&self, url: Url, source: moq_mux::Source) -> crate::Result<()> {
		whip::dial(self, url, source).await
	}
}

fn builder(policy: &DialPolicy) -> reqwest::ClientBuilder {
	// Install rind's provider unless the host already chose one.
	moq_crypto::provider::install_default();
	// A redirect's Referer would expose the dialed query token to the next origin.
	let mut builder = reqwest::Client::builder().referer(false);
	if *policy != DialPolicy::any() {
		// A proxy could resolve the destination itself, bypassing our resolver.
		builder = builder.no_proxy().dns_resolver(Resolver(policy.clone()));
	}
	let policy = policy.clone();
	builder.redirect(redirect::Policy::custom(move |attempt| {
		if !permits(&policy, attempt.url()) {
			return attempt.error(Refused);
		}
		redirect::Policy::default().redirect(attempt)
	}))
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
				.and_then(|line| line.split(' ').nth(4)?.parse().ok())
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
