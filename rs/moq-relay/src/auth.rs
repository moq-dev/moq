//! How a session is admitted: through an auth server behind `--auth-url`, with the
//! static grant `--auth-public` names for anonymous sessions, or by the embedding
//! process answering [`Admissions`]. Nothing else admits anyone; a verified client
//! certificate is reported to whoever decides as a fact.

mod caps;
mod issue;
mod metadata;
mod packaged;
mod refresh;

pub use caps::Limits;
pub(crate) use caps::{Caps, Pacer};
pub(crate) use issue::{Handle, Requests, code, refusal};
use metadata::Held;
pub use metadata::Metadata;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use moq_auth::guard::Capabilities;
use moq_auth::{Bytes, Grant, Request, lease};
use moq_auth::{Prefix, Prefixes};
use moq_net::{Path, stats::Tier};
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, OneOrMany, serde_as};
use tokio::sync::{Notify, oneshot};
use url::Url;

/// The longest a decider may take to verify a token presented in band. A
/// connection's admission has no bound of its own: it runs under the listener's
/// handshake deadline, which a token arriving after the handshake does not.
const ATTACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// This relay's product token, which every auth request carries so the server knows
/// which grant fields it reads.
pub(crate) const RELAY: &str = concat!("moq-relay/", env!("CARGO_PKG_VERSION"));

/// Where every session's grant comes from. Exactly one of `url` and the public
/// prefixes is set; [`validate`](Self::validate) refuses anything else.
#[serde_as]
#[derive(usage_rs::Args, Clone, Default, PartialEq, Serialize, Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// The auth server asked once per session event: `connect`, `attach`, `revalidate`, and
	/// `end`, each one JSON POST carrying everything the relay knows. `https://`
	/// presents the `--connect-tls-*` identity, `unix://` speaks HTTP over a socket,
	/// and `http://` is accepted for a loopback host only.
	/// For `/announced` and `/fetch`, POSTs also carry valid W3C `traceparent`
	/// and `tracestate` headers. These are client-supplied and untrusted.
	#[usage(long = "auth-url", env = "MOQ_AUTH_URL", setting = "auth.url")]
	// `DisplayFromStr` keeps a malformed URL out of the config file's error.
	#[serde_as(as = "Option<DisplayFromStr>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub url: Option<Url>,

	/// PEM roots used instead of system roots to verify the auth server's hostname.
	#[usage(long = "auth-root", env = "MOQ_AUTH_ROOT", setting = "auth.root", delimiter = ',')]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "crt", "cer"))]
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "OneOrMany<_>")]
	pub root: Vec<std::path::PathBuf>,

	/// Prefixes an anonymous session may both publish and subscribe to, rooted at
	/// `/`, such as `anon`, which covers `anon` and every path beneath it. The empty
	/// prefix covers everything; a wildcard such as `anon/**` is refused. Repeatable or
	/// comma-separated. Sets a static grant with no expiry and no server.
	#[usage(
		long = "auth-public",
		env = "MOQ_AUTH_PUBLIC",
		setting = "auth.public",
		delimiter = ','
	)]
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "OneOrMany<_>")]
	pub public: Vec<Prefix>,

	/// Prefixes an anonymous session may subscribe to, rooted at `/`. Repeatable.
	#[usage(
		long = "auth-public-subscribe",
		env = "MOQ_AUTH_PUBLIC_SUBSCRIBE",
		setting = "auth.public_subscribe",
		delimiter = ','
	)]
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "OneOrMany<_>")]
	pub public_subscribe: Vec<Prefix>,

	/// Prefixes an anonymous session may publish, rooted at `/`. Repeatable.
	#[usage(
		long = "auth-public-publish",
		env = "MOQ_AUTH_PUBLIC_PUBLISH",
		setting = "auth.public_publish",
		delimiter = ','
	)]
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "OneOrMany<_>")]
	pub public_publish: Vec<Prefix>,
}

impl std::fmt::Debug for Config {
	/// Redact the URL: `Config::load` traces the whole resolved config, and its
	/// userinfo carries the auth server's `--listen-secret`.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Config")
			.field("url", &self.url.as_ref().map(moq_tokio::RedactedUrl::new))
			.field("root", &self.root)
			.field("public", &self.public)
			.field("public_subscribe", &self.public_subscribe)
			.field("public_publish", &self.public_publish)
			.finish_non_exhaustive()
	}
}

/// Maximum in-band token verifications one session, or requests one HTTP/2
/// connection, may hold at its decider.
const VERIFICATIONS: usize = 128;

impl Config {
	/// The static grant the public prefixes name, or `None` when none is set.
	///
	/// Its prefixes are rooted at `/`, not at a dialed path: each session is granted
	/// what they reach from where it dialed, as a token with an empty root would be.
	pub fn public_grant(&self) -> Option<Grant> {
		let publish: Prefixes = self.public.iter().chain(&self.public_publish).cloned().collect();
		let subscribe: Prefixes = self.public.iter().chain(&self.public_subscribe).cloned().collect();
		(!publish.is_empty() || !subscribe.is_empty()).then(|| Grant::new(publish, subscribe))
	}

	/// Whether no source is named at all. Such a relay admits nothing on its own:
	/// [`Relay::load`](crate::Relay::load) hands its sessions to the embedder as
	/// [`Admissions`], and [`validate`](Self::validate) refuses it for a binary.
	pub fn is_empty(&self) -> bool {
		self.url.is_none() && self.public_grant().is_none()
	}

	/// Refuse a configuration that admits nobody, that names both a server and a
	/// static grant, or that pairs public rules with a client CA, so the question
	/// of who decides has one answer. `client_ca` is whether any listener verifies
	/// client certificates, which public rules would grant what they grant anyone.
	pub fn validate(&self, client_ca: bool) -> anyhow::Result<()> {
		self.validate_root()?;
		match (&self.url, self.public_grant()) {
			(Some(_), Some(_)) => anyhow::bail!("--auth-url and --auth-public cannot both be set; the server decides"),
			(None, None) => anyhow::bail!(
				"no --auth-url or --auth-public configured; nobody can authenticate (a client certificate admits nothing on its own)"
			),
			(None, Some(_)) if client_ca => anyhow::bail!(
				"a client CA (--listen-tls-root, --web-https-root, --cluster-listen-root) verifies client certificates, which --auth-public ignores; remove it, or grant certificates with --auth-url to `moq auth serve --mtls-*`"
			),
			_ => {}
		}
		Ok(())
	}

	/// Refuse a custom trust root unless it is used for an HTTPS auth server.
	pub fn validate_root(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.root.is_empty() || self.url.as_ref().is_some_and(|url| url.scheme() == "https"),
			"--auth-root requires --auth-url with an https:// URL"
		);
		Ok(())
	}

	/// Build the [`Auth`] this configuration describes, after [`validate`](Self::validate)
	/// with the same `client_ca`. `tls` is the client identity an `https://` server
	/// is dialed with, never its server trust; `node` names this relay in every request.
	pub fn init(
		&self,
		node: impl Into<String>,
		tls: &moq_tokio::tls::Connect,
		client_ca: bool,
	) -> anyhow::Result<Auth> {
		self.validate(client_ca)?;
		let decider = match (&self.url, self.public_grant()) {
			(Some(url), _) => {
				let tls = tls.build()?;
				let tls = crate::http_client::server_tls(&tls, &self.root)?;
				Decider::Server {
					client: moq_auth::Client::new(url.clone(), Some(tls))?,
					packaged: packaged::Server::new(url).map(Arc::new),
				}
			}
			(None, Some(grant)) => Decider::Public(Arc::new(
				moq_auth::Claims::default()
					.with_publish(grant.publish.path)
					.with_subscribe(grant.subscribe.path),
			)),
			(None, None) => unreachable!("validated above"),
		};
		Ok(Auth::new(node, decider))
	}
}

/// Why a session was refused, with the HTTP status and session code that report it.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum Error {
	/// The auth server answered and the answer was no.
	#[error(transparent)]
	Refused(moq_auth::Refusal),

	/// The auth server could not be asked, or answered nonsense; nothing is
	/// admitted because the server was down.
	#[error("auth server unavailable: {0}")]
	Unavailable(String),

	/// A grant does not cover the requested direction or path, or names something this
	/// relay cannot read or use.
	#[error("{0}")]
	Forbidden(String),

	/// The relay could not build the request the server needs.
	#[error("{0}")]
	Request(String),

	/// The grant caps a bitrate that nothing under this session's transport enforces, such
	/// as on HTTP or a gateway without that direction's limit. Carries the grant's stats
	/// `label` and `tier` so the refusal is attributed to the credential that asked.
	#[error("{reason}")]
	#[non_exhaustive]
	Unenforced {
		/// The refused grant's stats label.
		label: Option<String>,
		/// The refused grant's stats tier.
		tier: Option<String>,
		/// Why the cap could not be held.
		reason: String,
	},
}

impl From<moq_auth::Error> for Error {
	fn from(err: moq_auth::Error) -> Self {
		match err {
			moq_auth::Error::Refused(refusal) => Self::Refused(refusal),
			// A grant reaching nothing refuses the path, not the credential.
			moq_auth::Error::UselessGrant => {
				let mut refusal = moq_auth::Refusal::default();
				refusal.reason = moq_auth::refusal::Reason::Forbidden;
				Self::Refused(refusal)
			}
			moq_auth::Error::GrantExpired => {
				let mut refusal = moq_auth::Refusal::default();
				refusal.reason = moq_auth::refusal::Reason::Expired;
				Self::Refused(refusal)
			}
			// The server answered a grant this relay cannot read or accept: final, since
			// asking again gets the same answer, and no fault of the client's credential.
			err if err.is_final_grant() => Self::Forbidden(err.to_string()),
			other => Self::Unavailable(other.to_string()),
		}
	}
}

impl From<&Error> for http::StatusCode {
	fn from(err: &Error) -> Self {
		match err {
			// A server-side problem, not a credential problem: the client may retry.
			Error::Unavailable(_) => http::StatusCode::BAD_GATEWAY,
			Error::Request(_) => http::StatusCode::BAD_REQUEST,
			Error::Forbidden(_) | Error::Unenforced { .. } => http::StatusCode::FORBIDDEN,
			Error::Refused(refusal) if refusal.reason == moq_auth::refusal::Reason::Forbidden => {
				http::StatusCode::FORBIDDEN
			}
			// The credential is fine but at its limit, so the client may retry once a session ends.
			Error::Refused(refusal) if refusal.reason == moq_auth::refusal::Reason::Limit => {
				http::StatusCode::TOO_MANY_REQUESTS
			}
			_ => http::StatusCode::UNAUTHORIZED,
		}
	}
}

impl From<Error> for http::StatusCode {
	fn from(err: Error) -> Self {
		Self::from(&err)
	}
}

/// The code a refused session closes with, or a refused in-band token is answered with.
impl From<&Error> for moq_net::SessionError {
	fn from(err: &Error) -> Self {
		session_error(err)
	}
}

fn session_error(err: &Error) -> moq_net::SessionError {
	use moq_auth::refusal::Reason;
	use moq_net::SessionError;
	match err {
		Error::Refused(refusal) => match refusal.reason {
			Reason::Expired => SessionError::Expired,
			Reason::Malformed => SessionError::MalformedAuthToken,
			Reason::Forbidden => SessionError::Unauthorized,
			Reason::Limit => SessionError::TooManyRequests,
			_ => SessionError::Unauthorized,
		},
		Error::Forbidden(_) | Error::Unenforced { .. } => SessionError::Unauthorized,
		// The status is what separates "your credential is bad" from "the auth server is
		// down", so the client reports the real cause. Whether it reconnects does not
		// depend on the code.
		err => SessionError::App(http::StatusCode::from(err).as_u16()),
	}
}

#[cfg(feature = "web")]
impl axum::response::IntoResponse for Error {
	fn into_response(self) -> axum::response::Response {
		http::StatusCode::from(self).into_response()
	}
}

/// The grant a session was admitted under, reduced to what the origin scopes by.
///
/// Built from a [`Grant`] and the path the session dialed; rebuilt from the same
/// dialed path whenever the lease changes, so a re-check is compared field by field.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Granted {
	/// The path the session dialed, which a grant without `root` is relative to.
	pub(crate) path: String,
	/// The root the session is scoped to: the grant's `root` alias, else the dialed path.
	pub root: Path,
	/// Subtrees read from elsewhere on the origin: each path, relative to `root`,
	/// resolves at the absolute path it maps to.
	pub mounts: Vec<(Path, Path)>,
	/// Prefixes, relative to `root`, beneath which the session publishes no hidden path.
	pub exclude_hidden: Vec<Path>,
	/// What the session may subscribe to, relative to `root`, and its cap.
	pub subscribe: moq_auth::Access,
	/// What the session may publish, relative to `root`, and its cap.
	pub publish: moq_auth::Access,
	/// Where the session may dial 1:1 tunnels, relative to `root`. Neither publish nor
	/// subscribe implies it.
	pub dial: Prefixes,
	/// Where the session may accept 1:1 tunnels, relative to `root`. Neither publish nor
	/// subscribe implies it.
	pub accept: Prefixes,
	/// Where the session may push tracks to whoever listens, relative to `root`. Neither publish
	/// nor subscribe implies it.
	pub push: Prefixes,
	/// Where the session may listen for pushed tracks, relative to `root`. Neither publish nor
	/// subscribe implies it.
	pub listen: Prefixes,
	/// The tier this session's stats record under.
	pub tier: Tier,
	/// The path this session's stats record under, empty when the grant names none.
	pub label: Path,
	/// The opaque publisher identity used for live ingress stats, when supplied.
	pub publisher: Option<String>,
	/// How the session links into the cluster, absent for a client: a peer's routes
	/// entered elsewhere, and an upstream is never offered another upstream's routes.
	pub link: Option<moq_auth::Link>,
}

impl Granted {
	/// Reduce `grant` for a session that dialed `path`.
	///
	/// It keeps the prefixes the grant yields, each covering its whole subtree.
	///
	/// The dialed path is a URL path, whose one leading `/` is syntax rather than a
	/// segment. Fails with [`Error::Request`] if the rest of it is not a valid path,
	/// and with [`Error::Forbidden`] if a root, mount, tier, or label the grant names
	/// is not: one [`Path::new`] refuses.
	pub fn new(path: &str, grant: &Grant) -> Result<Self, Error> {
		let invalid = |err: moq_net::path::Error| Error::Forbidden(err.to_string());
		let root = match &grant.root {
			Some(root) => Path::new(root).map_err(invalid)?,
			None => Path::new(path.strip_prefix('/').unwrap_or(path))
				.map_err(|err| Error::Request(format!("path {path:?}: {err}")))?,
		};
		Ok(Self {
			path: path.to_string(),
			root,
			mounts: grant
				.mounts
				.iter()
				.map(|(at, target)| Ok((Path::new(at)?, Path::new(target)?)))
				.collect::<Result<_, _>>()
				.map_err(invalid)?,
			exclude_hidden: (grant.publish.exclude_hidden.iter())
				.map(|prefix| Path::new(prefix.as_str()))
				.collect::<Result<_, _>>()
				.map_err(invalid)?,
			subscribe: grant.subscribe.clone(),
			publish: grant.publish.access(),
			dial: grant.dial.clone(),
			accept: grant.accept.clone(),
			push: grant.push.clone(),
			listen: grant.listen.clone(),
			tier: crate::configured_tier(grant.tier.clone()).map_err(invalid)?,
			label: Path::new(grant.label.as_deref().unwrap_or_default()).map_err(invalid)?,
			publisher: grant.publisher.clone(),
			link: grant.link,
		})
	}

	/// Reserve the grant's tier only once its scope has passed admission.
	pub(crate) fn stats(&self, registry: &moq_net::stats::Registry) -> Result<moq_net::stats::Handle, Error> {
		registry
			.try_tier(self.tier.clone())
			.ok_or_else(|| Error::Forbidden(TIER_LIMIT.into()))
	}

	/// Rebuild from a re-checked grant, relative to the same dialed path,
	/// so a grant that drops its `root` alias resolves back to what was dialed.
	pub(crate) fn recheck(&self, grant: &Grant) -> Result<Self, Error> {
		Self::new(&self.path, grant)
	}

	/// Whether `other` still covers everything this scopes: the same root, mounts, and
	/// hidden exclusions, and every path still held under each verb.
	pub(crate) fn covered_by(&self, other: &Self) -> bool {
		self.root == other.root
			&& self.mounts == other.mounts
			&& self.exclude_hidden == other.exclude_hidden
			&& other.subscribe.path.covers(&self.subscribe.path)
			&& other.publish.path.covers(&self.publish.path)
			&& other.dial.covers(&self.dial)
			&& other.accept.covers(&self.accept)
			&& other.push.covers(&self.push)
			&& other.listen.covers(&self.listen)
	}

	/// Drop what `serves` does not allow, under every verb.
	fn restrict(&mut self, serves: &moq_net::auth::Grant) {
		self.publish.path = self.publish.path.intersect(&serves.publish);
		self.subscribe.path = self.subscribe.path.intersect(&serves.subscribe);
		self.dial = self.dial.intersect(&serves.dial);
		self.accept = self.accept.intersect(&serves.accept);
		self.push = self.push.intersect(&serves.push);
		self.listen = self.listen.intersect(&serves.listen);
	}

	/// What a session is authorized for under this scope.
	pub(crate) fn wire(&self) -> moq_net::auth::Grant {
		moq_net::auth::Grant::default()
			.with_publish(self.publish.path.clone())
			.with_subscribe(self.subscribe.path.clone())
			.with_dial(self.dial.clone())
			.with_accept(self.accept.clone())
			.with_push(self.push.clone())
			.with_listen(self.listen.clone())
	}

	/// Hold a stats level for each of `prefixes`, relative to `root` and read by a session
	/// under this scope, wherever its mounts place it: whoever may read a path may read its
	/// stats, which exist only while a level is held.
	pub(crate) fn levels<'a>(
		&self,
		stats: &moq_net::stats::Session,
		prefixes: impl IntoIterator<Item = &'a moq_net::Prefix>,
	) -> Vec<moq_net::stats::Level> {
		let level = |prefix: &moq_net::Prefix| {
			let prefix = Path::new(prefix.as_str()).ok()?;
			let mounted = (self.mounts.iter()).find_map(|(at, target)| Some((target, prefix.strip_prefix(at)?)));
			let (above, beneath) = mounted.unwrap_or((&self.root, prefix.clone()));
			// One too long to join is no path anyone can read.
			stats.level(above.join(&beneath).ok()?)
		};
		prefixes.into_iter().filter_map(level).collect()
	}

	/// Whether the session may dial or accept a tunnel anywhere.
	pub(crate) fn tunnels(&self) -> bool {
		!self.dial.is_empty() || !self.accept.is_empty()
	}

	/// Whether the session may push or listen for a track anywhere.
	pub(crate) fn pushes(&self) -> bool {
		!self.push.is_empty() || !self.listen.is_empty()
	}
}

/// What the relay enforces, so a grant needing anything newer is refused rather than ignored.
/// [`Pacer::supports`] still decides whether one connection can be held to a bitrate cap.
const CAPABILITIES: Capabilities = Capabilities::new()
	.with_root_rewrite(true)
	.with_mounts(true)
	.with_link(true)
	.with_rate(true)
	.with_hidden(true);

const TIER_LIMIT: &str = "stats tier limit reached, grant names a new tier";

/// The tier of a session's grant as its latest re-check left it, for readers that outlive a
/// borrow of the [`Lease`]. Unlike the session's stats context, it is kept with stats disabled.
#[derive(Clone)]
pub(crate) struct LiveTier(Arc<Mutex<Tier>>);

impl LiveTier {
	pub(crate) fn new(tier: Tier) -> Self {
		Self(Arc::new(Mutex::new(tier)))
	}

	pub(crate) fn get(&self) -> Tier {
		self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
	}

	fn retag(&self, stats: &moq_net::stats::Session, fresh: &Granted) -> Result<(), lease::Reason> {
		if !stats.try_retag_with_publisher(fresh.tier.clone(), &fresh.label, fresh.publisher.clone()) {
			return Err(TIER_LIMIT.into());
		}
		*self.0.lock().unwrap_or_else(PoisonError::into_inner) = fresh.tier.clone();
		Ok(())
	}
}

/// What admitted a session and keeps it admitted: the grant's lease and the
/// scope it was reduced to.
///
/// The lease is the decider's live word on the grant: the [`moq_auth::Client`]
/// behind an auth server, the embedder answering an [`Admission`], or nobody for
/// a fixed grant. [`ended`](Self::ended) resolves when that word no longer covers
/// the session; the holder then closes the session, and the lease with the reason.
pub struct Lease {
	watch: Watch,
	source: Option<Box<Source>>,
	consumer: lease::Consumer,
	token: Granted,
	/// The live session a re-check re-authorizes in place, once attached.
	session: Option<issue::Handle>,
	/// What the endpoint serves, when less than any grant may allow: `token` stays within it
	/// through every re-check.
	serves: Option<moq_net::auth::Grant>,
	/// When the grant runs out, enforced here whoever drives the lease: a fixed
	/// grant has no driver, and an auth server's may be mid-outage. Fixed on the ambient
	/// clock when the grant arrives, so re-polling [`ended`](Self::ended) never
	/// restarts the countdown.
	expires: Option<kio::clock::Instant>,
	/// The session's stats context, moved to a re-checked tier.
	pub(crate) stats: moq_net::stats::Session,
	/// What the grant lets the session read, held in `stats` unless `watch` holds each credential's.
	levels: Vec<moq_net::stats::Level>,
	/// The tier `stats` was last moved to.
	pub(crate) tier: LiveTier,
	/// What holds the connection to its grant's caps, or `None` on a transport that
	/// cannot, which refuses any capped grant.
	pacer: Option<Pacer>,
	/// The caps the connection holds.
	caps: Caps,
	/// Each live credential's metadata, for [`metadata`](Self::metadata).
	metadata: metadata::Live,
}

/// What [`Lease::outcome`] watches.
enum Watch {
	/// The connection lease alone, as for a session without in-band credentials.
	Lease,
	/// The connection lease asked its session to reconnect, so nothing is left to end
	/// it but the drain.
	Drained,
	/// Every credential the session holds, once it answers AUTH requests itself. Boxed
	/// so a lease without in-band credentials does not reserve its room.
	Refresh(Box<refresh::Refresh>),
}

struct Source {
	auth: Auth,
	request: Request,
}

impl Lease {
	/// Hold `consumer` for a session that dialed `path`, reducing its grant to
	/// what the origin scopes by.
	///
	/// Fails on a grant [`Grant::validate`] refuses, or whose paths are too long; see
	/// [`Granted::new`]. Fails too if the grant caps a bitrate, which nothing here enforces.
	pub fn new(path: &str, consumer: lease::Consumer) -> Result<Self, Error> {
		let grant = consumer.grant();
		grant.validate()?;
		Self::from_grant(path, &grant, consumer, None)
	}

	/// Hold a gateway session's grant and apply its caps to the supplied `limits`.
	///
	/// Each limit must be shared with the transport enforcing that direction. A cap
	/// with no enforcer refuses admission or ends the lease on revalidation.
	pub fn gateway(path: &str, consumer: lease::Consumer, limits: Limits) -> Result<Self, Error> {
		let grant = consumer.grant();
		grant.validate()?;
		Self::from_grant(path, &grant, consumer, Some(Pacer::Gateway(limits)))
	}

	/// Hold `consumer` with its token built from `grant`, a snapshot of it. A later
	/// update still reaches [`Self::ended`] as a change, which re-checks it.
	///
	/// A capped grant needs `pacer` to hold the connection to it, and is refused without.
	fn from_grant(path: &str, grant: &Grant, consumer: lease::Consumer, pacer: Option<Pacer>) -> Result<Self, Error> {
		CAPABILITIES
			.validate(grant)
			.map_err(|denied| Error::Forbidden(denied.message().to_string()))?;
		let caps = Caps::of(grant);
		if !Pacer::supports(pacer.as_ref(), caps) {
			return Err(Error::Unenforced {
				label: grant.label.clone(),
				tier: grant.tier.clone(),
				reason: caps::UNENFORCED.into(),
			});
		}
		let token = Granted::new(path, grant)?;
		if let Some(pacer @ Pacer::Gateway(_)) = &pacer {
			pacer.pace(caps);
		}
		let metadata = metadata::Live::default();
		metadata.set([(
			0,
			Held::new(&grant.dial, &grant.push, &Arc::new(grant.metadata.clone())),
		)]);
		Ok(Self {
			watch: Watch::Lease,
			source: None,
			tier: LiveTier::new(token.tier.clone()),
			token,
			metadata,
			expires: grant.deadline(),
			consumer,
			session: None,
			serves: None,
			stats: Default::default(),
			levels: Vec::new(),
			pacer,
			caps,
		})
	}

	/// Take AUTH decisions before the protocol driver chooses its default acceptor.
	pub(crate) fn preparing(
		mut self,
		handle: impl Into<issue::Handle>,
		requests: impl Into<issue::Requests>,
		role: Option<moq_net::setup::Role>,
	) -> Result<Self, moq_net::Error> {
		let refresh = refresh::Refresh::new(&mut self, handle.into(), requests.into(), role)?;
		self.watch = Watch::Refresh(Box::new(refresh));
		Ok(self)
	}

	/// Hold the scope to what `serves` allows, now and on every re-check, for an endpoint that
	/// serves less than the grant may allow. In-band credentials are not held to it.
	pub(crate) fn restrict(&mut self, serves: moq_net::auth::Grant) {
		self.token.restrict(&serves);
		self.levels = self.token.levels(&self.stats, &self.token.subscribe.path);
		self.serves = Some(serves);
	}

	/// Re-authorize the session of `handle` in place when a re-check changes what the grant
	/// allows, narrower or wider. Without it a narrower grant ends the lease.
	pub(crate) fn authorizing(mut self, handle: issue::Handle) -> Self {
		self.session = Some(handle);
		self
	}

	/// Attach the session's stats context, so a re-checked tier retags it live and
	/// [`supervise`](crate::supervise) hears the session start and stop publishing. Give the
	/// session's request the same one. While it lives, the lease also holds a
	/// [level](moq_net::stats::Session::level) for every prefix the grant lets the session read.
	pub fn with_stats(mut self, stats: moq_net::stats::Session) -> Self {
		self.levels = self.token.levels(&stats, &self.token.subscribe.path);
		self.stats = stats;
		self
	}

	/// The scope the session holds: what it was admitted under, with the patterns of
	/// the latest re-check that resized it.
	///
	/// Once the session answers in-band AUTH, `publish` and `subscribe` stay as admitted,
	/// since the session enforces each credential's itself. `dial`, `accept`, `push`, and `listen`
	/// are then the union of its live credentials'.
	pub fn granted(&self) -> &Granted {
		match &self.watch {
			Watch::Refresh(refresh) => refresh.granted(),
			Watch::Lease | Watch::Drained => &self.token,
		}
	}

	/// Whose metadata a tunnel this session dials, or a track it pushes, carries, as a handle that
	/// outlives this borrow.
	pub fn metadata(&self) -> Metadata {
		self.metadata.handle()
	}

	/// The caps the connection is held to: the union of its live credentials once
	/// [prepared](Self::preparing), which the connection applies before answering SETUP.
	pub(crate) fn caps(&self) -> Caps {
		match &self.watch {
			Watch::Refresh(refresh) => refresh.caps(),
			Watch::Lease | Watch::Drained => self.caps,
		}
	}

	/// Ask the decider to re-check every credential the session holds now, and each one it is
	/// still verifying once that is answered. A no-op on a fixed lease.
	pub fn revalidate(&self) {
		if let Watch::Refresh(refresh) = &self.watch {
			refresh.revalidate();
		} else {
			self.consumer.revalidate();
		}
	}

	/// Tell the decider whether the session publishes now, asking it to re-check every
	/// credential the session holds, and each one it is still verifying once that is answered.
	/// A no-op on a fixed lease.
	pub(crate) fn set_publishing(&mut self, publishing: bool) {
		if let Watch::Refresh(refresh) = &mut self.watch {
			refresh.set_publishing(publishing);
		} else {
			self.consumer.set_publishing(publishing);
		}
	}

	/// Wait for the lease to stop covering the session: the grant expired, was
	/// revoked, or was re-checked into one that no longer covers the token.
	///
	/// A grant with the same root and mounts re-authorizes an attached session for its
	/// patterns, narrower or wider, and keeps going; the origin handles the session was
	/// admitted with still bound it, so it never reaches past them. Without an attached
	/// session a narrower grant ends the lease and a wider one changes nothing.
	/// A changed root or mounts ends it, and so does a changed `link`,
	/// since the routes it already announced would be misreported as entering here or
	/// from a peer, or offered to the wrong links. A changed tier moves the session's
	/// [stats](Self::with_stats) to the new tier. If the registry's tier limit
	/// prevents that move, the whole session ends, even with other credentials.
	///
	/// Once the relay answers the session's AUTH requests itself, each of
	/// these ends only that credential's grant; the lease ends when no credential remains.
	/// The exception is the connection lease, or the last credential left, revoked with
	/// [`lease::Reason::Reconnect`]: it ends the lease at once, with that reason, while
	/// attachments are still live, and [`supervise`](crate::supervise) drains the session
	/// rather than closing it. Polled again during that drain, it watches only the other
	/// credentials, so their revocations and expiries still apply; with none, it never resolves.
	pub async fn ended(&mut self) -> lease::Reason {
		self.outcome().await.reason()
	}

	/// Waits for the lease to stop covering the session, as [`ended`](Self::ended)
	/// does, and says whether the session drains for a reconnect or closes.
	pub(crate) async fn outcome(&mut self) -> Ended {
		match &mut self.watch {
			Watch::Refresh(refresh) => return refresh.ended().await,
			// The connection lease keeps its grant for the drain once it asks for a reconnect.
			Watch::Drained => return std::future::pending().await,
			Watch::Lease => {}
		}
		// A gateway's only credential is the connection lease.
		match self.gateway_ended().await {
			lease::Reason::Reconnect => {
				self.watch = Watch::Drained;
				Ended::Drain
			}
			reason => {
				self.metadata.set([]);
				Ended::Close(Verdict::of(reason, &self.consumer))
			}
		}
	}

	/// [`ended`](Self::ended) for a lease without in-band credentials.
	async fn gateway_ended(&mut self) -> lease::Reason {
		loop {
			let expire = async {
				match self.expires {
					Some(at) => kio::clock::sleep_until(at).await,
					None => std::future::pending().await,
				}
			};
			tokio::select! {
				// A queued renewal cannot revive a grant whose deadline has passed.
				biased;
				() = expire => return lease::Reason::Expired,
				changed = self.consumer.changed() => match changed {
					Ok(grant) => {
						if let Err(reason) = still_valid(&grant) {
							return reason;
						}
						let mut fresh = match self.token.recheck(&grant) {
							Ok(fresh) => fresh,
							Err(err) => return err.to_string().into(),
						};
						if let Some(serves) = &self.serves {
							fresh.restrict(serves);
						}
						if fresh.root != self.token.root {
							return lease::Reason::Narrowed;
						}
						if fresh.mounts != self.token.mounts {
							return "mounts changed".into();
						}
						// A session's routes are filed under the exclusions it had.
						if fresh.exclude_hidden != self.token.exclude_hidden {
							return "hidden exclusions changed".into();
						}
						// Routes the session already announced were recorded as
						// entering here or from a peer; a flip would misreport them.
						if fresh.link != self.token.link {
							return "link changed".into();
						}
						let caps = Caps::of(&grant);
						if caps != self.caps && !Pacer::supports(self.pacer.as_ref(), caps) {
							return caps::UNENFORCED.into();
						}
						if self.session.is_none() && !self.token.covered_by(&fresh) {
							return lease::Reason::Narrowed;
						}
						// Check the tier before changing caps or authorizing new paths.
						if fresh.tier != self.token.tier
							|| fresh.label != self.token.label
							|| fresh.publisher != self.token.publisher
						{
							if let Err(reason) = self.tier.retag(&self.stats, &fresh) {
								return reason;
							}
							tracing::info!(
								tier = %fresh.tier,
								label = %fresh.label,
								publisher = ?fresh.publisher,
								"stats tier, label, or publisher changed"
							);
							self.token.tier = fresh.tier.clone();
							self.token.label = fresh.label.clone();
							self.token.publisher = fresh.publisher.clone();
						}
						if caps != self.caps {
							tracing::info!(%caps, "bitrate caps changed");
							if let Some(pacer) = &self.pacer {
								pacer.pace(caps);
							}
							self.caps = caps;
						}
						(self.token.publish.rate, self.token.subscribe.rate) = (fresh.publish.rate, fresh.subscribe.rate);
						if let Some(session) = &self.session
							&& (fresh.publish.path != self.token.publish.path
								|| fresh.subscribe.path != self.token.subscribe.path
								|| fresh.dial != self.token.dial
								|| fresh.accept != self.token.accept
								|| fresh.push != self.token.push
								|| fresh.listen != self.token.listen)
						{
							tracing::info!(
								publish = %join(&fresh.publish.path),
								subscribe = %join(&fresh.subscribe.path),
								dial = %join(&fresh.dial),
								accept = %join(&fresh.accept),
								push = %join(&fresh.push),
								listen = %join(&fresh.listen),
								"grant changed; re-authorizing the session",
							);
							session.authorize(&fresh.wire());
							self.token.publish.path = fresh.publish.path;
							// Hold the new before releasing the old, so a view both name lives on.
							self.levels = self.token.levels(&self.stats, &fresh.subscribe.path);
							self.token.subscribe.path = fresh.subscribe.path;
							self.token.dial = fresh.dial;
							self.token.accept = fresh.accept;
							self.token.push = fresh.push;
							self.token.listen = fresh.listen;
						}
						self.expires = grant.deadline();
						let held = Held::new(&self.token.dial, &self.token.push, &Arc::new(grant.metadata));
						self.metadata.set([(0, held)]);
					},
					Err(reason) => return reason,
				},
			}
		}
	}

	/// Resolve once the lease has ended and the decider heard; see
	/// [`moq_auth::lease::Consumer::reported`]. Take it before [`close`](Self::close).
	pub(crate) fn reported(&self) -> impl Future<Output = ()> + Send + 'static {
		self.consumer.reported()
	}

	/// End the lease with the session's close classification and the totals it
	/// moved, and learn what ended the session: that, or for a gateway the
	/// decider's reason if it revoked first. Dropping the consumer reports zero bytes.
	pub fn close(self, reason: impl Into<lease::Reason>, bytes: Bytes) -> lease::Reason {
		self.conclude(reason.into().into(), bytes)
	}

	/// [`Close`](Self::close) with `verdict`, so a forbidding refusal's detail reaches
	/// the connection's `end` even when the credential it forbade was not the first.
	pub(crate) fn conclude(mut self, verdict: Verdict, bytes: Bytes) -> lease::Reason {
		use futures_util::FutureExt;

		let Verdict { mut reason, mut detail } = verdict;
		// A gateway has one credential, so its revocation caused the transfer to
		// end. A refreshed session instead reports the result of its whole union,
		// which may have ended before the supervisor saw it: its first credential
		// may have ended with a reason a replacement outlived.
		match &mut self.watch {
			Watch::Lease | Watch::Drained => {
				// The lease's own end carries its own detail.
				if let std::task::Poll::Ready(ended) = self.consumer.poll_closed(&kio::Waiter::noop()) {
					return self.consumer.close(ended, bytes);
				}
				Verdict::close(self.consumer, reason, detail, bytes)
			}
			Watch::Refresh(refresh) => {
				// The session has closed by now, withdrawing every grant it was issued.
				// That is the effect of `reason`, not a verdict that overrides it.
				if let Some(ended) = refresh.ended().now_or_never().map(Ended::verdict)
					&& ended.reason != lease::Reason::Dropped
				{
					(reason, detail) = (ended.reason, ended.detail);
				}
				Verdict::close(self.consumer, reason.clone(), detail, bytes);
				reason
			}
		}
	}
}

/// How a lease stopped covering its session.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ended {
	/// The connection lease, or the session's last credential, was revoked with
	/// [`lease::Reason::Reconnect`]: the session drains as a shutdown would, keeping
	/// that credential's grant until it leaves or the drain deadline closes it. Every
	/// other in-band credential stays enforced, withdrawn when it ends.
	Drain,
	/// The lease ended with this verdict and the session closes with it.
	Close(Verdict),
}

impl Ended {
	/// Returns the reason the lease reports, [`lease::Reason::Reconnect`] for a drain.
	pub(crate) fn reason(self) -> lease::Reason {
		self.verdict().reason
	}

	fn verdict(self) -> Verdict {
		match self {
			Self::Drain => lease::Reason::Reconnect.into(),
			Self::Close(verdict) => verdict,
		}
	}
}

/// Why a credential, or the session's last one, ended, including the detail
/// of the refusal that forbade it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Verdict {
	pub(crate) reason: lease::Reason,
	detail: Option<moq_auth::refusal::Detail>,
}

impl From<lease::Reason> for Verdict {
	fn from(reason: lease::Reason) -> Self {
		Self { reason, detail: None }
	}
}

impl Verdict {
	/// The verdict of `consumer`, a credential's lease that ended with `reason`.
	fn of(reason: lease::Reason, consumer: &lease::Consumer) -> Self {
		let detail = match reason {
			lease::Reason::Forbidden => consumer.detail(),
			_ => None,
		};
		Self { reason, detail }
	}

	/// The code an in-band credential that ended this way is revoked or answered with.
	pub(crate) fn code(&self) -> moq_net::SessionError {
		match self.reason {
			lease::Reason::Expired => moq_net::SessionError::Expired,
			_ => moq_net::SessionError::Unauthorized,
		}
	}

	/// The failure the session closes with; see [`error`].
	pub(crate) fn error(&self) -> moq_net::Error {
		error(&self.reason)
	}

	/// End `consumer` with `reason`, reporting `detail` on a forbidden end.
	fn close(
		consumer: lease::Consumer,
		reason: lease::Reason,
		detail: Option<moq_auth::refusal::Detail>,
		bytes: Bytes,
	) -> lease::Reason {
		match reason {
			lease::Reason::Forbidden => consumer.forbid(detail, bytes),
			reason => consumer.close(reason, bytes),
		}
	}
}

/// Prefixes as one comma-separated line of quoted strings for logs, so the empty
/// prefix, which covers everything, still shows.
fn join(prefixes: &Prefixes) -> String {
	prefixes
		.iter()
		.map(|prefix| format!("{:?}", prefix.as_str()))
		.collect::<Vec<_>>()
		.join(",")
}

/// Expiry and graceful shutdown have distinct session errors. Other lease ends deny access.
pub(crate) fn error(reason: &lease::Reason) -> moq_net::Error {
	match reason {
		lease::Reason::Expired => moq_net::Error::Expired,
		lease::Reason::Shutdown | lease::Reason::Reconnect => moq_net::Error::GoingAway,
		_ => moq_net::Error::Stream(moq_net::StreamError::Unauthorized),
	}
}

/// Run gateway work while its admission lease still covers the session.
///
/// Work is dropped when the lease expires, narrows, or is revoked. A completed
/// work future ends the lease with zero byte totals. A gateway that tracks
/// transport totals can use [`Lease::ended`] and [`Lease::close`] directly.
#[cfg(test)]
pub(crate) async fn hold<T>(mut lease: Lease, work: impl std::future::Future<Output = T>) -> Result<T, lease::Reason> {
	tokio::select! {
		biased;
		reason = lease.ended() => {
			lease.close(reason.clone(), Bytes::default());
			Err(reason)
		},
		result = work => {
			lease.close("done", Bytes::default());
			Ok(result)
		},
	}
}

/// Who answers an [`Admission`].
///
/// Each admission is decided where it is submitted: nothing long-lived sits between
/// a session and its answer, so a panic deciding one costs only that session.
#[derive(Clone)]
enum Decider {
	/// The embedding process, through [`Admissions`].
	Embedded(Arc<Submitter>),
	Server {
		client: moq_auth::Client,
		/// Set when the URL names the address the packaged auth server listens on.
		packaged: Option<Arc<packaged::Server>>,
	},
	/// The public rules, as a token with an empty root.
	Public(Arc<moq_auth::Claims>),
	Refuse,
}

impl Decider {
	fn decide(&self, request: Request, connection: Option<lease::Consumer>) -> Result<Answer, Error> {
		match self {
			Self::Embedded(admissions) => {
				let (reply, answer) = oneshot::channel();
				let waiting = Arc::new(AtomicBool::new(true));
				admissions.0.push(Admission {
					request,
					connection,
					reply,
					waiting: waiting.clone(),
				})?;
				let abandon = Abandon {
					queue: admissions.0.clone(),
					waiting,
				};
				Ok(Box::pin(async move {
					let _abandon = abandon;
					answer
						.await
						.map_err(|_| Error::Unavailable("the admission went unanswered".into()))?
				}))
			}
			Self::Server { client, packaged } => {
				let client = client.clone();
				let packaged = packaged.clone();
				// The waiter owns the request, so dropping its answer cancels the HTTP
				// exchange and a panic unwinds only the session being admitted.
				Ok(Box::pin(async move {
					let answered = match connection {
						Some(connection) => {
							// An attachment always carries the token it attaches.
							let token = request.token.ok_or(Error::Refused(Default::default()))?;
							client.attach(&connection, token).await
						}
						None => client.connect(request).await,
					}
					.map_err(Error::from);
					if let (Err(Error::Unavailable(_)), Some(packaged)) = (&answered, packaged) {
						packaged.hint().await;
					}
					answered
				}))
			}
			// Nothing here can verify a token, so one is refused rather than ignored:
			// its holder expects it to count, and the public grant is not what it says.
			Self::Public(_) if request.token.is_some() => {
				tracing::debug!(path = ?request.path, "a token was presented to public rules");
				Ok(Box::pin(std::future::ready(Err(Error::Refused(Default::default())))))
			}
			Self::Public(rules) => {
				let result = match rules.authorize(&request.path) {
					Ok(access) => Ok(lease::Consumer::fixed(Grant::new(access.publish, access.subscribe))),
					// A path the rules don't reach is a refusal, never an outage a
					// client would retry.
					Err(err) => {
						tracing::debug!(path = ?request.path, ?err, "public rules refused");
						Err(Error::Refused(Default::default()))
					}
				};
				Ok(Box::pin(std::future::ready(result)))
			}
			Self::Refuse => Ok(Box::pin(std::future::ready(Err(Error::Refused(Default::default()))))),
		}
	}
}

/// Admits sessions through one admission decider.
#[derive(Clone)]
pub struct Auth {
	decider: Decider,
	node: Arc<str>,
	/// Whether the decider can verify a token presented in band; public rules cannot.
	in_band: bool,
	/// How many in-band tokens one session may have the decider verifying at once.
	#[cfg(test)]
	verifications: usize,
}

impl Auth {
	/// An `Auth` the embedding process answers for: every session is queued on the
	/// returned [`Admissions`] and waits for its [`Admission`] to be granted or
	/// refused. Dropping the `Admissions` fails every later session as unavailable.
	pub fn embedded(node: impl Into<String>) -> (Self, Admissions) {
		let queue = Arc::new(Queue {
			queued: Mutex::new(Queued {
				pending: VecDeque::new(),
				abandoned: 0,
				closed: false,
				dropped: false,
			}),
			ready: Notify::new(),
		});
		let submitter = Arc::new(Submitter(queue.clone()));
		(Self::new(node, Decider::Embedded(submitter)), Admissions(queue))
	}

	fn new(node: impl Into<String>, decider: Decider) -> Self {
		Self {
			in_band: !matches!(decider, Decider::Public(_)),
			decider,
			node: Arc::from(node.into()),
			#[cfg(test)]
			verifications: VERIFICATIONS,
		}
	}

	#[cfg(test)]
	pub(crate) fn with_verifications(mut self, verifications: usize) -> Self {
		assert!(verifications > 0);
		self.verifications = verifications;
		self
	}

	/// How many credentials one session, or one HTTP/2 connection, may have the decider verifying at once.
	pub(crate) fn verifications(&self) -> usize {
		#[cfg(test)]
		return self.verifications;
		#[cfg(not(test))]
		VERIFICATIONS
	}

	/// An `Auth` that refuses every session a server or a public grant would have
	/// decided, admitting only what the relay decides for itself (a LAN peer).
	pub fn refuse(node: impl Into<String>) -> Self {
		Self::new(node, Decider::Refuse)
	}

	/// The name this relay puts in every request.
	pub fn node(&self) -> &str {
		&self.node
	}

	/// A fresh `connect` request for this relay, before the transport's facts are filled in.
	///
	/// An embedder that accepts sessions on a transport of its own passes
	/// [`moq_auth::Transport::Embedded`] and sets [`identity`](Request::identity) to the
	/// peer that transport's handshake verified, which [`admit`](Self::admit) hands to
	/// the decider unchanged.
	pub fn request(&self, transport: moq_auth::Transport, path: impl Into<String>) -> Request {
		let mut request = Request::new(self.node.as_ref(), transport, path);
		request.relay = Some(RELAY.to_string());
		request
	}

	/// Admit a session: the lease it holds, carrying the scope the origin applies.
	///
	/// Waits on the decider for as long as the caller does. The caller owns the
	/// deadline: a listener bounds it with the connection's handshake deadline
	/// ([`moq_tokio::server::Request::expired`]), and dropping the future withdraws
	/// the admission from the decider.
	///
	/// A path naming a `.` or `..` segment is refused before the decider sees it. A
	/// URL transport resolves those away, but an in-band SETUP Path arrives verbatim,
	/// and `/tenant-a/../tenant-b` would reach the decider spelled under `tenant-a`.
	///
	/// A client certificate whose chain the relay could not trace is refused too, before
	/// the decider could scope it as a bare leaf, and so is one whose chain has
	/// [ended](moq_auth::Peer::expires) since its handshake.
	///
	/// A grant that caps a bitrate is refused: nothing here holds the session to it.
	pub async fn admit(&self, request: Request) -> Result<Lease, Error> {
		self.admit_paced(request, None).await
	}

	/// Scope trace headers to this read and its lease, even on a shared HTTP connection.
	#[cfg(feature = "web")]
	pub(crate) async fn admit_http(&self, request: Request, headers: &http::HeaderMap) -> Result<Lease, Error> {
		let mut auth = self.clone();
		if let Decider::Server { client, .. } = &mut auth.decider {
			let mut parents = headers.get_all("traceparent").iter();
			let parent = parents.next().and_then(|value| value.to_str().ok());
			let parent = parent.filter(|_| parents.next().is_none());
			let mut state = String::new();
			for value in headers.get_all("tracestate").iter() {
				let Ok(value) = value.to_str() else {
					state.clear();
					break;
				};
				let separator = usize::from(!state.is_empty());
				if state.len() + separator + value.len() > 512 {
					state.clear();
					break;
				}
				if separator != 0 {
					state.push(',');
				}
				state.push_str(value);
			}
			let state = (!state.is_empty()).then_some(state.as_str());
			client.set_trace_context(parent.and_then(|parent| moq_auth::TraceContext::new(parent, state)));
		}
		auth.admit(request).await
	}

	/// [Admit](Self::admit) a session whose connection `pacer` holds to a capped grant.
	pub(crate) async fn admit_paced(&self, request: Request, pacer: Option<Pacer>) -> Result<Lease, Error> {
		if navigates(&request.path) {
			return Err(Error::Request(format!("path {:?} has a dot segment", request.path)));
		}
		if let Some(peer) = &request.tls {
			if peer.chain.is_empty() {
				return Err(Error::Request(
					"the client certificate chain could not be traced".into(),
				));
			}
			if peer.expires.is_some_and(|expires| expires <= kio::clock::wall()) {
				return Err(moq_auth::Error::GrantExpired.into());
			}
		}
		// Build the token from the grant the admission checked: re-reading it could
		// pick up an update that skipped the check.
		let (consumer, grant) = self.decide(request.clone()).await?;
		if !grant.metadata.is_empty() {
			tracing::debug!(id = %request.id, metadata = ?grant.metadata, "session admitted with metadata");
		}
		let mut lease = Lease::from_grant(&request.path, &grant, consumer, pacer)?;
		lease.source = self.in_band.then(|| {
			Box::new(Source {
				auth: self.clone(),
				request,
			})
		});
		Ok(lease)
	}

	async fn decide(&self, request: Request) -> Result<(lease::Consumer, Grant), Error> {
		let answer = self.submit(request, None)?;
		answered_with(answer.await)
	}

	/// Hand one admission to the decider, returning its pending answer.
	fn submit(&self, request: Request, connection: Option<lease::Consumer>) -> Result<Answer, Error> {
		self.decider.decide(request, connection)
	}

	/// Admit a session on a grant this relay decided for itself, bypassing the server,
	/// such as a LAN peer whose membership proof it minted.
	pub(crate) fn admit_fixed(&self, path: &str, grant: Grant) -> Lease {
		Lease::new(path, lease::Consumer::fixed(grant)).expect("the relay's own grant fits")
	}
}

/// Whether `path` has a segment URL resolution reads as `.` or `..`, percent-encoded or not.
fn navigates(path: &str) -> bool {
	path.split('/')
		.any(|segment| matches!(segment.to_ascii_lowercase().replace("%2e", ".").as_str(), "." | ".."))
}

/// A decider's pending answer to one [`Admission`].
type Answer = futures_util::future::BoxFuture<'static, Result<lease::Consumer, Error>>;

fn timed_out() -> Error {
	Error::Unavailable("the admission timed out".into())
}

/// Check a decider's answer against the contract every decider is held to: a
/// grant that admits nothing or asks for a re-check without a bound is a bug, not
/// a refusal. Returns the grant snapshot it checked.
fn answered_with(answered: Result<lease::Consumer, Error>) -> Result<(lease::Consumer, Grant), Error> {
	let consumer = answered?;
	let grant = consumer.grant();
	grant.validate()?;
	Ok((consumer, grant))
}

/// Hold a changed grant to the contract its first answer met: one that admits nothing
/// narrowed the session away, one already past its expiry ended it, and one the relay
/// cannot enforce is refused.
fn still_valid(grant: &Grant) -> Result<(), lease::Reason> {
	grant.validate().map_err(|err| match err {
		moq_auth::Error::UselessGrant => lease::Reason::Narrowed,
		moq_auth::Error::GrantExpired => lease::Reason::Expired,
		err => err.to_string().into(),
	})?;
	CAPABILITIES.validate(grant).map_err(|_| lease::Reason::Narrowed)
}

/// The sessions an embedded [`Auth`] is waiting to admit, in arrival order.
///
/// The transport has already accepted each one; it waits for its answer, so a
/// slow decider holds connects the way a slow auth server would. A connection's
/// admission has no bound of its own: whoever awaits [`Auth::admit`] owns the
/// deadline, which the relay's listeners set to their handshake deadline. An
/// [attached](Admission::attached) token is refused as unavailable after ten
/// seconds, but holds one of its session's verification slots until the decider
/// answers or drops it, even past that, and the session's later tokens wait for a
/// slot before they reach the decider.
/// Answer in place or hand each [`Admission`] to its own task; nothing here
/// serializes them.
///
/// An admission whose session stopped waiting is skipped, never handed out, and
/// the queue sweeps them out as waiters give up, so a slow or stalled decider holds
/// memory for the sessions still waiting rather than every one that gave up.
pub struct Admissions(Arc<Queue>);

impl Admissions {
	/// The next session to decide, or `None` once every clone of the [`Auth`] is gone.
	pub async fn next(&mut self) -> Option<Admission> {
		loop {
			// A push before this waits stores a permit, so it is never missed.
			let ready = self.0.ready.notified();
			{
				let mut queued = self.0.lock();
				while let Some(admission) = queued.pending.pop_front() {
					// A waiter that gave up already cleared the flag. Claiming the flag
					// here stops its drop from counting it as abandoned.
					if admission.waiting.swap(false, Ordering::AcqRel) {
						return Some(admission);
					}
				}
				if queued.closed {
					return None;
				}
			}
			ready.await;
		}
	}
}

impl Drop for Admissions {
	fn drop(&mut self) {
		// Fail every waiting session as unanswered, and every later one as unavailable.
		let pending = {
			let mut queued = self.0.lock();
			queued.dropped = true;
			std::mem::take(&mut queued.pending)
		};
		drop(pending);
	}
}

/// The admissions an embedded [`Auth`] has submitted and its [`Admissions`] has
/// yet to take.
struct Queue {
	queued: Mutex<Queued>,
	/// Wakes [`Admissions::next`] for a new admission or the last [`Auth`] dropping.
	ready: Notify,
}

struct Queued {
	pending: VecDeque<Admission>,
	/// Waiters that gave up since the last sweep: at least as many as the abandoned
	/// admissions left in `pending`.
	abandoned: usize,
	/// Every clone of the [`Auth`] is gone, so no admission arrives again.
	closed: bool,
	/// The [`Admissions`] is gone, so no admission is answered again.
	dropped: bool,
}

impl Queue {
	fn lock(&self) -> MutexGuard<'_, Queued> {
		self.queued.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Queue `admission`, failing when nothing will answer it.
	fn push(&self, admission: Admission) -> Result<(), Error> {
		{
			let mut queued = self.lock();
			if queued.dropped {
				return Err(Error::Unavailable("nobody is answering admissions".into()));
			}
			queued.pending.push_back(admission);
		}
		self.ready.notify_one();
		Ok(())
	}

	/// Count one waiter giving up, sweeping out the abandoned admissions once they
	/// may be half the queue.
	///
	/// Abandoned admissions so stay at most half the queue after each give-up,
	/// however large a past burst was and whether or not anything is pushed later.
	/// A sweep costs the queue's length, paid for by the give-ups counted before it.
	fn abandon(&self) {
		let abandoned = {
			let mut queued = self.lock();
			if queued.pending.is_empty() {
				return;
			}
			queued.abandoned += 1;
			if queued.abandoned < queued.pending.len().div_ceil(2) {
				return;
			}
			queued.abandoned = 0;
			let (waiting, abandoned): (VecDeque<_>, _) = std::mem::take(&mut queued.pending)
				.into_iter()
				.partition(|admission| admission.waiting.load(Ordering::Acquire));
			queued.pending = waiting;
			abandoned
		};
		// Dropped outside the lock, like every other admission the queue releases.
		drop(abandoned);
	}
}

/// Marks a queued admission abandoned once its waiter stops waiting.
///
/// The guard rides in the answer future, so dropping that future, even before its
/// first poll, reports the give-up without waiting on a later push.
struct Abandon {
	queue: Arc<Queue>,
	waiting: Arc<AtomicBool>,
}

impl Drop for Abandon {
	fn drop(&mut self) {
		// An admission already handed out is no longer the queue's to sweep.
		if self.waiting.swap(false, Ordering::AcqRel) {
			self.queue.abandon();
		}
	}
}

/// The handle every clone of an embedded [`Auth`] shares: the last one dropping
/// ends [`Admissions::next`].
struct Submitter(Arc<Queue>);

impl Drop for Submitter {
	fn drop(&mut self) {
		self.0.lock().closed = true;
		self.0.ready.notify_one();
	}
}

/// One session waiting to be admitted: what the relay knows, and the two answers.
///
/// Dropping it unanswered fails the session as unavailable.
pub struct Admission {
	/// The `connect` request the relay built: every fact the transport knows.
	pub request: Request,
	connection: Option<lease::Consumer>,
	reply: oneshot::Sender<Result<lease::Consumer, Error>>,
	/// Whether its waiter still wants it: cleared when handed out or abandoned.
	waiting: Arc<AtomicBool>,
}

#[cfg(test)]
impl Admission {
	/// Resolve once the relay stops waiting for this decision.
	pub(crate) async fn abandoned(&mut self) {
		self.reply.closed().await
	}
}

impl Admission {
	/// Whether this verifies another credential presented in band for the session
	/// already admitted as `request.id`, rather than admitting a new session.
	pub fn attached(&self) -> bool {
		self.connection.is_some()
	}

	/// Admit the session on `lease`: [`lease::Consumer::fixed`] for a grant that
	/// never changes, or the consumer of a [`lease::Producer`] the decider keeps to
	/// re-check, update, revoke, and learn when the session ends.
	pub fn grant(self, lease: lease::Consumer) {
		// The session may have given up waiting; nothing to tell it then.
		let _ = self.reply.send(Ok(lease));
	}

	/// Refuse the session, with the reason its transport reports.
	pub fn refuse(self, err: Error) {
		let _ = self.reply.send(Err(err));
	}
}

/// The `moq_auth::Request` for an accepted transport request: every fact the
/// transport knows, nothing parsed on the server's behalf.
pub fn request_for(auth: &Auth, request: &moq_tokio::server::Request) -> Request {
	let transport = transport(request.transport());
	// A URL-less transport reports its root as empty; the contract says what was dialed.
	let path = match request.path() {
		"" => "/".to_string(),
		path => path.to_string(),
	};
	let mut out = auth.request(transport, path);
	out.query = request.query().map(str::to_owned);
	out.token = request
		.token()
		.map(|token| moq_auth::Token::new(token.kind, token.value.clone()));
	let link = request.link();
	out.remote = link.remote;
	out.local = link.local;
	// Only the SNI: a WebTransport CONNECT authority or WebSocket `Host` is client-chosen
	// without having selected a certificate, so a session without SNI reports none.
	out.server_name = link.server_name.clone();
	out.host = request.authority().map(str::to_owned);
	out.alpn = link.alpn.clone();
	out.role = request.role().and_then(role);
	out.implementation = request.peer_implementation().map(str::to_owned);
	out.tls = request.peer_identity().as_ref().and_then(peer);
	out
}

/// Build an auth request for a link, from the target and credential its SETUP carried. It
/// declares no role.
pub(crate) fn request_for_link(
	auth: &Auth,
	transport: moq_auth::Transport,
	target: &str,
	peer: &kixel_net::link::Peer,
) -> Request {
	let (path, query) = match target.split_once('?') {
		Some((path, query)) => (path, Some(query)),
		None => (target, None),
	};
	let path = match path {
		"" => "/",
		path => path,
	};
	let mut out = auth.request(transport, path);
	out.query = query.map(str::to_owned);
	// The auth server reads its bytes as it does a MoQ session's token.
	out.token = (peer.credential.as_ref())
		.map(|credential| moq_auth::Token::new(moq_auth::Token::OUT_OF_BAND, credential.as_bytes().to_vec()));
	out.implementation = peer.implementation.clone();
	out
}

/// Build an auth request from the path, credential, role, and implementation carried in SETUP.
pub(crate) fn request_for_setup(
	auth: &Auth,
	setup: &moq_net::server::Handshake,
	transport: moq_auth::Transport,
) -> Request {
	let (path, query) = match setup.path().split_once('?') {
		Some((path, query)) => (path, Some(query.to_string())),
		None => (setup.path(), None),
	};
	let mut request = auth.request(transport, if path.is_empty() { "/" } else { path });
	request.query = query;
	request.token = setup
		.token()
		.map(|token| moq_auth::Token::new(token.kind, token.value.clone()));
	request.role = setup.role().and_then(role);
	request.implementation = setup.peer_implementation().map(str::to_owned);
	request
}

/// The auth transport for a session's transport.
pub(crate) fn transport(transport: moq_tokio::Transport) -> moq_auth::Transport {
	match transport {
		moq_tokio::Transport::Quic => moq_auth::Transport::Quic,
		moq_tokio::Transport::WebTransport => moq_auth::Transport::WebTransport,
		moq_tokio::Transport::WebSocket => moq_auth::Transport::WebSocket,
		moq_tokio::Transport::Tcp => moq_auth::Transport::Tcp,
		moq_tokio::Transport::Tls => moq_auth::Transport::Tls,
		moq_tokio::Transport::Unix => moq_auth::Transport::Unix,
		// A transport added to moq-tokio before this mapping learns it still reaches
		// the decider, named as one it does not recognize.
		_ => moq_auth::Transport::Unknown,
	}
}

/// The auth role for a session role, `None` for one `moq-auth` cannot name yet.
pub(crate) fn role(role: moq_net::setup::Role) -> Option<moq_auth::Role> {
	match role {
		moq_net::setup::Role::Publisher => Some(moq_auth::Role::Publisher),
		moq_net::setup::Role::Subscriber => Some(moq_auth::Role::Subscriber),
		_ => None,
	}
}

/// The certificate facts for a verified peer, or `None` when the chain does not parse.
///
/// Reads the verdict the identity was built with at the handshake, so every admission on
/// one connection reports the same chain and end. A chain that could not be traced reports
/// an empty [`chain`](moq_auth::Peer::chain), which [`Auth::admit`] refuses.
pub(crate) fn peer(identity: &moq_tokio::tls::PeerIdentity) -> Option<moq_auth::Peer> {
	let fingerprint = identity.fingerprint()?;
	let chain = identity
		.lineage()
		.inspect_err(|err| tracing::debug!(%err, %fingerprint, "client certificate lineage"))
		.unwrap_or_default();
	Some({
		let mut peer = moq_auth::Peer::new(identity.name().unwrap_or_else(|| fingerprint.clone()), fingerprint);
		peer.chain = chain;
		peer.expires = identity.expiry();
		peer.serial = identity.serial();
		peer.issuer = identity.issuer().unwrap_or_default();
		peer
	})
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod admission_tests;
