//! How a session is admitted: through an auth server behind `--auth-url`, with the
//! static grant `--auth-public` names for anonymous sessions, or by the embedding
//! process answering [`Admissions`]. Nothing else admits anyone; a verified client
//! certificate is reported to whoever decides as a fact.

mod caps;
mod issue;
mod metadata;
mod refresh;

pub use caps::Limits;
pub(crate) use caps::{Caps, Pacer};
pub(crate) use issue::{Handle, Requests, code, refusal};
pub use metadata::Metadata;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::http;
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
#[derive(usage_rs::Args, Clone, Default, Serialize, Deserialize)]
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
				Decider::Server(moq_auth::Client::new(url.clone(), Some(tls))?)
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
	/// The tier this session's stats record under.
	pub tier: Tier,
	/// The path this session's stats record under, empty when the grant names none.
	pub label: Path,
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
			tier: crate::configured_tier(grant.tier.clone()).map_err(invalid)?,
			label: Path::new(grant.label.as_deref().unwrap_or_default()).map_err(invalid)?,
			link: grant.link,
		})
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
	}

	/// Drop what `serves` does not allow, under every verb.
	fn restrict(&mut self, serves: &moq_net::auth::Grant) {
		self.publish.path = self.publish.path.intersect(&serves.publish);
		self.subscribe.path = self.subscribe.path.intersect(&serves.subscribe);
		self.dial = self.dial.intersect(&serves.dial);
		self.accept = self.accept.intersect(&serves.accept);
	}

	/// What a session is authorized for under this scope.
	pub(crate) fn wire(&self) -> moq_net::auth::Grant {
		moq_net::auth::Grant::default()
			.with_publish(self.publish.path.clone())
			.with_subscribe(self.subscribe.path.clone())
			.with_dial(self.dial.clone())
			.with_accept(self.accept.clone())
	}

	/// Whether the session may dial or accept a tunnel anywhere.
	pub(crate) fn tunnels(&self) -> bool {
		!self.dial.is_empty() || !self.accept.is_empty()
	}
}

/// The tier of a session's grant as its latest re-check left it, for readers that outlive a
/// borrow of the [`Lease`]. Unlike the session's stats context, it is kept with stats disabled.
#[derive(Clone)]
pub(crate) struct LiveTier(Arc<Mutex<Tier>>);

impl LiveTier {
	fn new(tier: Tier) -> Self {
		Self(Arc::new(Mutex::new(tier)))
	}

	pub(crate) fn get(&self) -> Tier {
		self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
	}

	fn set(&self, tier: Tier) {
		*self.0.lock().unwrap_or_else(PoisonError::into_inner) = tier;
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
		metadata.set([(0, &grant.dial, &Arc::new(grant.metadata.clone()))]);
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
		self.serves = Some(serves);
	}

	/// Re-authorize the session of `handle` in place when a re-check changes what the grant
	/// allows, narrower or wider. Without it a narrower grant ends the lease.
	pub(crate) fn authorizing(mut self, handle: issue::Handle) -> Self {
		self.session = Some(handle);
		self
	}

	/// Attach the session's stats context, so a re-checked tier retags it live.
	pub fn with_stats(mut self, stats: moq_net::stats::Session) -> Self {
		self.stats = stats;
		self
	}

	/// The scope the session holds: what it was admitted under, with the patterns of
	/// the latest re-check that resized it.
	///
	/// Once the session answers in-band AUTH, `publish` and `subscribe` stay as admitted,
	/// since the session enforces each credential's itself. `dial` and `accept` are then the
	/// union of its live credentials'.
	pub fn granted(&self) -> &Granted {
		match &self.watch {
			Watch::Refresh(refresh) => refresh.granted(),
			Watch::Lease | Watch::Drained => &self.token,
		}
	}

	/// Whose metadata a tunnel this session dials carries, as a handle that outlives this borrow.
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

	/// Wait for the lease to stop covering the session: the grant expired, was
	/// revoked, or was re-checked into one that no longer covers the token.
	///
	/// A grant with the same root and mounts re-authorizes an attached session for its
	/// patterns, narrower or wider, and keeps going; the origin handles the session was
	/// admitted with still bound it, so it never reaches past them. Without an attached
	/// session a narrower grant ends the lease and a wider one changes nothing.
	/// A changed root or mounts ends it, and so does a changed `link`,
	/// since the routes it already announced would be misreported as entering here or
	/// from a peer, or offered to the wrong links. A changed tier keeps the session and
	/// moves its [stats](Self::with_stats) to the new tier.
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
						if caps != self.caps {
							if !Pacer::supports(self.pacer.as_ref(), caps) {
								return caps::UNENFORCED.into();
							}
							tracing::info!(%caps, "bitrate caps changed");
							if let Some(pacer) = &self.pacer {
								pacer.pace(caps);
							}
							self.caps = caps;
						}
						(self.token.publish.rate, self.token.subscribe.rate) = (fresh.publish.rate, fresh.subscribe.rate);
						if fresh.publish.path != self.token.publish.path
							|| fresh.subscribe.path != self.token.subscribe.path
							|| fresh.dial != self.token.dial
							|| fresh.accept != self.token.accept
						{
							match &self.session {
								Some(session) => {
									tracing::info!(
										publish = %join(&fresh.publish.path),
										subscribe = %join(&fresh.subscribe.path),
										dial = %join(&fresh.dial),
										accept = %join(&fresh.accept),
										"grant changed; re-authorizing the session",
									);
									session.authorize(&fresh.wire());
									self.token.publish.path = fresh.publish.path;
									self.token.subscribe.path = fresh.subscribe.path;
									self.token.dial = fresh.dial;
									self.token.accept = fresh.accept;
								}
								None if !self.token.covered_by(&fresh) => return lease::Reason::Narrowed,
								None => {}
							}
						}
						if fresh.tier != self.token.tier || fresh.label != self.token.label {
							tracing::info!(tier = %fresh.tier, label = %fresh.label, "stats tier or label changed");
							self.stats.retag(fresh.tier.clone(), &fresh.label);
							self.tier.set(fresh.tier.clone());
							self.token.tier = fresh.tier;
							self.token.label = fresh.label;
						}
						self.expires = grant.deadline();
						self.metadata.set([(0, &self.token.dial, &Arc::new(grant.metadata))]);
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
		use futures::FutureExt;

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
	Server(moq_auth::Client),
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
			Self::Server(client) => {
				let client = client.clone();
				// The waiter owns the request, so dropping its answer cancels the HTTP
				// exchange and a panic unwinds only the session being admitted.
				Ok(Box::pin(async move {
					Ok(match connection {
						Some(connection) => {
							// An attachment always carries the token it attaches.
							let token = request.token.ok_or(Error::Refused(Default::default()))?;
							client.attach(&connection, token).await?
						}
						None => client.connect(request).await?,
					})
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
	pub(crate) async fn admit_http(&self, request: Request, headers: &http::HeaderMap) -> Result<Lease, Error> {
		let mut auth = self.clone();
		if let Decider::Server(client) = &mut auth.decider {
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
type Answer = futures::future::BoxFuture<'static, Result<lease::Consumer, Error>>;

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
/// narrowed the session away, and one already past its expiry ended it.
fn still_valid(grant: &Grant) -> Result<(), lease::Reason> {
	grant.validate().map_err(|err| match err {
		moq_auth::Error::UselessGrant => lease::Reason::Narrowed,
		moq_auth::Error::GrantExpired => lease::Reason::Expired,
		err => err.to_string().into(),
	})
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
mod tests {
	use super::*;

	#[test]
	fn a_server_answer_can_be_created_and_dropped_without_a_runtime() {
		let client = moq_auth::Client::new("http://127.0.0.1:1/".parse().unwrap(), None).unwrap();
		let auth = Auth::new("test", Decider::Server(client));
		let answer = auth.submit(auth.request(moq_auth::Transport::Http, "/"), None).unwrap();
		drop(answer);
	}

	#[tokio::test]
	async fn dropping_an_admission_cancels_the_http_exchange() {
		use tokio::io::AsyncReadExt;

		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let auth = Auth::new("test", Decider::Server(moq_auth::Client::new(url, None).unwrap()));
		// Through `Auth::admit`, so detaching the answer anywhere on that path fails here.
		let mut admission = Box::pin(auth.admit(auth.request(moq_auth::Transport::Http, "/")));
		let (mut socket, _) = tokio::select! {
			accepted = listener.accept() => accepted.unwrap(),
			result = &mut admission => panic!("admitted before the server accepted: {:?}", result.err()),
		};
		let mut buffer = [0; 1024];
		let received = tokio::select! {
			received = socket.read(&mut buffer) => received.unwrap(),
			result = &mut admission => panic!("admitted before the server replied: {:?}", result.err()),
		};
		assert_ne!(received, 0, "the caller drove an HTTP request");
		drop(admission);
		// A request awaiting its response cannot return its connection to the pool.
		// Cancelling it closes that connection even while the auth server is stalled.
		loop {
			match socket.read(&mut buffer).await {
				Ok(0) => break,
				Ok(_) => {}
				Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => break,
				Err(err) => panic!("reading the cancelled request: {err}"),
			}
		}
	}

	fn submit_embedded(auth: &Auth, path: &str) -> Answer {
		auth.submit(auth.request(moq_auth::Transport::Http, path), None)
			.unwrap()
	}

	#[tokio::test]
	async fn an_abandoned_embedded_admission_is_skipped() {
		let (auth, mut admissions) = Auth::embedded("test");
		drop(submit_embedded(&auth, "/gone"));
		let waiting = submit_embedded(&auth, "/waiting");
		let admission = admissions.next().await.unwrap();
		assert_eq!(
			admission.request.path, "/waiting",
			"the decider never sees a session that gave up"
		);
		admission.refuse(Error::Refused(Default::default()));
		assert!(matches!(waiting.await, Err(Error::Refused(_))));
	}

	#[tokio::test]
	async fn abandoned_embedded_admissions_are_pruned_without_a_decider() {
		let (auth, mut admissions) = Auth::embedded("test");
		let waiting: Vec<_> = (0..32)
			.map(|i| submit_embedded(&auth, &format!("/waiting/{i}")))
			.collect();
		for i in 0..1024 {
			drop(submit_embedded(&auth, &format!("/gone/{i}")));
			let queued = admissions.0.lock().pending.len();
			assert!(queued <= 2 * waiting.len(), "{queued} admissions queued");
		}
		for i in 0..waiting.len() {
			let admission = admissions.next().await.unwrap();
			assert_eq!(
				admission.request.path,
				format!("/waiting/{i}"),
				"waiting sessions keep their order"
			);
		}
		drop(waiting);
		assert!(
			admissions
				.0
				.lock()
				.pending
				.iter()
				.all(|admission| admission.reply.is_closed())
		);
	}

	#[tokio::test]
	async fn a_cancelled_burst_is_reclaimed_without_a_later_push() {
		let (auth, admissions) = Auth::embedded("test");
		// A stalled decider takes none of the burst, then every session times out
		// and nothing is pushed afterwards.
		let burst: Vec<_> = (0..1024)
			.map(|i| submit_embedded(&auth, &format!("/burst/{i}")))
			.collect();
		assert_eq!(admissions.0.lock().pending.len(), 1024);
		drop(burst);
		assert!(
			admissions.0.lock().pending.is_empty(),
			"a burst whose sessions all gave up is reclaimed"
		);
	}

	#[tokio::test]
	async fn dropping_embedded_admissions_fails_waiting_and_later_sessions() {
		let (auth, admissions) = Auth::embedded("test");
		let waiting = submit_embedded(&auth, "/waiting");
		drop(admissions);
		assert!(matches!(waiting.await, Err(Error::Unavailable(_))));
		let later = auth.submit(auth.request(moq_auth::Transport::Http, "/later"), None);
		assert!(matches!(later.err(), Some(Error::Unavailable(_))));
	}

	#[tokio::test]
	async fn embedded_admissions_end_once_every_auth_is_gone() {
		let (auth, mut admissions) = Auth::embedded("test");
		let clone = auth.clone();
		let next = tokio::spawn(crate::task::boxed(async move { admissions.next().await.is_none() }));
		tokio::task::yield_now().await;
		drop(auth);
		tokio::task::yield_now().await;
		assert!(!next.is_finished(), "a clone can still submit");
		drop(clone);
		assert!(next.await.unwrap(), "no admission arrives once every clone is gone");
	}

	#[tokio::test]
	async fn queued_embedded_admissions_survive_the_last_auth() {
		let (auth, mut admissions) = Auth::embedded("test");
		let waiting = submit_embedded(&auth, "/waiting");
		drop(auth);
		let admission = admissions
			.next()
			.await
			.expect("a queued admission outlives the last Auth");
		assert_eq!(admission.request.path, "/waiting");
		admission.refuse(Error::Refused(Default::default()));
		assert!(matches!(waiting.await, Err(Error::Refused(_))));
		assert!(admissions.next().await.is_none());
	}

	fn prefixes(texts: &[&str]) -> moq_auth::Prefixes {
		texts.iter().map(|text| text.parse().unwrap()).collect()
	}

	fn config(url: Option<&str>, public: &[&str]) -> Config {
		Config {
			url: url.map(|url| url.parse().unwrap()),
			public: public.iter().map(|p| p.parse().unwrap()).collect(),
			..Default::default()
		}
	}

	/// An embedder's grant meets the contract an auth server's does.
	#[test]
	fn a_lease_refuses_a_grant_the_contract_refuses() {
		let mut tier = Grant::new(moq_net::Prefix::all(), moq_net::Prefix::all());
		tier.tier = Some("a b".into());
		assert!(Lease::new("/room", lease::Consumer::fixed(tier)).is_err());
	}

	#[tokio::test(start_paused = true)]
	async fn an_invalid_label_at_revalidation_ends_the_lease() {
		let grant = Grant::new(moq_net::Prefix::all(), moq_net::Prefix::all());
		let (producer, consumer) = lease::Producer::new(grant.clone());
		let mut lease = Lease::new("/room", consumer).unwrap();
		let mut wildcard = grant;
		wildcard.label = Some("project/*".into());
		producer.update(wildcard);
		assert!(lease.ended().await.to_string().contains("invalid stats label"));
		assert!(lease.granted().label.is_empty(), "the label never applied");
	}

	#[test]
	fn typed_refusal_preserves_transport_status() {
		use moq_auth::refusal::Reason;
		use moq_net::SessionError;
		for (reason, status, code) in [
			(
				Reason::Refused,
				http::StatusCode::UNAUTHORIZED,
				SessionError::Unauthorized,
			),
			(Reason::Expired, http::StatusCode::UNAUTHORIZED, SessionError::Expired),
			(
				Reason::Forbidden,
				http::StatusCode::FORBIDDEN,
				SessionError::Unauthorized,
			),
			(
				Reason::Malformed,
				http::StatusCode::UNAUTHORIZED,
				SessionError::MalformedAuthToken,
			),
			(
				Reason::Limit,
				http::StatusCode::TOO_MANY_REQUESTS,
				SessionError::TooManyRequests,
			),
		] {
			let mut refusal = moq_auth::Refusal::default();
			refusal.reason = reason;
			let error = Error::from(moq_auth::Error::Refused(refusal));
			assert_eq!(http::StatusCode::from(&error), status);
			assert_eq!(SessionError::from(&error), code);
		}
		let outage = Error::Unavailable("down".into());
		assert_eq!(SessionError::from(&outage), SessionError::App(502));
	}

	#[test]
	fn every_transport_has_an_auth_name() {
		use moq_tokio::Transport as T;
		for transport in [T::Quic, T::WebTransport, T::WebSocket, T::Tcp, T::Tls, T::Unix] {
			assert_eq!(super::transport(transport).as_str(), transport.as_str());
		}
	}

	/// Nothing holds a session admitted without a pacer to a cap, whatever its transport
	/// claims, so a capped grant is refused rather than dropped: at admission, and on a
	/// lease built without one.
	#[tokio::test(start_paused = true)]
	async fn capped_grants_are_refused_without_a_pacer() {
		use moq_auth::Transport::*;
		let rate = moq_auth::Rate::from_bps(8000).unwrap();
		for transport in [Quic, WebTransport, WebSocket, Tcp, Tls, Unix, Http, Rtmp, Srt] {
			for publish in [false, true] {
				let mut grant = Grant::new(Prefix::all(), Prefix::all());
				match publish {
					true => grant.publish.rate = Some(rate),
					false => grant.subscribe.rate = Some(rate),
				}
				let (auth, mut admissions) = Auth::embedded("test");
				let request = auth.request(transport, "/room");
				let (result, ()) = tokio::join!(auth.admit(request), async {
					admissions
						.next()
						.await
						.unwrap()
						.grant(lease::Consumer::fixed(grant.clone()));
				});
				let Err(Error::Unenforced { reason: message, .. }) = result else {
					panic!("{transport} admitted a cap it cannot enforce");
				};
				assert_eq!(message, caps::UNENFORCED, "{transport}");

				let (auth, mut admissions) = Auth::embedded("test");
				let request = auth.request(transport, "/room");
				let pacer = Pacer::new(|_| {});
				let (result, ()) = tokio::join!(auth.admit_paced(request, Some(pacer)), async {
					admissions
						.next()
						.await
						.unwrap()
						.grant(lease::Consumer::fixed(grant.clone()));
				});
				assert_eq!(result.expect("paced").caps(), Caps::of(&grant), "{transport}");

				assert!(matches!(
					Lease::new("/room", lease::Consumer::fixed(grant)),
					Err(Error::Unenforced { .. })
				));
			}
		}
	}

	/// A lease without in-band auth applies a re-checked cap through its pacer, and ends
	/// on one without a pacer.
	#[tokio::test(start_paused = true)]
	async fn a_rechecked_cap_reaches_the_connection() {
		use futures::FutureExt;
		let rate = moq_auth::Rate::from_bps(8000).unwrap();
		let uncapped = Grant::new(Prefix::all(), Prefix::all());
		let mut capped = uncapped.clone();
		capped.subscribe.rate = Some(rate);

		let applied = Arc::new(std::sync::Mutex::new(Vec::new()));
		let record = applied.clone();
		let pacer = Pacer::new(move |caps| record.lock().unwrap().push(caps));
		let (producer, consumer) = lease::Producer::new(uncapped.clone());
		let (auth, mut admissions) = Auth::embedded("test");
		let request = auth.request(moq_auth::Transport::Quic, "/room");
		let (lease, ()) = tokio::join!(auth.admit_paced(request, Some(pacer)), async {
			admissions.next().await.unwrap().grant(consumer);
		});
		let mut lease = lease.unwrap();
		for grant in [&capped, &uncapped] {
			producer.update(grant.clone());
			assert!(lease.ended().now_or_never().is_none(), "a cap change keeps the lease");
		}
		producer.revoke(lease::Reason::Refused);
		assert_eq!(lease.ended().await, lease::Reason::Refused);
		assert_eq!(*applied.lock().unwrap(), [Caps::of(&capped), Caps::default()]);

		let (producer, consumer) = lease::Producer::new(uncapped);
		let mut lease = Lease::new("/room", consumer).unwrap();
		producer.update(capped);
		assert_eq!(lease.ended().await.to_string(), caps::UNENFORCED);
	}

	#[kio::test]
	async fn a_gateway_lease_only_admits_caps_its_transport_enforces() {
		use futures::FutureExt;
		use moq_net::bandwidth::{Cap, Limit, Rate};

		let mut publish = Limit::default();
		let limits = Limits {
			publish: Some(publish.clone()),
			..Limits::default()
		};
		let mut grant = Grant::new(Prefix::all(), Prefix::all());
		grant.publish.rate = Some(moq_auth::Rate::from_bps(8000).unwrap());
		let (producer, consumer) = lease::Producer::new(grant.clone());
		let mut lease = Lease::gateway("/room", consumer, limits.clone()).unwrap();
		assert_eq!(publish.get(), Some(Cap::new(Rate::from_bps(8000))));

		grant.publish.rate = None;
		producer.update(grant.clone());
		assert!(lease.ended().now_or_never().is_none());
		assert_eq!(publish.get(), None);

		grant.subscribe.rate = Some(moq_auth::Rate::from_bps(8000).unwrap());
		assert!(matches!(
			Lease::gateway("/room", lease::Consumer::fixed(grant.clone()), limits),
			Err(Error::Unenforced { .. })
		));
		producer.update(grant);
		assert_eq!(lease.ended().await.to_string(), caps::UNENFORCED);
	}

	#[test]
	fn exactly_one_source() {
		assert!(config(None, &[]).validate(false).is_err());
		assert!(config(Some("http://127.0.0.1:4440/"), &[""]).validate(false).is_err());
		assert!(config(Some("http://127.0.0.1:4440/"), &[]).validate(false).is_ok());
		assert!(config(None, &["anon"]).validate(false).is_ok());

		let split = Config {
			public_subscribe: prefixes(&["anon"]).into_iter().collect(),
			..Default::default()
		};
		assert!(split.validate(false).is_ok());
		let grant = split.public_grant().unwrap();
		assert_eq!(grant.subscribe.path, prefixes(&["anon"]));
		assert!(grant.publish.path.is_empty());
	}

	/// An unknown `[auth]` key, such as the never-released `verifications`, fails to parse.
	#[test]
	fn unknown_keys_are_refused() {
		let error = toml::from_str::<Config>("url = \"http://127.0.0.1:4440/\"\nverifications = 4\n").unwrap_err();
		assert!(error.to_string().contains("verifications"), "{error}");
	}

	/// The public rules are rooted at `/`, like a token with an empty root. The empty
	/// prefix reads the same either way, which is how rooting them at the dialed path went
	/// unnoticed: `anon` at `/rooms/123` granted `rooms/123/anon`.
	#[tokio::test]
	async fn public_rules_are_rooted_at_slash() {
		let auth = Config {
			public_publish: prefixes(&["anon"]).into_iter().collect(),
			public_subscribe: prefixes(&["anon", "lobby/chat"]).into_iter().collect(),
			..Default::default()
		}
		.init("relay-1", &moq_tokio::tls::Connect::default(), false)
		.unwrap();

		for (path, root, publish, subscribe) in [
			("/", "", &["anon"][..], &["anon", "lobby/chat"][..]),
			("/anon", "anon", &[""], &[""]),
			("/anon/room", "anon/room", &[""], &[""]),
			("/lobby", "lobby", &[], &["chat"]),
		] {
			let lease = auth.admit(auth.request(moq_auth::Transport::Quic, path)).await.unwrap();
			assert_eq!(lease.granted().root, Path::new(root).unwrap(), "{path}");
			assert_eq!(lease.granted().publish.path, prefixes(publish), "{path}");
			assert_eq!(lease.granted().subscribe.path, prefixes(subscribe), "{path}");
		}

		// A path the rules don't reach is refused, never an outage the client retries.
		for path in ["/rooms/123", "/other/room", "/anonymous/room"] {
			let Err(err) = auth.admit(auth.request(moq_auth::Transport::Quic, path)).await else {
				panic!("{path} was admitted");
			};
			assert!(matches!(err, Error::Refused(_)), "{path}: {err}");
			assert_eq!(http::StatusCode::from(&err), http::StatusCode::UNAUTHORIZED);
		}
	}

	/// Public rules verify nothing, so a token is refused rather than ignored.
	#[tokio::test]
	async fn public_rules_refuse_a_token() {
		let auth = config(None, &[""])
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let mut setup = auth.request(moq_auth::Transport::Quic, "/");
		setup.token = Some(moq_auth::Token::new(moq_auth::Token::CAT, b"anything".to_vec()));
		let Err(err) = auth.admit(setup).await else {
			panic!("a token was admitted on the public grant");
		};
		assert!(matches!(err, Error::Refused(_)), "{err}");

		// A query is the client's own: the relay reads no parameter in it as a token.
		let mut query = auth.request(moq_auth::Transport::WebSocket, "/");
		query.query = Some("jwt=eyJ".into());
		assert!(auth.admit(query).await.is_ok());
	}

	/// A certificate is a fact the public rules ignore: it gets exactly what anyone does.
	#[tokio::test]
	async fn a_public_config_admits_anonymous_and_certificate_alike() {
		let auth = config(None, &["anon"])
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let anonymous = auth.request(moq_auth::Transport::Quic, "/anon/room");
		let mut certificate = anonymous.clone();
		certificate.tls = Some({
			let mut peer = moq_auth::Peer::new("edge0", "ab".repeat(32));
			peer.chain = vec!["ab".repeat(32)];
			peer.issuer = "CN=cluster".into();
			peer
		});
		for request in [anonymous, certificate] {
			let lease = auth.admit(request).await.unwrap();
			assert_eq!(lease.granted().root, Path::from_static("anon/room"));
			assert_eq!(lease.granted().subscribe.path, prefixes(&[""]));
			assert_eq!(lease.granted().tier, Tier::default());
		}
	}

	/// A certificate whose lineage could not be traced is refused before any decider
	/// sees it as a bare leaf, which would hide the intermediate a server scopes by.
	#[tokio::test]
	async fn an_untraced_certificate_chain_is_refused() {
		let auth = config(None, &["anon"])
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let mut request = auth.request(moq_auth::Transport::Quic, "/anon/room");
		request.tls = Some({
			let mut peer = moq_auth::Peer::new("edge0", "ab".repeat(32));
			peer.issuer = "CN=cluster".into();
			peer
		});
		assert!(matches!(auth.admit(request).await, Err(Error::Request(_))));
	}

	/// A certificate admits until its chain ends, not after.
	#[tokio::test]
	async fn an_ended_certificate_chain_is_refused() {
		let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
		let auth = config(None, &["anon"])
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let mut request = auth.request(moq_auth::Transport::Quic, "/anon/room");
		request.tls = Some({
			let mut peer = moq_auth::Peer::new("edge0", "ab".repeat(32));
			peer.chain = vec!["ab".repeat(32)];
			peer.expires = Some(clock.wall() + std::time::Duration::from_secs(60));
			peer
		});
		assert!(auth.admit(request.clone()).await.is_ok());
		clock.advance(std::time::Duration::from_secs(60)).unwrap();
		let Err(Error::Refused(refusal)) = auth.admit(request).await else {
			panic!("an ended chain was admitted");
		};
		assert_eq!(refusal.reason, moq_auth::refusal::Reason::Expired);
	}

	/// A listener with no roots trusts the leaf alone, so a client still sending its
	/// expired issuer is admitted.
	#[tokio::test]
	async fn an_expired_issuer_is_admitted_without_roots() {
		let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
		let root_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut root_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
		root_params.serial_number = Some(1u64.into());
		root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
		root_params.not_before = rcgen::date_time_ymd(1970, 1, 1);
		root_params.not_after = rcgen::date_time_ymd(1970, 1, 2);
		let root = root_params.self_signed(&root_key).unwrap();
		let issuer = rcgen::Issuer::new(root_params, root_key);
		let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut leaf = rcgen::CertificateParams::new(vec!["edge0.invalid".to_string()]).unwrap();
		leaf.serial_number = Some(2u64.into());
		let leaf = leaf.signed_by(&key, &issuer).unwrap();

		let mut listen = moq_tokio::tls::Listen::default();
		listen.generate = vec!["localhost".into()];
		listen.any_client_cert = true;
		let serve = listen.load().unwrap();

		let auth = config(None, &["anon"])
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let mut request = auth.request(moq_auth::Transport::Quic, "/anon/room");
		request.tls = peer(&serve.peer(vec![leaf.into(), root.into()]));
		assert_eq!(
			request.tls.as_ref().unwrap().chain.len(),
			2,
			"the issuer is still listed"
		);
		auth.admit(request).await.unwrap();
	}

	/// The relay reports the chain the leaf provably descends from, leaf first, ending
	/// at the listener root it verified against even when the client sent only its leaf.
	#[test]
	fn a_peer_reports_its_lineage_to_the_listener_root() {
		let root_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut root_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
		root_params.serial_number = Some(1u64.into());
		root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
		let root = root_params.self_signed(&root_key).unwrap();
		let issuer = rcgen::Issuer::new(root_params, root_key);
		let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut leaf = rcgen::CertificateParams::new(vec!["edge0.invalid".to_string()]).unwrap();
		leaf.serial_number = Some(2u64.into());
		let leaf = leaf.signed_by(&key, &issuer).unwrap();

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("root.pem");
		std::fs::write(&path, root.pem()).unwrap();
		let mut listen = moq_tokio::tls::Listen::default();
		listen.generate = vec!["localhost".into()];
		listen.root = vec![path];
		let serve = listen.load().unwrap();

		let peer = peer(&serve.peer(vec![leaf.into()])).unwrap();
		let root = serve.peer(vec![root.into()]).fingerprint().unwrap();
		assert_eq!(peer.chain, vec![peer.fingerprint.clone(), root]);
	}

	/// A public prefix covers its path and everything beneath it, but no sibling sharing
	/// its bytes, and the empty prefix covers everything.
	#[tokio::test]
	async fn a_public_prefix_admits_its_whole_subtree() {
		let auth = config(None, &["anon"])
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap();

		// Dialed at or beneath the prefix, the grant is everything there.
		for (path, root) in [("/anon", "anon"), ("/anon/room", "anon/room")] {
			let lease = auth.admit(auth.request(moq_auth::Transport::Quic, path)).await.unwrap();
			assert_eq!(lease.granted().root, Path::new(root).unwrap(), "{path}");
			assert_eq!(lease.granted().publish, prefixes(&[""]).into(), "{path}");
			assert_eq!(lease.granted().subscribe, prefixes(&[""]).into(), "{path}");
		}

		// Dialed above it, the grant reaches only that prefix.
		let lease = auth.admit(auth.request(moq_auth::Transport::Quic, "/")).await.unwrap();
		assert_eq!(lease.granted().publish, prefixes(&["anon"]).into());

		// A sibling, even one starting with the same bytes, is not reached.
		for path in ["/anonymous", "/other"] {
			let Err(err) = auth.admit(auth.request(moq_auth::Transport::Quic, path)).await else {
				panic!("{path} was admitted");
			};
			assert!(matches!(err, Error::Refused(_)), "{path}: {err}");
		}

		// The empty prefix covers every path.
		let everything = config(None, &[""])
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let lease = everything
			.admit(everything.request(moq_auth::Transport::Quic, "/other/room"))
			.await
			.unwrap();
		assert_eq!(lease.granted().publish, prefixes(&[""]).into());
	}

	/// The embedder's answer is the session's verdict; an answer that never comes,
	/// or a decider that is gone, is an outage rather than a refusal.
	#[tokio::test]
	async fn an_embedded_auth_admits_what_the_embedder_answers() {
		let (auth, mut admissions) = Auth::embedded("relay-1");
		let request = || auth.request(moq_auth::Transport::Quic, "/anon/room");

		let decide = async {
			let admission = admissions.next().await.expect("an admission");
			assert_eq!(admission.request.path, "/anon/room");
			admission.grant(lease::Consumer::fixed(Grant::new(prefixes(&[""]), prefixes(&[""]))));
			let admission = admissions.next().await.expect("an admission");
			admission.refuse(Error::Refused(Default::default()));
			// A grant that admits nothing is the decider's mistake, refused like a server's.
			let admission = admissions.next().await.expect("an admission");
			admission.grant(lease::Consumer::fixed(Grant::new(Prefixes::new(), Prefixes::new())));
			// Dropped without an answer.
			drop(admissions.next().await.expect("an admission"));
			admissions
		};
		let admit = async {
			let lease = auth.admit(request()).await.expect("granted");
			assert_eq!(lease.granted().root, Path::from_static("anon/room"));
			assert!(matches!(auth.admit(request()).await, Err(Error::Refused(_))));
			assert!(matches!(auth.admit(request()).await, Err(Error::Refused(_))));
			assert!(matches!(auth.admit(request()).await, Err(Error::Unavailable(_))));
		};
		let (admissions, ()) = tokio::join!(decide, admit);

		drop(admissions);
		assert!(matches!(auth.admit(request()).await, Err(Error::Unavailable(_))));
	}

	#[tokio::test]
	async fn dropping_the_last_auth_ends_admissions() {
		use futures::FutureExt;

		let (auth, mut admissions) = Auth::embedded("relay-1");
		let clone = auth.clone();
		drop(auth);
		assert!(admissions.next().now_or_never().is_none(), "a clone still admits");
		drop(clone);
		assert!(admissions.next().await.is_none());
	}

	#[tokio::test]
	async fn refuse_answers_the_admission_queue() {
		let auth = Auth::refuse("relay-1");
		let request = auth.request(moq_auth::Transport::Quic, "/anon/room");
		assert!(matches!(auth.admit(request).await, Err(Error::Refused(_))));
	}

	/// The session supervisor re-polls `ended` on every nudge; that must not
	/// restart the countdown to `expires`.
	#[kio::test]
	async fn re_polling_keeps_the_expiry_deadline() {
		use std::time::Duration;

		let start = kio::clock::now();
		let mut grant = Grant::new(prefixes(&[""]), prefixes(&[""]));
		grant.expires = Some(kio::clock::wall() + Duration::from_secs(10));
		let mut lease = Lease::new("/room", lease::Consumer::fixed(grant)).unwrap();
		for _ in 0..9 {
			assert!(
				kio::clock::timeout(Duration::from_secs(1), lease.ended())
					.await
					.is_err()
			);
		}
		assert_eq!(lease.ended().await, lease::Reason::Expired);
		assert_eq!(
			kio::clock::now(),
			start.saturating_add(Duration::from_secs(10)),
			"expired at the deadline despite re-polling"
		);
	}

	#[kio::test]
	async fn an_expired_grant_ends_at_once() {
		use std::time::Duration;

		let mut grant = Grant::new(prefixes(&[""]), prefixes(&[""]));
		grant.expires = Some(kio::clock::wall() + Duration::from_secs(1));
		let (producer, consumer) = lease::Producer::new(grant.clone());
		let mut lease = Lease::new("/room", consumer).unwrap();

		grant.expires = Some(kio::clock::wall() - Duration::from_secs(1));
		let start = kio::clock::now();
		producer.update(grant.clone());
		assert_eq!(lease.ended().await, lease::Reason::Expired);
		assert_eq!(kio::clock::now(), start, "no grace after expiry");

		// Nor is a lease taken on one already past.
		let Err(err) = Lease::new("/room", lease::Consumer::fixed(grant)) else {
			panic!("an expired grant was leased");
		};
		assert_eq!(moq_net::SessionError::from(&err), moq_net::SessionError::Expired);
	}

	#[test]
	fn token_keeps_every_grant_prefix() {
		let mut grant = Grant::new(prefixes(&["alice"]), prefixes(&[""]));
		grant.root = Some("pid/room".into());
		grant.tier = Some("gold".into());
		grant.label = Some("project/key/123".into());
		let token = Granted::new("/vanity/room", &grant).unwrap();
		assert_eq!(token.root, Path::from_static("pid/room"));
		assert_eq!(token.publish.path, prefixes(&["alice"]));
		assert_eq!(token.subscribe.path, prefixes(&[""]));
		assert_eq!(token.tier, Tier::new(moq_net::Path::from_static("gold")));
		assert_eq!(token.label, Path::from_static("project/key/123"));

		let all = prefixes(&["lobby/chat", "alice", ""]);
		let token = Granted::new("/", &Grant::new(all.clone(), Prefixes::new())).unwrap();
		assert_eq!(token.publish.path, all);
		assert!(
			token.label.is_empty(),
			"an absent label is the empty label, not the root"
		);
	}

	/// A dot segment never reaches the decider, however it is spelled; a name that
	/// only contains dots is an ordinary segment.
	#[tokio::test]
	async fn admit_refuses_dot_segments() {
		let auth = config(None, &[""])
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		for path in ["/tenant-a/../tenant-b", "/..", "/a/.", "/a/%2e%2E/b", "/a/.%2e", "/%2E"] {
			let Err(err) = auth.admit(auth.request(moq_auth::Transport::Quic, path)).await else {
				panic!("{path} was admitted");
			};
			assert!(matches!(err, Error::Request(_)), "{path}: {err}");
		}
		for path in ["/a/...", "/.hidden", "/a/..b"] {
			auth.admit(auth.request(moq_auth::Transport::Quic, path))
				.await
				.unwrap_or_else(|err| panic!("{path}: {err}"));
		}
	}

	#[test]
	fn token_refuses_empty_segments() {
		let all = || Grant::new(prefixes(&[""]), prefixes(&[""]));
		// The dialed URL path's one leading `/` is syntax; any other empty segment is the client's.
		assert_eq!(Granted::new("/room", &all()).unwrap().root, Path::from_static("room"));
		for dialed in ["/room/", "//room", "/room//cam"] {
			assert!(
				matches!(Granted::new(dialed, &all()), Err(Error::Request(_))),
				"{dialed}"
			);
		}

		// A grant naming one is the auth server's.
		let mut grant = all();
		grant.root = Some("room/".into());
		assert!(matches!(Granted::new("/room", &grant), Err(Error::Forbidden(_))));
	}

	#[test]
	fn a_narrower_recheck_is_not_covered() {
		let wide = Granted::new("/room", &Grant::new(prefixes(&[""]), prefixes(&[""]))).unwrap();
		let narrow = Granted::new("/room", &Grant::new(prefixes(&["alice"]), prefixes(&[""]))).unwrap();
		let moved = Granted::new("/other", &Grant::new(prefixes(&[""]), prefixes(&[""]))).unwrap();
		let mut mounted = Grant::new(prefixes(&[""]), prefixes(&[""]));
		mounted.mounts.insert(".svc".into(), ".svc/room".into());
		let mounted = Granted::new("/room", &mounted).unwrap();
		assert_eq!(
			mounted.mounts,
			[(Path::from_static(".svc"), Path::from_static(".svc/room"))]
		);
		assert!(wide.covered_by(&wide));
		assert!(narrow.covered_by(&wide));
		assert!(!wide.covered_by(&narrow));
		assert!(!wide.covered_by(&moved));
		// A mount moves what a path resolves to, so either way it is a new scope.
		assert!(!wide.covered_by(&mounted));
		assert!(!mounted.covered_by(&wide));
	}

	/// Routes a session announced were recorded as a peer's or not; a re-check that
	/// flips it closes the session rather than misreport them.
	#[tokio::test]
	async fn a_recheck_that_flips_the_link_closes() {
		let grant = Grant::new(prefixes(&[""]), prefixes(&[""]));
		let (producer, consumer) = lease::Producer::new(grant.clone());
		let mut lease = Lease::new("/", consumer).unwrap();
		assert_eq!(lease.granted().link, None);

		let mut peer = grant;
		peer.link = Some(moq_auth::Link::Peer);
		producer.update(peer.clone());
		assert_eq!(lease.ended().await.to_string(), "link changed");

		// Routes already offered to (or withheld from) the session were filtered
		// by whether it is upstream, so flipping that closes it too.
		let (producer, consumer) = lease::Producer::new(peer.clone());
		let mut lease = Lease::new("/", consumer).unwrap();
		let mut upstream = peer;
		upstream.link = Some(moq_auth::Link::Upstream);
		producer.update(upstream);
		assert_eq!(lease.ended().await.to_string(), "link changed");
	}

	#[test]
	fn a_recheck_resolves_a_dropped_root_to_the_dialed_path() {
		let everything = || Grant::new(prefixes(&[""]), prefixes(&[""]));
		let mut aliased = everything();
		aliased.root = Some("pid/room".into());
		let token = Granted::new("/vanity/room", &aliased).unwrap();
		assert_eq!(token.root, Path::from_static("pid/room"));

		// The same alias still names the same root.
		assert_eq!(token.recheck(&aliased).unwrap().root, token.root);
		// A grant without the alias is relative to what was dialed, not to the old root.
		assert_eq!(
			token.recheck(&everything()).unwrap().root,
			Path::from_static("vanity/room")
		);
	}

	/// The signer and `Path::new` agree on every root spelled with `a`, `/`, and `\` up to
	/// seven bytes, so a token is never issued for a root the relay refuses, nor refused for
	/// one it accepts.
	#[test]
	fn a_signer_issues_exactly_the_roots_a_path_accepts() {
		let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).unwrap();
		let mut frontier = vec![String::new()];
		let mut roots = frontier.clone();
		for _ in 0..7 {
			frontier = frontier
				.iter()
				.flat_map(|root| ['a', '/', '\\'].map(|c| format!("{root}{c}")))
				.collect();
			roots.extend(frontier.iter().cloned());
		}
		assert_eq!(roots.len(), 3280);
		for root in roots {
			let claims = moq_auth::Claims::default()
				.with_root(&root)
				.with_publish([moq_auth::Prefix::all()]);
			assert_eq!(key.sign(&claims).is_ok(), Path::new(&root).is_ok(), "{root:?}");
		}
	}
}

#[cfg(test)]
mod admission_tests;
